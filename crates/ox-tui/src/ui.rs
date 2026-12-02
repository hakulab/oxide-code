//! Pure Ratatui rendering for [`App`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use crate::app::{App, ToolCallStatus, TranscriptEntry};
use crate::markdown::{MarkdownCache, render_markdown_incremental};
use crate::overlay::Overlay;
use crate::statusline::render_statusline;
use crate::theme::RenderCtx;

/// Minimum height of the input box (including top and bottom borders).
const MIN_INPUT_HEIGHT: u16 = 3;
/// Maximum height of the input box (including top and bottom borders).
const MAX_INPUT_HEIGHT: u16 = 6;
/// Maximum visible rows inside a select overlay.
const MAX_OVERLAY_ITEMS: u16 = 6;

/// Renders the transcript pane, optional inline overlay, input box, and status bar into `frame`.
pub fn render(app: &App, frame: &mut Frame) {
    let ctx = RenderCtx {
        width: frame.area().width,
        theme: app.theme(),
        expanded: app.expanded(),
    };

    let input_lines = u16::try_from(app.input().split('\n').count()).unwrap_or(MAX_INPUT_HEIGHT);
    let input_height = input_lines
        .saturating_add(2)
        .clamp(MIN_INPUT_HEIGHT, MAX_INPUT_HEIGHT);

    if let Some(overlay) = app.overlay() {
        let overlay_height = overlay_height(overlay);
        let [transcript_area, overlay_area, input_area, status_area] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(overlay_height),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        render_transcript(app, ctx, frame, transcript_area);
        render_overlay(overlay, ctx, frame, overlay_area);
        render_input(app, ctx, frame, input_area);
        render_status(app, ctx, frame, status_area);
    } else {
        let [transcript_area, input_area, status_area] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        render_transcript(app, ctx, frame, transcript_area);
        render_input(app, ctx, frame, input_area);
        render_status(app, ctx, frame, status_area);
    }
}

fn render_transcript(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let mut caches = app.markdown_caches().borrow_mut();
    let lines = build_transcript_lines(app.visible_entries(), app.hidden_turns(), ctx, &mut caches);
    let inner_width = area.width.saturating_sub(2);
    let inner_height = usize::from(area.height.saturating_sub(2));
    let total_lines = wrapped_line_count(&lines, inner_width);
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_offset = usize::from(app.scroll()).min(max_scroll);
    let start = max_scroll.saturating_sub(scroll_offset);
    let scroll_y = u16::try_from(start).unwrap_or(u16::MAX);

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(
            Block::bordered()
                .title(" Transcript ")
                .border_style(ctx.theme.border),
        )
        .scroll((scroll_y, 0));
    frame.render_widget(widget, area);
}

fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    let width = usize::from(width);
    if width == 0 {
        return lines.len();
    }
    lines
        .iter()
        .map(|line| wrapped_single_line_count(line, width))
        .sum()
}

fn wrapped_single_line_count(line: &Line<'_>, width: usize) -> usize {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    if text.is_empty() {
        return 1;
    }

    let mut rows = 1usize;
    let mut col = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        let is_ws = ch.is_whitespace();
        let mut token_len = 0usize;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() != is_ws {
                break;
            }
            chars.next();
            token_len += 1;
        }
        if is_ws {
            if col + token_len <= width {
                col += token_len;
            } else {
                rows += 1;
                col = 0;
            }
        } else if col == 0 {
            if token_len > width {
                rows += (token_len - 1) / width;
                col = ((token_len - 1) % width) + 1;
            } else {
                col = token_len;
            }
        } else if col + token_len <= width {
            col += token_len;
        } else {
            rows += 1;
            if token_len > width {
                rows += (token_len - 1) / width;
                col = ((token_len - 1) % width) + 1;
            } else {
                col = token_len;
            }
        }
    }
    rows
}

fn build_transcript_lines(
    entries: &[TranscriptEntry],
    hidden_turns: usize,
    ctx: RenderCtx<'_>,
    markdown_caches: &mut Vec<MarkdownCache>,
) -> Vec<Line<'static>> {
    if entries.is_empty() && hidden_turns == 0 {
        markdown_caches.clear();
        return vec![Line::from(Span::styled(
            "Type a prompt below and press Enter to begin (/help for commands).",
            ctx.theme.muted,
        ))];
    }

    markdown_caches.resize_with(entries.len(), MarkdownCache::new);

    let mut lines = Vec::new();
    if hidden_turns > 0 {
        let label = if hidden_turns == 1 {
            "-- 1 earlier turn hidden --".to_owned()
        } else {
            format!("-- {hidden_turns} earlier turns hidden --")
        };
        lines.push(Line::from(Span::styled(label, ctx.theme.muted)));
        if !entries.is_empty() {
            lines.push(Line::default());
        }
    }

    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::default());
        }

        match entry {
            TranscriptEntry::User(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "you> ",
                    text,
                    ctx.theme.user_prefix,
                    ctx.theme.user_body,
                );
            }

            TranscriptEntry::Thinking(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "thinking> ",
                    text,
                    ctx.theme.thinking_prefix,
                    ctx.theme.thinking_body,
                );
            }

            TranscriptEntry::Assistant(text) => {
                lines.extend(render_markdown_incremental(
                    &mut markdown_caches[idx],
                    text,
                    Some(("ox> ", ctx.theme.assistant_prefix)),
                    ctx.theme,
                ));
            }

            TranscriptEntry::ToolCall {
                name,
                arguments,
                status,
                ..
            } => {
                render_tool_call(&mut lines, name, arguments, status, ctx);
            }

            TranscriptEntry::System(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "[system] ",
                    text,
                    ctx.theme.system,
                    ctx.theme.system,
                );
            }
        }
    }
    lines
}

fn render_tool_call(
    out: &mut Vec<Line<'static>>,
    name: &str,
    arguments: &str,
    status: &ToolCallStatus,
    ctx: RenderCtx<'_>,
) {
    let marker = if ctx.expanded { "▾" } else { "▸" };
    match status {
        ToolCallStatus::Running => {
            out.push(Line::from(Span::styled(
                format!("{marker} [tool] {name} (running...)"),
                ctx.theme.tool_running,
            )));
            if ctx.expanded && !arguments.is_empty() {
                push_tool_body(out, "args", arguments, ctx.theme.tool_body);
            }
        }

        ToolCallStatus::Ok(output) => {
            if ctx.expanded {
                out.push(Line::from(Span::styled(
                    format!("{marker} [tool] {name}"),
                    ctx.theme.tool_ok,
                )));
                if !arguments.is_empty() {
                    push_tool_body(out, "args", arguments, ctx.theme.tool_body);
                }
                push_tool_body(out, "out", output, ctx.theme.tool_body);
            } else {
                let summary = first_line_preview(output);
                out.push(Line::from(Span::styled(
                    format!("{marker} [tool] {name}: {summary}"),
                    ctx.theme.tool_ok,
                )));
            }
        }

        ToolCallStatus::Error(err) => {
            if ctx.expanded {
                out.push(Line::from(Span::styled(
                    format!("{marker} [tool:error] {name}"),
                    ctx.theme.tool_error,
                )));
                if !arguments.is_empty() {
                    push_tool_body(out, "args", arguments, ctx.theme.tool_body);
                }
                push_tool_body(out, "err", err, ctx.theme.tool_error);
            } else {
                let summary = first_line_preview(err);
                out.push(Line::from(Span::styled(
                    format!("{marker} [tool:error] {name}: {summary}"),
                    ctx.theme.tool_error,
                )));
            }
        }
    }
}

fn push_tool_body(out: &mut Vec<Line<'static>>, label: &str, text: &str, style: Style) {
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or_default();
    out.push(Line::from(Span::styled(
        format!("  │ {label}: {first}"),
        style,
    )));
    for rest in lines {
        out.push(Line::from(Span::styled(format!("  │ {rest}"), style)));
    }
}

fn push_prefixed_lines(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    text: &str,
    prefix_style: Style,
    body_style: Style,
) {
    let mut iter = text.split('\n');
    let first = iter.next().unwrap_or_default();
    out.push(Line::from(vec![
        Span::styled(prefix.to_owned(), prefix_style),
        Span::styled(first.to_owned(), body_style),
    ]));
    for rest in iter {
        out.push(Line::from(Span::styled(rest.to_owned(), body_style)));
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
    }
}

fn render_overlay(overlay: &Overlay, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    match overlay {
        Overlay::Select {
            title,
            selected,
            filter,
            ..
        } => {
            let mut lines = vec![Line::from(Span::styled(
                format!("filter: {filter}"),
                ctx.theme.muted,
            ))];
            let items = overlay.filtered_items();
            if items.is_empty() {
                lines.push(Line::from(Span::styled("(no matches)", ctx.theme.muted)));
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
                        ctx.theme.overlay_selected
                    } else {
                        ctx.theme.overlay_item
                    };
                    lines.push(Line::from(Span::styled(format!("{prefix}{item}"), style)));
                }
            }
            let widget = Paragraph::new(lines).block(
                Block::bordered()
                    .title(format!(" {title} (Enter select, Esc cancel) "))
                    .border_style(ctx.theme.border_focused),
            );
            frame.render_widget(widget, area);
        }

        Overlay::Confirm {
            title,
            message,
            selected,
        } => {
            let yes_style = if *selected {
                ctx.theme.overlay_selected
            } else {
                ctx.theme.overlay_item
            };
            let no_style = if *selected {
                ctx.theme.overlay_item
            } else {
                ctx.theme.overlay_selected
            };
            let lines = vec![
                Line::from(Span::styled(message.clone(), ctx.theme.overlay_title)),
                Line::from(vec![
                    Span::styled(" [Yes] ", yes_style),
                    Span::raw("  "),
                    Span::styled(" [No] ", no_style),
                ]),
            ];
            let widget = Paragraph::new(lines).block(
                Block::bordered()
                    .title(format!(" {title} (y/n, Esc cancel) "))
                    .border_style(ctx.theme.border_focused),
            );
            frame.render_widget(widget, area);
        }

        Overlay::Input { title, value, .. } => {
            let widget = Paragraph::new(value.as_str()).block(
                Block::bordered()
                    .title(format!(" {title} (Enter confirm, Esc cancel) "))
                    .border_style(ctx.theme.border_focused),
            );
            frame.render_widget(widget, area);
        }
    }
}

fn render_input(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    let title = if app.is_busy() {
        " Input (busy...) "
    } else {
        " Input (Enter send, /help commands, Ctrl+C quit) "
    };
    let border_style = if app.overlay().is_none() && !app.is_busy() {
        ctx.theme.border_focused
    } else {
        ctx.theme.border
    };
    let widget = Paragraph::new(app.input())
        .block(Block::bordered().title(title).border_style(border_style))
        .wrap(Wrap { trim: false });
    frame.render_widget(widget, area);

    if app.overlay().is_none() && !app.is_busy() && area.width > 2 && area.height > 2 {
        let prefix = &app.input()[..app.cursor().min(app.input().len())];
        let row = u16::try_from(prefix.matches('\n').count()).unwrap_or(0);
        let col_str = prefix.split('\n').next_back().unwrap_or_default();
        let col = u16::try_from(col_str.chars().count()).unwrap_or(0);
        let max_x = area.x.saturating_add(area.width.saturating_sub(2));
        let max_y = area.y.saturating_add(area.height.saturating_sub(2));
        let cursor_x = area.x.saturating_add(1).saturating_add(col).min(max_x);
        let cursor_y = area.y.saturating_add(1).saturating_add(row).min(max_y);
        frame.set_cursor_position(Position::new(cursor_x, cursor_y));
    }
}

fn render_status(app: &App, ctx: RenderCtx<'_>, frame: &mut Frame, area: Rect) {
    render_statusline(app, ctx, frame, area);
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::app::App;
    use crate::overlay::Overlay;

    use super::render;

    fn render_to_string(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("create test terminal");
        terminal
            .draw(|frame| render(app, frame))
            .expect("draw frame");
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn render_shows_empty_placeholder_and_status_bar() {
        let app = App::new("gemini-4-hydrogen");
        let screen = render_to_string(&app, 90, 12);

        assert!(screen.contains("Transcript"));
        assert!(screen.contains("Type a prompt below"));
        assert!(screen.contains("gemini-4-hydrogen"));
        assert!(screen.contains("Ctx: 0k"));
        assert!(!screen.contains("idle"));
    }

    #[test]
    fn render_displays_transcript_entries_collapsible_tools_and_markdown() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("check files".into());
        app.apply_agent_event(AgentEvent::ThinkingDelta("reading repo".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
        });

        let running_screen = render_to_string(&app, 90, 16);
        assert!(running_screen.contains("▸ [tool] read (running...)"));
        assert!(running_screen.contains("read"));
        assert!(running_screen.contains("Input (busy...)"));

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

        let compact_screen = render_to_string(&app, 90, 22);
        assert!(compact_screen.contains("you> check files"));
        assert!(compact_screen.contains("thinking> reading repo"));
        assert!(compact_screen.contains("▸ [tool] read: first line"));
        assert!(!compact_screen.contains("second line"));
        assert!(compact_screen.contains("▸ [tool:error] bash: permission denied"));
        assert!(compact_screen.contains("ox> Done"));
        assert!(compact_screen.contains("• item ok"));
        assert!(compact_screen.contains("[system] max turns (2) reached"));
        assert!(compact_screen.contains("Ctx: 0.1k"));

        // Toggle Ctrl+O to expand tool arguments and full output
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        let expanded_screen = render_to_string(&app, 90, 28);
        assert!(expanded_screen.contains("expanded"));
        assert!(expanded_screen.contains("▾ [tool] read"));
        assert!(expanded_screen.contains(r#"args: {"path":"Cargo.toml"}"#));
        assert!(expanded_screen.contains("second line"));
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
        assert!(one_hidden.contains("-- 1 earlier turn hidden --"));
        assert!(!one_hidden.contains("turn-1"));
        assert!(one_hidden.contains("turn-2"));
        assert!(one_hidden.contains("turn-3"));

        // Keeping 1 turn hides 2 earlier turns (plural label).
        app.clear_screen(Some(1));
        let two_hidden = render_to_string(&app, 80, 16);
        assert!(two_hidden.contains("-- 2 earlier turns hidden --"));
        assert!(!two_hidden.contains("turn-2"));
        assert!(two_hidden.contains("turn-3"));

        // Keeping 0 turns still renders the divider instead of the empty placeholder.
        app.clear_screen(Some(0));
        let all_hidden = render_to_string(&app, 80, 16);
        assert!(all_hidden.contains("-- 3 earlier turns hidden --"));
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
    fn wrapped_line_count_handles_zero_width_long_tokens_and_whitespace() {
        let cases = [
            (
                "zero width falls back to logical line count",
                vec!["hello", "world"],
                0,
                2,
            ),
            ("empty line occupies one row", vec![""], 10, 1),
            (
                "single token wider than viewport wraps across rows",
                vec!["abcdefghij"],
                4,
                3,
            ),
            (
                "long token after short word breaks to new row then wraps",
                vec!["hi abcdefgh"],
                4,
                3,
            ),
            (
                "whitespace overflowing row wraps cleanly",
                vec!["abc   x"],
                4,
                2,
            ),
        ];

        for (name, raw_lines, width, expected) in cases {
            let lines: Vec<super::Line<'static>> =
                raw_lines.into_iter().map(super::Line::from).collect();
            assert_eq!(super::wrapped_line_count(&lines, width), expected, "{name}");
        }
    }
}
