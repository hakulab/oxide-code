//! Pure Ratatui rendering for [`App`].

mod input;
mod overlay;
mod transcript;

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::{App, SubagentState, SubagentStatus};
use crate::input::overlay::Overlay;
use crate::input::trigger::ActiveTrigger;
use crate::render::statusline::render_statusline;
use crate::style::config::{LayoutSlot, TuiConfig};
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

/// Default keybinding hint items when the `hints` layout slot is enabled.
const HINT_ITEMS: &[&str] = &[
    "Enter send",
    "Shift+Enter newline",
    "Ctrl+O expand",
    "/help",
    "Ctrl+C quit",
];

/// Maximum visible candidate rows in the non-blocking completion popup.
const MAX_COMPLETION_ROWS: usize = 8;

/// Resolved vertical slot entry, including optional inline overlay, completion popup, subagent
/// strip, and transient contextual hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    Overlay,
    CompletionPopup,
    SubagentStrip,
    ContextualHint,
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
    let input_height = input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &config.input,
        frame.area().width,
    );
    let completion = if app.overlay().is_none() {
        app.active_trigger()
    } else {
        None
    };

    let (slots, constraints) = build_layout_plan(
        config,
        app.overlay(),
        completion,
        !app.subagents().is_empty(),
        app.active_hint().is_some(),
        input_height,
    );
    let areas = Layout::vertical(constraints).split(frame.area());

    for (slot, area) in slots.into_iter().zip(areas.iter().copied()) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                render_header(app, ctx, config, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                transcript::render_transcript(app, ctx, config, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Input) => {
                input::render_input(app, ctx, &config.input, ascii, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline(app, ctx, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                render_hints(app, ctx, config, frame, area);
            }

            ResolvedSlot::Overlay => {
                if let Some(overlay) = app.overlay() {
                    overlay::render_overlay(overlay, ctx, ascii, frame, area);
                }
            }

            ResolvedSlot::CompletionPopup => {
                if let Some(trigger) = completion {
                    render_completion_popup(trigger, ctx, config, frame, area);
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
    completion: Option<&ActiveTrigger>,
    has_subagents: bool,
    has_active_hint: bool,
    input_height: u16,
) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let needs_transient_hint = has_active_hint && !config.layout.slots.contains(&LayoutSlot::Hints);
    let extra = usize::from(overlay.is_some())
        + usize::from(completion.is_some())
        + usize::from(has_subagents)
        + usize::from(needs_transient_hint);
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut overlay_inserted = overlay.is_none();
    let mut completion_inserted = completion.is_none();
    let mut subagent_inserted = !has_subagents;

    for &slot in &config.layout.slots {
        if slot == LayoutSlot::Input {
            if !overlay_inserted {
                slots.push(ResolvedSlot::Overlay);
                overlay_inserted = true;
            }
            if !completion_inserted {
                slots.push(ResolvedSlot::CompletionPopup);
                completion_inserted = true;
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
    if !completion_inserted {
        slots.push(ResolvedSlot::CompletionPopup);
    }
    if !subagent_inserted {
        slots.push(ResolvedSlot::SubagentStrip);
    }
    if needs_transient_hint {
        slots.push(ResolvedSlot::ContextualHint);
    }

    let overlay_h = overlay.map_or(0, overlay::overlay_height);
    let completion_h = completion.map_or(0, |t| {
        u16::try_from(t.candidates.len().min(MAX_COMPLETION_ROWS)).unwrap_or(u16::MAX)
    });
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => Constraint::Min(3),
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(input_height),
            ResolvedSlot::Configured(
                LayoutSlot::Header | LayoutSlot::Statusline | LayoutSlot::Hints,
            )
            | ResolvedSlot::SubagentStrip
            | ResolvedSlot::ContextualHint => Constraint::Length(1),
            ResolvedSlot::Overlay => Constraint::Length(overlay_h),
            ResolvedSlot::CompletionPopup => Constraint::Length(completion_h),
        })
        .collect();

    (slots, constraints)
}

pub(super) fn visible_window(len: usize, selected: usize, max_visible: usize) -> Range<usize> {
    let window = len.min(max_visible);
    if window == 0 {
        return 0..0;
    }
    let clamped = selected.min(len.saturating_sub(1));
    let start = if clamped >= window {
        clamped + 1 - window
    } else {
        0
    };
    start..(start + window).min(len)
}

fn render_completion_popup(
    trigger: &ActiveTrigger,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let range = visible_window(
        trigger.candidates.len(),
        trigger.selected,
        MAX_COMPLETION_ROWS,
    );
    let start = range.start;

    let lines: Vec<Line<'static>> = trigger.candidates[range]
        .iter()
        .enumerate()
        .map(|(offset, candidate)| {
            let is_selected = start + offset == trigger.selected;
            let row_style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            let marker = if is_selected { "> " } else { "  " };
            let mut spans = vec![
                Span::styled(marker.to_owned(), row_style),
                Span::styled(format!("{} ", candidate.source_tag), ctx.theme.chrome.muted),
                Span::styled(candidate.insert_text.clone(), row_style),
            ];
            if !candidate.description.is_empty() {
                spans.push(Span::styled(
                    format!("  {}", candidate.description),
                    ctx.theme.chrome.muted,
                ));
            }
            Line::from(spans)
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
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

fn render_hints(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let text = app.active_hint().map_or_else(
        || HINT_ITEMS.join(&config.glyphs.status_separator),
        |hint| format!("Tip: {}  (Esc to dismiss)", hint.text),
    );
    let widget = Paragraph::new(Line::from(Span::styled(text, ctx.theme.chrome.muted)));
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

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Position;

    use ox_core::agent::{AgentEvent, AgentStopReason};
    use ox_core::client::{StopReason, Usage};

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
        assert!(screen.contains("◐ 0k"));
        assert!(!screen.contains("idle"));
        // padding_x (0) + prompt width (2) = x=2
        assert_eq!(cursor.x, 2);
    }

    #[test]
    fn render_displays_transcript_entries_collapsible_tools_and_markdown() {
        let mut app = App::new("gemini-4-hydrogen");
        app.submit_user_message("check files\nline two".into(), Vec::new());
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
        assert!(compact_screen.contains("◐ 0.1k"));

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
        cfg.hints.enabled = false;

        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.submit_user_message("hello".into(), Vec::new());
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
        // Rounded border (1) + padding_x (0) + prompt width (2) = x=3
        assert_eq!(cursor.x, 3);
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
            app.submit_user_message(format!("msg-{i}"), Vec::new());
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
            app.submit_user_message(format!("turn-{i}"), Vec::new());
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
        app.submit_user_message("hi".into(), Vec::new());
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
                assert!(!rows[0].contains("◐ 0k"), "{name}");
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
            app.submit_user_message("hello\nline two".into(), Vec::new());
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
            app.submit_user_message("first".into(), Vec::new());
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
        app.submit_user_message("hi".into(), Vec::new());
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
        app.submit_user_message(
            "alpha beta gamma delta epsilon zeta eta theta".into(),
            Vec::new(),
        );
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
        app.submit_user_message("line one\nline two".into(), Vec::new());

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

        let input_h = super::input::compute_input_height(
            app.input(),
            app.pending_attachments(),
            &app.tui_config().input,
            12,
        );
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

        app.submit_user_message("hello".into(), Vec::new());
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

        let help_rendered = render_to_string(&app, 90, 70);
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

    #[test]
    fn render_completion_popup_and_shell_transcript_entry() {
        let mut app = App::new("gemini-4-hydrogen");
        app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
        app.record_shell_result("false".into(), "boom".into(), Some(1), false);

        for ch in "/he".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }

        let rendered = render_to_string(&app, 90, 24);
        assert!(rendered.contains("[shell] !echo hi (exit 0)"));
        assert!(rendered.contains("[shell:local] !false (exit 1)"));
        assert!(rendered.contains("[cmd] /help"));
    }

    #[test]
    fn render_contextual_hint_in_transient_slot_and_dismiss_with_esc() {
        let mut app = App::new("gemini-4-hydrogen");
        app.hint_engine_mut()
            .push_dynamic("test.tip", "Try /stats for token usage", 100);
        app.evaluate_hints();
        assert!(app.active_hint().is_some());

        // Default layout omits LayoutSlot::Hints, so a transient ContextualHint row is inserted.
        let with_tip = render_to_string(&app, 90, 20);
        assert!(with_tip.contains("Tip: Try /stats for token usage  (Esc to dismiss)"));

        // Pressing Esc when idle with no overlay or trigger dismisses the active hint.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
        assert!(app.active_hint().is_none());

        let after_dismiss = render_to_string(&app, 90, 20);
        assert!(!after_dismiss.contains("Tip: Try /stats for token usage"));
    }

    #[test]
    fn render_hints_slot_shows_active_tip_and_falls_back_to_default_items() {
        let mut config = TuiConfig::default();
        config.layout.slots = vec![
            LayoutSlot::Transcript,
            LayoutSlot::Input,
            LayoutSlot::Statusline,
            LayoutSlot::Hints,
        ];
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(config);

        let fallback = render_to_string(&app, 100, 20);
        assert!(fallback.contains("Enter send"));
        assert!(fallback.contains("Ctrl+C quit"));

        app.hint_engine_mut()
            .push_dynamic("test.slot", "Press Ctrl+O to expand", 100);
        app.evaluate_hints();

        let with_tip = render_to_string(&app, 100, 20);
        assert!(with_tip.contains("Tip: Press Ctrl+O to expand  (Esc to dismiss)"));
        assert!(!with_tip.contains("Enter send"));
    }

    #[test]
    fn esc_closes_overlay_and_trigger_before_dismissing_active_hint() {
        let mut app = App::new("gemini-4-hydrogen");
        app.hint_engine_mut()
            .push_dynamic("test.priority", "Esc precedence tip", 100);
        app.evaluate_hints();
        assert!(app.active_hint().is_some());

        // Open an overlay: Esc closes the overlay without dismissing the active hint.
        app.open_palette();
        assert!(app.overlay().is_some());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
        assert!(app.overlay().is_none());
        assert!(app.active_hint().is_some());

        // Activate a completion trigger: Esc closes the trigger without dismissing the active hint.
        for ch in "/he".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(app.active_trigger().is_some());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
        assert!(app.active_trigger().is_none());
        assert!(app.active_hint().is_some());

        // With neither overlay nor trigger active, Esc dismisses the active hint.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            None
        );
        assert!(app.active_hint().is_none());
    }

    #[test]
    fn render_input_displays_pending_attachment_chips_and_expands_height() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let png = dir.path().join("shot.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");

        let mut app = App::new("gemini-4-hydrogen");
        let base_height = super::input::compute_input_height(
            app.input(),
            app.pending_attachments(),
            &app.tui_config().input,
            80,
        );
        app.handle_paste(png.display().to_string());
        let with_chip_height = super::input::compute_input_height(
            app.input(),
            app.pending_attachments(),
            &app.tui_config().input,
            80,
        );
        assert_eq!(with_chip_height, base_height + 1);

        let rendered = render_to_string(&app, 80, 16);
        assert!(rendered.contains("[image/png: shot.png]"));
    }

    #[test]
    fn render_disabled_hints_omits_contextual_hint_in_default_layout() {
        let mut cfg = TuiConfig::default();
        cfg.hints.enabled = false;
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);

        app.hint_engine_mut()
            .push_dynamic("test.disabled", "Should not render", 100);
        app.evaluate_hints();
        assert!(app.active_hint().is_none());

        let screen = render_to_string(&app, 90, 20);
        assert!(!screen.contains("Should not render"));
        assert!(!screen.contains("Tip:"));
    }

    #[test]
    fn render_handles_empty_or_partial_layout_slots_and_nerd_preset() {
        // Empty layout.slots renders cleanly without panicking.
        let mut empty_cfg = TuiConfig::default();
        empty_cfg.layout.slots = Vec::new();
        let empty_app = App::new("gemini-4-hydrogen").with_tui_config(empty_cfg);
        let empty_screen = render_to_string(&empty_app, 80, 12);
        assert_eq!(empty_screen.trim(), "");

        // Omitting Statusline renders transcript and input without statusline text.
        let mut no_status_cfg = TuiConfig::default();
        no_status_cfg.layout.slots = vec![LayoutSlot::Transcript, LayoutSlot::Input];
        let no_status_app = App::new("gemini-4-hydrogen").with_tui_config(no_status_cfg);
        let no_status_screen = render_to_string(&no_status_app, 80, 12);
        assert!(no_status_screen.contains("Type a prompt below"));
        assert!(no_status_screen.contains("Ask anything..."));
        assert!(!no_status_screen.contains("◐ 0k"));

        // Omitting Transcript renders input and statusline without transcript placeholder.
        let mut no_transcript_cfg = TuiConfig::default();
        no_transcript_cfg.layout.slots = vec![LayoutSlot::Input, LayoutSlot::Statusline];
        let no_transcript_app = App::new("gemini-4-hydrogen").with_tui_config(no_transcript_cfg);
        let no_transcript_screen = render_to_string(&no_transcript_app, 80, 12);
        assert!(!no_transcript_screen.contains("Type a prompt below"));
        assert!(no_transcript_screen.contains("Ask anything..."));
        assert!(no_transcript_screen.contains("gemini-4-hydrogen"));

        // Built-in `nerd` preset renders Nerd Font tool and status separator glyphs.
        let mut nerd_cfg = TuiConfig::default();
        let nerd_patch =
            crate::style::config::load_builtin_tui_preset("nerd").expect("nerd preset");
        nerd_cfg.apply(&nerd_patch);
        let mut nerd_app = App::new("gemini-4-hydrogen")
            .with_tui_config(nerd_cfg)
            .with_statusline(
                crate::render::statusline::StatusLineConfig::default()
                    .with_style(crate::render::statusline::StatusLineStyle::Plain),
            );
        nerd_app.submit_user_message("hello".into(), Vec::new());
        nerd_app.apply_agent_event(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
        });
        let nerd_screen = render_to_string(&nerd_app, 80, 16);
        assert!(nerd_screen.contains("hello"));
        assert!(nerd_screen.contains("read"));
        assert!(nerd_screen.contains("gemini-4-hydrogen"));
        assert!(
            nerd_screen.contains("\u{f054} \u{f00c} read"),
            "expected Nerd Font tool glyphs in screen:\n{nerd_screen}"
        );
        assert!(
            nerd_screen.contains('\u{e0b1}'),
            "expected Nerd Font status separator in screen:\n{nerd_screen}"
        );
    }
}
