//! Event-driven Markdown renderer with incremental block caching for assistant transcripts.

mod cache;
mod links;
mod table;

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

pub(crate) use self::cache::render_markdown_incremental_with_anchors;
pub use self::cache::{MarkdownCache, render_markdown_incremental};
use self::links::push_autolinked_spans;
use self::table::{ParsedTable, render_table};
use crate::render::highlight::HighlightState;
use crate::style::theme::{Theme, fg_only};

const THEMATIC_BREAK_RULE: &str = "────────────────────";
const ASCII_THEMATIC_BREAK_RULE: &str = "--------------------";
const CODE_COPY_MIN_GAP: usize = 2;
pub(crate) const UNORDERED_BULLET: &str = "• ";
pub(crate) const ASCII_UNORDERED_BULLET: &str = "* ";
pub(crate) const TASK_UNCHECKED: &str = "[ ] ";
pub(crate) const TASK_CHECKED: &str = "[x] ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeBlockSnippet {
    /// Fence language tag, or empty if unspecified.
    pub lang: String,
    pub code: String,
}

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

#[derive(Debug, Clone, Copy)]
pub struct MarkdownOptions<'a> {
    theme: &'a Theme,
    base_style: Style,
    first_prefix: Option<(&'a str, Style)>,
    width: Option<u16>,
    ascii: bool,
    copy_label: Option<&'a str>,
}

impl<'a> MarkdownOptions<'a> {
    /// Defaults `base_style` to `theme.message.assistant_body`.
    #[must_use]
    pub const fn new(theme: &'a Theme) -> Self {
        Self {
            theme,
            base_style: theme.message.assistant_body,
            first_prefix: None,
            width: None,
            ascii: false,
            copy_label: None,
        }
    }

    #[must_use]
    pub const fn first_prefix(mut self, prefix: &'a str, style: Style) -> Self {
        self.first_prefix = Some((prefix, style));
        self
    }

    #[must_use]
    pub const fn base_style(mut self, style: Style) -> Self {
        self.base_style = style;
        self
    }

    /// Viewport width for horizontal rules and tables (does not wrap text).
    #[must_use]
    pub const fn width(mut self, width: Option<u16>) -> Self {
        self.width = width;
        self
    }

    #[must_use]
    pub const fn ascii(mut self, ascii: bool) -> Self {
        self.ascii = ascii;
        self
    }

    /// Right-aligned copy affordance label rendered on fenced code block headers when `width` fits.
    #[must_use]
    pub const fn copy_label(mut self, label: Option<&'a str>) -> Self {
        self.copy_label = label;
        self
    }
}

/// Positioned copy-button metadata for a rendered fenced code block header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeBlockCopyAnchor {
    pub(crate) block_idx: usize,
    pub(crate) line_idx: usize,
    pub(crate) col_offset: usize,
    pub(crate) width: usize,
    pub(crate) code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedMarkdown {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) copy_anchors: Vec<CodeBlockCopyAnchor>,
    pub(crate) fenced_code_blocks: usize,
}

#[must_use]
pub fn render_markdown(text: &str, opts: &MarkdownOptions<'_>) -> Vec<Line<'static>> {
    render_markdown_with_anchors(text, opts).lines
}

#[must_use]
pub(crate) fn render_markdown_with_anchors(
    text: &str,
    opts: &MarkdownOptions<'_>,
) -> RenderedMarkdown {
    let clean = crate::strip_ansi_and_controls_multiline(text);
    let mut renderer = MarkdownRenderer::new(&clean, *opts);
    renderer.render();
    renderer.finish()
}

/// Replaces the copy affordance on a single rendered fenced code block header with
/// `copied_label`, preserving right-alignment without invalidating [`MarkdownCache`].
pub(crate) fn apply_copied_feedback(
    rendered: &mut RenderedMarkdown,
    block_idx: usize,
    copied_label: &str,
    copied_style: Style,
) {
    let Some(anchor) = rendered
        .copy_anchors
        .iter_mut()
        .find(|anchor| anchor.block_idx == block_idx)
    else {
        return;
    };
    let Some(line) = rendered.lines.get_mut(anchor.line_idx) else {
        return;
    };
    if line.spans.len() < 2 {
        return;
    }

    let pad_idx = line.spans.len() - 2;
    let label_idx = line.spans.len() - 1;
    let pad_w = line.spans[pad_idx].content.width();
    let avail = pad_w + anchor.width;
    let Some(label) = [copied_label, "copied"].into_iter().find(|candidate| {
        let w = candidate.width();
        w > 0 && w < avail
    }) else {
        return;
    };

    let new_label_w = label.width();
    let new_pad_w = avail - new_label_w;
    let left_w = anchor.col_offset.saturating_sub(pad_w);
    line.spans[pad_idx] = Span::raw(" ".repeat(new_pad_w));
    line.spans[label_idx] = Span::styled(label.to_owned(), copied_style);
    anchor.col_offset = left_w + new_pad_w;
    anchor.width = new_label_w;
}

/// Renders a single line of inline Markdown into sanitized styled spans, stripping block and
/// inline syntax markers while inheriting `base_style` for plain text.
#[must_use]
pub(crate) fn render_inline_markdown(
    line: &str,
    base_style: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let clean = crate::sanitize_body_line(line);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut raw_spans = Vec::new();
    let mut style_stack = vec![base_style];

    for event in Parser::new_ext(trimmed, parser_options()) {
        match event {
            Event::Start(tag) => {
                let current = *style_stack.last().unwrap_or(&base_style);
                match tag {
                    Tag::Strong | Tag::Heading { .. } => {
                        style_stack.push(current.add_modifier(Modifier::BOLD));
                    }
                    Tag::Emphasis => {
                        style_stack.push(current.add_modifier(Modifier::ITALIC));
                    }
                    Tag::Strikethrough => {
                        style_stack.push(current.add_modifier(Modifier::CROSSED_OUT));
                    }
                    Tag::Link { .. } => {
                        style_stack.push(current.patch(fg_only(theme.markdown.link)));
                    }
                    _ => {}
                }
            }

            Event::End(
                TagEnd::Strong
                | TagEnd::Heading(_)
                | TagEnd::Emphasis
                | TagEnd::Strikethrough
                | TagEnd::Link,
            ) => {
                _ = style_stack.pop();
            }

            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                let style = *style_stack.last().unwrap_or(&base_style);
                push_coalesced_span(&mut raw_spans, &text, style);
            }

            Event::Code(code) => {
                let style = style_stack
                    .last()
                    .copied()
                    .unwrap_or(base_style)
                    .remove_modifier(Modifier::ITALIC)
                    .patch(fg_only(theme.markdown.inline_code));
                push_coalesced_span(&mut raw_spans, &code, style);
            }

            _ => {}
        }
    }

    if !raw_spans
        .iter()
        .any(|span| span.content.chars().any(char::is_control))
    {
        return raw_spans;
    }

    let mut spans = Vec::with_capacity(raw_spans.len());
    for span in raw_spans {
        let clean_span = crate::sanitize_body_line(&span.content);
        push_coalesced_span(&mut spans, &clean_span, span.style);
    }

    spans
}

fn push_coalesced_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
    } else {
        spans.push(Span::styled(text.to_owned(), style));
    }
}

#[derive(Debug, Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(u64),
}

struct ListState {
    kind: ListKind,
    item_pending_marker: bool,
    item_indent: usize,
}

struct CodeBlockState {
    fenced: bool,
    lang: String,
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
    base_style: Style,
    first_prefix: Option<(&'a str, Style)>,
    width: Option<u16>,
    rule_width: Option<usize>,
    ascii: bool,
    copy_label: Option<&'a str>,

    out: Vec<Line<'static>>,
    copy_anchors: Vec<CodeBlockCopyAnchor>,
    fenced_code_blocks: usize,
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
    fn new(source: &'a str, opts: MarkdownOptions<'a>) -> Self {
        Self {
            source,
            theme: opts.theme,
            base_style: opts.base_style,
            first_prefix: opts.first_prefix,
            width: opts.width,
            rule_width: opts.width.map(|w| usize::from(w).clamp(1, 60)),
            ascii: opts.ascii,
            copy_label: opts.copy_label,
            out: Vec::new(),
            copy_anchors: Vec::new(),
            fenced_code_blocks: 0,
            current_spans: Vec::new(),
            line_has_content: false,
            style_stack: vec![opts.base_style],
            blockquote_depth: 0,
            list_stack: Vec::new(),
            in_link: false,
            code_block: None,
            table: None,
            block_depth: 0,
            last_top_block_end: None,
        }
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

    fn finish(self) -> RenderedMarkdown {
        RenderedMarkdown {
            lines: self.out,
            copy_anchors: self.copy_anchors,
            fenced_code_blocks: self.fenced_code_blocks,
        }
    }

    fn handle_event(&mut self, event: Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.handle_start(tag, range),
            Event::End(tag_end) => self.handle_end(tag_end, range),
            Event::Text(text) => self.handle_text(&text),
            Event::Code(code) => self.handle_inline_code(&code),
            Event::SoftBreak | Event::HardBreak => self.handle_break(),
            Event::Rule => self.handle_rule(range),
            Event::TaskListMarker(checked) => self.handle_task_list_marker(checked),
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
                    item_indent: 0,
                });
            }

            Tag::Item => {
                self.flush_line();
                if let Some(list) = self.list_stack.last_mut() {
                    list.item_pending_marker = true;
                    list.item_indent = 0;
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
                self.style_stack.push(self.base_style);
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
                self.finish_code_block();
                self.finish_block(range.end);
            }

            TagEnd::Table => {
                self.finish_table();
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

    fn maybe_insert_blank_line(&mut self, start: usize) {
        if self.block_depth == 0
            && let Some(prev_end) = self.last_top_block_end
            && start >= prev_end
            && has_blank_line(&self.source[prev_end..start])
        {
            self.push_line(Vec::new());
        }
    }

    fn start_code_block(&mut self, kind: CodeBlockKind<'_>, start: usize) {
        self.flush_line();
        self.maybe_insert_blank_line(start);
        self.block_depth += 1;
        let (fenced, lang) = match kind {
            CodeBlockKind::Fenced(info) => (
                true,
                crate::sanitize_body_line(info.split_whitespace().next().unwrap_or(""))
                    .into_owned(),
            ),
            CodeBlockKind::Indented => (false, String::new()),
        };
        self.code_block = Some(CodeBlockState {
            fenced,
            lang,
            buffer: String::new(),
        });
    }

    fn finish_code_block(&mut self) {
        let Some(code_block) = self.code_block.take() else {
            return;
        };
        let body = code_block
            .buffer
            .strip_suffix('\n')
            .unwrap_or(&code_block.buffer);

        let mut header_spans = self.blockquote_prefix_spans();
        let chrome_style = self.code_block_chrome_style();
        if code_block.lang.is_empty() {
            let fence = if self.ascii { "+-" } else { "╭─" };
            header_spans.push(Span::styled(fence, chrome_style));
        } else {
            let fence = if self.ascii { "+- " } else { "╭─ " };
            header_spans.push(Span::styled(fence, chrome_style));
            header_spans.push(Span::styled(
                code_block.lang.clone(),
                self.theme.markdown.code_fence,
            ));
        }

        let block_idx = if code_block.fenced {
            let idx = self.fenced_code_blocks;
            self.fenced_code_blocks += 1;
            idx
        } else {
            0
        };

        if code_block.fenced
            && !body.is_empty()
            && let Some(label) = self.copy_label
            && let Some(total_width) = self.width
        {
            let first_prefix_w = self.first_prefix.map_or(0, |(prefix, _)| prefix.width());
            let left_w = first_prefix_w
                + header_spans
                    .iter()
                    .map(|span| span.content.width())
                    .sum::<usize>();
            let label_w = label.width();
            let total_w = usize::from(total_width);
            if label_w > 0 && left_w + CODE_COPY_MIN_GAP + label_w <= total_w {
                let pad_w = total_w - left_w - label_w;
                header_spans.push(Span::raw(" ".repeat(pad_w)));
                header_spans.push(Span::styled(label.to_owned(), self.theme.chrome.muted));
                self.copy_anchors.push(CodeBlockCopyAnchor {
                    block_idx,
                    line_idx: self.out.len(),
                    col_offset: left_w + pad_w,
                    width: label_w,
                    code: code_block.buffer.clone(),
                });
            }
        }
        self.push_line(header_spans);

        if !body.is_empty() {
            let gutter = self.code_block_gutter_span();
            let mut highlight_state = HighlightState::for_lang(&code_block.lang);
            for raw_line in body.split('\n') {
                let mut spans = self.blockquote_prefix_spans();
                spans.push(gutter.clone());
                spans.extend(highlight_state.highlight_line(raw_line, self.theme));
                self.push_line(spans);
            }
        }

        let mut spans = self.blockquote_prefix_spans();
        let footer = if self.ascii { "+-" } else { "╰─" };
        spans.push(Span::styled(footer, self.code_block_chrome_style()));
        self.push_line(spans);
    }

    fn code_block_chrome_style(&self) -> Style {
        self.theme
            .markdown
            .code_fence
            .remove_modifier(Modifier::ITALIC)
    }

    fn code_block_gutter_span(&self) -> Span<'static> {
        let gutter = if self.ascii { "| " } else { "│ " };
        Span::styled(gutter, self.code_block_chrome_style())
    }

    fn finish_table(&mut self) {
        let Some(builder) = self.table.take() else {
            return;
        };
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

    fn finish_block(&mut self, end: usize) {
        self.block_depth = self.block_depth.saturating_sub(1);
        if self.block_depth == 0 {
            self.record_top_block_end(end);
        }
    }

    fn record_top_block_end(&mut self, end: usize) {
        let trimmed_end = self.source[..end]
            .trim_end_matches([' ', '\t', '\r', '\n'])
            .len();
        self.last_top_block_end = Some(trimmed_end);
    }

    fn handle_text(&mut self, text: &str) {
        if let Some(code_block) = self.code_block.as_mut() {
            code_block.buffer.push_str(text);
            return;
        }

        let clean = crate::sanitize_body_line(text);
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
            target.push(Span::styled(clean.into_owned(), style));
        } else {
            push_autolinked_spans(&clean, style, self.theme, target);
        }
    }

    fn handle_inline_code(&mut self, code: &str) {
        let clean = crate::sanitize_body_line(code);
        let span = Span::styled(clean.into_owned(), self.theme.markdown.inline_code);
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
            table.current_cell.push(Span::styled(" ", style));
            return;
        }

        self.flush_line();
    }

    fn handle_rule(&mut self, range: Range<usize>) {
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

    fn handle_task_list_marker(&mut self, checked: bool) {
        self.ensure_line_prefix();
        let marker = if checked {
            TASK_CHECKED
        } else {
            TASK_UNCHECKED
        };
        if let Some(list) = self.list_stack.last_mut() {
            list.item_indent += marker.width();
        }
        self.current_spans
            .push(Span::styled(marker, self.theme.markdown.bullet));
        self.line_has_content = true;
    }

    fn current_style(&self) -> Style {
        self.style_stack.last().copied().unwrap_or(self.base_style)
    }

    fn ensure_line_prefix(&mut self) {
        if self.line_has_content {
            return;
        }

        self.current_spans.extend(self.blockquote_prefix_spans());

        if !self.list_stack.is_empty() {
            let parent_indent = self.parent_list_indent();
            let list = self.list_stack.last_mut().expect("list_stack is non-empty");
            if list.item_pending_marker {
                list.item_pending_marker = false;
                let bullet = match &mut list.kind {
                    ListKind::Unordered => if self.ascii {
                        ASCII_UNORDERED_BULLET
                    } else {
                        UNORDERED_BULLET
                    }
                    .to_owned(),
                    ListKind::Ordered(number) => {
                        let label = format!("{number}. ");
                        *number += 1;
                        label
                    }
                };
                list.item_indent = bullet.width();
                let marker = format!("{}{bullet}", " ".repeat(parent_indent));
                self.current_spans
                    .push(Span::styled(marker, self.theme.markdown.bullet));
            } else {
                let total_indent = parent_indent + list.item_indent;
                self.current_spans
                    .push(Span::styled(" ".repeat(total_indent), self.base_style));
            }
        }
    }

    fn parent_list_indent(&self) -> usize {
        self.list_stack
            .iter()
            .take(self.list_stack.len().saturating_sub(1))
            .map(|state| {
                if state.item_indent > 0 {
                    state.item_indent
                } else {
                    UNORDERED_BULLET.width()
                }
            })
            .sum()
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

const fn parser_options() -> Options {
    Options::ENABLE_TABLES
        .union(Options::ENABLE_STRIKETHROUGH)
        .union(Options::ENABLE_TASKLISTS)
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

#[cfg(test)]
mod tests;
