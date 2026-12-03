//! Event-driven Markdown renderer with incremental block caching for assistant transcripts.

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::render::highlight::{HighlightState, highlight_code_line};
use crate::style::theme::Theme;

/// Horizontal rule glyph repeated for Markdown thematic breaks.
const THEMATIC_BREAK_RULE: &str = "────────────────────";
/// ASCII fallback for Markdown thematic breaks.
const ASCII_THEMATIC_BREAK_RULE: &str = "--------------------";

const fn parser_options() -> Options {
    Options::ENABLE_TABLES
        .union(Options::ENABLE_STRIKETHROUGH)
        .union(Options::ENABLE_TASKLISTS)
}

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
/// Skips fenced code blocks, indented code blocks, and inline code spans.
pub fn extract_links(text: &str) -> Vec<Hyperlink> {
    let mut links = Vec::new();
    let mut in_code_block = false;
    let mut active_link: Option<(String, String)> = None;

    for event in Parser::new_ext(text, parser_options()) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,

            Event::End(TagEnd::CodeBlock) => in_code_block = false,

            Event::Code(code) if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push_str(&code);
                }
            }

            Event::Start(Tag::Link { dest_url, .. }) if !in_code_block => {
                active_link = Some((String::new(), dest_url.into_string()));
            }

            Event::End(TagEnd::Link) => {
                if let Some((label, url)) = active_link.take()
                    && !label.is_empty()
                    && !url.is_empty()
                {
                    links.push(Hyperlink { label, url });
                }
            }

            Event::Text(content) if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push_str(&content);
                } else {
                    extract_autolinks(&content, &mut links);
                }
            }

            Event::SoftBreak | Event::HardBreak if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push(' ');
                }
            }

            _ => {}
        }
    }

    links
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
            && has_blank_line(&self.source[prev_end.saturating_sub(1)..])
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
            && has_blank_line(&self.source[prev_end.saturating_sub(1)..start])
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
                    self.last_top_block_end = Some(range.end);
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
                        let gutter = if self.ascii { "| " } else { "│ " };
                        for raw_line in body.split('\n') {
                            let mut spans = self.blockquote_prefix_spans();
                            spans.push(Span::styled(gutter, self.theme.markdown.code_fence));
                            spans.extend(highlight_code_line(
                                raw_line,
                                &code_block.lang,
                                &mut code_block.highlight_state,
                                self.theme,
                            ));
                            self.push_line(spans);
                        }
                    }
                    let fence_label = format_code_fence(false, "", self.rule_width, self.ascii);
                    let mut spans = self.blockquote_prefix_spans();
                    spans.push(Span::styled(fence_label, self.theme.markdown.code_fence));
                    self.push_line(spans);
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

    fn start_code_block(&mut self, kind: CodeBlockKind<'_>, start: usize) {
        self.flush_line();
        self.maybe_insert_blank_line(start);
        self.block_depth += 1;
        let lang = match kind {
            CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_owned(),
            CodeBlockKind::Indented => String::new(),
        };
        let fence_label = format_code_fence(true, &lang, self.rule_width, self.ascii);
        let mut spans = self.blockquote_prefix_spans();
        spans.push(Span::styled(fence_label, self.theme.markdown.code_fence));
        self.push_line(spans);
        self.code_block = Some(CodeBlockState {
            lang,
            highlight_state: HighlightState::default(),
            buffer: String::new(),
        });
    }

    fn finish_block(&mut self, end: usize) {
        self.block_depth = self.block_depth.saturating_sub(1);
        if self.block_depth == 0 {
            self.last_top_block_end = Some(end);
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

struct ParsedTable {
    alignments: Vec<Alignment>,
    header: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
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

struct AutolinkMatch<'a> {
    start: usize,
    end: usize,
    label: &'a str,
    url: String,
}

fn find_next_bare_url(s: &str) -> Option<AutolinkMatch<'_>> {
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
        return Some(AutolinkMatch {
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

fn find_next_issue_ref(s: &str) -> Option<AutolinkMatch<'_>> {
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

        return Some(AutolinkMatch {
            start: owner_start,
            end,
            label: &s[owner_start..end],
            url: format!("https://github.com/{owner}/{repo}/issues/{number}"),
        });
    }
    None
}

fn next_autolink(s: &str) -> Option<AutolinkMatch<'_>> {
    [find_next_bare_url(s), find_next_issue_ref(s)]
        .into_iter()
        .flatten()
        .min_by_key(|m| m.start)
}

fn extract_autolinks(text: &str, out: &mut Vec<Hyperlink>) {
    let mut rest = text;
    while let Some(m) = next_autolink(rest) {
        out.push(Hyperlink {
            label: m.label.to_owned(),
            url: m.url,
        });
        rest = &rest[m.end..];
    }
}

fn push_autolinked_spans(text: &str, base: Style, theme: &Theme, out: &mut Vec<Span<'static>>) {
    let mut rest = text;
    while !rest.is_empty() {
        let Some(m) = next_autolink(rest) else {
            out.push(Span::styled(rest.to_owned(), base));
            break;
        };
        if m.start > 0 {
            out.push(Span::styled(rest[..m.start].to_owned(), base));
        }
        out.push(Span::styled(
            m.label.to_owned(),
            base.patch(theme.markdown.link),
        ));
        rest = &rest[m.end..];
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ratatui::style::Modifier;

    use crate::style::theme::Theme;

    use super::{
        MarkdownCache, THEMATIC_BREAK_RULE, complete_blocks_len, render_markdown,
        render_markdown_incremental,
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

    #[test]
    fn extract_links_preserves_inline_code_labels() {
        let extracted =
            super::extract_links("Run [`cargo test`](https://example.com/test) and `ignored`.");
        assert_eq!(
            extracted,
            vec![super::Hyperlink {
                label: "cargo test".into(),
                url: "https://example.com/test".into(),
            }]
        );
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

        assert_eq!(
            rendered,
            vec!["│ outer", "│ │ inner", "", "┌───", "│ let x = 1;", "└───"]
        );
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
}
