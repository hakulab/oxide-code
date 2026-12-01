//! Pure Ratatui rendering for [`App`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use crate::app::{App, AppStatus, ToolCallStatus, TranscriptEntry};

/// Minimum height of the input box (including top and bottom borders).
const MIN_INPUT_HEIGHT: u16 = 3;
/// Maximum height of the input box (including top and bottom borders).
const MAX_INPUT_HEIGHT: u16 = 6;

/// Renders the transcript pane, input box, and status bar into `frame`.
pub fn render(app: &App, frame: &mut Frame) {
    let input_lines = u16::try_from(app.input().lines().count().max(1)).unwrap_or(MAX_INPUT_HEIGHT);
    let input_height = input_lines
        .saturating_add(2)
        .clamp(MIN_INPUT_HEIGHT, MAX_INPUT_HEIGHT);

    let [transcript_area, input_area, status_area] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_transcript(app, frame, transcript_area);
    render_input(app, frame, input_area);
    render_status(app, frame, status_area);
}

fn render_transcript(app: &App, frame: &mut Frame, area: Rect) {
    let lines = build_transcript_lines(app.entries());
    let inner_height = area.height.saturating_sub(2);
    let total_lines = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let max_scroll = total_lines.saturating_sub(inner_height);
    let scroll_y = max_scroll.saturating_sub(app.scroll().min(max_scroll));

    let widget = Paragraph::new(lines)
        .block(Block::bordered().title(" Transcript "))
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(widget, area);
}

fn build_transcript_lines(entries: &[TranscriptEntry]) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return vec![Line::from(Span::styled(
            "Type a prompt below and press Enter to begin.",
            Style::default().fg(Color::DarkGray),
        ))];
    }

    let mut lines = Vec::new();
    for entry in entries {
        match entry {
            TranscriptEntry::User(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "you> ",
                    text,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                    Style::default(),
                );
            }

            TranscriptEntry::Thinking(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "thinking> ",
                    text,
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                    Style::default().fg(Color::DarkGray),
                );
            }

            TranscriptEntry::Assistant(text) => {
                push_prefixed_lines(
                    &mut lines,
                    "ox> ",
                    text,
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                    Style::default(),
                );
            }

            TranscriptEntry::ToolCall { name, status, .. } => {
                let (label, color) = match status {
                    ToolCallStatus::Running => {
                        (format!("[tool] {name} (running...)"), Color::Yellow)
                    }
                    ToolCallStatus::Ok(output) => {
                        let summary = first_line_preview(output);
                        (format!("[tool] {name}: {summary}"), Color::Blue)
                    }
                    ToolCallStatus::Error(err) => {
                        let summary = first_line_preview(err);
                        (format!("[tool:error] {name}: {summary}"), Color::Red)
                    }
                };
                lines.push(Line::from(Span::styled(label, Style::default().fg(color))));
            }

            TranscriptEntry::System(text) => {
                lines.push(Line::from(Span::styled(
                    format!("[system] {text}"),
                    Style::default().fg(Color::Magenta),
                )));
            }
        }
    }
    lines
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

fn render_input(app: &App, frame: &mut Frame, area: Rect) {
    let title = if app.is_busy() {
        " Input (busy...) "
    } else {
        " Input (Enter to send, Esc/Ctrl+C to quit) "
    };
    let widget = Paragraph::new(app.input())
        .block(Block::bordered().title(title))
        .wrap(Wrap { trim: false });
    frame.render_widget(widget, area);

    if !app.is_busy() && area.width > 2 && area.height > 2 {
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

fn render_status(app: &App, frame: &mut Frame, area: Rect) {
    let state_label = match app.status() {
        AppStatus::Idle => "idle".to_owned(),
        AppStatus::Thinking => "thinking...".to_owned(),
        AppStatus::Streaming => "streaming...".to_owned(),
        AppStatus::RunningTool(name) => format!("tool: {name}"),
    };
    let usage = app.usage();
    let text = format!(
        " model: {} | status: {} | tokens: in {} / out {}",
        app.model(),
        state_label,
        usage.input_tokens,
        usage.output_tokens,
    );
    let widget = Paragraph::new(Line::from(Span::styled(
        text,
        Style::default().fg(Color::Black).bg(Color::Gray),
    )));
    frame.render_widget(widget, area);
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::app::App;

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
        let screen = render_to_string(&app, 80, 12);

        assert!(screen.contains("Transcript"));
        assert!(screen.contains("Type a prompt below"));
        assert!(screen.contains("model: gemini-4-hydrogen"));
        assert!(screen.contains("status: idle"));
        assert!(screen.contains("tokens: in 0 / out 0"));
    }

    #[test]
    fn render_displays_transcript_entries_and_usage() {
        let mut app = App::new("claude-sonnet-5-5");
        app.submit_user_message("check files".into());
        app.apply_agent_event(AgentEvent::ThinkingDelta("reading repo".into()));
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "Cargo.toml"}),
        });

        let running_screen = render_to_string(&app, 80, 16);
        assert!(running_screen.contains("[tool] read (running...)"));
        assert!(running_screen.contains("status: tool: read"));
        assert!(running_screen.contains("Input (busy...)"));

        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "x".repeat(80),
            is_error: false,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c2".into(),
            name: "bash".into(),
            content: "permission denied".into(),
            is_error: true,
        });
        app.apply_agent_event(AgentEvent::TextDelta("line 1\nline 2".into()));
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

        let done_screen = render_to_string(&app, 80, 18);
        assert!(done_screen.contains("you> check files"));
        assert!(done_screen.contains("thinking> reading repo"));
        assert!(done_screen.contains("[tool] read:"));
        assert!(done_screen.contains("..."));
        assert!(done_screen.contains("[tool:error] bash: permission denied"));
        assert!(done_screen.contains("ox> line 1"));
        assert!(done_screen.contains("line 2"));
        assert!(done_screen.contains("[system] max turns (2) reached"));
        assert!(done_screen.contains("tokens: in 120 / out 45"));
        assert!(done_screen.contains("status: idle"));
    }

    #[test]
    fn render_reflects_input_and_scroll_offset() {
        let mut app = App::new("gpt-6.2");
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
        let top_screen = render_to_string(&app, 80, 10);
        assert!(top_screen.contains("msg-0"));
    }
}
