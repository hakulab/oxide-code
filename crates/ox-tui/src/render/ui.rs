//! Pure Ratatui rendering for [`App`].

mod input;
mod overlay;
mod resume;
mod transcript;

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use crate::app::{App, AppStatus, FullscreenMode, RewindState, SubagentState, SubagentStatus};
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

const UNICODE_SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ASCII_SPINNER_FRAMES: &[&str] = &["|", "/", "-", "\\"];

/// Resolved vertical slot entry, including optional inline overlay, completion popup, subagent
/// strip, transient contextual hint, and live activity indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    Overlay,
    CompletionPopup,
    SubagentStrip,
    ContextualHint,
    ActivityIndicator,
}

struct LayoutPlanInputs<'a> {
    config: &'a TuiConfig,
    overlay: Option<&'a Overlay>,
    completion: Option<&'a ActiveTrigger>,
    has_subagents: bool,
    has_active_hint: bool,
    has_activity: bool,
    input_height: u16,
}

/// Renders the configured TUI layout slots and optional inline overlay into `frame`.
pub fn render(app: &App, frame: &mut Frame) {
    let ctx = RenderCtx {
        width: frame.area().width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let config = app.tui_config();
    if let Some(mode) = app.fullscreen() {
        render_fullscreen(app, mode, ctx, config, frame);
        return;
    }
    let ascii = config.glyphs.is_ascii();
    let input_height = input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &config.input,
        &config.glyphs.attachment,
        frame.area().width,
    );
    let completion = if app.overlay().is_none() {
        app.active_trigger()
    } else {
        None
    };

    let (slots, constraints) = build_layout_plan(&LayoutPlanInputs {
        config,
        overlay: app.overlay(),
        completion,
        has_subagents: !app.subagents().is_empty(),
        has_active_hint: app.active_hint().is_some(),
        has_activity: app.is_busy(),
        input_height,
    });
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
                input::render_input(
                    app,
                    ctx,
                    &config.input,
                    &config.glyphs.attachment,
                    ascii,
                    frame,
                    area,
                );
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline(app, ctx, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                render_hints(app, ctx, config, frame, area);
            }

            ResolvedSlot::Overlay => {
                if let Some(overlay) = app.overlay() {
                    overlay::render_overlay(
                        overlay,
                        ctx,
                        &config.glyphs.search,
                        ascii,
                        frame,
                        area,
                    );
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

            ResolvedSlot::ActivityIndicator => {
                render_activity_indicator(app, ctx, config, ascii, frame, area);
            }
        }
    }
}

fn render_fullscreen(
    app: &App,
    mode: &FullscreenMode,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
) {
    let [content_area, footer_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    match mode {
        FullscreenMode::Rewind(state) => {
            transcript::render_rewind_transcript(app, state, ctx, config, frame, content_area);
            render_rewind_footer(state, ctx, config, frame, footer_area);
        }

        FullscreenMode::Resume(state) => {
            resume::render_resume(app, state, ctx, config, frame, content_area, footer_area);
        }
    }
}

fn render_rewind_footer(
    state: &RewindState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let sep = &config.glyphs.status_separator;
    let selected = state.selected_turn + 1;
    let total = state.turn_count;
    let hints = [
        "↑/↓ turn",
        "Shift+↑/↓ scroll",
        "Ctrl+O expand",
        "Enter rewind",
        "f fork",
        "Esc cancel",
    ]
    .join(sep);
    let spans = vec![
        Span::styled(
            format!("Rewind [turn {selected}/{total}]"),
            ctx.theme.overlay.title,
        ),
        Span::styled(sep.clone(), ctx.theme.chrome.muted),
        Span::styled(hints, ctx.theme.chrome.muted),
    ];
    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let needs_transient_hint =
        inputs.has_active_hint && !config.layout.slots.contains(&LayoutSlot::Hints);
    let extra = usize::from(inputs.overlay.is_some())
        + usize::from(inputs.completion.is_some())
        + usize::from(inputs.has_subagents)
        + usize::from(needs_transient_hint)
        + usize::from(inputs.has_activity);
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut overlay_inserted = inputs.overlay.is_none();
    let mut completion_inserted = inputs.completion.is_none();
    let mut subagent_inserted = !inputs.has_subagents;
    let mut hint_inserted = !needs_transient_hint;
    let mut activity_inserted = !inputs.has_activity;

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
            if !hint_inserted {
                slots.push(ResolvedSlot::ContextualHint);
                hint_inserted = true;
            }
            if !activity_inserted {
                slots.push(ResolvedSlot::ActivityIndicator);
                activity_inserted = true;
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
    if !hint_inserted {
        slots.push(ResolvedSlot::ContextualHint);
    }
    if !activity_inserted {
        slots.push(ResolvedSlot::ActivityIndicator);
    }

    let overlay_h = inputs.overlay.map_or(0, overlay::overlay_height);
    let completion_h = inputs.completion.map_or(0, |t| {
        u16::try_from(t.candidates.len().min(MAX_COMPLETION_ROWS)).unwrap_or(u16::MAX)
    });
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => Constraint::Min(3),
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(inputs.input_height),
            ResolvedSlot::Configured(
                LayoutSlot::Header | LayoutSlot::Statusline | LayoutSlot::Hints,
            )
            | ResolvedSlot::SubagentStrip
            | ResolvedSlot::ContextualHint
            | ResolvedSlot::ActivityIndicator => Constraint::Length(1),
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
    let visible = &trigger.candidates[range];
    let tag_col_width = visible
        .iter()
        .map(|candidate| candidate.source_tag.width())
        .max()
        .unwrap_or(0);
    let text_col_width = visible
        .iter()
        .map(|candidate| candidate.insert_text.width())
        .max()
        .unwrap_or(0);

    let lines: Vec<Line<'static>> = visible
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
            let tag_pad = " ".repeat(tag_col_width.saturating_sub(candidate.source_tag.width()));
            let mut spans = vec![
                Span::styled(marker.to_owned(), row_style),
                Span::styled(format!("{}{tag_pad} ", candidate.source_tag), row_style),
                Span::styled(candidate.insert_text.clone(), row_style),
            ];
            if !candidate.description.is_empty() {
                let text_pad =
                    " ".repeat(text_col_width.saturating_sub(candidate.insert_text.width()));
                spans.push(Span::styled(
                    format!("{text_pad}  {}", candidate.description),
                    row_style,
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

fn render_activity_indicator(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let label = match app.status() {
        AppStatus::Idle => return,
        AppStatus::Thinking | AppStatus::Streaming => "Thinking...".to_owned(),
        AppStatus::RunningTool(name) => format!("Running {name}..."),
    };
    let frames = if ascii {
        ASCII_SPINNER_FRAMES
    } else {
        UNICODE_SPINNER_FRAMES
    };
    let spinner = frames[app.spinner_tick() % frames.len()];
    let sep = if ascii { " | " } else { " · " };
    let meta = match app.elapsed_turn_secs() {
        Some(secs) => format!(" ({secs}s{sep}Esc to interrupt)"),
        None => " (Esc to interrupt)".to_owned(),
    };
    let inner = inset_horizontal(area, config.layout.padding_x);
    let spans = vec![
        Span::styled(format!("{spinner} "), ctx.theme.tool.running),
        Span::styled(label, ctx.theme.overlay.title),
        Span::styled(meta, ctx.theme.chrome.muted),
    ];
    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

#[cfg(test)]
mod tests;
