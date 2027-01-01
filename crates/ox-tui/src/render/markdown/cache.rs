//! Incremental Markdown block cache for streaming assistant responses.

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use ratatui::style::Style;
use ratatui::text::Line;

use super::{
    CodeBlockCopyAnchor, MarkdownOptions, RenderedMarkdown, has_blank_line, parser_options,
    render_markdown_with_anchors,
};
use crate::style::theme::Theme;

#[derive(Debug, Clone, Default)]
pub struct MarkdownCache {
    cached_prefix: String,
    cached_lines: Vec<Line<'static>>,
    cached_anchors: Vec<CodeBlockCopyAnchor>,
    cached_code_blocks: usize,
    cached_tail: String,
    cached_tail_lines: Vec<Line<'static>>,
    cached_tail_anchors: Vec<CodeBlockCopyAnchor>,
    cached_tail_code_blocks: usize,
    has_link_ref_def: bool,
    theme: Option<Theme>,
    base_style: Style,
    first_prefix: Option<(String, Style)>,
    width: Option<u16>,
    ascii: bool,
    copy_label: Option<String>,
}

impl MarkdownCache {
    pub const fn new() -> Self {
        Self {
            cached_prefix: String::new(),
            cached_lines: Vec::new(),
            cached_anchors: Vec::new(),
            cached_code_blocks: 0,
            cached_tail: String::new(),
            cached_tail_lines: Vec::new(),
            cached_tail_anchors: Vec::new(),
            cached_tail_code_blocks: 0,
            has_link_ref_def: false,
            theme: None,
            base_style: Style::new(),
            first_prefix: None,
            width: None,
            ascii: false,
            copy_label: None,
        }
    }

    pub fn clear(&mut self) {
        self.clear_prefix();
        self.cached_tail.clear();
        self.cached_tail_lines.clear();
        self.cached_tail_anchors.clear();
        self.cached_tail_code_blocks = 0;
        self.has_link_ref_def = false;
        self.theme = None;
        self.base_style = Style::new();
        self.first_prefix = None;
        self.width = None;
        self.ascii = false;
        self.copy_label = None;
    }

    fn clear_prefix(&mut self) {
        self.cached_prefix.clear();
        self.cached_lines.clear();
        self.cached_anchors.clear();
        self.cached_code_blocks = 0;
    }

    /// Byte length of the cached closed-block prefix.
    pub const fn cached_len(&self) -> usize {
        self.cached_prefix.len()
    }
}

/// Renders `text` incrementally with `cache`, producing output identical to
/// [`super::render_markdown`].
#[must_use]
pub fn render_markdown_incremental(
    cache: &mut MarkdownCache,
    text: &str,
    opts: &MarkdownOptions<'_>,
) -> Vec<Line<'static>> {
    render_markdown_incremental_with_anchors(cache, text, opts).lines
}

#[must_use]
pub(crate) fn render_markdown_incremental_with_anchors(
    cache: &mut MarkdownCache,
    text: &str,
    opts: &MarkdownOptions<'_>,
) -> RenderedMarkdown {
    let clean = crate::strip_ansi_and_controls_multiline(text);
    let text = clean.as_ref();
    let prefix_changed = match (&cache.first_prefix, opts.first_prefix) {
        (Some((cached_text, cached_style)), Some((prefix, style))) => {
            cached_text != prefix || *cached_style != style
        }

        (None, None) => false,

        _ => true,
    };

    let mut cache_reset = false;
    if cache.theme.as_ref() != Some(opts.theme)
        || cache.base_style != opts.base_style
        || cache.width != opts.width
        || cache.ascii != opts.ascii
        || cache.copy_label.as_deref() != opts.copy_label
        || prefix_changed
        || !text.starts_with(&cache.cached_prefix)
    {
        cache.clear();
        cache.theme = Some(opts.theme.clone());
        cache.base_style = opts.base_style;
        cache.first_prefix = opts
            .first_prefix
            .map(|(prefix, style)| (prefix.to_owned(), style));
        cache.width = opts.width;
        cache.ascii = opts.ascii;
        cache.copy_label = opts.copy_label.map(str::to_owned);
        cache_reset = true;
    }

    let mut remaining = &text[cache.cached_prefix.len()..];
    if !cache_reset && remaining == cache.cached_tail {
        return assemble_rendered(cache);
    }

    if !cache.has_link_ref_def && remaining.contains("]:") {
        cache.has_link_ref_def = true;
        if !cache.cached_prefix.is_empty() {
            cache.clear_prefix();
            remaining = text;
        }
    }

    let newly_closed = if cache.has_link_ref_def {
        0
    } else {
        complete_blocks_len(remaining)
    };
    if newly_closed > 0 {
        let block_opts = MarkdownOptions {
            first_prefix: cache
                .cached_lines
                .is_empty()
                .then_some(opts.first_prefix)
                .flatten(),
            ..*opts
        };
        let base_line = cache.cached_lines.len();
        let base_block = cache.cached_code_blocks;
        let closed = render_markdown_with_anchors(&remaining[..newly_closed], &block_opts);
        cache.cached_lines.extend(closed.lines);
        cache
            .cached_anchors
            .extend(closed.copy_anchors.into_iter().map(|mut anchor| {
                anchor.line_idx += base_line;
                anchor.block_idx += base_block;
                anchor
            }));
        cache.cached_code_blocks += closed.fenced_code_blocks;
        cache.cached_prefix.push_str(&remaining[..newly_closed]);
    }

    let tail = &text[cache.cached_prefix.len()..];
    let tail_opts = MarkdownOptions {
        first_prefix: cache
            .cached_lines
            .is_empty()
            .then_some(opts.first_prefix)
            .flatten(),
        ..*opts
    };
    let tail_rendered = render_markdown_with_anchors(tail, &tail_opts);
    cache.cached_tail.clear();
    cache.cached_tail.push_str(tail);
    cache.cached_tail_lines = tail_rendered.lines;
    cache.cached_tail_anchors = tail_rendered.copy_anchors;
    cache.cached_tail_code_blocks = tail_rendered.fenced_code_blocks;

    assemble_rendered(cache)
}

fn assemble_rendered(cache: &MarkdownCache) -> RenderedMarkdown {
    let mut lines = Vec::with_capacity(cache.cached_lines.len() + cache.cached_tail_lines.len());
    lines.extend(cache.cached_lines.iter().cloned());
    lines.extend(cache.cached_tail_lines.iter().cloned());

    let tail_base_line = cache.cached_lines.len();
    let tail_base_block = cache.cached_code_blocks;
    let mut copy_anchors =
        Vec::with_capacity(cache.cached_anchors.len() + cache.cached_tail_anchors.len());
    copy_anchors.extend(cache.cached_anchors.iter().cloned());
    copy_anchors.extend(cache.cached_tail_anchors.iter().cloned().map(|mut anchor| {
        anchor.line_idx += tail_base_line;
        anchor.block_idx += tail_base_block;
        anchor
    }));

    RenderedMarkdown {
        lines,
        copy_anchors,
        fenced_code_blocks: cache.cached_code_blocks + cache.cached_tail_code_blocks,
    }
}

/// Byte length of the longest closed-block prefix, stopping before the trailing top-level block so
/// streaming constructs never lock prematurely.
pub(super) fn complete_blocks_len(text: &str) -> usize {
    let mut depth = 0usize;
    let mut prev_block: Option<(usize, bool)> = None;
    let mut current_continuable = false;
    let mut safe_split = 0usize;

    let try_commit = |start: usize, prev: Option<(usize, bool)>, safe_split: &mut usize| {
        let Some((prev_end, prev_continuable)) = prev else {
            return;
        };
        let split = text[..start].rfind('\n').map_or(0, |nl| nl + 1);
        if text[start..].contains('\n')
            || (!prev_continuable && split >= prev_end && has_blank_line(&text[prev_end..split]))
        {
            *safe_split = split;
        }
    };

    for (event, range) in Parser::new_ext(text, parser_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => {}
            Event::Start(tag) => {
                if depth == 0 {
                    try_commit(range.start, prev_block, &mut safe_split);
                    current_continuable =
                        matches!(tag, Tag::List(_) | Tag::CodeBlock(CodeBlockKind::Indented));
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let trimmed_end = text[..range.end]
                        .trim_end_matches([' ', '\t', '\r', '\n'])
                        .len();
                    prev_block = Some((trimmed_end, current_continuable));
                }
            }
            Event::Rule if depth == 0 => {
                try_commit(range.start, prev_block, &mut safe_split);
                let trimmed_end = text[..range.end]
                    .trim_end_matches([' ', '\t', '\r', '\n'])
                    .len();
                prev_block = Some((trimmed_end, false));
            }
            _ => {}
        }
    }

    safe_split
}
