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

#[derive(Clone, Copy)]
enum ContainerMarker {
    Blockquote,
    ListIndent(usize),
}

struct OpenFence {
    ch: u8,
    len: usize,
    containers: Vec<ContainerMarker>,
}

enum FenceLine<'a> {
    ClosedByContainer,
    BlankInsideList,
    Content { extra_spaces: usize, rest: &'a str },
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

/// Byte length of the longest closed-block prefix, stopping before any block a following line
/// could still extend.
pub(super) fn complete_blocks_len(text: &str) -> usize {
    let mut fence: Option<OpenFence> = None;
    let mut html_block: Option<HtmlBlockKind> = None;
    let mut list_indent: Option<usize> = None;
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

        if let Some(open) = fence.as_ref() {
            match match_open_fence_containers(line, &open.containers) {
                FenceLine::Content { extra_spaces, rest } => {
                    if is_fence_close(extra_spaces, rest, open.ch, open.len) {
                        fence = None;
                    }
                    prev_ended_newline = has_newline;
                    continue;
                }
                FenceLine::BlankInsideList => {
                    prev_ended_newline = has_newline;
                    continue;
                }
                FenceLine::ClosedByContainer => {
                    fence = None;
                }
            }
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
                if list_indent.is_some() || in_indented_code {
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
                let continues_list = list_indent.is_some()
                    && (starts_indented(line) || strip_list_marker(0, 0, line).is_some());
                let continues_indented = in_indented_code && is_indented_code_line(line);
                if !continues_list && !continues_indented {
                    last_closed = close_at;
                    list_indent = None;
                    in_indented_code = false;
                }
                pending_blank_close = None;
            }
        } else if in_indented_code && !is_indented_code_line(line) {
            in_indented_code = false;
        }

        if let Some((opening, opened_list_indent)) = detect_container_fence_open(line, list_indent)
        {
            if let Some(indent) = opened_list_indent {
                list_indent = Some(indent);
            } else if opening.containers.is_empty() {
                list_indent = None;
            }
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

        if let Some((indent, _, _, _)) = strip_list_marker(0, 0, line) {
            if !in_indented_code {
                list_indent = Some(indent);
            }
        } else if list_indent.is_none() && !in_indented_code && is_indented_code_line(line) {
            in_indented_code = true;
        }

        prev_ended_newline = has_newline;
    }

    last_closed
}

fn match_open_fence_containers<'a>(line: &'a str, containers: &[ContainerMarker]) -> FenceLine<'a> {
    let mut rest = line;
    let mut col = 0usize;
    let mut extra_spaces = 0usize;
    for (idx, &marker) in containers.iter().enumerate() {
        match marker {
            ContainerMarker::Blockquote => {
                let Some((next_col, next_extra, after)) =
                    strip_blockquote_marker(col, extra_spaces, rest)
                else {
                    return FenceLine::ClosedByContainer;
                };
                col = next_col;
                extra_spaces = next_extra;
                rest = after;
            }
            ContainerMarker::ListIndent(indent) => {
                if rest.trim().is_empty() {
                    let has_inner_blockquote = containers[idx + 1..]
                        .iter()
                        .any(|m| matches!(m, ContainerMarker::Blockquote));
                    return if has_inner_blockquote {
                        FenceLine::ClosedByContainer
                    } else {
                        FenceLine::BlankInsideList
                    };
                }
                let needed = indent.saturating_sub(extra_spaces);
                let carried = extra_spaces.saturating_sub(indent);
                let Some((next_col, next_extra, after)) = strip_indent(col, rest, needed) else {
                    return FenceLine::ClosedByContainer;
                };
                col = next_col;
                extra_spaces = carried + next_extra;
                rest = after;
            }
        }
    }
    FenceLine::Content { extra_spaces, rest }
}

fn detect_container_fence_open(
    line: &str,
    active_list_indent: Option<usize>,
) -> Option<(OpenFence, Option<usize>)> {
    let mut containers = Vec::new();
    let mut rest = line;
    let mut col = 0usize;
    let mut extra_spaces = 0usize;

    consume_container_markers(&mut containers, &mut col, &mut extra_spaces, &mut rest);

    if containers.is_empty()
        && let Some(list_indent) = active_list_indent
        && let Some((next_col, next_extra, after)) = strip_indent(0, rest, list_indent)
    {
        let mut nested_containers = vec![ContainerMarker::ListIndent(list_indent)];
        let mut nested_col = next_col;
        let mut nested_extra = next_extra;
        let mut nested_rest = after;
        consume_container_markers(
            &mut nested_containers,
            &mut nested_col,
            &mut nested_extra,
            &mut nested_rest,
        );
        if let Some((ch, len)) = detect_fence_open(nested_extra, nested_rest) {
            return Some((
                OpenFence {
                    ch,
                    len,
                    containers: nested_containers,
                },
                None,
            ));
        }
    }

    let (ch, len) = detect_fence_open(extra_spaces, rest)?;
    let top_list_indent = match containers.first() {
        Some(&ContainerMarker::ListIndent(indent)) => Some(indent),
        _ => None,
    };
    Some((
        OpenFence {
            ch,
            len,
            containers,
        },
        top_list_indent,
    ))
}

fn consume_container_markers(
    containers: &mut Vec<ContainerMarker>,
    col: &mut usize,
    extra_spaces: &mut usize,
    rest: &mut &str,
) {
    loop {
        if let Some((next_col, next_extra, after)) =
            strip_blockquote_marker(*col, *extra_spaces, rest)
        {
            containers.push(ContainerMarker::Blockquote);
            *col = next_col;
            *extra_spaces = next_extra;
            *rest = after;
            continue;
        }
        if let Some((indent, next_col, next_extra, after)) =
            strip_list_marker(*col, *extra_spaces, rest)
        {
            containers.push(ContainerMarker::ListIndent(indent));
            *col = next_col;
            *extra_spaces = next_extra;
            *rest = after;
            continue;
        }
        break;
    }
}

fn strip_blockquote_marker(
    col: usize,
    extra_spaces: usize,
    line: &str,
) -> Option<(usize, usize, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if extra_spaces + spaces > 3 || line.as_bytes().get(spaces) != Some(&b'>') {
        return None;
    }
    let after_gt_col = col + spaces + 1;
    let after = &line[spaces + 1..];
    if let Some(rest) = after.strip_prefix(' ') {
        Some((after_gt_col + 1, 0, rest))
    } else if let Some(rest) = after.strip_prefix('\t') {
        let tab_w = 4 - (after_gt_col % 4);
        Some((after_gt_col + tab_w, tab_w - 1, rest))
    } else {
        Some((after_gt_col, 0, after))
    }
}

fn strip_list_marker(
    col: usize,
    extra_spaces: usize,
    line: &str,
) -> Option<(usize, usize, usize, &str)> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    let lead = extra_spaces + spaces;
    if lead > 3 || line.as_bytes().get(spaces) == Some(&b'\t') {
        return None;
    }
    let after_lead = &line[spaces..];
    let bytes = after_lead.as_bytes();
    let &first = bytes.first()?;

    let marker_len = if matches!(first, b'-' | b'*' | b'+') {
        1
    } else {
        let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
        if (1..=9).contains(&digits) && matches!(bytes.get(digits), Some(b'.' | b')')) {
            digits + 1
        } else {
            return None;
        }
    };

    let after_marker_col = col + spaces + marker_len;
    match bytes.get(marker_len) {
        None => Some((lead + marker_len + 1, after_marker_col, 0, "")),
        Some(b' ' | b'\t') => {
            let mut ws_end = marker_len;
            let mut c = after_marker_col;
            while ws_end < bytes.len() {
                match bytes[ws_end] {
                    b' ' => {
                        c += 1;
                        ws_end += 1;
                    }
                    b'\t' => {
                        c += 4 - (c % 4);
                        ws_end += 1;
                    }
                    _ => break,
                }
            }
            let ws_cols = c - after_marker_col;
            let rest_after = &after_lead[ws_end..];
            if rest_after.is_empty() {
                Some((lead + marker_len + 1, c, 0, ""))
            } else if ws_cols > 4 {
                Some((lead + marker_len + 1, c, ws_cols - 1, rest_after))
            } else {
                Some((lead + marker_len + ws_cols, c, 0, rest_after))
            }
        }
        Some(_) => None,
    }
}

fn strip_indent(col: usize, line: &str, min_indent: usize) -> Option<(usize, usize, &str)> {
    let mut consumed = 0usize;
    let bytes = line.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && consumed < min_indent {
        match bytes[idx] {
            b' ' => {
                consumed += 1;
                idx += 1;
            }
            b'\t' => {
                consumed += 4 - ((col + consumed) % 4);
                idx += 1;
            }
            _ => return None,
        }
    }
    if consumed < min_indent {
        return None;
    }
    Some((col + consumed, consumed - min_indent, &line[idx..]))
}

fn is_fence_close(extra_spaces: usize, line: &str, fence_char: u8, fence_len: usize) -> bool {
    let Some(rest) = strip_up_to_3_spaces_with_extra(extra_spaces, line) else {
        return false;
    };
    let run = rest.bytes().take_while(|&b| b == fence_char).count();
    run >= fence_len && rest[run..].trim().is_empty()
}

fn starts_indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

fn is_indented_code_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_none()
}

fn detect_fence_open(extra_spaces: usize, line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_3_spaces_with_extra(extra_spaces, line)?;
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
    strip_up_to_3_spaces_with_extra(0, line)
}

fn strip_up_to_3_spaces_with_extra(extra_spaces: usize, line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if extra_spaces + spaces > 3 || line.as_bytes().get(spaces) == Some(&b'\t') {
        return None;
    }
    Some(&line[spaces..])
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
