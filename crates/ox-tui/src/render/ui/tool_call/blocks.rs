//! Block renderers for expanded tool call display blocks.

use std::borrow::Cow;
use std::cmp::Ordering;

use ox_protocol::display::{DisplayBlock, DisplayField};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::super::disclosure::{
    INLINE_HEAD_LINES, INLINE_MAX_BODY_LINES, INLINE_TAIL_LINES, slice_inline_head_tail,
};
use super::{
    ArgField, ArgFieldValue, ArgsBlock, DiffStats, GutterCtx, digit_width, push_gutter_line,
    push_gutter_markdown_line, push_truncated_notice,
};
use crate::render::highlight::HighlightState;
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_line, wrap_owned_line};
use crate::style::theme::Theme;
use crate::{has_visible_text, sanitize_body_line, sanitize_single_line_text};

const MAX_FIELD_KEY_COLS: usize = 24;

#[derive(Clone, Copy)]
struct MultilineArgField<'a> {
    key: &'a str,
    content: &'a str,
    truncated: bool,
    omitted_lines: Option<usize>,
}

#[derive(Clone, Copy)]
struct CodeBlock<'a> {
    lang: Option<&'a str>,
    title: Option<&'a str>,
    start_line: Option<usize>,
    content: &'a str,
    truncated: bool,
    omitted_lines: Option<usize>,
}

#[derive(Clone, Copy)]
struct DiffBlock<'a> {
    path: Option<&'a str>,
    lang: Option<&'a str>,
    additions: Option<usize>,
    deletions: Option<usize>,
    content: &'a str,
    truncated: bool,
    omitted_lines: Option<usize>,
}

#[derive(Clone, Copy)]
struct MarkdownBlock<'a> {
    title: Option<&'a str>,
    content: &'a str,
    truncated: bool,
    omitted_lines: Option<usize>,
}

#[derive(Clone, Copy)]
struct TextBlock<'a> {
    title: Option<&'a str>,
    content: &'a str,
    is_error: bool,
    truncated: bool,
    omitted_lines: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Added,
    Removed,
    Context,
    Meta,
}

struct DiffLine<'a> {
    kind: DiffLineKind,
    old_no: Option<usize>,
    new_no: Option<usize>,
    text: &'a str,
}

struct DiffHunk<'a> {
    lines: Vec<DiffLine<'a>>,
}

pub(super) fn render_args_block(
    out: &mut Vec<Line<'static>>,
    block: &ArgsBlock,
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    match block {
        ArgsBlock::Object(fields) => {
            render_object_args_block(out, fields, gutter_ctx, inline_bounded, max_lines)
        }
        ArgsBlock::Display(display_block) => render_display_blocks(
            out,
            &[Cow::Borrowed(display_block)],
            tool_target,
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
    }
}

pub(super) fn estimate_display_blocks_lines(blocks: &[Cow<'_, DisplayBlock>]) -> usize {
    blocks
        .iter()
        .map(|block| estimate_block_lines(block.as_ref()))
        .sum()
}

pub(super) fn render_display_blocks(
    out: &mut Vec<Line<'static>>,
    blocks: &[Cow<'_, DisplayBlock>],
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    let mut emitted_any = false;
    let mut pre_omitted = 0usize;
    for block in blocks {
        if is_block_empty(block.as_ref(), tool_target) {
            continue;
        }
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            pre_omitted = pre_omitted.saturating_add(estimate_block_lines(block.as_ref()));
            continue;
        }
        if emitted_any {
            if gutter_ctx.gutter.content.is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
        }
        let omitted = render_display_block(
            out,
            block.as_ref(),
            tool_target,
            gutter_ctx,
            inline_bounded,
            max_lines,
        );
        pre_omitted = pre_omitted.saturating_add(omitted);
        emitted_any = true;
    }
    pre_omitted
}

fn render_display_block(
    out: &mut Vec<Line<'static>>,
    block: &DisplayBlock,
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    match block {
        DisplayBlock::Code {
            lang,
            title,
            start_line,
            content,
            truncated,
            omitted_lines,
        } => render_code_block(
            out,
            CodeBlock {
                lang: lang.as_deref(),
                title: title.as_deref(),
                start_line: *start_line,
                content,
                truncated: *truncated,
                omitted_lines: *omitted_lines,
            },
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
        DisplayBlock::Diff {
            path,
            lang,
            additions,
            deletions,
            content,
            truncated,
            omitted_lines,
            ..
        } => render_diff_block(
            out,
            DiffBlock {
                path: path.as_deref(),
                lang: lang.as_deref(),
                additions: *additions,
                deletions: *deletions,
                content,
                truncated: *truncated,
                omitted_lines: *omitted_lines,
            },
            tool_target,
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            omitted_lines,
        } => render_markdown_block(
            out,
            MarkdownBlock {
                title: title.as_deref(),
                content,
                truncated: *truncated,
                omitted_lines: *omitted_lines,
            },
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
        DisplayBlock::Fields { title, fields } => render_fields_block(
            out,
            title.as_deref(),
            fields,
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
        DisplayBlock::Text {
            title,
            content,
            is_error,
            truncated,
            omitted_lines,
        } => render_text_block(
            out,
            TextBlock {
                title: title.as_deref(),
                content,
                is_error: *is_error,
                truncated: *truncated,
                omitted_lines: *omitted_lines,
            },
            gutter_ctx,
            inline_bounded,
            max_lines,
        ),
    }
}

fn estimate_block_lines(block: &DisplayBlock) -> usize {
    match block {
        DisplayBlock::Code { content, .. }
        | DisplayBlock::Diff { content, .. }
        | DisplayBlock::Markdown { content, .. }
        | DisplayBlock::Text { content, .. } => content.lines().count().max(1),
        DisplayBlock::Fields { fields, .. } => fields.len().max(1),
    }
}

pub(super) fn is_block_empty(block: &DisplayBlock, tool_target: Option<&str>) -> bool {
    match block {
        DisplayBlock::Code {
            title,
            content,
            truncated,
            ..
        }
        | DisplayBlock::Text {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.is_empty() && !truncated,
        DisplayBlock::Diff {
            path,
            content,
            truncated,
            ..
        } => {
            let shows_path = path
                .as_deref()
                .and_then(sanitize_single_line_text)
                .is_some_and(|p| Some(p) != tool_target.and_then(sanitize_single_line_text));
            !shows_path && content.is_empty() && !truncated
        }
        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            ..
        } => !has_non_empty(title.as_deref()) && content.trim().is_empty() && !truncated,
        DisplayBlock::Fields { title, fields } => {
            !has_non_empty(title.as_deref()) && fields.is_empty()
        }
    }
}

fn has_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(has_visible_text)
}

fn render_code_block(
    out: &mut Vec<Line<'static>>,
    block: CodeBlock<'_>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    let title = block.title.and_then(sanitize_single_line_text);
    let lang = block.lang.and_then(sanitize_single_line_text);

    if let Some(t) = title {
        let mut header_spans = vec![Span::styled(t, gutter_ctx.theme.chrome.muted)];
        if let Some(l) = lang.as_deref() {
            header_spans.push(Span::styled("  ", gutter_ctx.theme.chrome.muted));
            header_spans.push(Span::styled(
                l.to_owned(),
                gutter_ctx.theme.markdown.code_fence,
            ));
        }
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    let mut highlighter = lang
        .as_deref()
        .map_or_else(HighlightState::default, HighlightState::for_lang);
    let total_raw = block.content.lines().count();
    let (line_pairs, mut skipped) = slice_inline_head_tail(block.content.lines(), inline_bounded);
    let total_selected = line_pairs.len();

    if let Some(start) = block.start_line {
        let max_line_no = start.saturating_add(total_raw.saturating_sub(1));
        let num_w = digit_width(max_line_no);
        let sep = if gutter_ctx.ascii { "| " } else { "│ " };
        let prefix_w = num_w + 1 + sep.width();
        let pad = " ".repeat(num_w);
        let cont_prefix = Span::styled(format!("{pad} {sep}"), gutter_ctx.theme.chrome.muted);
        // Require at least 2 remaining columns so 2-column CJK characters are never dropped.
        let fits_gutter_and_num = gutter_ctx.body_width >= prefix_w + 2;

        for (pos, (idx, raw_line)) in line_pairs.into_iter().enumerate() {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                skipped = skipped.saturating_add(total_selected - pos);
                break;
            }
            let line_no = start.saturating_add(idx);
            let num_prefix = Span::styled(
                format!("{line_no:>num_w$} {sep}"),
                gutter_ctx.theme.chrome.muted,
            );
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
            if fits_gutter_and_num {
                let options = WrapOptions::new(gutter_ctx.width)
                    .initial_indent(gutter_indent(gutter_ctx, num_prefix))
                    .subsequent_indent(gutter_indent(gutter_ctx, cont_prefix.clone()));
                out.extend(wrap_owned_line(Line::from(code_spans), &options));
            } else {
                let mut spans = Vec::with_capacity(code_spans.len() + 1);
                spans.push(num_prefix);
                spans.extend(code_spans);
                push_gutter_line(out, Line::from(spans), gutter_ctx);
            }
        }
    } else {
        for (pos, (_, raw_line)) in line_pairs.into_iter().enumerate() {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                skipped = skipped.saturating_add(total_selected - pos);
                break;
            }
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
            push_gutter_line(out, Line::from(code_spans), gutter_ctx);
        }
    }

    if skipped > 0 {
        skipped.saturating_add(block.omitted_lines.unwrap_or(0))
    } else {
        if block.truncated {
            push_truncated_notice(out, block.omitted_lines, gutter_ctx);
        }
        0
    }
}

fn render_diff_block(
    out: &mut Vec<Line<'static>>,
    block: DiffBlock<'_>,
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    let theme = gutter_ctx.theme;
    let clean_path = block.path.and_then(sanitize_single_line_text);
    let suppress_path =
        clean_path.is_some() && clean_path == tool_target.and_then(sanitize_single_line_text);

    if let Some(p) = clean_path
        && !suppress_path
    {
        let mut header_spans = vec![Span::styled(p, theme.chrome.muted)];
        if let Some(stats) =
            (block.additions.is_some() || block.deletions.is_some()).then_some(DiffStats {
                additions: block.additions,
                deletions: block.deletions,
            })
        {
            header_spans.push(Span::styled(" ", theme.chrome.muted));
            stats.push_spans(&mut header_spans, theme);
        }
        push_gutter_line(out, Line::from(header_spans), gutter_ctx);
    }

    let hunks = parse_unified_hunks(block.content);
    let skipped = if hunks.is_empty() || hunks.iter().all(|h| h.lines.is_empty()) {
        let (selected, mut skipped) = slice_inline_head_tail(block.content.lines(), inline_bounded);
        let total_selected = selected.len();
        for (pos, (_, line)) in selected.into_iter().enumerate() {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                skipped = skipped.saturating_add(total_selected - pos);
                break;
            }
            let clean = sanitize_body_line(line);
            let style = diff_fallback_line_style(&clean, theme);
            push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), style)),
                gutter_ctx,
            );
        }
        skipped
    } else {
        let total_diff_lines: usize = hunks.iter().map(|h| h.lines.len()).sum();
        if inline_bounded && total_diff_lines > INLINE_MAX_BODY_LINES {
            render_diff_hunks_bounded(out, &hunks, block.lang, gutter_ctx, total_diff_lines);
            total_diff_lines - INLINE_HEAD_LINES - INLINE_TAIL_LINES
        } else {
            render_diff_hunks(out, &hunks, block.lang, gutter_ctx, max_lines)
        }
    };

    if skipped > 0 {
        skipped.saturating_add(block.omitted_lines.unwrap_or(0))
    } else {
        if block.truncated {
            push_truncated_notice(out, block.omitted_lines, gutter_ctx);
        }
        0
    }
}

fn parse_unified_hunks(content: &str) -> Vec<DiffHunk<'_>> {
    let mut hunks = Vec::new();
    let mut current: Option<(DiffHunk<'_>, usize, usize)> = None;

    for line in content.lines() {
        if let Some((old_start, new_start)) = parse_hunk_header(line) {
            if let Some((hunk, _, _)) = current.take() {
                hunks.push(hunk);
            }
            current = Some((DiffHunk { lines: Vec::new() }, old_start, new_start));
            continue;
        }

        let Some((hunk, old_no, new_no)) = current.as_mut() else {
            continue;
        };

        if let Some(added) = line.strip_prefix('+') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_no: None,
                new_no: Some(*new_no),
                text: added,
            });
            *new_no = new_no.saturating_add(1);
        } else if let Some(removed) = line.strip_prefix('-') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_no: Some(*old_no),
                new_no: None,
                text: removed,
            });
            *old_no = old_no.saturating_add(1);
        } else if let Some(ctx) = line.strip_prefix(' ') {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_no: Some(*old_no),
                new_no: Some(*new_no),
                text: ctx,
            });
            *old_no = old_no.saturating_add(1);
            *new_no = new_no.saturating_add(1);
        } else if line.is_empty() {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_no: Some(*old_no),
                new_no: Some(*new_no),
                text: "",
            });
            *old_no = old_no.saturating_add(1);
            *new_no = new_no.saturating_add(1);
        } else {
            hunk.lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                old_no: None,
                new_no: None,
                text: line,
            });
        }
    }

    if let Some((hunk, _, _)) = current {
        hunks.push(hunk);
    }

    hunks
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

fn render_diff_hunks(
    out: &mut Vec<Line<'static>>,
    hunks: &[DiffHunk<'_>],
    lang: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    max_lines: Option<usize>,
) -> usize {
    let (num_w, prefix_w, fits_line_numbers) = diff_gutter_metrics(hunks, gutter_ctx);
    let clean_lang = lang.map(str::trim).filter(|s| !s.is_empty());
    let total_lines: usize = hunks.iter().map(|h| h.lines.len()).sum();
    let mut emitted = 0usize;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            return total_lines.saturating_sub(emitted);
        }
        if hunk_idx > 0 {
            push_diff_hunk_separator(out, num_w, fits_line_numbers, gutter_ctx);
        }

        let mut highlighter =
            clean_lang.map_or_else(HighlightState::default, HighlightState::for_lang);
        for diff_line in &hunk.lines {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                return total_lines.saturating_sub(emitted);
            }
            push_diff_line(
                out,
                diff_line,
                &mut highlighter,
                num_w,
                prefix_w,
                fits_line_numbers,
                gutter_ctx,
            );
            emitted += 1;
        }
    }
    0
}

fn render_diff_hunks_bounded(
    out: &mut Vec<Line<'static>>,
    hunks: &[DiffHunk<'_>],
    lang: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
    total_diff_lines: usize,
) {
    let (num_w, prefix_w, fits_line_numbers) = diff_gutter_metrics(hunks, gutter_ctx);
    let clean_lang = lang.map(str::trim).filter(|s| !s.is_empty());
    let tail_start = total_diff_lines - INLINE_TAIL_LINES;

    let mut global_idx = 0usize;
    let mut last_emitted_hunk: Option<usize> = None;
    let mut highlighter = clean_lang.map_or_else(HighlightState::default, HighlightState::for_lang);
    let mut active_hunk: Option<usize> = None;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        for diff_line in &hunk.lines {
            let in_head = global_idx < INLINE_HEAD_LINES;
            let in_tail = global_idx >= tail_start;
            if in_head || in_tail {
                let crossing_within_region = last_emitted_hunk.is_some_and(|prev| prev != hunk_idx)
                    && global_idx != tail_start;
                if crossing_within_region {
                    push_diff_hunk_separator(out, num_w, fits_line_numbers, gutter_ctx);
                }
                if active_hunk != Some(hunk_idx) {
                    highlighter =
                        clean_lang.map_or_else(HighlightState::default, HighlightState::for_lang);
                    active_hunk = Some(hunk_idx);
                }
                push_diff_line(
                    out,
                    diff_line,
                    &mut highlighter,
                    num_w,
                    prefix_w,
                    fits_line_numbers,
                    gutter_ctx,
                );
                last_emitted_hunk = Some(hunk_idx);
            }
            global_idx += 1;
        }
    }
}

fn diff_gutter_metrics(hunks: &[DiffHunk<'_>], gutter_ctx: &GutterCtx<'_>) -> (usize, usize, bool) {
    let max_line_no = hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .filter_map(|l| l.old_no.max(l.new_no))
        .max()
        .unwrap_or(1);
    let num_w = digit_width(max_line_no);
    let prefix_w = num_w + 3;
    // Require at least 2 remaining columns so 2-column CJK characters are never dropped.
    let fits_line_numbers = gutter_ctx.body_width >= prefix_w + 2;
    (num_w, prefix_w, fits_line_numbers)
}

fn push_diff_hunk_separator(
    out: &mut Vec<Line<'static>>,
    num_w: usize,
    fits_line_numbers: bool,
    gutter_ctx: &GutterCtx<'_>,
) {
    let sep = if gutter_ctx.ascii { "..." } else { "⋮" };
    let sep_text = if fits_line_numbers && !gutter_ctx.ascii {
        format!("{sep:>num_w$}")
    } else {
        sep.to_owned()
    };
    push_gutter_line(
        out,
        Line::from(Span::styled(sep_text, gutter_ctx.theme.chrome.muted)),
        gutter_ctx,
    );
}

fn push_diff_line(
    out: &mut Vec<Line<'static>>,
    diff_line: &DiffLine<'_>,
    highlighter: &mut HighlightState,
    num_w: usize,
    prefix_w: usize,
    fits_line_numbers: bool,
    gutter_ctx: &GutterCtx<'_>,
) {
    let theme = gutter_ctx.theme;
    let (line_no, sign, gutter_style, code_spans) = match diff_line.kind {
        DiffLineKind::Added => (
            diff_line.new_no,
            '+',
            theme.diff.added.add_modifier(Modifier::DIM),
            highlight_diff_line(highlighter, diff_line.text, theme.diff.added, theme),
        ),
        DiffLineKind::Removed => (
            diff_line.old_no,
            '-',
            theme.diff.removed.add_modifier(Modifier::DIM),
            highlight_diff_line(highlighter, diff_line.text, theme.diff.removed, theme),
        ),
        DiffLineKind::Context => (
            diff_line.new_no,
            ' ',
            theme.chrome.muted,
            highlight_context_line(highlighter, diff_line.text, theme),
        ),
        DiffLineKind::Meta => (
            None,
            ' ',
            theme.chrome.muted,
            vec![Span::styled(
                sanitize_body_line(diff_line.text).into_owned(),
                theme.chrome.muted,
            )],
        ),
    };

    if fits_line_numbers {
        let num_str = line_no.map_or_else(|| " ".repeat(num_w), |n| format!("{n:>num_w$}"));
        let prefix = Span::styled(format!("{num_str} {sign} "), gutter_style);
        let cont = Span::styled(" ".repeat(prefix_w), gutter_style);
        let options = WrapOptions::new(gutter_ctx.width)
            .initial_indent(gutter_indent(gutter_ctx, prefix))
            .subsequent_indent(gutter_indent(gutter_ctx, cont));
        out.extend(wrap_owned_line(Line::from(code_spans), &options));
    } else {
        let mut spans = Vec::with_capacity(code_spans.len() + 1);
        spans.push(Span::styled(format!("{sign} "), gutter_style));
        spans.extend(code_spans);
        push_gutter_line(out, Line::from(spans), gutter_ctx);
    }
}

fn highlight_diff_line(
    highlighter: &mut HighlightState,
    text: &str,
    diff_style: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if !highlighter.is_active() {
        return vec![Span::styled(
            sanitize_body_line(text).into_owned(),
            diff_style,
        )];
    }
    let mut spans = highlighter.highlight_line(text, theme);
    if let Some(bg) = diff_style.bg {
        for span in &mut spans {
            span.style = span.style.bg(bg);
        }
    } else {
        for span in &mut spans {
            if span.style == theme.markdown.code_block {
                span.style = diff_style;
            }
        }
    }
    spans
}

fn highlight_context_line(
    highlighter: &mut HighlightState,
    text: &str,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if !highlighter.is_active() {
        return vec![Span::styled(
            sanitize_body_line(text).into_owned(),
            theme.tool.body,
        )];
    }
    highlighter.highlight_line(text, theme)
}

fn diff_fallback_line_style(line: &str, theme: &Theme) -> Style {
    if line.starts_with("@@") {
        theme.markdown.bullet
    } else if line.starts_with("+++") || line.starts_with("---") {
        theme.chrome.muted
    } else if line.starts_with('+') {
        theme.diff.added
    } else if line.starts_with('-') {
        theme.diff.removed
    } else {
        theme.tool.body
    }
}

fn render_markdown_block(
    out: &mut Vec<Line<'static>>,
    block: MarkdownBlock<'_>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    let MarkdownBlock {
        title,
        content,
        truncated,
        omitted_lines,
    } = block;
    if let Some(t) = title.and_then(sanitize_single_line_text) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t, gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }

    let mut skipped = 0usize;
    let mut rendered_count = 0usize;
    if !content.is_empty() {
        let md_width = u16::try_from(gutter_ctx.body_width).ok().filter(|&w| w > 0);
        let md_opts = MarkdownOptions::new(gutter_ctx.theme)
            .base_style(gutter_ctx.theme.tool.body)
            .width(md_width)
            .ascii(gutter_ctx.ascii);
        let md_lines = render_markdown(content, &md_opts);
        let total = md_lines.len();
        rendered_count = total;
        for (pos, md_line) in md_lines.into_iter().enumerate() {
            if let Some(limit) = max_lines
                && out.len() >= limit
            {
                skipped = total - pos;
                break;
            }
            push_gutter_markdown_line(out, md_line, gutter_ctx);
        }
    }

    if skipped > 0 {
        skipped.saturating_add(omitted_lines.unwrap_or(0))
    } else if inline_bounded && truncated && rendered_count > INLINE_MAX_BODY_LINES {
        omitted_lines.unwrap_or(0)
    } else {
        if truncated {
            push_truncated_notice(out, omitted_lines, gutter_ctx);
        }
        0
    }
}

fn render_object_args_block(
    out: &mut Vec<Line<'static>>,
    fields: &[ArgField],
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    if fields.is_empty() {
        return 0;
    }

    let max_key_w = fields
        .iter()
        .filter(|field| matches!(field.value, ArgFieldValue::SingleLine(_)))
        .map(|field| field.key.width())
        .max()
        .unwrap_or(0);
    let key_col_w = max_key_w
        .min(MAX_FIELD_KEY_COLS)
        .min(gutter_ctx.body_width.saturating_sub(4).max(1));

    let mut pre_omitted = 0usize;
    for (idx, field) in fields.iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            pre_omitted = pre_omitted.saturating_add(estimate_arg_fields_lines(&fields[idx..]));
            break;
        }
        match &field.value {
            ArgFieldValue::SingleLine(value) => {
                push_field_row(out, &field.key, value, key_col_w, gutter_ctx);
            }
            ArgFieldValue::Multiline {
                content,
                truncated,
                omitted_lines,
            } => {
                let omitted = render_multiline_arg_field(
                    out,
                    MultilineArgField {
                        key: &field.key,
                        content,
                        truncated: *truncated,
                        omitted_lines: *omitted_lines,
                    },
                    gutter_ctx,
                    inline_bounded,
                    max_lines,
                );
                pre_omitted = pre_omitted.saturating_add(omitted);
            }
        }
    }
    pre_omitted
}

fn estimate_arg_fields_lines(fields: &[ArgField]) -> usize {
    fields
        .iter()
        .map(|field| match &field.value {
            ArgFieldValue::SingleLine(_) => 1,
            ArgFieldValue::Multiline {
                content,
                omitted_lines,
                ..
            } => 1usize
                .saturating_add(content.lines().count().max(1))
                .saturating_add(omitted_lines.unwrap_or(0)),
        })
        .sum()
}

fn render_multiline_arg_field(
    out: &mut Vec<Line<'static>>,
    field: MultilineArgField<'_>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    push_gutter_line(
        out,
        Line::from(Span::styled(
            format!("{}:", field.key),
            gutter_ctx.theme.chrome.muted,
        )),
        gutter_ctx,
    );

    let (selected, mut skipped) = slice_inline_head_tail(field.content.lines(), inline_bounded);
    let total_selected = selected.len();
    let use_indent = gutter_ctx.body_width > 2;
    for (pos, (_, raw_line)) in selected.into_iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            skipped = skipped.saturating_add(total_selected - pos);
            break;
        }
        let clean = sanitize_body_line(raw_line);
        if clean.is_empty() {
            if gutter_ctx.gutter.content.is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
        } else if use_indent {
            let indent = gutter_indent(gutter_ctx, Span::raw("  "));
            let options = WrapOptions::new(gutter_ctx.width)
                .initial_indent(indent.clone())
                .subsequent_indent(indent);
            out.extend(wrap_owned_line(
                Line::from(Span::styled(clean.into_owned(), gutter_ctx.theme.tool.body)),
                &options,
            ));
        } else {
            push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), gutter_ctx.theme.tool.body)),
                gutter_ctx,
            );
        }
    }

    if skipped > 0 {
        skipped.saturating_add(field.omitted_lines.unwrap_or(0))
    } else {
        if field.truncated {
            push_truncated_notice(out, field.omitted_lines, gutter_ctx);
        }
        0
    }
}

fn render_fields_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    fields: &[DisplayField],
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    if let Some(t) = title.and_then(sanitize_single_line_text) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t, gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }
    if fields.is_empty() {
        return 0;
    }

    let sanitized: Vec<(String, String)> = fields
        .iter()
        .map(|f| {
            (
                sanitize_single_line_text(&f.key).unwrap_or_default(),
                sanitize_single_line_text(&f.value).unwrap_or_default(),
            )
        })
        .collect();

    let max_key_w = sanitized.iter().map(|(k, _)| k.width()).max().unwrap_or(0);
    let key_col_w = max_key_w
        .min(MAX_FIELD_KEY_COLS)
        .min(gutter_ctx.body_width.saturating_sub(4).max(1));

    let (selected, mut skipped) = slice_inline_head_tail(sanitized.iter(), inline_bounded);
    let total_selected = selected.len();
    for (pos, (_, (key, value))) in selected.into_iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            skipped = skipped.saturating_add(total_selected - pos);
            break;
        }
        push_field_row(out, key, value, key_col_w, gutter_ctx);
    }
    skipped
}

fn push_field_row(
    out: &mut Vec<Line<'static>>,
    key: &str,
    value: &str,
    key_col_w: usize,
    gutter_ctx: &GutterCtx<'_>,
) {
    let formatted_key = format_aligned_key(key, key_col_w, gutter_ctx.ascii);
    let key_prefix = Span::styled(format!("{formatted_key}: "), gutter_ctx.theme.chrome.muted);
    let prefix_w = key_prefix.width();
    if gutter_ctx.body_width > prefix_w {
        let cont_prefix = Span::styled(" ".repeat(prefix_w), gutter_ctx.theme.chrome.muted);
        let options = WrapOptions::new(gutter_ctx.width)
            .initial_indent(gutter_indent(gutter_ctx, key_prefix))
            .subsequent_indent(gutter_indent(gutter_ctx, cont_prefix));
        out.extend(wrap_line(
            &Line::from(Span::styled(value, gutter_ctx.theme.tool.body)),
            &options,
        ));
    } else {
        push_gutter_line(
            out,
            Line::from(vec![
                Span::styled(format!("{key}: "), gutter_ctx.theme.chrome.muted),
                Span::styled(value.to_owned(), gutter_ctx.theme.tool.body),
            ]),
            gutter_ctx,
        );
    }
}

fn format_aligned_key(key: &str, col_width: usize, ascii: bool) -> String {
    let key_w = key.width();
    match key_w.cmp(&col_width) {
        Ordering::Greater => truncate_to_width(key, col_width, ascii),
        Ordering::Less => {
            let pad = " ".repeat(col_width - key_w);
            format!("{key}{pad}")
        }
        Ordering::Equal => key.to_owned(),
    }
}

fn render_text_block(
    out: &mut Vec<Line<'static>>,
    block: TextBlock<'_>,
    gutter_ctx: &GutterCtx<'_>,
    inline_bounded: bool,
    max_lines: Option<usize>,
) -> usize {
    let title_style = if block.is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.chrome.muted
    };
    let body_style = if block.is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.tool.body
    };

    if let Some(t) = block.title.and_then(sanitize_single_line_text) {
        push_gutter_line(out, Line::from(Span::styled(t, title_style)), gutter_ctx);
    }

    let (selected, mut skipped) = slice_inline_head_tail(block.content.lines(), inline_bounded);
    let total_selected = selected.len();
    for (pos, (_, line)) in selected.into_iter().enumerate() {
        if let Some(limit) = max_lines
            && out.len() >= limit
        {
            skipped = skipped.saturating_add(total_selected - pos);
            break;
        }
        let clean = sanitize_body_line(line);
        push_gutter_line(
            out,
            Line::from(Span::styled(clean.into_owned(), body_style)),
            gutter_ctx,
        );
    }

    if skipped > 0 {
        skipped.saturating_add(block.omitted_lines.unwrap_or(0))
    } else {
        if block.truncated {
            push_truncated_notice(out, block.omitted_lines, gutter_ctx);
        }
        0
    }
}

fn gutter_indent(gutter_ctx: &GutterCtx<'_>, extra: Span<'static>) -> Vec<Span<'static>> {
    if gutter_ctx.gutter.content.is_empty() {
        vec![extra]
    } else {
        vec![gutter_ctx.gutter.clone(), extra]
    }
}
