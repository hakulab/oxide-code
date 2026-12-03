//! Event-driven Markdown renderer with incremental block caching for assistant transcripts.

mod links;
mod table;

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::render::highlight::{HighlightState, highlight_code_line};
use crate::style::theme::Theme;

use links::push_autolinked_spans;
use table::{ParsedTable, render_table};

pub use links::{Hyperlink, extract_links, format_osc8};

/// Horizontal rule glyph repeated for Markdown thematic breaks.
const THEMATIC_BREAK_RULE: &str = "────────────────────";
/// ASCII fallback for Markdown thematic breaks.
const ASCII_THEMATIC_BREAK_RULE: &str = "--------------------";

const fn parser_options() -> Options {
    Options::ENABLE_TABLES
        .union(Options::ENABLE_STRIKETHROUGH)
        .union(Options::ENABLE_TASKLISTS)
}

/// A fenced or indented code block extracted from Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeBlockSnippet {
    /// Language tag from the code fence info string, or empty if unspecified.
    pub lang: String,
    /// Raw code contents inside the block.
    pub code: String,
}

/// Extracts all code blocks from `markdown` in document order.
#[must_use]
pub fn extract_code_blocks(markdown: &str) -> Vec<CodeBlockSnippet> {
    let mut blocks = Vec::new();
    let mut in_code_block = false;
    let mut current_lang = String::new();
    let mut current_code = String::new();

    for event in Parser::new_ext(markdown, parser_options()) {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code_block = true;
                current_lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                current_code.clear();
            }

            Event::Text(text) if in_code_block => {
                current_code.push_str(&text);
            }

            Event::End(TagEnd::CodeBlock) => {
                blocks.push(CodeBlockSnippet {
                    lang: std::mem::take(&mut current_lang),
                    code: std::mem::take(&mut current_code),
                });
                in_code_block = false;
            }

            _ => {}
        }
    }

    blocks
}

/// Incremental Markdown block cache for streaming assistant responses.
///
/// Caches rendered lines for closed top-level blocks (blank-line boundaries outside open fenced
/// code blocks and plain paragraph lines without inline syntax delimiters) so each streaming
/// update only re-parses the trailing unclosed block.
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
/// Supports headings, ordered and unordered lists, task lists, blockquotes, thematic breaks, GFM
/// tables, inline formatting, links, and syntax-highlighted code blocks.
pub fn render_markdown(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_markdown_with_width(text, first_prefix, theme, None)
}

/// Renders a Markdown string into styled Ratatui lines using an optional viewport `width` for
/// horizontal rules and tables.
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
    let mut renderer = MarkdownRenderer::new(text, first_prefix, theme, width, ascii);
    renderer.render();
    renderer.finish()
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
        let block_prefix = if cache.cached_lines.is_empty() {
            first_prefix
        } else {
            None
        };
        let closed_lines = render_markdown_with_options(
            &remaining[..newly_closed],
            block_prefix,
            theme,
            width,
            ascii,
        );
        cache.cached_lines.extend(closed_lines);
        cache.cached_prefix.push_str(&remaining[..newly_closed]);
    }

    let tail = &text[cache.cached_prefix.len()..];
    let tail_prefix = if cache.cached_lines.is_empty() {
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

#[derive(Debug, Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

struct ListState {
    kind: ListKind,
    item_pending_marker: bool,
}

struct CodeBlockState {
    lang: String,
    highlight_state: HighlightState,
    buffer: String,
}

struct TableBuilder {
    alignments: Vec<Alignment>,
    header: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
}

struct MarkdownRenderer<'a> {
    source: &'a str,
    theme: &'a Theme,
    first_prefix: Option<(&'a str, Style)>,
    width: Option<u16>,
    rule_width: Option<usize>,
    ascii: bool,

    out: Vec<Line<'static>>,
    current_spans: Vec<Span<'static>>,
    line_has_content: bool,

    style_stack: Vec<Style>,
    blockquote_depth: usize,
    list_stack: Vec<ListState>,
    in_link: bool,

    code_block: Option<CodeBlockState>,
    table: Option<TableBuilder>,

    block_depth: usize,
    last_top_block_end: Option<usize>,
}

impl<'a> MarkdownRenderer<'a> {
    fn new(
        source: &'a str,
        first_prefix: Option<(&'a str, Style)>,
        theme: &'a Theme,
        width: Option<u16>,
        ascii: bool,
    ) -> Self {
        Self {
            source,
            theme,
            first_prefix,
            width,
            rule_width: width.map(|w| usize::from(w).clamp(12, 60)),
            ascii,
            out: Vec::new(),
            current_spans: Vec::new(),
            line_has_content: false,
            style_stack: vec![theme.message.assistant_body],
            blockquote_depth: 0,
            list_stack: Vec::new(),
            in_link: false,
            code_block: None,
            table: None,
            block_depth: 0,
            last_top_block_end: None,
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack
            .last()
            .copied()
            .unwrap_or(self.theme.message.assistant_body)
    }

    fn render(&mut self) {
        let parser = Parser::new_ext(self.source, parser_options()).into_offset_iter();
        for (event, range) in parser {
            self.handle_event(event, range);
        }
        self.flush_line();
        if let Some(prev_end) = self.last_top_block_end
            && !self.out.is_empty()
            && has_blank_line(&self.source[prev_end..])
        {
            self.push_line(Vec::new());
        }
    }

    fn finish(self) -> Vec<Line<'static>> {
        self.out
    }

    fn maybe_insert_blank_line(&mut self, start: usize) {
        if self.block_depth == 0
            && let Some(prev_end) = self.last_top_block_end
            && start >= prev_end
            && has_blank_line(&self.source[prev_end..start])
        {
            self.push_line(Vec::new());
        }
    }

    fn handle_event(&mut self, event: Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.handle_start(tag, range),
            Event::End(tag_end) => self.handle_end(tag_end, range),
            Event::Text(text) => self.handle_text(&text),
            Event::Code(code) => self.handle_inline_code(&code),
            Event::SoftBreak | Event::HardBreak => self.handle_break(),
            Event::Rule => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                let rule = format_thematic_break(self.rule_width, self.ascii);
                let mut spans = self.blockquote_prefix_spans();
                spans.push(Span::styled(rule, self.theme.markdown.rule));
                self.push_line(spans);
                if self.block_depth == 0 {
                    self.record_top_block_end(range.end);
                }
            }
            Event::TaskListMarker(checked) => {
                self.ensure_line_prefix();
                let marker = if checked { "[x] " } else { "[ ] " };
                self.current_spans
                    .push(Span::styled(marker, self.theme.markdown.bullet));
                self.line_has_content = true;
            }
            _ => {}
        }
    }

    fn handle_start(&mut self, tag: Tag<'_>, range: Range<usize>) {
        match tag {
            Tag::Paragraph => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                self.block_depth += 1;
            }

            Tag::Heading { .. } => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                self.block_depth += 1;
                self.style_stack.push(self.theme.markdown.heading);
            }

            Tag::BlockQuote(_) => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                self.block_depth += 1;
                self.blockquote_depth += 1;
                self.style_stack.push(self.theme.markdown.blockquote);
            }

            Tag::List(start_number) => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                self.block_depth += 1;
                let kind = start_number.map_or(ListKind::Unordered, ListKind::Ordered);
                self.list_stack.push(ListState {
                    kind,
                    item_pending_marker: false,
                });
            }

            Tag::Item => {
                self.flush_line();
                if let Some(list) = self.list_stack.last_mut() {
                    list.item_pending_marker = true;
                }
            }

            Tag::CodeBlock(kind) => self.start_code_block(kind, range.start),

            Tag::Table(alignments) => {
                self.flush_line();
                self.maybe_insert_blank_line(range.start);
                self.block_depth += 1;
                self.table = Some(TableBuilder {
                    alignments,
                    header: Vec::new(),
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                });
            }

            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
                self.style_stack.push(self.theme.markdown.table_header);
            }

            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
                self.style_stack.push(self.theme.message.assistant_body);
            }

            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.current_cell.clear();
                }
            }

            Tag::Strong => {
                let style = self.current_style().add_modifier(Modifier::BOLD);
                self.style_stack.push(style);
            }

            Tag::Emphasis => {
                let style = self.current_style().add_modifier(Modifier::ITALIC);
                self.style_stack.push(style);
            }

            Tag::Strikethrough => {
                let style = self.current_style().add_modifier(Modifier::CROSSED_OUT);
                self.style_stack.push(style);
            }

            Tag::Link { .. } => {
                self.in_link = true;
                let style = self.current_style().patch(self.theme.markdown.link);
                self.style_stack.push(style);
            }

            _ => {}
        }
    }

    fn handle_end(&mut self, tag_end: TagEnd, range: Range<usize>) {
        match tag_end {
            TagEnd::Paragraph => {
                self.flush_line();
                self.finish_block(range.end);
            }

            TagEnd::Heading(_) => {
                self.flush_line();
                _ = self.style_stack.pop();
                self.finish_block(range.end);
            }

            TagEnd::BlockQuote(_) => {
                self.flush_line();
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                _ = self.style_stack.pop();
                self.finish_block(range.end);
            }

            TagEnd::List(_) => {
                self.flush_line();
                _ = self.list_stack.pop();
                self.finish_block(range.end);
            }

            TagEnd::Item => {
                self.flush_line();
            }

            TagEnd::CodeBlock => {
                if let Some(mut code_block) = self.code_block.take() {
                    let body = code_block
                        .buffer
                        .strip_suffix('\n')
                        .unwrap_or(&code_block.buffer);
                    if !body.is_empty() {
                        let gutter = self.code_block_gutter_span();
                        for raw_line in body.split('\n') {
                            let mut spans = self.blockquote_prefix_spans();
                            spans.push(gutter.clone());
                            spans.extend(highlight_code_line(
                                raw_line,
                                &code_block.lang,
                                &mut code_block.highlight_state,
                                self.theme,
                            ));
                            self.push_line(spans);
                        }
                    }
                }
                self.finish_block(range.end);
            }

            TagEnd::Table => {
                if let Some(builder) = self.table.take() {
                    let parsed = ParsedTable {
                        alignments: builder.alignments,
                        header: builder.header,
                        rows: builder.rows,
                    };
                    for table_line in render_table(&parsed, self.theme, self.width, self.ascii) {
                        let mut spans = self.blockquote_prefix_spans();
                        spans.extend(table_line.spans);
                        self.push_line(spans);
                    }
                }
                self.finish_block(range.end);
            }

            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.header = std::mem::take(&mut table.current_row);
                }
                _ = self.style_stack.pop();
            }

            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.rows.push(std::mem::take(&mut table.current_row));
                }
                _ = self.style_stack.pop();
            }

            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table
                        .current_row
                        .push(std::mem::take(&mut table.current_cell));
                }
            }

            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                _ = self.style_stack.pop();
            }

            TagEnd::Link => {
                self.in_link = false;
                _ = self.style_stack.pop();
            }

            _ => {}
        }
    }

    fn code_block_gutter_span(&self) -> Span<'static> {
        let gutter = if self.ascii { "| " } else { "│ " };
        let style = self
            .theme
            .markdown
            .code_fence
            .remove_modifier(Modifier::ITALIC);
        Span::styled(gutter, style)
    }

    fn start_code_block(&mut self, kind: CodeBlockKind<'_>, start: usize) {
        self.flush_line();
        self.maybe_insert_blank_line(start);
        self.block_depth += 1;
        let lang = match kind {
            CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_owned(),
            CodeBlockKind::Indented => String::new(),
        };
        if !lang.is_empty() {
            let mut spans = self.blockquote_prefix_spans();
            spans.push(self.code_block_gutter_span());
            spans.push(Span::styled(lang.clone(), self.theme.markdown.code_fence));
            self.push_line(spans);
        }
        self.code_block = Some(CodeBlockState {
            lang,
            highlight_state: HighlightState::default(),
            buffer: String::new(),
        });
    }

    fn record_top_block_end(&mut self, end: usize) {
        let trimmed_end = self.source[..end]
            .trim_end_matches([' ', '\t', '\r', '\n'])
            .len();
        self.last_top_block_end = Some(trimmed_end);
    }

    fn finish_block(&mut self, end: usize) {
        self.block_depth = self.block_depth.saturating_sub(1);
        if self.block_depth == 0 {
            self.record_top_block_end(end);
        }
    }

    fn handle_text(&mut self, text: &str) {
        if let Some(code_block) = self.code_block.as_mut() {
            code_block.buffer.push_str(text);
            return;
        }

        let style = self.current_style();
        if self.table.is_none() {
            self.ensure_line_prefix();
            self.line_has_content = true;
        }
        let target = self
            .table
            .as_mut()
            .map_or(&mut self.current_spans, |table| &mut table.current_cell);
        if self.in_link {
            target.push(Span::styled(text.to_owned(), style));
        } else {
            push_autolinked_spans(text, style, self.theme, target);
        }
    }

    fn handle_inline_code(&mut self, code: &str) {
        let span = Span::styled(code.to_owned(), self.theme.markdown.inline_code);
        if let Some(table) = self.table.as_mut() {
            table.current_cell.push(span);
            return;
        }

        self.ensure_line_prefix();
        self.current_spans.push(span);
        self.line_has_content = true;
    }

    fn handle_break(&mut self) {
        let style = self.current_style();
        if let Some(table) = self.table.as_mut() {
            table.current_cell.push(Span::styled(" ".to_owned(), style));
            return;
        }

        self.flush_line();
    }

    fn blockquote_prefix_spans(&self) -> Vec<Span<'static>> {
        if self.blockquote_depth == 0 {
            return Vec::new();
        }
        let gutter = if self.ascii { "| " } else { "│ " };
        let gutter_style = self
            .theme
            .markdown
            .blockquote
            .remove_modifier(Modifier::ITALIC);
        (0..self.blockquote_depth)
            .map(|_| Span::styled(gutter, gutter_style))
            .collect()
    }

    fn ensure_line_prefix(&mut self) {
        if self.line_has_content {
            return;
        }

        self.current_spans.extend(self.blockquote_prefix_spans());

        let depth = self.list_stack.len();
        if let Some(list) = self.list_stack.last_mut() {
            let indent = "  ".repeat(depth - 1);
            if list.item_pending_marker {
                list.item_pending_marker = false;
                let marker = match &mut list.kind {
                    ListKind::Unordered => {
                        let bullet = if self.ascii { "* " } else { "• " };
                        format!("{indent}{bullet}")
                    }
                    ListKind::Ordered(number) => {
                        let label = format!("{indent}{number}. ");
                        *number += 1;
                        label
                    }
                };
                self.current_spans
                    .push(Span::styled(marker, self.theme.markdown.bullet));
            } else {
                self.current_spans.push(Span::styled(
                    "  ".repeat(depth),
                    self.theme.message.assistant_body,
                ));
            }
        }
    }

    fn flush_line(&mut self) {
        if !self.line_has_content {
            return;
        }
        let spans = std::mem::take(&mut self.current_spans);
        self.line_has_content = false;
        self.push_line(spans);
    }

    fn push_line(&mut self, mut spans: Vec<Span<'static>>) {
        if let Some((prefix, style)) = self.first_prefix.take() {
            spans.insert(0, Span::styled(prefix.to_owned(), style));
        }
        self.out.push(Line::from(spans));
    }
}

fn has_blank_line(gap: &str) -> bool {
    let mut newline_count = 0usize;
    for ch in gap.chars() {
        match ch {
            '\n' => {
                newline_count += 1;
                if newline_count >= 2 {
                    return true;
                }
            }
            ' ' | '\t' | '\r' => {}
            _ => newline_count = 0,
        }
    }
    false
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

fn detect_fence_open(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if !matches!(first, b'`' | b'~') {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

/// Returns the byte length of the longest prefix of `text` whose top-level blocks are closed.
///
/// Commits at top-level blank-line boundaries (`\n\n` outside open fenced code blocks) and after
/// plain paragraph lines whose following line cannot retroactively turn them into a Setext heading
/// or GFM table.
fn complete_blocks_len(text: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut last_closed = 0;
    let mut offset = 0;
    let mut prev_ended_newline = false;
    let mut prev_plain_end: Option<usize> = None;

    for segment in text.split_inclusive('\n') {
        offset += segment.len();
        let has_newline = segment.ends_with('\n');
        let without_lf = segment.strip_suffix('\n').unwrap_or(segment);
        let line = without_lf.strip_suffix('\r').unwrap_or(without_lf);
        let trimmed = line.trim_start();

        if let Some((fence_char, fence_len)) = fence {
            let run = trimmed.bytes().take_while(|&b| b == fence_char).count();
            if run >= fence_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            prev_ended_newline = has_newline;
            prev_plain_end = None;
            continue;
        }

        if let Some(opening) = detect_fence_open(trimmed) {
            fence = Some(opening);
            prev_ended_newline = has_newline;
            prev_plain_end = None;
            continue;
        }

        if let Some(plain_end) = prev_plain_end
            && !trimmed.is_empty()
            && !trimmed.starts_with(['-', '=', '>', '*', '+', '#'])
            && !trimmed.contains('|')
            && !trimmed.bytes().next().is_some_and(|b| b.is_ascii_digit())
        {
            last_closed = last_closed.max(plain_end);
        }

        if prev_ended_newline && has_newline && trimmed.is_empty() {
            last_closed = offset;
            prev_plain_end = None;
        } else if has_newline && is_plain_paragraph_line(line) {
            prev_plain_end = Some(offset);
        } else {
            prev_plain_end = None;
        }
        prev_ended_newline = has_newline;
    }

    last_closed
}

fn is_plain_paragraph_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !line.starts_with([' ', '\t', '>', '-', '*', '+', '#'])
        && !line.contains(['|', '*', '_', '`', '[', '~'])
        && !line.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ratatui::style::Modifier;

    use crate::style::theme::Theme;

    use super::{
        CodeBlockSnippet, MarkdownCache, THEMATIC_BREAK_RULE, complete_blocks_len,
        extract_code_blocks, render_markdown, render_markdown_incremental,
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
        assert_eq!(lines.len(), 4);

        assert_eq!(lines[0].spans[0].content, "ox> ");
        assert_eq!(lines[0].spans[1].content, "Summary");
        assert_eq!(lines[0].spans[1].style, theme.markdown.heading);

        assert_eq!(lines[1].spans[0].content, "• ");
        assert_eq!(lines[1].spans[2].content, "cargo test");
        assert_eq!(lines[1].spans[2].style, theme.markdown.inline_code);
        assert!(
            lines[1].spans[4]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );

        let gutter_style = theme.markdown.code_fence.remove_modifier(Modifier::ITALIC);
        assert_eq!(lines[2].spans[0].content, "│ ");
        assert_eq!(lines[2].spans[0].style, gutter_style);
        assert_eq!(lines[2].spans[1].content, "rust");
        assert_eq!(lines[2].spans[1].style, theme.markdown.code_fence);
        assert_eq!(lines[3].spans[0].content, "│ ");
        assert_eq!(lines[3].spans[0].style, gutter_style);
        assert_eq!(lines[3].spans[1].content, "fn");
        assert_eq!(lines[3].spans[1].style, theme.code.keyword);
        assert_eq!(lines[3].spans[2].content, " main() {}");
    }

    #[test]
    fn render_markdown_styles_blockquotes_and_thematic_breaks() {
        let theme = Theme::default();
        let md = indoc! {"
            > Quoted with `code`
            >
            > Nested line

            ---
            ***
            ___
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 6);

        assert_eq!(lines[0].spans[0].content, "│ ");
        assert_eq!(
            lines[0].spans[0].style,
            theme.markdown.blockquote.remove_modifier(Modifier::ITALIC)
        );
        assert_eq!(lines[0].spans[1].content, "Quoted with ");
        assert_eq!(lines[0].spans[1].style, theme.markdown.blockquote);
        assert_eq!(lines[0].spans[2].content, "code");
        assert_eq!(lines[0].spans[2].style, theme.markdown.inline_code);

        assert_eq!(lines[1].spans[0].content, "│ ");
        assert_eq!(lines[1].spans[1].content, "Nested line");

        assert_eq!(lines[2].spans.len(), 0);

        for line in &lines[3..6] {
            assert_eq!(line.spans[0].content, THEMATIC_BREAK_RULE);
            assert_eq!(line.spans[0].style, theme.markdown.rule);
        }
    }

    #[test]
    fn render_markdown_styles_ordered_nested_and_task_lists() {
        let theme = Theme::default();
        let md = indoc! {"
            1. First
            2. Second
               - Nested bullet
            - [x] Done
            - [ ] Pending
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert_eq!(
            rendered,
            vec![
                "1. First",
                "2. Second",
                "  • Nested bullet",
                "• [x] Done",
                "• [ ] Pending",
            ]
        );
    }

    #[test]
    fn render_markdown_styles_italic_and_strikethrough() {
        let theme = Theme::default();
        let md = "Use *italic* and ~~removed~~ text.";

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|s| s.content == "italic" && s.style.add_modifier.contains(Modifier::ITALIC))
        );
        assert!(lines[0].spans.iter().any(|s| {
            s.content == "removed" && s.style.add_modifier.contains(Modifier::CROSSED_OUT)
        }));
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

        let first = "# One\n\nTwo";
        let lines = render_markdown_incremental(&mut cache, first, None, &default_theme);
        assert_eq!(lines, render_markdown(first, None, &default_theme));
        assert!(cache.cached_len() > 0);

        let latte_lines = render_markdown_incremental(&mut cache, first, None, &latte_theme);
        assert_eq!(latte_lines, render_markdown(first, None, &latte_theme));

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

        let diverged = "# Different\n\nBody";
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
        assert_eq!(complete_blocks_len("line 1\n\nline 2"), "line 1\n\n".len());

        let unclosed = indoc! {"
            intro

            ```rust
            fn main() {}

            still inside
        "};
        assert_eq!(complete_blocks_len(unclosed), "intro\n\n".len());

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
    fn render_markdown_with_options_formats_code_blocks_with_left_bar() {
        let theme = Theme::default();
        let cases = [
            (
                "labeled unicode code block",
                indoc! {"
                    ```rust
                    fn main() {}
                    ```
                "}
                .trim_end(),
                false,
                vec!["│ rust", "│ fn main() {}"],
            ),
            (
                "unlabeled unicode code block omits header",
                indoc! {"
                    ```
                    plain
                    ```
                "}
                .trim_end(),
                false,
                vec!["│ plain"],
            ),
            (
                "labeled ascii code block",
                indoc! {"
                    ```rust
                    fn main() {}
                    ```
                "}
                .trim_end(),
                true,
                vec!["| rust", "| fn main() {}"],
            ),
        ];

        for (name, md, ascii, expected) in cases {
            let lines = super::render_markdown_with_options(md, None, &theme, Some(20), ascii);
            let rendered: Vec<String> = lines
                .iter()
                .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();

            assert_eq!(rendered, expected, "{name}");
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

        assert_eq!(lines[0].spans[0].style, theme.markdown.table_border);
        assert_eq!(lines[2].spans[0].style, theme.markdown.table_border);
        assert_eq!(lines[4].spans[0].style, theme.markdown.table_border);
        assert!(
            lines[1]
                .spans
                .iter()
                .any(|s| s.content == "Left" && s.style == theme.markdown.table_header)
        );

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
    fn render_markdown_renders_nested_blockquotes_and_indented_code_blocks() {
        let theme = Theme::default();
        let md = indoc! {"
            > outer
            > > inner

                let x = 1;
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert_eq!(rendered, vec!["│ outer", "│ │ inner", "", "│ let x = 1;"]);
    }

    #[test]
    fn render_markdown_incremental_matches_full_for_multiline_inline_formatting() {
        let theme = Theme::default();
        let full = indoc! {"
            Start with **bold across
            two lines** and *italic
            lines* and ~~struck
            lines~~ and [link
            label](https://example.com).

            Next paragraph.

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
    fn render_markdown_preserves_blank_lines_after_multibyte_utf8_blocks() {
        let theme = Theme::default();
        let md = indoc! {"
            Hello 世界

            - 項目一

            ```rust
            let x = 1;
            ```

            ---

            Done…
        "};

        let lines = render_markdown(md, None, &theme);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();

        assert_eq!(rendered[0], "Hello 世界");
        assert_eq!(rendered[1], "");
        assert_eq!(rendered[2], "• 項目一");
        assert_eq!(rendered[3], "");
        assert_eq!(rendered[4], "│ rust");
        assert_eq!(rendered[5], "│ let x = 1;");
        assert_eq!(rendered[6], "");
        assert_eq!(rendered[7], THEMATIC_BREAK_RULE);
        assert_eq!(rendered[8], "");
        assert_eq!(rendered[9], "Done…");
    }

    #[test]
    fn extract_code_blocks_handles_fenced_unlabeled_and_multiple_blocks() {
        let md = indoc! {"
            Intro text with `inline code`.

            ```rust title=main.rs
            fn main() {
                println!(\"hi\");
            }
            ```

            Some explanation.

            ```
            plain text block
            ```
        "};

        let blocks = extract_code_blocks(md);
        assert_eq!(
            blocks,
            vec![
                CodeBlockSnippet {
                    lang: "rust".into(),
                    code: indoc! {r#"
                        fn main() {
                            println!("hi");
                        }
                    "#}
                    .into(),
                },
                CodeBlockSnippet {
                    lang: String::new(),
                    code: "plain text block\n".into(),
                },
            ]
        );
    }

    #[test]
    fn extract_code_blocks_returns_empty_when_none_present() {
        assert_eq!(
            extract_code_blocks("Just a paragraph with `inline` code."),
            Vec::new()
        );
    }
}
