//! Transcript rendering and entry formatting.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use crate::app::{App, ToolCallStatus, TranscriptEntry};
use crate::render::markdown::{MarkdownCache, render_markdown_incremental_with_options};
use crate::render::wrapping::{WrapOptions, wrap_line, wrap_lines};
use crate::style::config::{Density, MessageStyle, ToolStyle, TuiConfig, TuiGlyphsConfig};
use crate::style::theme::RenderCtx;

use super::{ASCII_BORDER_SET, inset_horizontal};

pub(super) fn render_transcript(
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

    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            push_entry_separator(&mut lines, config, ctx, inner_width, ascii);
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

            TranscriptEntry::Shell {
                command,
                output,
                exit_code,
                injected,
            } => render_shell_entry(
                &mut lines,
                command,
                output,
                *exit_code,
                *injected,
                ctx,
                &config.glyphs,
            ),
        }
    }
    lines
}

fn push_entry_separator(
    lines: &mut Vec<Line<'static>>,
    config: &TuiConfig,
    ctx: RenderCtx<'_>,
    inner_width: u16,
    ascii: bool,
) {
    if config.chrome.show_dividers {
        let rule_len = usize::from(inner_width).clamp(1, 80);
        let rule = if ascii { "-" } else { "─" };
        lines.push(Line::from(Span::styled(
            rule.repeat(rule_len),
            ctx.theme.chrome.border,
        )));
    }
    let gap_lines = match config.chrome.density {
        Density::Compact => 0,
        Density::Normal => 1,
        Density::Relaxed => 2,
    };
    for _ in 0..gap_lines {
        lines.push(Line::default());
    }
}

fn render_shell_entry(
    out: &mut Vec<Line<'static>>,
    command: &str,
    output: &str,
    exit_code: Option<i32>,
    injected: bool,
    ctx: RenderCtx<'_>,
    glyphs: &TuiGlyphsConfig,
) {
    let ok = exit_code == Some(0);
    let icon = if ok {
        &glyphs.tool_ok
    } else {
        &glyphs.tool_error
    };
    let status_style = if ok {
        ctx.theme.tool.ok
    } else {
        ctx.theme.tool.error
    };
    let mode_tag = if injected { "[shell]" } else { "[shell:local]" };
    let exit_label = exit_code.map_or_else(|| "err".to_owned(), |c| format!("exit {c}"));

    out.push(Line::from(vec![
        Span::styled(format!("{icon} "), status_style),
        Span::styled(format!("{mode_tag} "), ctx.theme.chrome.muted),
        Span::styled(format!("!{command}"), ctx.theme.tool.body),
        Span::styled(format!(" ({exit_label})"), ctx.theme.chrome.muted),
    ]));

    if !output.is_empty() {
        for line in output.lines() {
            out.push(Line::from(vec![
                Span::styled("  ", ctx.theme.chrome.muted),
                Span::styled(line.to_owned(), ctx.theme.tool.body),
            ]));
        }
    }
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
