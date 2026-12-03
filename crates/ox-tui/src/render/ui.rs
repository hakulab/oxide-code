//! Pure Ratatui rendering for [`App`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use crate::app::{App, SubagentState, SubagentStatus, ToolCallStatus, TranscriptEntry};
use crate::input::overlay::Overlay;
use crate::render::markdown::{MarkdownCache, render_markdown_incremental_with_options};
use crate::render::statusline::render_statusline;
use crate::render::wrapping::{WrapOptions, wrap_line, wrap_lines, wrap_raw_line_ranges};
use crate::style::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig, TuiGlyphsConfig,
    TuiInputConfig,
};
use crate::style::theme::RenderCtx;

/// Pure 7-bit ASCII border set used when the active TUI glyph preset is ASCII.
const ASCII_BORDER_SET: symbols::border::Set = symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;
/// Default keybinding hint items when the `hints` layout slot is enabled.
const HINT_ITEMS: &[&str] = &[
    "Enter send",
    "Shift+Enter newline",
    "Ctrl+O expand",
    "/help",
    "Ctrl+C quit",
];

/// Resolved vertical slot entry, including optional inline overlay and subagent strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    Overlay,
    SubagentStrip,
}

/// Renders the configured TUI layout slots and optional inline overlay into `frame`.
pub fn render(app: &App, frame: &mut Frame) {
    let ctx = RenderCtx {
        width: frame.area().width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let config = app.tui_config();
    let ascii = config.glyphs.is_ascii();
    let input_height = compute_input_height(app.input(), &config.input, frame.area().width);

    let (slots, constraints) = build_layout_plan(
        config,
        app.overlay(),
        !app.subagents().is_empty(),
        input_height,
    );
    let areas = Layout::vertical(constraints).split(frame.area());

    for (slot, area) in slots.into_iter().zip(areas.iter().copied()) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                render_header(app, ctx, config, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                render_transcript(app, ctx, config, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Input) => {
                render_input(app, ctx, &config.input, ascii, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline(app, ctx, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Hints) => {
                render_hints(ctx, config, frame, area);
            }

            ResolvedSlot::Overlay => {
                if let Some(overlay) = app.overlay() {
                    render_overlay(overlay, ctx, ascii, frame, area);
                }
            }

            ResolvedSlot::SubagentStrip => {
                render_subagent_strip(app.subagents(), ctx, config, frame, area);
            }
        }
    }
}

fn build_layout_plan(
    config: &TuiConfig,
    overlay: Option<&Overlay>,
    has_subagents: bool,
    input_height: u16,
) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let extra = usize::from(overlay.is_some()) + usize::from(has_subagents);
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut overlay_inserted = overlay.is_none();
    let mut subagent_inserted = !has_subagents;

    for &slot in &config.layout.slots {
        if slot == LayoutSlot::Input {
            if !overlay_inserted {
                slots.push(ResolvedSlot::Overlay);
                overlay_inserted = true;
            }
            if !subagent_inserted {
                slots.push(ResolvedSlot::SubagentStrip);
                subagent_inserted = true;
            }
        }
        slots.push(ResolvedSlot::Configured(slot));
    }

    if !overlay_inserted {
        slots.push(ResolvedSlot::Overlay);
    }
    if !subagent_inserted {
        slots.push(ResolvedSlot::SubagentStrip);
    }

    let overlay_h = overlay.map_or(0, overlay_height);
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => Constraint::Min(3),
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(input_height),
            ResolvedSlot::Configured(
                LayoutSlot::Header | LayoutSlot::Statusline | LayoutSlot::Hints,
            )
            | ResolvedSlot::SubagentStrip => Constraint::Length(1),
            ResolvedSlot::Overlay => Constraint::Length(overlay_h),
        })
        .collect();

    (slots, constraints)
}

fn input_content_width(cfg: &TuiInputConfig, area_width: u16) -> usize {
    let inner_width = match cfg.border {
        InputBorderStyle::Rounded | InputBorderStyle::Plain => area_width.saturating_sub(2),
        InputBorderStyle::TopBottom | InputBorderStyle::None => area_width,
    };
    let pad = cfg.padding_x.min(inner_width / 2);
    usize::from(inner_width.saturating_sub(pad.saturating_mul(2)))
}

fn compute_input_height(input: &str, cfg: &TuiInputConfig, area_width: u16) -> u16 {
    let min_rows = cfg.min_height.max(1);
    let max_rows = cfg.max_height.max(min_rows);
    let content_width = input_content_width(cfg, area_width);
    let prompt_pad = " ".repeat(cfg.prompt.width());
    let visual_lines: usize = input
        .split('\n')
        .enumerate()
        .map(|(idx, line)| {
            let line_prefix = if idx == 0 {
                cfg.prompt.as_str()
            } else {
                prompt_pad.as_str()
            };
            let prefixed = format!("{line_prefix}{line}");
            wrap_raw_line_ranges(&prefixed, content_width).len()
        })
        .sum();
    let content_lines = u16::try_from(visual_lines)
        .unwrap_or(max_rows)
        .clamp(min_rows, max_rows);
    let border_rows = match cfg.border {
        InputBorderStyle::TopBottom | InputBorderStyle::Rounded | InputBorderStyle::Plain => 2,
        InputBorderStyle::None => 0,
    };
    content_lines.saturating_add(border_rows)
}

fn inset_horizontal(area: Rect, padding_x: u16) -> Rect {
    let pad = padding_x.min(area.width / 2);
    Rect {
        x: area.x.saturating_add(pad),
        y: area.y,
        width: area.width.saturating_sub(pad.saturating_mul(2)),
        height: area.height,
    }
}

fn render_header(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let sep = &config.glyphs.status_separator;
    let mut spans = vec![
        Span::styled("ox", ctx.theme.overlay.title),
        Span::styled(sep.clone(), ctx.theme.chrome.muted),
        Span::styled(app.model_display_name().to_owned(), ctx.theme.chrome.muted),
    ];
    if let Some(cwd) = app.cwd() {
        spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
        spans.push(Span::styled(cwd.to_owned(), ctx.theme.chrome.muted));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn render_hints(ctx: RenderCtx<'_>, config: &TuiConfig, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let hints = HINT_ITEMS.join(&config.glyphs.status_separator);
    let widget = Paragraph::new(Line::from(Span::styled(hints, ctx.theme.chrome.muted)));
    frame.render_widget(widget, inner);
}

fn render_subagent_strip(
    subagents: &[SubagentStatus],
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let sep = &config.glyphs.status_separator;
    let running_glyph = &config.glyphs.tool_running;
    let mut spans = Vec::new();

    for (idx, subagent) in subagents.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
        }
        match &subagent.state {
            SubagentState::Running(task) => {
                spans.push(Span::styled(
                    format!("{running_glyph} "),
                    ctx.theme.tool.running,
                ));
                spans.push(Span::styled(subagent.role.clone(), ctx.theme.overlay.title));
                if !task.is_empty() {
                    spans.push(Span::styled(format!(": {task}"), ctx.theme.chrome.muted));
                }
            }

            SubagentState::Waiting => {
                spans.push(Span::styled(subagent.role.clone(), ctx.theme.chrome.muted));
                spans.push(Span::styled(
                    " (waiting)".to_owned(),
                    ctx.theme.chrome.muted,
                ));
            }
        }
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn render_transcript(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let ascii = config.glyphs.is_ascii();
    let (render_area, block) = if config.chrome.transcript_border {
        let mut block = Block::bordered().border_style(ctx.theme.chrome.border);
        if ascii {
            block = block.border_set(ASCII_BORDER_SET);
        }
        (area, Some(block))
    } else {
        (inset_horizontal(area, config.layout.padding_x), None)
    };

    let (inner_width, inner_height) = if config.chrome.transcript_border {
        (
            render_area.width.saturating_sub(2),
            usize::from(render_area.height.saturating_sub(2)),
        )
    } else {
        (render_area.width, usize::from(render_area.height))
    };

    let mut caches = app.markdown_caches().borrow_mut();
    let raw_lines = build_transcript_lines(
        app.visible_entries(),
        app.hidden_turns(),
        ctx,
        config,
        inner_width,
        &mut caches,
    );
    let lines = wrap_lines(&raw_lines, usize::from(inner_width));

    let total_lines = lines.len();
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_offset = usize::from(app.scroll()).min(max_scroll);
    let start = max_scroll.saturating_sub(scroll_offset);
    let scroll_y = u16::try_from(start).unwrap_or(u16::MAX);

    let mut widget = Paragraph::new(lines).scroll((scroll_y, 0));
    if let Some(block) = block {
        widget = widget.block(block);
    }
    frame.render_widget(widget, render_area);
}

fn build_transcript_lines(
    entries: &[TranscriptEntry],
    hidden_turns: usize,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    inner_width: u16,
    markdown_caches: &mut Vec<MarkdownCache>,
) -> Vec<Line<'static>> {
    if entries.is_empty() && hidden_turns == 0 {
        markdown_caches.clear();
        return vec![Line::from(Span::styled(
            "Type a prompt below and press Enter to begin (/help for commands).",
            ctx.theme.chrome.muted,
        ))];
    }

    markdown_caches.resize_with(entries.len(), MarkdownCache::new);

    let ascii = config.glyphs.is_ascii();
    let mut lines = Vec::new();
    push_hidden_turns_banner(&mut lines, hidden_turns, !entries.is_empty(), ctx, ascii);

    let gap_lines = match config.chrome.density {
        Density::Compact => 0,
        Density::Normal => 1,
        Density::Relaxed => 2,
    };

    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            if config.chrome.show_dividers {
                let rule_len = usize::from(inner_width).clamp(1, 80);
                let rule = if ascii { "-" } else { "─" };
                lines.push(Line::from(Span::styled(
                    rule.repeat(rule_len),
                    ctx.theme.chrome.border,
                )));
            }
            for _ in 0..gap_lines {
                lines.push(Line::default());
            }
        }

        match entry {
            TranscriptEntry::User(text) => render_user_entry(
                &mut lines,
                text,
                ctx,
                config.chrome.message_style,
                &config.glyphs,
                &config.input.prompt,
                inner_width,
            ),

            TranscriptEntry::Thinking(text) => render_thinking_entry(
                &mut lines,
                text,
                ctx,
                config.chrome.message_style,
                &config.glyphs,
                inner_width,
            ),

            TranscriptEntry::Assistant(text) => {
                let first_prefix = match config.chrome.message_style {
                    MessageStyle::Prefix => Some(("ox> ", ctx.theme.message.assistant_prefix)),
                    MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => None,
                };
                lines.extend(render_markdown_incremental_with_options(
                    &mut markdown_caches[idx],
                    text,
                    first_prefix,
                    ctx.theme,
                    Some(inner_width),
                    ascii,
                ));
            }

            TranscriptEntry::ToolCall {
                name,
                arguments,
                status,
                ..
            } => render_tool_call(
                &mut lines,
                name,
                arguments,
                status,
                ctx,
                config.chrome.tool_style,
                &config.glyphs,
            ),

            TranscriptEntry::System(text) => render_system_entry(
                &mut lines,
                text,
                ctx,
                config.chrome.message_style,
                ascii,
                inner_width,
            ),

            TranscriptEntry::Markdown(text) => {
                lines.extend(render_markdown_incremental_with_options(
                    &mut markdown_caches[idx],
                    text,
                    None,
                    ctx.theme,
                    Some(inner_width),
                    ascii,
                ));
            }
        }
    }
    lines
}

fn render_system_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: RenderCtx<'_>,
    style: MessageStyle,
    ascii: bool,
    inner_width: u16,
) {
    let prefix = match style {
        MessageStyle::Prefix => "[system] ",
        MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => {
            if ascii {
                "* "
            } else {
                "· "
            }
        }
    };
    push_prefixed_lines(
        out,
        prefix,
        text,
        ctx.theme.message.system,
        ctx.theme.message.system,
        inner_width,
    );
}

fn push_hidden_turns_banner(
    lines: &mut Vec<Line<'static>>,
    hidden_turns: usize,
    has_entries: bool,
    ctx: RenderCtx<'_>,
    ascii: bool,
) {
    if hidden_turns == 0 {
        return;
    }
    let bar = if ascii { "--" } else { "──" };
    let label = if hidden_turns == 1 {
        format!("{bar} 1 earlier turn hidden {bar}")
    } else {
        format!("{bar} {hidden_turns} earlier turns hidden {bar}")
    };
    lines.push(Line::from(Span::styled(label, ctx.theme.chrome.muted)));
    if has_entries {
        lines.push(Line::default());
    }
}

fn render_user_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: RenderCtx<'_>,
    style: MessageStyle,
    glyphs: &TuiGlyphsConfig,
    input_prompt: &str,
    inner_width: u16,
) {
    match style {
        MessageStyle::AccentBar => {
            push_gutter_lines(
                out,
                &glyphs.accent_bar,
                text,
                ctx.theme.message.user_prefix,
                ctx.theme.message.user_body,
                inner_width,
            );
        }

        MessageStyle::Prompt => {
            let continuation = " ".repeat(input_prompt.width());
            push_hanging_lines(
                out,
                input_prompt,
                &continuation,
                text,
                ctx.theme.message.user_prefix,
                ctx.theme.message.user_body,
                inner_width,
            );
        }

        MessageStyle::Prefix => {
            push_prefixed_lines(
                out,
                "you> ",
                text,
                ctx.theme.message.user_prefix,
                ctx.theme.message.user_body,
                inner_width,
            );
        }

        MessageStyle::Box => {
            let (top, side, bottom) = if glyphs.is_ascii() {
                ("+---", "| ", "+---")
            } else {
                ("╭───", "│ ", "╰───")
            };
            out.push(Line::from(Span::styled(top, ctx.theme.message.user_prefix)));
            push_gutter_lines(
                out,
                side,
                text,
                ctx.theme.message.user_prefix,
                ctx.theme.message.user_body,
                inner_width,
            );
            out.push(Line::from(Span::styled(
                bottom,
                ctx.theme.message.user_prefix,
            )));
        }
    }
}

fn render_thinking_entry(
    out: &mut Vec<Line<'static>>,
    text: &str,
    ctx: RenderCtx<'_>,
    style: MessageStyle,
    glyphs: &TuiGlyphsConfig,
    inner_width: u16,
) {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return;
    }

    match style {
        MessageStyle::Prefix => {
            push_prefixed_lines(
                out,
                "thinking> ",
                trimmed,
                ctx.theme.message.thinking_prefix,
                ctx.theme.message.thinking_body,
                inner_width,
            );
        }

        MessageStyle::AccentBar | MessageStyle::Prompt | MessageStyle::Box => {
            push_gutter_lines(
                out,
                &glyphs.accent_bar,
                trimmed,
                ctx.theme
                    .message
                    .thinking_prefix
                    .remove_modifier(Modifier::ITALIC),
                ctx.theme.message.thinking_body,
                inner_width,
            );
        }
    }
}

fn render_tool_call(
    out: &mut Vec<Line<'static>>,
    name: &str,
    arguments: &str,
    status: &ToolCallStatus,
    ctx: RenderCtx<'_>,
    tool_style: ToolStyle,
    glyphs: &TuiGlyphsConfig,
) {
    let marker = if ctx.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let (icon, header_style, body) = match status {
        ToolCallStatus::Running => (glyphs.tool_running.as_str(), ctx.theme.tool.running, None),
        ToolCallStatus::Ok(output) => (
            glyphs.tool_ok.as_str(),
            ctx.theme.tool.ok,
            Some((
                "out",
                output.as_str(),
                ctx.theme.tool.body,
                ctx.theme.chrome.muted,
            )),
        ),
        ToolCallStatus::Error(err) => (
            glyphs.tool_error.as_str(),
            ctx.theme.tool.error,
            Some((
                "err",
                err.as_str(),
                ctx.theme.tool.error,
                ctx.theme.tool.error,
            )),
        ),
    };
    let ascii = glyphs.is_ascii();
    let header = format!("{marker} {icon} {name}");

    match tool_style {
        ToolStyle::Compact => {
            if let Some((_, text, _, summary_style)) = body
                && !ctx.expanded
            {
                let summary = first_line_preview(text);
                out.push(Line::from(vec![
                    Span::styled(header, header_style),
                    Span::styled(format!("  {summary}"), summary_style),
                ]));
                return;
            }
            out.push(Line::from(Span::styled(header, header_style)));
            if ctx.expanded {
                let prefix = if ascii { "  | " } else { "  │ " };
                if !arguments.is_empty() {
                    push_tool_body(
                        out,
                        prefix,
                        ctx.theme.tool.body,
                        "args",
                        arguments,
                        ctx.theme.tool.body,
                    );
                }
                if let Some((label, text, body_style, _)) = body {
                    push_tool_body(out, prefix, body_style, label, text, body_style);
                }
            }
        }

        ToolStyle::Card => {
            let (top, side, bottom) = if ascii {
                ("+- ", "| ", "+---")
            } else {
                ("╭─ ", "│ ", "╰───")
            };
            out.push(Line::from(vec![
                Span::styled(top, ctx.theme.chrome.border),
                Span::styled(header, header_style),
            ]));
            if ctx.expanded {
                if !arguments.is_empty() {
                    push_tool_body(
                        out,
                        side,
                        ctx.theme.chrome.border,
                        "args",
                        arguments,
                        ctx.theme.tool.body,
                    );
                }
                if let Some((label, text, body_style, _)) = body {
                    push_tool_body(out, side, ctx.theme.chrome.border, label, text, body_style);
                }
            } else if let Some((_, text, _, summary_style)) = body {
                let summary = first_line_preview(text);
                out.push(Line::from(vec![
                    Span::styled(side, ctx.theme.chrome.border),
                    Span::styled(summary, summary_style),
                ]));
            }
            out.push(Line::from(Span::styled(bottom, ctx.theme.chrome.border)));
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

fn push_gutter_lines(
    out: &mut Vec<Line<'static>>,
    gutter: &str,
    text: &str,
    gutter_style: Style,
    body_style: Style,
    inner_width: u16,
) {
    let options = WrapOptions::new(usize::from(inner_width))
        .initial_indent(vec![Span::styled(gutter, gutter_style)])
        .subsequent_indent(vec![Span::styled(gutter, gutter_style)]);
    for raw_line in text.split('\n') {
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, body_style)),
            &options,
        ));
    }
}

fn push_hanging_lines(
    out: &mut Vec<Line<'static>>,
    first_prefix: &str,
    continuation_prefix: &str,
    text: &str,
    prefix_style: Style,
    body_style: Style,
    inner_width: u16,
) {
    let width = usize::from(inner_width);
    let first_options = WrapOptions::new(width)
        .initial_indent(vec![Span::styled(first_prefix, prefix_style)])
        .subsequent_indent(vec![Span::styled(continuation_prefix, prefix_style)]);
    let rest_options = WrapOptions::new(width)
        .initial_indent(vec![Span::styled(continuation_prefix, prefix_style)])
        .subsequent_indent(vec![Span::styled(continuation_prefix, prefix_style)]);

    for (idx, raw_line) in text.split('\n').enumerate() {
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, body_style)),
            options,
        ));
    }
}

fn push_prefixed_lines(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    text: &str,
    prefix_style: Style,
    body_style: Style,
    inner_width: u16,
) {
    let width = usize::from(inner_width);
    let first_options =
        WrapOptions::new(width).initial_indent(vec![Span::styled(prefix, prefix_style)]);
    let rest_options = WrapOptions::new(width);

    for (idx, raw_line) in text.split('\n').enumerate() {
        let options = if idx == 0 {
            &first_options
        } else {
            &rest_options
        };
        out.extend(wrap_line(
            &Line::from(Span::styled(raw_line, body_style)),
            options,
        ));
    }
}

fn first_line_preview(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        return "ok".to_owned();
    }
    let mut chars = line.chars();
    let preview: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

fn overlay_height(overlay: &Overlay) -> u16 {
    match overlay {
        Overlay::Select { .. } => {
            let count = u16::try_from(overlay.filtered_items().len())
                .unwrap_or(MAX_OVERLAY_ITEMS)
                .clamp(1, MAX_OVERLAY_ITEMS);
            // Borders (2) + filter line (1) + items
            count.saturating_add(3)
        }

        Overlay::Confirm { .. } => 4,

        Overlay::Input { .. } => 3,

        Overlay::Palette { .. } => {
            let count = u16::try_from(overlay.filtered_palette_entries().len())
                .unwrap_or(MAX_OVERLAY_ITEMS)
                .clamp(1, MAX_OVERLAY_ITEMS);
            // Borders (2) + search line (1) + entries
            count.saturating_add(3)
        }
    }
}

fn overlay_block<'a>(title: String, border_style: Style, ascii: bool) -> Block<'a> {
    let block = Block::bordered().title(title).border_style(border_style);
    if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else {
        block.border_type(BorderType::Rounded)
    }
}

fn render_overlay(
    overlay: &Overlay,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    match overlay {
        Overlay::Select {
            title,
            selected,
            filter,
            ..
        } => {
            let mut lines = vec![Line::from(Span::styled(
                format!("filter: {filter}"),
                ctx.theme.chrome.muted,
            ))];
            let items = overlay.filtered_items();
            if items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no matches)",
                    ctx.theme.chrome.muted,
                )));
            } else {
                let max_visible = usize::from(MAX_OVERLAY_ITEMS);
                let clamped_selected = (*selected).min(items.len().saturating_sub(1));
                let window_start = if clamped_selected >= max_visible {
                    clamped_selected + 1 - max_visible
                } else {
                    0
                };
                for (idx, item) in items
                    .iter()
                    .enumerate()
                    .skip(window_start)
                    .take(max_visible)
                {
                    let is_selected = idx == clamped_selected;
                    let prefix = if is_selected { "> " } else { "  " };
                    let style = if is_selected {
                        ctx.theme.overlay.selected
                    } else {
                        ctx.theme.overlay.item
                    };
                    lines.push(Line::from(Span::styled(format!("{prefix}{item}"), style)));
                }
            }
            let widget = Paragraph::new(lines).block(overlay_block(
                format!(" {title} (Enter select, Esc cancel) "),
                ctx.theme.chrome.border_focused,
                ascii,
            ));
            frame.render_widget(widget, area);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
        } => {
            let yes_style = if *selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            let no_style = if *selected {
                ctx.theme.overlay.item
            } else {
                ctx.theme.overlay.selected
            };
            let lines = vec![
                Line::from(Span::styled(message.clone(), ctx.theme.overlay.title)),
                Line::from(vec![
                    Span::styled(" [Yes] ", yes_style),
                    Span::raw("  "),
                    Span::styled(" [No] ", no_style),
                ]),
            ];
            let widget = Paragraph::new(lines).block(overlay_block(
                format!(" {title} (y/n, Esc cancel) "),
                ctx.theme.chrome.border_focused,
                ascii,
            ));
            frame.render_widget(widget, area);
        }

        Overlay::Input { title, value, .. } => {
            let widget = Paragraph::new(value.as_str()).block(overlay_block(
                format!(" {title} (Enter confirm, Esc cancel) "),
                ctx.theme.chrome.border_focused,
                ascii,
            ));
            frame.render_widget(widget, area);
        }

        Overlay::Palette {
            title,
            selected,
            query,
            ..
        } => {
            let entries = overlay.filtered_palette_entries();
            let view = PaletteView::new(title, *selected, query, &entries);
            render_palette_overlay(view, ctx, ascii, frame, area);
        }
    }
}

#[derive(Clone, Copy)]
struct PaletteView<'a> {
    title: &'a str,
    selected: usize,
    query: &'a str,
    entries: &'a [&'a crate::input::overlay::PaletteEntry],
}

impl<'a> PaletteView<'a> {
    const fn new(
        title: &'a str,
        selected: usize,
        query: &'a str,
        entries: &'a [&'a crate::input::overlay::PaletteEntry],
    ) -> Self {
        Self {
            title,
            selected,
            query,
            entries,
        }
    }
}

fn render_palette_overlay(
    palette: PaletteView<'_>,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let mut lines = vec![Line::from(Span::styled(
        format!("search: {}", palette.query),
        ctx.theme.chrome.muted,
    ))];
    if palette.entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no matching commands)",
            ctx.theme.chrome.muted,
        )));
    } else {
        let max_visible = usize::from(MAX_OVERLAY_ITEMS);
        let clamped_selected = palette
            .selected
            .min(palette.entries.len().saturating_sub(1));
        let window_start = if clamped_selected >= max_visible {
            clamped_selected + 1 - max_visible
        } else {
            0
        };
        for (idx, entry) in palette
            .entries
            .iter()
            .enumerate()
            .skip(window_start)
            .take(max_visible)
        {
            let is_selected = idx == clamped_selected;
            let prefix = if is_selected { "> " } else { "  " };
            let name_style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            let detail_style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            let mut spans = vec![
                Span::styled(format!("{prefix}{}", entry.name), name_style),
                Span::styled(format!("  {}", entry.description), detail_style),
            ];
            if let Some(shortcut) = &entry.shortcut {
                spans.push(Span::styled(format!("  [{shortcut}]"), detail_style));
            }
            lines.push(Line::from(spans));
        }
    }
    let widget = Paragraph::new(lines).block(overlay_block(
        format!(" {} (Enter run, Esc cancel) ", palette.title),
        ctx.theme.chrome.border_focused,
        ascii,
    ));
    frame.render_widget(widget, area);
}

fn render_input_border(
    border: InputBorderStyle,
    border_style: Style,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) -> Rect {
    let block = match border {
        InputBorderStyle::TopBottom => Block::default()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(border_style),
        InputBorderStyle::Rounded => Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style),
        InputBorderStyle::Plain => Block::bordered().border_style(border_style),
        InputBorderStyle::None => return area,
    };
    let block = if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else {
        block
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn render_input(
    app: &App,
    ctx: RenderCtx<'_>,
    cfg: &TuiInputConfig,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let focused = app.overlay().is_none() && !app.is_busy();
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };

    let inner = render_input_border(cfg.border, border_style, ascii, frame, area);

    let content_area = inset_horizontal(inner, cfg.padding_x);
    let prompt_style = if focused {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let prompt_width = u16::try_from(cfg.prompt.width()).unwrap_or(0);
    let continuation_pad = " ".repeat(usize::from(prompt_width));

    let raw_lines = if app.input().is_empty() {
        let placeholder = if app.is_busy() {
            "Working..."
        } else {
            cfg.placeholder.as_str()
        };
        vec![Line::from(vec![
            Span::styled(cfg.prompt.clone(), prompt_style),
            Span::styled(placeholder.to_owned(), ctx.theme.chrome.muted),
        ])]
    } else {
        app.input()
            .split('\n')
            .enumerate()
            .map(|(idx, line)| {
                let prefix = if idx == 0 {
                    Span::styled(cfg.prompt.clone(), prompt_style)
                } else {
                    Span::raw(continuation_pad.clone())
                };
                Line::from(vec![
                    prefix,
                    Span::styled(line.to_owned(), ctx.theme.message.user_body),
                ])
            })
            .collect()
    };

    let content_width = usize::from(content_area.width);
    let lines = wrap_lines(&raw_lines, content_width);
    frame.render_widget(Paragraph::new(lines), content_area);

    if focused && content_area.width > 0 && content_area.height > 0 {
        let input = app.input();
        let cursor = app.cursor().min(input.len());
        let mut cursor_row = 0usize;
        let mut cursor_col = usize::from(prompt_width);
        let mut line_byte_start = 0usize;

        for (idx, full_line) in input.split('\n').enumerate() {
            let line_prefix = if idx == 0 {
                cfg.prompt.as_str()
            } else {
                continuation_pad.as_str()
            };
            let prefixed = format!("{line_prefix}{full_line}");
            let ranges = wrap_raw_line_ranges(&prefixed, content_width);
            let line_byte_end = line_byte_start + full_line.len();
            if cursor <= line_byte_end {
                let target = line_prefix.len() + (cursor - line_byte_start);
                if let Some((row_offset, &(start, _))) = ranges
                    .iter()
                    .enumerate()
                    .find(|&(_, &(_, end))| target <= end)
                {
                    cursor_row += row_offset;
                    cursor_col = prefixed[start..target.max(start)].width();
                } else if let Some(&(start, _)) = ranges.last() {
                    cursor_row += ranges.len().saturating_sub(1);
                    cursor_col = prefixed[start..target.max(start)].width();
                }
                break;
            }
            cursor_row += ranges.len();
            line_byte_start = line_byte_end + 1;
        }
        let max_x = content_area
            .x
            .saturating_add(content_area.width.saturating_sub(1));
        let max_y = content_area
            .y
            .saturating_add(content_area.height.saturating_sub(1));
        let cursor_x = content_area
            .x
            .saturating_add(u16::try_from(cursor_col).unwrap_or(u16::MAX))
            .min(max_x);
        let cursor_y = content_area
            .y
            .saturating_add(u16::try_from(cursor_row).unwrap_or(u16::MAX))
            .min(max_y);
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Position;

    use crate::app::App;
    use crate::input::overlay::Overlay;
    use crate::style::config::{
        Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig,
    };

    use super::render;

    fn render_to_string(app: &App, width: u16, height: u16) -> String {
        let (screen, _) = render_with_cursor(app, width, height);
        screen
    }

    fn render_with_cursor(app: &App, width: u16, height: u16) -> (String, Position) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        terminal
            .draw(|frame| render(app, frame))
            .expect("draw frame");
        let cursor = terminal.get_cursor_position().expect("cursor position");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        (out, cursor)
    }

    #[test]
    fn render_shows_borderless_transcript_prompt_placeholder_and_status_bar() {
        let app = App::new("gemini-4-hydrogen");
        let (screen, cursor) = render_with_cursor(&app, 90, 12);

        assert!(!screen.contains(" Transcript "));
        assert!(!screen.contains(" Input ("));
        assert!(screen.contains("Type a prompt below"));
        assert!(screen.contains("❯ Ask anything... (/help)"));
        assert!(screen.contains("gemini-4-hydrogen"));
        assert!(screen.contains("Ctx: 0k"));
        assert!(!screen.contains("idle"));
        // padding_x (1) + prompt width (2) = x=3
        assert_eq!(cursor.x, 3);
    }

    #[test]
    fn render_displays_transcript_entries_collapsible_tools_and_markdown() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("check files\nline two".into());
        app.apply_agent_event(AgentEvent::ThinkingDelta("reading repo".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
        });

        let running_screen = render_to_string(&app, 90, 16);
        assert!(running_screen.contains("▸ ⋯ read"));
        assert!(running_screen.contains("Working..."));

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "first line\nsecond line".into(),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c2".into(),
            name: "bash".into(),
            content: "permission denied".into(),
            is_error: true,
        });
        app.apply_agent_event(AgentEvent::TextDelta("# Done\n- item `ok`".into()));
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 120,
            output_tokens: 45,
            ..Usage::default()
        }));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 2,
            messages: Vec::new(),
        });

        let compact_screen = render_to_string(&app, 90, 24);
        assert!(compact_screen.contains("▎ check files"));
        assert!(compact_screen.contains("▎ line two"));
        assert!(compact_screen.contains("▎ reading repo"));
        assert!(compact_screen.contains("▸ ✓ read  first line"));
        assert!(!compact_screen.contains("second line"));
        assert!(compact_screen.contains("▸ ✗ bash  permission denied"));
        assert!(compact_screen.contains("Done"));
        assert!(!compact_screen.contains("ox> Done"));
        assert!(compact_screen.contains("• item ok"));
        assert!(compact_screen.contains("· max turns (2) reached"));
        assert!(compact_screen.contains("Ctx: 0.1k"));

        // Toggle Ctrl+O to expand tool arguments and full output
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        let expanded_screen = render_to_string(&app, 90, 28);
        assert!(expanded_screen.contains("expanded"));
        assert!(expanded_screen.contains("▾ ✓ read"));
        assert!(expanded_screen.contains(r#"args: {"path":"Cargo.toml"}"#));
        assert!(expanded_screen.contains("second line"));
    }

    #[test]
    fn render_respects_configurable_slots_chrome_and_input_borders() {
        let mut cfg = TuiConfig::default();
        cfg.layout.slots = vec![
            LayoutSlot::Header,
            LayoutSlot::Transcript,
            LayoutSlot::Input,
            LayoutSlot::Statusline,
            LayoutSlot::Hints,
        ];
        cfg.input.border = InputBorderStyle::Rounded;
        cfg.input.prompt = "» ".to_owned();
        cfg.chrome.transcript_border = true;
        cfg.chrome.message_style = MessageStyle::Prefix;
        cfg.chrome.tool_style = ToolStyle::Card;
        cfg.chrome.density = Density::Compact;
        cfg.chrome.show_dividers = true;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("hello".into());
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::TextDelta("world".into()));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });

        let (screen, cursor) = render_with_cursor(&app, 90, 20);
        assert!(screen.contains("ox · gemini-4-hydrogen"));
        assert!(screen.contains("you> hello"));
        assert!(screen.contains("╭─ ▸ ✓ read"));
        assert!(screen.contains("ox> world"));
        assert!(screen.contains("Enter send"));
        // Rounded border (1) + padding_x (1) + prompt width (2) = x=4
        assert_eq!(cursor.x, 4);
    }

    #[test]
    fn render_displays_inline_overlays_between_transcript_and_input() {
        let mut app = App::new("gemini-4-hydrogen");
        app.open_overlay(Overlay::select(
            "Model",
            vec!["gemini-4-hydrogen".into(), "gpt-6.2".into()],
        ));
        let select_screen = render_to_string(&app, 90, 16);
        assert!(select_screen.contains("Model (Enter select, Esc cancel)"));
        assert!(select_screen.contains("> gemini-4-hydrogen"));

        app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
        let confirm_screen = render_to_string(&app, 90, 16);
        assert!(confirm_screen.contains("Discard history?"));
        assert!(confirm_screen.contains("[Yes]"));
        assert!(confirm_screen.contains("[No]"));

        app.open_overlay(Overlay::input("Tag"));
        let input_screen = render_to_string(&app, 90, 16);
        assert!(input_screen.contains("Tag (Enter confirm, Esc cancel)"));
    }

    #[test]
    fn render_select_overlay_slides_window_past_visible_limit() {
        let mut app = App::new("gemini-4-hydrogen");
        let items: Vec<String> = (0..10).map(|i| format!("option-{i}")).collect();
        app.open_overlay(Overlay::select("Pick", items));

        for _ in 0..7 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }

        let screen = render_to_string(&app, 90, 16);
        assert!(screen.contains("> option-7"));
        assert!(!screen.contains("option-0"));
    }

    #[test]
    fn render_reflects_input_and_scroll_offset() {
        let mut app = App::new("gemini-4-hydrogen");
        for i in 0..10 {
            app.submit_user_message(format!("msg-{i}"));
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            });
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));

        let bottom_screen = render_to_string(&app, 80, 10);
        assert!(bottom_screen.contains("msg-9"));
        assert!(bottom_screen.contains("hi"));

        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let top_screen = render_to_string(&app, 80, 10);
        assert!(top_screen.contains("msg-0"));
    }

    #[test]
    fn render_displays_hidden_turns_divider_after_clear_screen() {
        let mut app = App::new("gemini-4-hydrogen");
        for i in 1..=3 {
            app.submit_user_message(format!("turn-{i}"));
            app.apply_agent_event(AgentEvent::TextDelta(format!("reply-{i}")));
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            });
        }

        // Default keeps 2 turns, hiding 1 earlier turn.
        app.clear_screen(None);
        let one_hidden = render_to_string(&app, 80, 16);
        assert!(one_hidden.contains("── 1 earlier turn hidden ──"));
        assert!(!one_hidden.contains("turn-1"));
        assert!(one_hidden.contains("turn-2"));
        assert!(one_hidden.contains("turn-3"));

        // Keeping 1 turn hides 2 earlier turns (plural label).
        app.clear_screen(Some(1));
        let two_hidden = render_to_string(&app, 80, 16);
        assert!(two_hidden.contains("── 2 earlier turns hidden ──"));
        assert!(!two_hidden.contains("turn-2"));
        assert!(two_hidden.contains("turn-3"));

        // Keeping 0 turns still renders the divider instead of the empty placeholder.
        app.clear_screen(Some(0));
        let all_hidden = render_to_string(&app, 80, 16);
        assert!(all_hidden.contains("── 3 earlier turns hidden ──"));
        assert!(!all_hidden.contains("Type a prompt below"));
    }

    #[test]
    fn render_reuses_markdown_cache_and_scrolls_wrapped_lines() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("hi".into());
        app.apply_agent_event(AgentEvent::TextDelta(
            "First closed line\nSecond line with enough words to wrap onto multiple visual rows in a narrow viewport TAIL_MARKER".into(),
        ));

        let narrow = render_to_string(&app, 28, 10);
        assert!(
            narrow.contains("TAIL_MARKER"),
            "wrapped bottom line should stay visible when pinned to bottom: {narrow}"
        );
        assert!(
            app.markdown_caches()
                .borrow()
                .iter()
                .any(|cache| cache.cached_len() > 0),
            "assistant entry should populate incremental markdown cache"
        );
    }

    #[test]
    fn render_layout_slot_combinations() {
        let cases = [
            (
                "default slots render transcript, input, and bottom statusline",
                vec![
                    LayoutSlot::Transcript,
                    LayoutSlot::Input,
                    LayoutSlot::Statusline,
                ],
                None,
                false,
                false,
                false,
            ),
            (
                "header with cwd and hints render alongside default slots",
                vec![
                    LayoutSlot::Header,
                    LayoutSlot::Transcript,
                    LayoutSlot::Input,
                    LayoutSlot::Statusline,
                    LayoutSlot::Hints,
                ],
                Some("/home/u/src/app"),
                true,
                true,
                false,
            ),
            (
                "top statusline renders on first row",
                vec![
                    LayoutSlot::Statusline,
                    LayoutSlot::Transcript,
                    LayoutSlot::Input,
                ],
                None,
                false,
                false,
                true,
            ),
        ];

        for (name, slots, cwd, expect_header, expect_hints, expect_top_status) in cases {
            let mut cfg = TuiConfig::default();
            cfg.layout.slots = slots;

            let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
            if let Some(dir) = cwd {
                app = app.with_cwd(dir);
            }

            let screen = render_to_string(&app, 90, 14);
            let rows: Vec<&str> = screen.lines().collect();

            assert_eq!(
                screen.contains("ox · gemini-4-hydrogen · /home/u/src/app"),
                expect_header,
                "{name}"
            );
            assert_eq!(screen.contains("Enter send"), expect_hints, "{name}");
            if expect_top_status {
                assert!(rows[0].contains("gemini-4-hydrogen"), "{name}");
            } else {
                assert!(!rows[0].contains("Ctx: 0k"), "{name}");
            }
        }

        // Overlay still renders when the Input slot is omitted.
        let mut cfg = TuiConfig::default();
        cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Statusline];
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.open_overlay(Overlay::confirm("Quit", "Exit now?"));
        let screen = render_to_string(&app, 90, 14);
        assert!(screen.contains("Exit now?"));
    }

    #[test]
    fn render_input_border_styles_and_cursor_positioning() {
        let cases = [
            (
                "top_bottom",
                InputBorderStyle::TopBottom,
                "❯ ",
                1,
                '─',
                3,
                11,
            ),
            ("rounded", InputBorderStyle::Rounded, "» ", 2, '╭', 5, 11),
            ("plain", InputBorderStyle::Plain, "> ", 1, '┌', 4, 11),
            ("none", InputBorderStyle::None, "$ ", 2, ' ', 4, 12),
        ];

        for (name, border, prompt, padding_x, border_glyph, base_x, expected_y) in cases {
            let mut cfg = TuiConfig::default();
            cfg.input.border = border;
            cfg.input.prompt = prompt.to_owned();
            cfg.input.padding_x = padding_x;

            let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
            app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
            app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));

            let (screen, cursor) = render_with_cursor(&app, 60, 14);

            assert!(screen.contains(prompt), "{name}");
            assert!(screen.contains("bc"), "{name}");
            if border_glyph != ' ' {
                assert!(screen.contains(border_glyph), "{name}");
            }
            assert_eq!(cursor.x, base_x + 2, "{name}");
            assert_eq!(cursor.y, expected_y, "{name}");
        }
    }

    #[test]
    fn render_message_styles_cover_all_variants() {
        let cases = [
            (
                "accent_bar",
                MessageStyle::AccentBar,
                "▎ hello",
                "▎ plan",
                "reply",
                "· max turns (1) reached",
            ),
            (
                "prompt",
                MessageStyle::Prompt,
                "❯ hello",
                "▎ plan",
                "reply",
                "· max turns (1) reached",
            ),
            (
                "prefix",
                MessageStyle::Prefix,
                "you> hello",
                "thinking> plan",
                "ox> reply",
                "[system] max turns (1) reached",
            ),
            (
                "box",
                MessageStyle::Box,
                "╭───",
                "▎ plan",
                "reply",
                "· max turns (1) reached",
            ),
        ];

        for (name, style, expected_user, expected_thinking, expected_asst, expected_sys) in cases {
            let mut cfg = TuiConfig::default();
            cfg.chrome.message_style = style;

            let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
            app.submit_user_message("hello\nline two".into());
            app.apply_agent_event(AgentEvent::ThinkingDelta("plan".into()));
            app.apply_agent_event(AgentEvent::TextDelta("reply".into()));
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 1,
                messages: Vec::new(),
            });

            let screen = render_to_string(&app, 80, 22);

            assert!(screen.contains(expected_user), "{name}");
            assert!(screen.contains("line two"), "{name}");
            assert!(screen.contains(expected_thinking), "{name}");
            assert!(screen.contains(expected_asst), "{name}");
            assert!(screen.contains(expected_sys), "{name}");
        }
    }

    #[test]
    fn render_tool_styles_cover_compact_and_card_states() {
        let cases = [
            (
                "compact collapsed",
                ToolStyle::Compact,
                false,
                "▸ ⋯ scan",
                "▸ ✓ read  out1",
                "▸ ✗ bash  err1",
            ),
            (
                "compact expanded",
                ToolStyle::Compact,
                true,
                "▾ ⋯ scan",
                "  │ out: out1",
                "  │ err: err1",
            ),
            (
                "card collapsed",
                ToolStyle::Card,
                false,
                "╭─ ▸ ⋯ scan",
                "╭─ ▸ ✓ read",
                "╭─ ▸ ✗ bash",
            ),
            (
                "card expanded",
                ToolStyle::Card,
                true,
                "│ args: {\"k\":1}",
                "│ out: out1",
                "│ err: err1",
            ),
        ];

        for (name, tool_style, expanded, expect_running, expect_ok, expect_err) in cases {
            let mut cfg = TuiConfig::default();
            cfg.chrome.tool_style = tool_style;

            let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
            app.apply_agent_event(AgentEvent::ToolCallStart {
                id: "c1".into(),
                name: "scan".into(),
                arguments: serde_json::json!({"k": 1}),
            });
            app.apply_agent_event(AgentEvent::ToolCallStart {
                id: "c2".into(),
                name: "read".into(),
                arguments: serde_json::json!({"p": "a"}),
            });
            app.apply_agent_event(AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "read".into(),
                content: "out1\nout2".into(),
                is_error: false,
            });
            app.apply_agent_event(AgentEvent::ToolCallStart {
                id: "c3".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"cmd": "ls"}),
            });
            app.apply_agent_event(AgentEvent::ToolResult {
                call_id: "c3".into(),
                name: "bash".into(),
                content: "err1\nerr2".into(),
                is_error: true,
            });

            if expanded {
                app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
            }

            let screen = render_to_string(&app, 80, 32);

            assert!(screen.contains(expect_running), "{name}: {screen}");
            assert!(screen.contains(expect_ok), "{name}: {screen}");
            assert!(screen.contains(expect_err), "{name}: {screen}");
            if expanded {
                assert!(screen.contains("out2"), "{name}");
                assert!(screen.contains("err2"), "{name}");
            }
        }
    }

    #[test]
    fn render_density_and_dividers_control_entry_spacing() {
        let cases = [
            (
                "compact without dividers",
                Density::Compact,
                false,
                1,
                false,
            ),
            ("normal without dividers", Density::Normal, false, 2, false),
            (
                "relaxed without dividers",
                Density::Relaxed,
                false,
                3,
                false,
            ),
            ("normal with dividers", Density::Normal, true, 3, true),
        ];

        for (name, density, show_dividers, expected_row_delta, expect_divider) in cases {
            let mut cfg = TuiConfig::default();
            cfg.chrome.density = density;
            cfg.chrome.show_dividers = show_dividers;

            let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
            app.submit_user_message("first".into());
            app.apply_agent_event(AgentEvent::TextDelta("second".into()));
            app.apply_agent_event(AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            });

            let screen = render_to_string(&app, 60, 14);
            let rows: Vec<&str> = screen.lines().collect();
            let first_row = rows
                .iter()
                .position(|r| r.contains("first"))
                .expect("first row");
            let second_row = rows
                .iter()
                .position(|r| r.contains("second"))
                .expect("second row");

            assert_eq!(second_row - first_row, expected_row_delta, "{name}");
            assert_eq!(
                rows[first_row + 1].contains("────────"),
                expect_divider,
                "{name}"
            );
        }
    }

    #[test]
    fn render_trims_trailing_blank_lines_in_thinking_blocks() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("hi".into());
        app.apply_agent_event(AgentEvent::ThinkingDelta("step one\n\n  \n".into()));
        app.apply_agent_event(AgentEvent::TextDelta("done".into()));

        let screen = render_to_string(&app, 60, 14);
        let accent_rows: Vec<&str> = screen
            .lines()
            .filter(|row| row.trim_start().starts_with('▎'))
            .collect();
        // One row for user ("hi") and one for thinking ("step one"), without trailing empty rows.
        assert_eq!(accent_rows.len(), 2, "unexpected accent rows:\n{screen}");
        assert!(accent_rows[0].contains("hi"));
        assert!(accent_rows[1].contains("step one"));
    }

    #[test]
    fn render_preserves_accent_bar_on_wrapped_user_and_thinking_lines() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("alpha beta gamma delta epsilon zeta eta theta".into());
        app.apply_agent_event(AgentEvent::ThinkingDelta(
            "first second third fourth fifth sixth seventh".into(),
        ));

        // Narrow width (24 cols, padding_x=1 -> inner_width=22, content_width=20) forces wrapping.
        let screen = render_to_string(&app, 24, 16);
        let rows: Vec<&str> = screen.lines().collect();

        let alpha_idx = rows
            .iter()
            .position(|r| r.contains("alpha"))
            .expect("alpha row");
        let theta_idx = rows
            .iter()
            .position(|r| r.contains("theta"))
            .expect("theta row");
        assert!(theta_idx > alpha_idx, "user message should wrap:\n{screen}");
        for row in &rows[alpha_idx..=theta_idx] {
            assert!(
                row.trim_start().starts_with("▎ "),
                "wrapped user row lost accent bar: {row:?}\n{screen}"
            );
        }

        let first_idx = rows
            .iter()
            .position(|r| r.contains("first"))
            .expect("first row");
        let seventh_idx = rows
            .iter()
            .position(|r| r.contains("seventh"))
            .expect("seventh row");
        assert!(
            seventh_idx > first_idx,
            "thinking block should wrap:\n{screen}"
        );
        for row in &rows[first_idx..=seventh_idx] {
            assert!(
                row.trim_start().starts_with("▎ "),
                "wrapped thinking row lost accent bar: {row:?}\n{screen}"
            );
        }
    }

    #[test]
    fn render_uses_configured_prompt_and_status_separator_for_prompt_style_and_hints() {
        let mut cfg = TuiConfig::default();
        cfg.chrome.message_style = MessageStyle::Prompt;
        cfg.input.prompt = ">> ".into();
        cfg.glyphs.status_separator = " | ".into();
        cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input, LayoutSlot::Hints];

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("line one\nline two".into());

        let screen = render_to_string(&app, 90, 12);
        assert!(screen.contains(">> line one"), "screen:\n{screen}");
        assert!(screen.contains("   line two"), "screen:\n{screen}");
        assert!(
            screen.contains("Enter send | Shift+Enter newline | Ctrl+O expand"),
            "screen:\n{screen}"
        );
    }

    #[test]
    fn render_subagent_strip_appears_above_input_only_when_active() {
        use crate::app::{SubagentState, SubagentStatus};

        let mut app = App::new("gemini-4-hydrogen");
        let idle_screen = render_to_string(&app, 80, 12);
        assert!(!idle_screen.contains("reviewer"));
        assert!(!idle_screen.contains("waiting"));

        app.upsert_subagent(SubagentStatus {
            id: "sub-1".into(),
            role: "reviewer".into(),
            state: SubagentState::Running("checking diff".into()),
        });
        app.upsert_subagent(SubagentStatus {
            id: "sub-2".into(),
            role: "tester".into(),
            state: SubagentState::Waiting,
        });

        let active_screen = render_to_string(&app, 80, 12);
        let rows: Vec<&str> = active_screen.lines().collect();
        let strip_row = rows
            .iter()
            .position(|r| r.contains("reviewer") && r.contains("checking diff"))
            .expect("subagent strip row");
        assert!(rows[strip_row].contains("tester (waiting)"));
        assert!(rows[strip_row].contains(&app.tui_config().glyphs.tool_running));
        assert!(rows[strip_row].contains(&app.tui_config().glyphs.status_separator));

        let input_row = rows
            .iter()
            .position(|r| r.contains("Ask anything..."))
            .expect("input row");
        assert!(strip_row < input_row);

        // Running subagent with empty detail omits the colon separator.
        app.upsert_subagent(SubagentStatus {
            id: "sub-1".into(),
            role: "reviewer".into(),
            state: SubagentState::Running(String::new()),
        });
        let compact_screen = render_to_string(&app, 80, 12);
        assert!(compact_screen.contains("reviewer"));
        assert!(!compact_screen.contains("reviewer:"));

        // Removing all subagents restores the exact zero-chrome idle layout.
        assert!(app.remove_subagent("sub-1"));
        assert!(app.remove_subagent("sub-2"));
        assert_eq!(render_to_string(&app, 80, 12), idle_screen);
    }

    #[test]
    fn soft_wrapped_single_line_input_grows_height_and_places_cursor() {
        let mut cfg = TuiConfig::default();
        cfg.input.prompt = "> ".to_owned();
        cfg.input.padding_x = 0;
        cfg.input.border = InputBorderStyle::TopBottom;
        cfg.input.min_height = 1;
        cfg.input.max_height = 5;
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

        // Width 12 with "> " (2 cols): "hello world foo" wraps to 2 visual rows:
        // row 0: "> hello" (7 cols), row 1: "world foo" (9 cols).
        for ch in "hello world foo".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let input_h = super::compute_input_height(app.input(), &app.tui_config().input, 12);
        assert_eq!(input_h, 4, "2 wrapped content rows + 2 border rows");

        let (_, cursor) = render_with_cursor(&app, 12, 12);
        // Layout height 12: transcript (7) + input (4, rows 7..11, content rows 8..10) + status (1).
        assert_eq!(cursor, Position::new(9, 9));

        // Move cursor inside "world" ("hello wo|rld foo"): "world" wraps onto row 1 because of the
        // characters after the cursor, so the cursor must stay on row 1 at col 2.
        for _ in 0..7 {
            app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        let (_, mid_cursor) = render_with_cursor(&app, 12, 12);
        assert_eq!(mid_cursor, Position::new(2, 9));
    }

    #[test]
    fn ascii_preset_renders_only_seven_bit_ascii_characters() {
        let mut cfg = TuiConfig::default();
        let patch = crate::style::config::load_builtin_tui_preset("ascii").expect("ascii preset");
        cfg.apply(&patch);
        cfg.chrome.show_dividers = true;
        cfg.chrome.tool_style = ToolStyle::Card;
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

        app.submit_user_message("hello".into());
        app.apply_agent_event(AgentEvent::TextDelta(
            indoc::indoc! {"
                # Heading

                - item one
                > quote

                ---

                ```rust
                let x = 1;
                ```

                | A | B |
                | - | - |
                | 1 | 2 |
            "}
            .trim_end()
            .into(),
        ));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "call_1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "call_1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        });
        app.open_overlay(Overlay::confirm("Confirm", "Proceed?"));

        let screen = render_to_string(&app, 80, 30);
        for (idx, ch) in screen.char_indices() {
            assert!(
                ch.is_ascii(),
                "non-ASCII char {ch:?} (U+{:04X}) at byte {idx} in screen:\n{screen}",
                ch as u32
            );
        }
    }

    #[test]
    fn render_palette_overlay_and_markdown_help_entry() {
        let mut app = App::new("gemini-4-hydrogen");
        for ch in "/help".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let help_rendered = render_to_string(&app, 90, 60);
        assert!(help_rendered.contains("Slash Commands"));
        assert!(help_rendered.contains("Keybindings"));

        app.open_palette();
        let palette_rendered = render_to_string(&app, 90, 24);
        assert!(palette_rendered.contains("Command Palette"));
        assert!(palette_rendered.contains("search:"));

        for ch in "zzzz-no-match".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let empty_rendered = render_to_string(&app, 90, 24);
        assert!(empty_rendered.contains("(no matching commands)"));
    }
}
