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

/// Byte length of the longest closed-block prefix, stopping before blocks that a following line
/// could still extend (fenced code blocks, `CommonMark` type 1-5 HTML blocks, multi-line Setext
/// headings, GFM tables, loose lists, and indented code blocks).
pub(super) fn complete_blocks_len(text: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut html_block: Option<HtmlBlockKind> = None;
    let mut in_list = false;
    let mut in_indented_code = false;
    let mut pending_blank_close: Option<usize> = None;
    let mut last_closed = 0;
    let mut offset = 0;
    let mut prev_ended_newline = false;

    for segment in text.split_inclusive('\n') {
        offset += segment.len();
        let has_newline = segment.ends_with('\n');
        let without_lf = segment.strip_suffix('\n').unwrap_or(segment);
        let line = without_lf.strip_suffix('\r').unwrap_or(without_lf);
        let trimmed = line.trim_start();

        if let Some((fence_char, fence_len)) = fence {
            if is_fence_close(line, fence_char, fence_len) {
                fence = None;
            }
            prev_ended_newline = has_newline;
            continue;
        }

        if let Some(kind) = html_block {
            if kind.is_closed_by(line) {
                html_block = None;
            }
            prev_ended_newline = has_newline;
            continue;
        }

        if trimmed.is_empty() {
            if prev_ended_newline && has_newline {
                if in_list || in_indented_code {
                    pending_blank_close = Some(offset);
                } else {
                    last_closed = offset;
                }
            }
            prev_ended_newline = has_newline;
            continue;
        }

        if let Some(close_at) = pending_blank_close {
            if has_newline {
                let continues_list = in_list && (starts_indented(line) || is_list_item_start(line));
                let continues_indented = in_indented_code && is_indented_code_line(line);
                if !continues_list && !continues_indented {
                    last_closed = close_at;
                    in_list = false;
                    in_indented_code = false;
                }
                pending_blank_close = None;
            }
        } else if in_indented_code && !is_indented_code_line(line) {
            in_indented_code = false;
        }

        if let Some(opening) = detect_fence_open(line) {
            fence = Some(opening);
            prev_ended_newline = has_newline;
            continue;
        }

        if let Some(kind) = detect_html_block_open(line) {
            if !kind.is_closed_by(line) {
                html_block = Some(kind);
            }
            prev_ended_newline = has_newline;
            continue;
        }

        if !in_list && !in_indented_code {
            if is_list_item_start(line) {
                in_list = true;
            } else if is_indented_code_line(line) {
                in_indented_code = true;
            }
        }

        prev_ended_newline = has_newline;
    }

    last_closed
}

fn is_fence_close(line: &str, fence_char: u8, fence_len: usize) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let run = rest.bytes().take_while(|&b| b == fence_char).count();
    run >= fence_len && rest[run..].trim().is_empty()
}

fn starts_indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

fn is_list_item_start(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'-' | b'*' | b'+') {
        return matches!(bytes.get(1), None | Some(b' ' | b'\t'));
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    (1..=9).contains(&digits)
        && matches!(bytes.get(digits), Some(b'.' | b')'))
        && matches!(bytes.get(digits + 1), None | Some(b' ' | b'\t'))
}

fn is_indented_code_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_none()
}

fn detect_fence_open(line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_3_spaces(line)?;
    let first = *rest.as_bytes().first()?;
    if !matches!(first, b'`' | b'~') {
        return None;
    }
    let count = rest.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    if first == b'`' && rest[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 || line.as_bytes().get(spaces) == Some(&b'\t') {
        return None;
    }
    Some(&line[spaces..])
}

#[derive(Clone, Copy)]
enum HtmlBlockKind {
    RawTag,
    Comment,
    ProcessingInstruction,
    Declaration,
    Cdata,
}

impl HtmlBlockKind {
    fn is_closed_by(self, line: &str) -> bool {
        match self {
            Self::RawTag => {
                let lower = line.to_ascii_lowercase();
                ["</pre>", "</script>", "</style>", "</textarea>"]
                    .iter()
                    .any(|closing| lower.contains(closing))
            }
            Self::Comment => line.contains("-->"),
            Self::ProcessingInstruction => line.contains("?>"),
            Self::Declaration => line.contains('>'),
            Self::Cdata => line.contains("]]>"),
        }
    }
}

fn detect_html_block_open(line: &str) -> Option<HtmlBlockKind> {
    let rest = strip_up_to_3_spaces(line)?;
    if !rest.starts_with('<') {
        return None;
    }
    if rest.starts_with("<!--") {
        return Some(HtmlBlockKind::Comment);
    }
    if rest.starts_with("<?") {
        return Some(HtmlBlockKind::ProcessingInstruction);
    }
    if rest.starts_with("<![CDATA[") {
        return Some(HtmlBlockKind::Cdata);
    }
    let bytes = rest.as_bytes();
    if bytes.get(1) == Some(&b'!') && bytes.get(2).is_some_and(u8::is_ascii_alphabetic) {
        return Some(HtmlBlockKind::Declaration);
    }
    for tag in ["<pre", "<script", "<style", "<textarea"] {
        if rest.len() >= tag.len()
            && rest.is_char_boundary(tag.len())
            && rest[..tag.len()].eq_ignore_ascii_case(tag)
            && matches!(
                rest.as_bytes().get(tag.len()),
                None | Some(b' ' | b'\t' | b'>')
            )
        {
            return Some(HtmlBlockKind::RawTag);
        }
    }
    None
}
