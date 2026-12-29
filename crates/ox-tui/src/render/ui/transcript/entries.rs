//! Per-entry transcript renderers and prefix/gutter wrapping helpers.

use std::borrow::Cow;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::super::disclosure::{BoundedBodySpec, bound_inline_body_lines, slice_inline_head_tail};
use super::super::tool_call::{
    GutterCtx, HeaderBadge, HeaderParts, RenderedToolCall, ToolCallCtx, ToolCallView,
    build_header_line, fold_marker_prefix, push_gutter_line, push_gutter_markdown_line,
    push_truncated_notice, render_tool_call_with_action,
};
use super::TranscriptCtx;
use super::notifications::render_background_notification_entry;
use crate::app::{CodeBlockId, CodeBlockSurface, TranscriptEntry, UserMessage, UserMessagePart};
use crate::render::markdown::{
    CodeBlockCopyAnchor, MarkdownCache, MarkdownOptions, RenderedMarkdown, apply_copied_feedback,
    render_inline_markdown, render_markdown_incremental_with_anchors,
};
use crate::render::transcript_cache::{CachedActionHit, CachedCodeBlockHit};
use crate::render::wrapping::{WrapOptions, truncate_spans_to_width, wrap_line, wrap_owned_line};
use crate::style::config::{MessagePrefix, TuiGlyphsConfig, format_attachment_chip};

const SHELL_COLLAPSED_LINES: usize = 3;
const THINKING_PREVIEW_MAX_COLS: usize = 60;

#[derive(Clone, Copy)]
struct CompactionSummaryView<'a> {
    summary: &'a str,
    archived_session_id: Option<&'a str>,
    archived_seq_range: Option<(i64, i64)>,
}

type PrefixedAnchorSink<'a> = (
    &'a [CodeBlockCopyAnchor],
    CodeBlockSurface,
    usize,
    &'a mut Vec<CachedCodeBlockHit>,
);

pub(super) fn render_transcript_entry(
    lines: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    entry: &TranscriptEntry,
    entry_idx: usize,
    is_selected: bool,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> (bool, Option<CachedActionHit>) {
    match entry {
        TranscriptEntry::User(message) => {
            render_user_entry(lines, message, is_selected, ctx);
            (false, None)
        }
        TranscriptEntry::Thinking(text) => {
            let show_all = render_thinking_entry(lines, text, ctx);
            (text.trim_end().contains('\n'), show_all)
        }
        TranscriptEntry::Assistant(text) => {
            render_assistant_entry(lines, code_hits, text, entry_idx, cache, ctx);
            (false, None)
        }
        TranscriptEntry::ToolCall {
            name,
            arguments,
            summary,
            status,
            display,
            started_at,
            duration,
            ..
        } => {
            let view = ToolCallView {
                name,
                arguments,
                summary: summary.as_deref(),
                status,
                display: display.as_ref(),
                started_at: *started_at,
                duration: *duration,
            };
            let rendered = render_tool_call_entry(lines, view, ctx);
            (rendered.toggleable, rendered.action)
        }
        TranscriptEntry::System(text) => {
            render_system_entry(lines, text, ctx);
            (false, None)
        }
        TranscriptEntry::Shell {
            command,
            output,
            exit_code,
            injected,
        } => {
            let show_all = render_shell_entry(
                lines,
                command,
                output,
                *exit_code,
                *injected,
                is_selected,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::CompactionSummary {
            summary,
            archived_session_id,
            archived_seq_range,
        } => {
            let show_all = render_compaction_summary_entry(
                lines,
                code_hits,
                CompactionSummaryView {
                    summary,
                    archived_session_id: archived_session_id.as_deref(),
                    archived_seq_range: *archived_seq_range,
                },
                entry_idx,
                cache,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::BackgroundNotification { notifications } => {
            let show_all = render_background_notification_entry(
                lines,
                code_hits,
                notifications,
                entry_idx,
                cache,
                ctx,
            );
            (true, show_all)
        }
        TranscriptEntry::Recap { content } => {
            render_recap_card_entry(lines, code_hits, content, entry_idx, cache, ctx);
            (true, None)
        }
    }
}

fn render_user_entry(
    out: &mut Vec<Line<'static>>,
    message: &UserMessage,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let (prefix_style, body_style, chip_style) = if selected {
        (
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
        )
    } else {
        (
            theme.message.user_prefix,
            theme.message.user_body,
            theme.attachment_chip_style(),
        )
    };
    let lines = build_user_message_lines(message, body_style, chip_style, &ctx.config.glyphs);
    push_prefixed_wrapped_lines(
        out,
        lines,
        &ctx.config.chrome.prefixes.user,
        prefix_style,
        ctx.inner_width,
        false,
        None,
    );
}

pub(in crate::render::ui) fn build_user_message_lines(
    message: &UserMessage,
    body_style: Style,
    chip_style: Style,
    glyphs: &TuiGlyphsConfig,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut att_idx = 0usize;

    for part in message.parts() {
        match part {
            UserMessagePart::Text(text) => {
                for (idx, raw_line) in text.split('\n').enumerate() {
                    if idx > 0 {
                        lines.push(Line::from(std::mem::take(&mut current)));
                    }
                    let clean = crate::sanitize_body_line(raw_line);
                    if !clean.is_empty() {
                        current.push(Span::styled(clean.into_owned(), body_style));
                    }
                }
            }
            UserMessagePart::Attachment {
                media_type,
                filename,
            } => {
                att_idx += 1;
                let chip =
                    format_attachment_chip(media_type, filename.as_deref(), att_idx, Some(glyphs));
                current.push(Span::styled(chip, chip_style));
            }
        }
    }

    lines.push(Line::from(current));
    lines
}

fn render_thinking_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return None;
    }

    if !ctx.render.expanded && trimmed.contains('\n') {
        render_collapsed_thinking_entry(out, trimmed, ctx);
        return None;
    }

    let theme = ctx.render.theme;
    let prefix = &ctx.config.chrome.prefixes.thinking;

    let (selected, pre_omitted) = slice_inline_head_tail(trimmed.split('\n'), true);
    let mut body_lines = Vec::new();
    push_prefixed_wrapped_lines(
        &mut body_lines,
        selected.into_iter().map(|(_, raw_line)| {
            Line::from(Span::styled(
                crate::sanitize_body_line(raw_line),
                theme.message.thinking_body,
            ))
        }),
        prefix,
        theme.message.thinking_prefix,
        ctx.inner_width,
        false,
        None,
    );

    let cont = prefix.continuation();
    let prefix_width = cont.width();
    bound_inline_body_lines(
        out,
        body_lines,
        None,
        &BoundedBodySpec {
            prefix: Span::styled(cont.into_owned(), theme.message.thinking_prefix),
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted,
            theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    )
}

fn render_collapsed_thinking_entry(
    out: &mut Vec<Line<'static>>,
    trimmed: &str,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let body_style = theme.message.thinking_body;
    let extra_lines = trimmed.split('\n').count().saturating_sub(1);

    let preview_spans = trimmed
        .split('\n')
        .find_map(|raw_line| {
            let rendered =
                trim_spans_whitespace(render_inline_markdown(raw_line, body_style, theme));
            (!rendered.is_empty()).then_some(rendered)
        })
        .unwrap_or_else(|| vec![Span::styled("...", body_style)]);

    let mut preview_spans = truncate_spans_to_width(
        preview_spans,
        THINKING_PREVIEW_MAX_COLS,
        ctx.ascii,
        body_style,
    );

    let noun = crate::pluralize(extra_lines, "line", "lines");
    preview_spans.push(Span::styled(
        format!(" (+{extra_lines} {noun})"),
        body_style,
    ));

    let marker = ctx.config.glyphs.tool_collapsed.as_str();
    let marker_span = Span::styled(fold_marker_prefix(marker), theme.chrome.muted);
    let indent_width = marker_span.width();
    let width = usize::from(ctx.inner_width);
    // Require 3 content columns after the gutter so wide glyphs and ASCII "..." still fit.
    if width > indent_width + 2 {
        let options = WrapOptions::new(width)
            .initial_indent(vec![marker_span])
            .subsequent_indent(vec![Span::raw(" ".repeat(indent_width))]);
        out.extend(wrap_owned_line(Line::from(preview_spans), &options));
    } else {
        preview_spans.insert(0, marker_span);
        out.extend(wrap_owned_line(
            Line::from(preview_spans),
            &WrapOptions::new(width),
        ));
    }
}

fn trim_spans_whitespace(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut trimmed = Vec::with_capacity(spans.len());
    let mut leading = true;

    for span in spans {
        let content = if leading {
            let rest = span.content.trim_start();
            if rest.is_empty() {
                continue;
            }
            leading = false;
            if rest.len() == span.content.len() {
                span.content
            } else {
                Cow::Owned(rest.to_owned())
            }
        } else {
            span.content
        };
        trimmed.push(Span::styled(content, span.style));
    }

    while let Some(last) = trimmed.last_mut() {
        let trimmed_len = last.content.trim_end().len();
        if trimmed_len == 0 {
            _ = trimmed.pop();
        } else {
            if trimmed_len < last.content.len() {
                last.content.to_mut().truncate(trimmed_len);
            }
            break;
        }
    }

    trimmed
}

fn render_assistant_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    text: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let prefix = &ctx.config.chrome.prefixes.assistant;
    let content_width = prefix.content_width(ctx.inner_width);
    let rendered = render_entry_markdown(text, Some(content_width), entry_idx, cache, ctx);
    push_prefixed_wrapped_lines(
        out,
        rendered.lines,
        prefix,
        ctx.render.theme.message.assistant_prefix,
        ctx.inner_width,
        true,
        Some((&rendered.copy_anchors, ctx.surface, entry_idx, code_hits)),
    );
}

fn render_tool_call_entry(
    out: &mut Vec<Line<'static>>,
    view: ToolCallView<'_>,
    ctx: TranscriptCtx<'_>,
) -> RenderedToolCall {
    render_tool_call_with_action(
        out,
        view,
        ToolCallCtx {
            render: ctx.render,
            glyphs: &ctx.config.glyphs,
            running_glyph: ctx.running_glyph,
            inner_width: ctx.inner_width,
            ascii: ctx.ascii,
            now: ctx.now,
        },
        ctx.show_expand_hint,
    )
}

fn render_system_entry(out: &mut Vec<Line<'static>>, text: &str, ctx: TranscriptCtx<'_>) {
    let style = ctx.render.theme.message.system;
    push_prefixed_text(
        out,
        text,
        &ctx.config.chrome.prefixes.system,
        style,
        style,
        ctx.inner_width,
    );
}

fn render_shell_entry(
    out: &mut Vec<Line<'static>>,
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    injected: bool,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let ok = exit_code == Some(0);
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let icon = if ok {
        glyphs.tool_ok.as_str()
    } else {
        glyphs.tool_error.as_str()
    };
    let (marker_style, status_style, muted_style, body_style) = if selected {
        (
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
            theme.overlay.selected,
        )
    } else {
        (
            theme.chrome.muted,
            if ok { theme.tool.ok } else { theme.tool.error },
            theme.chrome.muted,
            theme.tool.body,
        )
    };

    let name = format!("!{command}");
    let exit_label = exit_code.map_or_else(|| "err".to_owned(), |c| format!("exit {c}"));
    let meta = if injected {
        exit_label
    } else {
        format!("[local]  {exit_label}")
    };

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style,
            icon,
            name: &name,
            header_style: status_style,
            target: None,
            target_style: body_style,
            badge: Some(HeaderBadge::Text(Cow::Borrowed(&meta), muted_style)),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if output.is_empty() {
        return None;
    }

    let gutter_ctx = GutterCtx::new(
        theme,
        marker,
        !ok,
        ctx.inner_width,
        ctx.ascii,
        selected.then_some(theme.overlay.selected),
    );

    if ctx.render.expanded {
        render_expanded_shell_body(out, output, body_style, gutter_ctx, ctx)
    } else {
        let mut lines = output.lines();
        for line in lines.by_ref().take(SHELL_COLLAPSED_LINES) {
            let clean = crate::sanitize_body_line(line);
            push_gutter_line(
                out,
                Line::from(Span::styled(clean.into_owned(), body_style)),
                &gutter_ctx,
            );
        }
        let omitted = lines.count();
        if omitted > 0 {
            push_truncated_notice(out, Some(omitted), &gutter_ctx);
        }
        None
    }
}

fn render_expanded_shell_body(
    out: &mut Vec<Line<'static>>,
    output: &str,
    body_style: Style,
    gutter_ctx: GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let (selected, pre_omitted) = slice_inline_head_tail(output.lines(), true);
    let mut body_lines = Vec::new();
    for (_, line) in selected {
        let clean = crate::sanitize_body_line(line);
        push_gutter_line(
            &mut body_lines,
            Line::from(Span::styled(clean.into_owned(), body_style)),
            &gutter_ctx,
        );
    }
    let prefix_width = gutter_ctx.gutter.content.width();
    bound_inline_body_lines(
        out,
        body_lines,
        None,
        &BoundedBodySpec {
            prefix: gutter_ctx.gutter,
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted,
            theme: ctx.render.theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    )
}

fn render_compaction_summary_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let CompactionSummaryView {
        summary,
        archived_session_id,
        archived_seq_range,
    } = view;
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let preview = (!ctx.render.expanded)
        .then(|| {
            summary
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(|line| crate::sanitize_body_line(line).into_owned())
        })
        .flatten();
    let badge_text = archived_seq_range.map(|(start, end)| format!("seq {start}..={end}"));

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon: glyphs.tool_ok.as_str(),
            name: "Compaction summary",
            header_style: theme.chrome.border_focused,
            target: preview.as_deref(),
            target_style: theme.tool.body,
            badge: badge_text
                .as_deref()
                .map(|label| HeaderBadge::Text(Cow::Borrowed(label), theme.chrome.muted)),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    let gutter_ctx = GutterCtx::new(theme, marker, false, ctx.inner_width, ctx.ascii, None);

    if ctx.render.expanded {
        render_expanded_compaction_body(out, code_hits, view, entry_idx, cache, gutter_ctx, ctx)
    } else {
        let hint = match (archived_session_id, ctx.show_expand_hint) {
            (Some(session_id), true) => {
                let archive = format_archive_pointer_hint(session_id, archived_seq_range);
                let sep = glyphs.status_separator.trim();
                Some(format!("{archive} {sep} Ctrl+O or click to expand"))
            }
            (Some(session_id), false) => {
                Some(format_archive_pointer_hint(session_id, archived_seq_range))
            }
            (None, true) => Some("Ctrl+O or click to expand".to_owned()),
            (None, false) => None,
        };
        if let Some(hint) = hint {
            push_gutter_line(
                out,
                Line::from(Span::styled(hint, theme.chrome.muted)),
                &gutter_ctx,
            );
        }
        None
    }
}

fn render_expanded_compaction_body(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    view: CompactionSummaryView<'_>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    gutter_ctx: GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let mut body_lines = Vec::new();
    let mut body_code_hits = Vec::new();
    let trimmed = view.summary.trim();
    if !trimmed.is_empty() {
        let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
        let rendered = render_entry_markdown(
            trimmed,
            (body_width > 0).then_some(body_width),
            entry_idx,
            cache,
            ctx,
        );
        push_gutter_markdown_lines(
            &mut body_lines,
            rendered,
            &gutter_ctx,
            ctx.surface,
            entry_idx,
            &mut body_code_hits,
        );
    }
    if let Some(session_id) = view.archived_session_id {
        let hint = format_archive_pointer_hint(session_id, view.archived_seq_range);
        push_gutter_line(
            &mut body_lines,
            Line::from(Span::styled(hint, ctx.render.theme.chrome.muted)),
            &gutter_ctx,
        );
    }
    let prefix_width = gutter_ctx.gutter.content.width();
    let action = bound_inline_body_lines(
        out,
        body_lines,
        Some(&mut body_code_hits),
        &BoundedBodySpec {
            prefix: gutter_ctx.gutter,
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted: 0,
            theme: ctx.render.theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    );
    code_hits.extend(body_code_hits);
    action
}

pub(in crate::render::ui) fn format_archive_pointer_hint(
    session_id: &str,
    archived_seq_range: Option<(i64, i64)>,
) -> String {
    let clean_id = crate::sanitize_body_line(session_id);
    match archived_seq_range {
        Some((start, end)) => {
            format!("Archived seq {start}..={end}: ox sessions show {clean_id} --full")
        }
        None => format!("Archived history: ox sessions show {clean_id} --full"),
    }
}

fn render_recap_card_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    content: &str,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon: glyphs.tool_ok.as_str(),
            name: "Session recap",
            header_style: theme.chrome.border_focused,
            target: None,
            target_style: theme.tool.body,
            badge: Some(HeaderBadge::Text(
                Cow::Borrowed("read-only"),
                theme.chrome.muted,
            )),
            duration: None,
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        return;
    }

    let gutter_ctx = GutterCtx::new(theme, marker, false, ctx.inner_width, ctx.ascii, None);
    let trimmed = content.trim();
    if !trimmed.is_empty() {
        let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
        let rendered = render_entry_markdown(
            trimmed,
            (body_width > 0).then_some(body_width),
            entry_idx,
            cache,
            ctx,
        );
        push_gutter_markdown_lines(
            out,
            rendered,
            &gutter_ctx,
            ctx.surface,
            entry_idx,
            code_hits,
        );
    }
}

fn render_entry_markdown(
    text: &str,
    width: Option<u16>,
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> RenderedMarkdown {
    render_entry_markdown_with_offset(text, width, entry_idx, 0, cache, ctx)
}

pub(super) fn render_entry_markdown_with_offset(
    text: &str,
    width: Option<u16>,
    entry_idx: usize,
    block_idx_offset: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> RenderedMarkdown {
    let md_opts = MarkdownOptions::new(ctx.render.theme)
        .width(width)
        .ascii(ctx.ascii)
        .copy_label(ctx.copy_label);
    let mut rendered = render_markdown_incremental_with_anchors(cache, text, &md_opts);
    if let Some(copied) = ctx.copied_block
        && copied.surface == ctx.surface
        && copied.entry_idx == entry_idx
        && let Some(local_block_idx) = copied.block_idx.checked_sub(block_idx_offset)
        && let Some(label) = ctx.copied_label
    {
        apply_copied_feedback(
            &mut rendered,
            local_block_idx,
            label,
            ctx.render.theme.tool.ok,
        );
    }
    rendered
}

fn push_gutter_markdown_lines(
    out: &mut Vec<Line<'static>>,
    rendered: RenderedMarkdown,
    gutter_ctx: &GutterCtx<'_>,
    surface: CodeBlockSurface,
    entry_idx: usize,
    code_hits: &mut Vec<CachedCodeBlockHit>,
) {
    push_gutter_markdown_lines_with_offset(
        out, rendered, gutter_ctx, surface, entry_idx, 0, code_hits,
    );
}

pub(super) fn push_gutter_markdown_lines_with_offset(
    out: &mut Vec<Line<'static>>,
    rendered: RenderedMarkdown,
    gutter_ctx: &GutterCtx<'_>,
    surface: CodeBlockSurface,
    entry_idx: usize,
    block_idx_offset: usize,
    code_hits: &mut Vec<CachedCodeBlockHit>,
) {
    let gutter_w = gutter_ctx.gutter.content.width();
    let mut anchor_idx = 0usize;
    for (idx, line) in rendered.lines.into_iter().enumerate() {
        let row = out.len();
        while let Some(anchor) = rendered.copy_anchors.get(anchor_idx) {
            if anchor.line_idx != idx {
                break;
            }
            code_hits.push(CachedCodeBlockHit {
                row,
                col_offset: gutter_w + anchor.col_offset,
                width: anchor.width,
                id: CodeBlockId {
                    surface,
                    entry_idx,
                    block_idx: block_idx_offset + anchor.block_idx,
                },
                code: anchor.code.clone(),
            });
            anchor_idx += 1;
        }
        push_gutter_markdown_line(out, line, gutter_ctx);
    }
}

fn push_prefixed_text(
    out: &mut Vec<Line<'static>>,
    text: &str,
    prefix: &MessagePrefix,
    prefix_style: Style,
    body_style: Style,
    width: u16,
) {
    push_prefixed_wrapped_lines(
        out,
        text.split('\n').map(|raw_line| {
            Line::from(Span::styled(
                crate::sanitize_body_line(raw_line),
                body_style,
            ))
        }),
        prefix,
        prefix_style,
        width,
        false,
        None,
    );
}

fn push_prefixed_wrapped_lines<'a>(
    out: &mut Vec<Line<'static>>,
    lines: impl IntoIterator<Item = Line<'a>>,
    prefix: &MessagePrefix,
    prefix_style: Style,
    width: u16,
    hanging_indent: bool,
    mut anchors: Option<PrefixedAnchorSink<'_>>,
) {
    let first = prefix.first();
    let continuation = prefix.continuation();
    let first_width = first.width();
    let cont_width = continuation.width();
    let first_indent = if first.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(first, prefix_style)]
    };
    let cont_indent = if continuation.is_empty() {
        Vec::new()
    } else {
        vec![Span::styled(continuation.as_ref(), prefix_style)]
    };

    let width = usize::from(width);
    let first_options = WrapOptions::new(width)
        .initial_indent(first_indent)
        .subsequent_indent(cont_indent.clone())
        .hanging_indent(hanging_indent);
    let rest_options = WrapOptions::new(width)
        .initial_indent(cont_indent.clone())
        .subsequent_indent(cont_indent)
        .hanging_indent(hanging_indent);

    let mut anchor_idx = 0usize;
    for (idx, line) in lines.into_iter().enumerate() {
        let row = out.len();
        if let Some((copy_anchors, surface, entry_idx, code_hits)) = anchors.as_mut() {
            let indent_w = if idx == 0 { first_width } else { cont_width };
            while let Some(anchor) = copy_anchors.get(anchor_idx) {
                if anchor.line_idx != idx {
                    break;
                }
                code_hits.push(CachedCodeBlockHit {
                    row,
                    col_offset: indent_w + anchor.col_offset,
                    width: anchor.width,
                    id: CodeBlockId {
                        surface: *surface,
                        entry_idx: *entry_idx,
                        block_idx: anchor.block_idx,
                    },
                    code: anchor.code.clone(),
                });
                anchor_idx += 1;
            }
        }
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(&line, options));
    }
}
