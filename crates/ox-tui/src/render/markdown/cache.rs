//! Incremental Markdown block cache for streaming assistant responses.

use ratatui::style::Style;
use ratatui::text::Line;

use super::render_markdown_with_options;
use crate::style::theme::Theme;

/// Incremental Markdown block cache for streaming assistant responses.
///
/// Caches rendered lines for closed top-level blocks (blank-line boundaries outside open fenced
/// code blocks and plain paragraph lines without inline syntax delimiters) and the trailing
/// unclosed block so unchanged frames skip re-parsing and syntax highlighting.
#[derive(Debug, Clone, Default)]
pub struct MarkdownCache {
    cached_prefix: String,
    cached_lines: Vec<Line<'static>>,
    cached_tail: String,
    cached_tail_lines: Vec<Line<'static>>,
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
            cached_tail: String::new(),
            cached_tail_lines: Vec::new(),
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
        self.cached_tail.clear();
        self.cached_tail_lines.clear();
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

/// Incrementally renders a Markdown string using `cache`, reusing closed top-level blocks.
///
/// Produces output identical to [`super::render_markdown`] while avoiding re-parsing closed blocks
/// during streaming updates.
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

    let mut cache_reset = false;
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
        cache_reset = true;
    }

    let remaining = &text[cache.cached_prefix.len()..];
    if !cache_reset && remaining == cache.cached_tail {
        return assemble_lines(&cache.cached_lines, &cache.cached_tail_lines);
    }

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
    cache.cached_tail.clear();
    cache.cached_tail.push_str(tail);
    cache.cached_tail_lines = tail_lines;

    assemble_lines(&cache.cached_lines, &cache.cached_tail_lines)
}

fn assemble_lines(
    cached_lines: &[Line<'static>],
    tail_lines: &[Line<'static>],
) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(cached_lines.len() + tail_lines.len());
    out.extend(cached_lines.iter().cloned());
    out.extend(tail_lines.iter().cloned());
    out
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

fn is_plain_paragraph_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !line.starts_with([' ', '\t', '>', '-', '*', '+', '#'])
        && !line.contains(['|', '*', '_', '`', '[', '~'])
        && !line.bytes().next().is_some_and(|b| b.is_ascii_digit())
}
