//! Block renderers for expanded tool call display blocks.

use std::borrow::Cow;
use std::cmp::Ordering;

use ox_protocol::display::{DisplayBlock, DisplayField};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::{
    DiffStats, GutterCtx, digit_width, push_gutter_line, push_gutter_markdown_line,
    push_truncated_notice, sanitize_body_line,
};
use crate::render::highlight::HighlightState;
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_line, wrap_owned_line};
use crate::style::theme::Theme;
use crate::{has_visible_text, sanitize_single_line_text};

const MAX_FIELD_KEY_COLS: usize = 24;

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

pub(super) fn render_display_blocks(
    out: &mut Vec<Line<'static>>,
    blocks: &[Cow<'_, DisplayBlock>],
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let mut emitted_any = false;
    for block in blocks {
        if is_block_empty(block.as_ref(), tool_target) {
            continue;
        }
        if emitted_any {
            out.push(Line::from(gutter_ctx.gutter.clone()));
        }
        match block.as_ref() {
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
            ),
            DisplayBlock::Markdown {
                title,
                content,
                truncated,
                omitted_lines,
            } => render_markdown_block(
                out,
                title.as_deref(),
                content,
                *truncated,
                *omitted_lines,
                gutter_ctx,
            ),
            DisplayBlock::Fields { title, fields } => {
                render_fields_block(out, title.as_deref(), fields, gutter_ctx);
            }
            DisplayBlock::Text {
                title,
                content,
                is_error,
                truncated,
                omitted_lines,
            } => render_text_block(
                out,
                title.as_deref(),
                content,
                *is_error,
                *truncated,
                *omitted_lines,
                gutter_ctx,
            ),
        }
        emitted_any = true;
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
) {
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
    let raw_lines: Vec<&str> = block.content.lines().collect();

    if let Some(start) = block.start_line {
        let max_line_no = start.saturating_add(raw_lines.len().saturating_sub(1));
        let num_w = digit_width(max_line_no);
        let sep = if gutter_ctx.ascii { "| " } else { "│ " };
        let prefix_w = num_w + 1 + sep.width();
        let cont_prefix = Span::styled(
            format!("{} {sep}", " ".repeat(num_w)),
            gutter_ctx.theme.chrome.muted,
        );
        let fits_gutter_and_num = gutter_ctx.body_width > prefix_w;

        for (idx, raw_line) in raw_lines.into_iter().enumerate() {
            let line_no = start.saturating_add(idx);
            let num_prefix = Span::styled(
                format!("{line_no:>num_w$} {sep}"),
                gutter_ctx.theme.chrome.muted,
            );
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
            if fits_gutter_and_num {
                let options = WrapOptions::new(gutter_ctx.width)
                    .initial_indent(vec![gutter_ctx.gutter.clone(), num_prefix])
                    .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix.clone()]);
                out.extend(wrap_owned_line(Line::from(code_spans), &options));
            } else {
                let mut spans = Vec::with_capacity(code_spans.len() + 1);
                spans.push(num_prefix);
                spans.extend(code_spans);
                push_gutter_line(out, Line::from(spans), gutter_ctx);
            }
        }
    } else {
        for raw_line in raw_lines {
            let code_spans = highlighter.highlight_line(raw_line, gutter_ctx.theme);
            push_gutter_line(out, Line::from(code_spans), gutter_ctx);
        }
    }

    if block.truncated {
        push_truncated_notice(out, block.omitted_lines, gutter_ctx);
    }
}

fn render_diff_block(
    out: &mut Vec<Line<'static>>,
    block: DiffBlock<'_>,
    tool_target: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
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
    if hunks.is_empty() {
        for line in block.content.lines() {
            let clean = sanitize_body_line(line);
            let style = diff_fallback_line_style(&clean, theme);
            push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), style)),
                gutter_ctx,
            );
        }
    } else {
        render_diff_hunks(out, &hunks, block.lang, gutter_ctx);
    }

    if block.truncated {
        push_truncated_notice(out, block.omitted_lines, gutter_ctx);
    }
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

fn render_diff_hunks(
    out: &mut Vec<Line<'static>>,
    hunks: &[DiffHunk<'_>],
    lang: Option<&str>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let theme = gutter_ctx.theme;
    let max_line_no = hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .filter_map(|l| l.old_no.max(l.new_no))
        .max()
        .unwrap_or(1);
    let num_w = digit_width(max_line_no);
    let prefix_w = num_w + 3;
    let fits_line_numbers = gutter_ctx.body_width > prefix_w;
    let clean_lang = lang.map(str::trim).filter(|s| !s.is_empty());

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        if hunk_idx > 0 {
            let sep = if gutter_ctx.ascii { "..." } else { "⋮" };
            let sep_text = if fits_line_numbers && !gutter_ctx.ascii {
                format!("{sep:>num_w$}")
            } else {
                sep.to_owned()
            };
            push_gutter_line(
                out,
                Line::from(Span::styled(sep_text, theme.chrome.muted)),
                gutter_ctx,
            );
        }

        let mut highlighter =
            clean_lang.map_or_else(HighlightState::default, HighlightState::for_lang);

        for diff_line in &hunk.lines {
            let (line_no, sign, gutter_style, code_spans) = match diff_line.kind {
                DiffLineKind::Added => (
                    diff_line.new_no,
                    '+',
                    theme.diff.added.add_modifier(Modifier::DIM),
                    highlight_diff_line(&mut highlighter, diff_line.text, theme.diff.added, theme),
                ),
                DiffLineKind::Removed => (
                    diff_line.old_no,
                    '-',
                    theme.diff.removed.add_modifier(Modifier::DIM),
                    highlight_diff_line(
                        &mut highlighter,
                        diff_line.text,
                        theme.diff.removed,
                        theme,
                    ),
                ),
                DiffLineKind::Context => (
                    diff_line.new_no,
                    ' ',
                    theme.chrome.muted,
                    highlight_context_line(&mut highlighter, diff_line.text, theme),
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
                    .initial_indent(vec![gutter_ctx.gutter.clone(), prefix])
                    .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont]);
                out.extend(wrap_owned_line(Line::from(code_spans), &options));
            } else {
                let mut spans = Vec::with_capacity(code_spans.len() + 1);
                spans.push(Span::styled(format!("{sign} "), gutter_style));
                spans.extend(code_spans);
                push_gutter_line(out, Line::from(spans), gutter_ctx);
            }
        }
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
    title: Option<&str>,
    content: &str,
    truncated: bool,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    if let Some(t) = title.and_then(sanitize_single_line_text) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t, gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }

    if !content.is_empty() {
        let md_width = u16::try_from(gutter_ctx.body_width).ok().filter(|&w| w > 0);
        let md_opts = MarkdownOptions::new(gutter_ctx.theme)
            .base_style(gutter_ctx.theme.tool.body)
            .width(md_width)
            .ascii(gutter_ctx.ascii);
        let md_lines = render_markdown(content, &md_opts);
        for md_line in md_lines {
            push_gutter_markdown_line(out, md_line, gutter_ctx);
        }
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}

fn render_fields_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    fields: &[DisplayField],
    gutter_ctx: &GutterCtx<'_>,
) {
    if let Some(t) = title.and_then(sanitize_single_line_text) {
        push_gutter_line(
            out,
            Line::from(Span::styled(t, gutter_ctx.theme.chrome.muted)),
            gutter_ctx,
        );
    }
    if fields.is_empty() {
        return;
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

    for (key, value) in sanitized {
        let formatted_key = format_aligned_key(&key, key_col_w, gutter_ctx.ascii);
        let key_prefix = Span::styled(format!("{formatted_key}: "), gutter_ctx.theme.chrome.muted);
        let prefix_w = key_prefix.width();
        if gutter_ctx.body_width > prefix_w {
            let cont_prefix = Span::styled(" ".repeat(prefix_w), gutter_ctx.theme.chrome.muted);
            let options = WrapOptions::new(gutter_ctx.width)
                .initial_indent(vec![gutter_ctx.gutter.clone(), key_prefix])
                .subsequent_indent(vec![gutter_ctx.gutter.clone(), cont_prefix]);
            out.extend(wrap_line(
                &Line::from(Span::styled(value.as_str(), gutter_ctx.theme.tool.body)),
                &options,
            ));
        } else {
            push_gutter_line(
                out,
                Line::from(vec![
                    Span::styled(format!("{key}: "), gutter_ctx.theme.chrome.muted),
                    Span::styled(value, gutter_ctx.theme.tool.body),
                ]),
                gutter_ctx,
            );
        }
    }
}

fn format_aligned_key(key: &str, col_width: usize, ascii: bool) -> String {
    let key_w = key.width();
    match key_w.cmp(&col_width) {
        Ordering::Greater => truncate_to_width(key, col_width, ascii),
        Ordering::Less => format!("{key}{}", " ".repeat(col_width - key_w)),
        Ordering::Equal => key.to_owned(),
    }
}

fn render_text_block(
    out: &mut Vec<Line<'static>>,
    title: Option<&str>,
    content: &str,
    is_error: bool,
    truncated: bool,
    omitted_lines: Option<usize>,
    gutter_ctx: &GutterCtx<'_>,
) {
    let title_style = if is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.chrome.muted
    };
    let body_style = if is_error {
        gutter_ctx.theme.tool.error
    } else {
        gutter_ctx.theme.tool.body
    };

    if let Some(t) = title.and_then(sanitize_single_line_text) {
        push_gutter_line(out, Line::from(Span::styled(t, title_style)), gutter_ctx);
    }

    for line in content.lines() {
        let clean = sanitize_body_line(line);
        push_gutter_line(
            out,
            Line::from(Span::styled(clean.into_owned(), body_style)),
            gutter_ctx,
        );
    }

    if truncated {
        push_truncated_notice(out, omitted_lines, gutter_ctx);
    }
}
