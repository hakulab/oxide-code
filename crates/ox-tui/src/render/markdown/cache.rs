//! Incremental Markdown block cache for streaming assistant responses.

use ratatui::style::Style;
use ratatui::text::Line;

use super::{CodeBlockCopyAnchor, MarkdownOptions, RenderedMarkdown, render_markdown_with_anchors};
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
            theme: None,
            base_style: Style::new(),
            first_prefix: None,
            width: None,
            ascii: false,
            copy_label: None,
        }
    }

    pub fn clear(&mut self) {
        self.cached_prefix.clear();
        self.cached_lines.clear();
        self.cached_anchors.clear();
        self.cached_code_blocks = 0;
        self.cached_tail.clear();
        self.cached_tail_lines.clear();
        self.cached_tail_anchors.clear();
        self.cached_tail_code_blocks = 0;
        self.theme = None;
        self.base_style = Style::new();
        self.first_prefix = None;
        self.width = None;
        self.ascii = false;
        self.copy_label = None;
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

    let remaining = &text[cache.cached_prefix.len()..];
    if !cache_reset && remaining == cache.cached_tail {
        return assemble_rendered(cache);
    }

    let newly_closed = complete_blocks_len(remaining);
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

/// Byte length of the longest closed-block prefix, stopping before lines a follower could turn
/// into a Setext heading or GFM table.
pub(super) fn complete_blocks_len(text: &str) -> usize {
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

fn is_plain_paragraph_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !line.starts_with([' ', '\t', '>', '-', '*', '+', '#'])
        && !line.contains(['|', '*', '_', '`', '[', '~'])
        && !line.bytes().next().is_some_and(|b| b.is_ascii_digit())
}
