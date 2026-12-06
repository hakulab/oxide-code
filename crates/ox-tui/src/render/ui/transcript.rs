//! Transcript rendering and entry formatting.

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::{bordered_block, inset_horizontal};
use crate::app::{App, RewindState, ToolCallStatus, TranscriptEntry};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownCache, render_markdown_incremental_with_options};
use crate::render::wrapping::{WrapOptions, wrap_line};
use crate::style::config::{Density, MessageStyle, ToolStyle, TuiConfig};
use crate::style::theme::RenderCtx;

#[derive(Clone, Copy)]
struct TranscriptCtx<'a> {
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
    running_glyph: &'a str,
    inner_width: u16,
    ascii: bool,
}

#[derive(Clone, Copy)]
struct LineWrapStyle {
    prefix: Style,
    body: Style,
    width: u16,
}

#[derive(Clone, Copy)]
struct ToolBody<'a> {
    label: &'a str,
    text: &'a str,
    body_style: Style,
    summary_style: Style,
}

struct RawEntrySpan {
    raw_range: Range<usize>,
    target: HitTarget,
}

struct PreparedTranscript<'a> {
    render_area: Rect,
    content_rect: Rect,
    block: Option<Block<'static>>,
    inner_height: usize,
    ctx: TranscriptCtx<'a>,
}

fn prepare_transcript_frame<'a>(
    app: &'a App,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    area: Rect,
) -> PreparedTranscript<'a> {
    let ascii = config.glyphs.is_ascii();
    let (render_area, content_rect, block) = if config.chrome.transcript_border {
        let block = bordered_block(Borders::ALL, true, ctx.theme.chrome.border, ascii, 1);
        let inner = block.inner(area);
        (area, inner, Some(block))
    } else {
        let inset = inset_horizontal(area, config.layout.padding_x);
        (inset, inset, None)
    };

    let inner_width = content_rect.width;
    let viewport_height = content_rect.height;
    app.set_viewport_height(viewport_height);

    PreparedTranscript {
        render_area,
        content_rect,
        block,
        inner_height: usize::from(viewport_height),
        ctx: TranscriptCtx {
            render: ctx,
            config,
            running_glyph: config.glyphs.tool_running_frame(app.spinner_tick()),
            inner_width,
            ascii,
        },
    }
}

fn wrap_lines_with_offsets(
    raw_lines: &[Line<'_>],
    width: usize,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let options = WrapOptions::new(width);
    let mut wrapped = Vec::with_capacity(raw_lines.len());
    let mut offsets = Vec::with_capacity(raw_lines.len() + 1);
    for line in raw_lines {
        offsets.push(wrapped.len());
        wrapped.extend(wrap_line(line, &options));
    }
    offsets.push(wrapped.len());
    (wrapped, offsets)
}

fn record_visible_entry_hits(
    spans: &[RawEntrySpan],
    raw_to_wrapped: &[usize],
    visible_start: usize,
    inner_height: usize,
    content_rect: Rect,
    hits: &mut HitMap,
) {
    let visible_end = visible_start.saturating_add(inner_height);
    for span in spans {
        let wrapped_start = raw_to_wrapped[span.raw_range.start];
        let wrapped_end = raw_to_wrapped[span.raw_range.end];
        let vis_start = wrapped_start.max(visible_start);
        let vis_end = wrapped_end.min(visible_end);
        if vis_start < vis_end {
            let rel_y = u16::try_from(vis_start - visible_start).unwrap_or(u16::MAX);
            let height = u16::try_from(vis_end - vis_start).unwrap_or(u16::MAX);
            hits.push(
                Rect::new(
                    content_rect.x,
                    content_rect.y.saturating_add(rel_y),
                    content_rect.width,
                    height,
                ),
                span.target,
            );
        }
    }
}

pub(super) fn render_transcript(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::TranscriptPane);
    let prepared = prepare_transcript_frame(app, ctx, config, area);
    let mut caches = app.markdown_caches().borrow_mut();
    let (raw_lines, _, raw_spans) = build_transcript_lines(
        app.visible_entries(),
        app.hidden_turns(),
        None,
        prepared.ctx,
        &mut caches,
    );
    let (lines, raw_to_wrapped) =
        wrap_lines_with_offsets(&raw_lines, usize::from(prepared.ctx.inner_width));

    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(prepared.inner_height);
    let scroll_offset = usize::from(app.scroll()).min(max_scroll);
    let start = max_scroll.saturating_sub(scroll_offset);
    let scroll_y = u16::try_from(start).unwrap_or(u16::MAX);

    record_visible_entry_hits(
        &raw_spans,
        &raw_to_wrapped,
        start,
        prepared.inner_height,
        prepared.content_rect,
        hits,
    );

    let mut widget = Paragraph::new(lines).scroll((scroll_y, 0));
    if let Some(block) = prepared.block {
        widget = widget.block(block);
    }
    frame.render_widget(widget, prepared.render_area);
}

pub(super) fn render_rewind_transcript(
    app: &App,
    state: &RewindState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::RewindTranscriptPane);
    let prepared = prepare_transcript_frame(app, ctx, config, area);
    let mut caches = app.markdown_caches().borrow_mut();
    let (raw_lines, selected_raw_range, raw_spans) = build_transcript_lines(
        app.entries(),
        0,
        Some(state.selected_turn),
        prepared.ctx,
        &mut caches,
    );
    let width = usize::from(prepared.ctx.inner_width);
    let (lines, raw_to_wrapped) = wrap_lines_with_offsets(&raw_lines, width);
    let selected_wrapped_start = selected_raw_range.map(|range| raw_to_wrapped[range.start]);

    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(prepared.inner_height);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);

    if state.needs_scroll_to_selected.get() {
        if let Some(target_y) = selected_wrapped_start {
            let desired_start = target_y.saturating_sub(2).min(max_scroll);
            let desired_scroll = max_scroll.saturating_sub(desired_start);
            state
                .scroll
                .set(u16::try_from(desired_scroll).unwrap_or(u16::MAX));
        }
        state.needs_scroll_to_selected.set(false);
    }

    let clamped_scroll = state.scroll.get().min(max_scroll_u16);
    state.scroll.set(clamped_scroll);
    let start = max_scroll.saturating_sub(usize::from(clamped_scroll));
    let scroll_y = u16::try_from(start).unwrap_or(u16::MAX);

    record_visible_entry_hits(
        &raw_spans,
        &raw_to_wrapped,
        start,
        prepared.inner_height,
        prepared.content_rect,
        hits,
    );

    let mut widget = Paragraph::new(lines).scroll((scroll_y, 0));
    if let Some(block) = prepared.block {
        widget = widget.block(block);
    }
    frame.render_widget(widget, prepared.render_area);
}

/// Renders `entries` as styled transcript lines for a read-only preview surface.
pub(super) fn render_preview_entries(
    entries: &[TranscriptEntry],
    render: RenderCtx<'_>,
    config: &TuiConfig,
    inner_width: u16,
) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return Vec::new();
    }
    let ctx = TranscriptCtx {
        render: RenderCtx {
            width: inner_width,
            expanded: false,
            ..render
        },
        config,
        running_glyph: config.glyphs.tool_running_frame(0),
        inner_width,
        ascii: config.glyphs.is_ascii(),
    };
    let mut caches = Vec::new();
    let (lines, _, _) = build_transcript_lines(entries, 0, None, ctx, &mut caches);
    lines
}

fn build_transcript_lines(
    entries: &[TranscriptEntry],
    hidden_turns: usize,
    highlight_user_turn: Option<usize>,
    ctx: TranscriptCtx<'_>,
    markdown_caches: &mut Vec<MarkdownCache>,
) -> (Vec<Line<'static>>, Option<Range<usize>>, Vec<RawEntrySpan>) {
    if entries.is_empty() && hidden_turns == 0 {
        markdown_caches.clear();
        return (
            vec![Line::from(Span::styled(
                "Type a prompt below and press Enter to begin (/help for commands).",
                ctx.render.theme.chrome.muted,
            ))],
            None,
            Vec::new(),
        );
    }

    markdown_caches.resize_with(entries.len(), MarkdownCache::new);

    let mut lines = Vec::new();
    let mut selected_range = None;
    let mut raw_spans = Vec::new();
    let mut user_turn_idx = 0usize;
    push_hidden_turns_banner(&mut lines, hidden_turns, !entries.is_empty(), ctx);

    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            push_entry_separator(&mut lines, ctx);
        }

        match entry {
            TranscriptEntry::User(text) => {
                let is_selected = highlight_user_turn == Some(user_turn_idx);
                let start = lines.len();
                render_user_entry(&mut lines, text, is_selected, ctx);
                let raw_range = start..lines.len();
                if is_selected {
                    selected_range = Some(raw_range.clone());
                }
                if highlight_user_turn.is_some() {
                    raw_spans.push(RawEntrySpan {
                        raw_range,
                        target: HitTarget::RewindTurn(user_turn_idx),
                    });
                }
                user_turn_idx += 1;
            }
            TranscriptEntry::Thinking(text) => {
                let start = lines.len();
                render_thinking_entry(&mut lines, text, ctx);
                if text.trim_end().contains('\n') && lines.len() > start {
                    raw_spans.push(RawEntrySpan {
                        raw_range: start..lines.len(),
                        target: HitTarget::TranscriptToggleExpand,
                    });
                }
            }
            TranscriptEntry::Assistant(text) => {
                render_assistant_entry(&mut lines, text, &mut markdown_caches[idx], ctx);
            }
            TranscriptEntry::ToolCall {
                name,
                arguments,
                status,
                ..
            } => {
                let start = lines.len();
                render_tool_call(&mut lines, name, arguments, status, ctx);
                if lines.len() > start {
                    raw_spans.push(RawEntrySpan {
                        raw_range: start..lines.len(),
                        target: HitTarget::TranscriptToggleExpand,
                    });
                }
            }
            TranscriptEntry::System(text) => render_system_entry(&mut lines, text, ctx),
            TranscriptEntry::Markdown(text) => {
                render_markdown_entry(&mut lines, text, &mut markdown_caches[idx], ctx);
            }
            TranscriptEntry::Shell {
                command,
                output,
                exit_code,
                injected,
            } => render_shell_entry(&mut lines, command, output, *exit_code, *injected, ctx),
        }
    }
    (lines, selected_range, raw_spans)
}

fn render_assistant_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    let first_prefix = match ctx.config.chrome.message_style {
        MessageStyle::Prefix => Some(("ox> ", ctx.render.theme.message.assistant_prefix)),
        MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => None,
    };
    out.extend(render_markdown_incremental_with_options(
        cache,
        text,
        first_prefix,
        ctx.render.theme,
        Some(ctx.inner_width),
        ctx.ascii,
    ));
}

fn render_markdown_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) {
    out.extend(render_markdown_incremental_with_options(
        cache,
        text,
        None,
        ctx.render.theme,
        Some(ctx.inner_width),
        ctx.ascii,
    ));
}

fn push_entry_separator(lines: &mut Vec<Line<'static>>, ctx: TranscriptCtx<'_>) {
    if ctx.config.chrome.show_dividers {
        let rule_len = usize::from(ctx.inner_width).clamp(1, 80);
        let rule = if ctx.ascii { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule.repeat(rule_len),
            ctx.render.theme.chrome.border,
        )));
    }
    let gap_lines = match ctx.config.chrome.density {
        Density::Compact => 0,
        Density::Normal => 1,
        Density::Relaxed => 2,
    };
    for _ in 0..gap_lines {
        lines.push(Line::default());
    }
}

fn push_hidden_turns_banner(
    lines: &mut Vec<Line<'static>>,
    hidden_turns: usize,
    has_entries: bool,
    ctx: TranscriptCtx<'_>,
) {
    if hidden_turns == 0 {
        return;
    }
    let bar = if ctx.ascii { "--" } else { "──" };
    let label = if hidden_turns == 1 {
        format!("{bar} 1 earlier turn hidden {bar}")
    } else {
        format!("{bar} {hidden_turns} earlier turns hidden {bar}")
    };
    lines.push(Line::from(Span::styled(
        label,
        ctx.render.theme.chrome.muted,
    )));
    if has_entries {
        lines.push(Line::default());
    }
}

fn render_user_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    selected: bool,
    ctx: TranscriptCtx<'_>,
) {
    let theme = ctx.render.theme;
    let (prefix_style, body_style) = if selected {
        (theme.overlay.selected, theme.overlay.selected)
    } else {
        (theme.message.user_prefix, theme.message.user_body)
    };
    let wrap_style = LineWrapStyle {
        prefix: prefix_style,
        body: body_style,
        width: ctx.inner_width,
    };
    match ctx.config.chrome.message_style {
        MessageStyle::AccentBar => {
            push_gutter_lines(out, &ctx.config.glyphs.accent_bar, text, wrap_style);
        }

        MessageStyle::Prompt => {
            let input_prompt = ctx.config.input.prompt.as_str();
            let continuation = " ".repeat(input_prompt.width());
            push_hanging_lines(out, input_prompt, &continuation, text, wrap_style);
        }

        MessageStyle::Prefix => {
            push_prefixed_lines(out, "you> ", text, wrap_style);
        }

        MessageStyle::Box => {
            let (top, side, bottom) = if ctx.ascii {
                ("+---", "| ", "+---")
            } else {
                ("╭───", "│ ", "╰───")
            };
            out.push(Line::from(Span::styled(top, prefix_style)));
            push_gutter_lines(out, side, text, wrap_style);
            out.push(Line::from(Span::styled(bottom, prefix_style)));
        }
    }
}

fn render_thinking_entry(out: &mut Vec<Line<'static>>, text: &str, ctx: TranscriptCtx<'_>) {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return;
    }

    let collapsed = if ctx.render.expanded {
        None
    } else {
        collapsed_thinking_preview(trimmed, &ctx.config.glyphs.tool_collapsed)
    };
    let rendered = collapsed.as_deref().unwrap_or(trimmed);

    let theme = ctx.render.theme;
    match ctx.config.chrome.message_style {
        MessageStyle::Prefix => {
            let wrap_style = LineWrapStyle {
                prefix: theme.message.thinking_prefix,
                body: theme.message.thinking_body,
                width: ctx.inner_width,
            };
            push_prefixed_lines(out, "thinking> ", rendered, wrap_style);
        }

        MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => {
            let wrap_style = LineWrapStyle {
                prefix: theme
                    .message
                    .thinking_prefix
                    .remove_modifier(Modifier::ITALIC),
                body: theme.message.thinking_body,
                width: ctx.inner_width,
            };
            push_gutter_lines(out, &ctx.config.glyphs.accent_bar, rendered, wrap_style);
        }
    }
}

fn collapsed_thinking_preview(trimmed: &str, collapsed_marker: &str) -> Option<String> {
    let mut lines = trimmed.split('\n');
    let first_raw = lines.next()?;
    let extra_lines = lines.count();
    if extra_lines == 0 {
        return None;
    }

    let first = first_raw.trim();
    let preview = if first.is_empty() {
        trimmed
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(|| "...".to_owned(), truncate_preview)
    } else {
        truncate_preview(first)
    };
    let noun = if extra_lines == 1 { "line" } else { "lines" };
    Some(format!(
        "{collapsed_marker} {preview} (+{extra_lines} {noun})"
    ))
}

fn render_tool_call(
    out: &mut Vec<Line<'static>>,
    name: &str,
    arguments: &str,
    status: &ToolCallStatus,
    ctx: TranscriptCtx<'_>,
) {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let (icon, header_style, body) = match status {
        ToolCallStatus::Running => (ctx.running_glyph, theme.tool.running, None),
        ToolCallStatus::Ok(output) => (
            glyphs.tool_ok.as_str(),
            theme.tool.ok,
            Some(ToolBody {
                label: "out",
                text: output.as_str(),
                body_style: theme.tool.body,
                summary_style: theme.chrome.muted,
            }),
        ),
        ToolCallStatus::Error(err) => (
            glyphs.tool_error.as_str(),
            theme.tool.error,
            Some(ToolBody {
                label: "err",
                text: err.as_str(),
                body_style: theme.tool.error,
                summary_style: theme.tool.error,
            }),
        ),
    };
    let header = format!("{marker} {icon} {name}");

    match ctx.config.chrome.tool_style {
        ToolStyle::Compact => {
            render_tool_call_compact(out, &header, header_style, arguments, body, ctx);
        }
        ToolStyle::Card => {
            render_tool_call_card(out, &header, header_style, arguments, body, ctx);
        }
    }
}

fn render_tool_call_compact(
    out: &mut Vec<Line<'static>>,
    header: &str,
    header_style: Style,
    arguments: &str,
    body: Option<ToolBody<'_>>,
    ctx: TranscriptCtx<'_>,
) {
    if let Some(body) = body
        && !ctx.render.expanded
    {
        let summary = first_line_preview(body.text);
        out.push(Line::from(vec![
            Span::styled(header.to_owned(), header_style),
            Span::styled(format!("  {summary}"), body.summary_style),
        ]));
        return;
    }

    out.push(Line::from(Span::styled(header.to_owned(), header_style)));
    if ctx.render.expanded {
        let prefix = if ctx.ascii { "  | " } else { "  │ " };
        let body_style = ctx.render.theme.tool.body;
        if !arguments.is_empty() {
            push_tool_body(out, prefix, body_style, "args", arguments, body_style);
        }
        if let Some(body) = body {
            push_tool_body(
                out,
                prefix,
                body.body_style,
                body.label,
                body.text,
                body.body_style,
            );
        }
    }
}

fn render_tool_call_card(
    out: &mut Vec<Line<'static>>,
    header: &str,
    header_style: Style,
    arguments: &str,
    body: Option<ToolBody<'_>>,
    ctx: TranscriptCtx<'_>,
) {
    let border_style = ctx.render.theme.chrome.border;
    let (top, side, bottom) = if ctx.ascii {
        ("+- ", "| ", "+---")
    } else {
        ("╭─ ", "│ ", "╰───")
    };
    out.push(Line::from(vec![
        Span::styled(top, border_style),
        Span::styled(header.to_owned(), header_style),
    ]));
    if ctx.render.expanded {
        if !arguments.is_empty() {
            push_tool_body(
                out,
                side,
                border_style,
                "args",
                arguments,
                ctx.render.theme.tool.body,
            );
        }
        if let Some(body) = body {
            push_tool_body(
                out,
                side,
                border_style,
                body.label,
                body.text,
                body.body_style,
            );
        }
    } else if let Some(body) = body {
        let summary = first_line_preview(body.text);
        out.push(Line::from(vec![
            Span::styled(side, border_style),
            Span::styled(summary, body.summary_style),
        ]));
    }
    out.push(Line::from(Span::styled(bottom, border_style)));
}

fn render_system_entry(out: &mut Vec<Line<'static>>, text: &str, ctx: TranscriptCtx<'_>) {
    let prefix = match ctx.config.chrome.message_style {
        MessageStyle::Prefix => "[system] ",
        MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => {
            if ctx.ascii {
                "* "
            } else {
                "· "
            }
        }
    };
    let style = ctx.render.theme.message.system;
    let wrap_style = LineWrapStyle {
        prefix: style,
        body: style,
        width: ctx.inner_width,
    };
    push_prefixed_lines(out, prefix, text, wrap_style);
}

fn render_shell_entry(
    out: &mut Vec<Line<'static>>,
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    injected: bool,
    ctx: TranscriptCtx<'_>,
) {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let ok = exit_code == Some(0);
    let icon = if ok {
        &glyphs.tool_ok
    } else {
        &glyphs.tool_error
    };
    let status_style = if ok { theme.tool.ok } else { theme.tool.error };
    let mode_tag = if injected { "[shell]" } else { "[shell:local]" };
    let exit_label = exit_code.map_or_else(|| "err".to_owned(), |c| format!("exit {c}"));

    out.push(Line::from(vec![
        Span::styled(format!("{icon} "), status_style),
        Span::styled(format!("{mode_tag} "), theme.chrome.muted),
        Span::styled(format!("!{command}"), theme.tool.body),
        Span::styled(format!(" ({exit_label})"), theme.chrome.muted),
    ]));

    if !output.is_empty() {
        for line in output.lines() {
            out.push(Line::from(vec![
                Span::styled("  ", theme.chrome.muted),
                Span::styled(line.to_owned(), theme.tool.body),
            ]));
        }
    }
}

fn push_tool_body(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
    label: &str,
    text: &str,
    body_style: Style,
) {
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or_default();
    out.push(Line::from(vec![
        Span::styled(prefix.to_owned(), prefix_style),
        Span::styled(format!("{label}: {first}"), body_style),
    ]));
    for rest in lines {
        out.push(Line::from(vec![
            Span::styled(prefix.to_owned(), prefix_style),
            Span::styled(rest.to_owned(), body_style),
        ]));
    }
}

fn push_gutter_lines(out: &mut Vec<Line<'static>>, gutter: &str, text: &str, style: LineWrapStyle) {
    let options = WrapOptions::new(usize::from(style.width))
        .initial_indent(vec![Span::styled(gutter, style.prefix)])
        .subsequent_indent(vec![Span::styled(gutter, style.prefix)]);
    for raw_line in text.split('\n') {
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, style.body)),
            &options,
        ));
    }
}

fn push_hanging_lines(
    out: &mut Vec<Line<'static>>,
    first_prefix: &str,
    continuation_prefix: &str,
    text: &str,
    style: LineWrapStyle,
) {
    let width = usize::from(style.width);
    let first_options = WrapOptions::new(width)
        .initial_indent(vec![Span::styled(first_prefix, style.prefix)])
        .subsequent_indent(vec![Span::styled(continuation_prefix, style.prefix)]);
    let rest_options = WrapOptions::new(width)
        .initial_indent(vec![Span::styled(continuation_prefix, style.prefix)])
        .subsequent_indent(vec![Span::styled(continuation_prefix, style.prefix)]);

    for (idx, raw_line) in text.split('\n').enumerate() {
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, style.body)),
            options,
        ));
    }
}

fn push_prefixed_lines(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    text: &str,
    style: LineWrapStyle,
) {
    let width = usize::from(style.width);
    let first_options =
        WrapOptions::new(width).initial_indent(vec![Span::styled(prefix, style.prefix)]);
    let rest_options = WrapOptions::new(width);

    for (idx, raw_line) in text.split('\n').enumerate() {
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, style.body)),
            options,
        ));
    }
}

fn truncate_preview(line: &str) -> String {
    let mut chars = line.chars();
    let preview: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

fn first_line_preview(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        return "ok".to_owned();
    }
    truncate_preview(line)
}
