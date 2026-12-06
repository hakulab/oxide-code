//! Pure Ratatui rendering for [`App`].

mod hint_bar;
mod input;
mod overlay;
mod resume;
mod transcript;

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use self::hint_bar::{HintItem, fit_hint_bar, fit_hint_bar_with_rects};
use crate::app::{App, AppStatus, FullscreenMode, RewindState, SubagentState};
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::render::hit_map::{HitMap, HitTarget, RewindFooterAction};
use crate::render::statusline::{render_statusline_with_hits, statusline_height};
use crate::render::wrapping::{WrapOptions, truncate_to_width, wrap_line, wrap_raw_line_ranges};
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

pub(super) fn search_icon_prefix(search_icon: &str) -> String {
    if search_icon.is_ascii() {
        format!("{search_icon} ")
    } else {
        format!("{search_icon}  ")
    }
}

pub(super) fn list_item_prefix(is_selected: bool, gutter_width: usize) -> String {
    let width = gutter_width.max(2);
    if is_selected {
        format!(">{}", " ".repeat(width - 1))
    } else {
        " ".repeat(width)
    }
}

pub(super) fn bordered_block<'a>(
    borders: Borders,
    rounded: bool,
    border_style: Style,
    ascii: bool,
    padding_x: u16,
) -> Block<'a> {
    let mut block = Block::default().borders(borders).border_style(border_style);
    if padding_x > 0 {
        block = block.padding(Padding::horizontal(padding_x));
    }
    if ascii {
        block.border_set(ASCII_BORDER_SET)
    } else if rounded {
        block.border_type(BorderType::Rounded)
    } else {
        block
    }
}

/// Default keybinding hint items when the `hints` layout slot is enabled.
const HINT_ITEMS: &[HintItem<'static>] = &[
    HintItem::new("Enter send", 0),
    HintItem::new("Shift+Enter newline", 3),
    HintItem::new("Ctrl+O expand", 4),
    HintItem::new("/help", 2),
    HintItem::new("Ctrl+C quit", 1),
];

/// Maximum visual rows allocated to a wrapped contextual `Tip:` hint.
const MAX_HINT_ROWS: u16 = 2;

/// Maximum visible candidate rows in the non-blocking completion popup.
const MAX_COMPLETION_ROWS: usize = 8;

const BRAILLE_SPINNER_FRAMES: &[&str] = &["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
const ASCII_SPINNER_FRAMES: &[&str] = &["|", "/", "-", "\\"];

pub(super) fn spinner_frame(app: &App) -> &'static str {
    let frames = if app.tui_config().glyphs.is_ascii() {
        ASCII_SPINNER_FRAMES
    } else {
        BRAILLE_SPINNER_FRAMES
    };
    frames[app.spinner_tick() % frames.len()]
}

pub(super) fn running_tool_glyph(app: &App) -> &str {
    let glyphs = &app.tui_config().glyphs;
    if glyphs.is_default_tool_running() {
        spinner_frame(app)
    } else {
        glyphs.tool_running.as_str()
    }
}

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
    overlay_height: Option<u16>,
    completion: Option<&'a ActiveTrigger>,
    has_subagents: bool,
    has_active_hint: bool,
    hint_height: u16,
    has_activity: bool,
    input_height: u16,
    statusline_height: u16,
}

/// Renders the configured TUI layout slots and optional inline overlay into `frame`.
pub fn render(app: &App, frame: &mut Frame) {
    let mut hits = app.take_hit_map();
    hits.clear();

    let ctx = RenderCtx {
        width: frame.area().width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let config = app.tui_config();
    if let Some(mode) = app.fullscreen() {
        render_fullscreen(app, mode, ctx, config, frame, &mut hits);
        app.set_hit_map(hits);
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
    let hint_height = compute_hint_height(app, config, frame.area().width);
    let statusline_height = statusline_height(app);
    let completion = if app.overlay().is_none() {
        app.active_trigger()
    } else {
        None
    };

    let overlay_height = app
        .overlay()
        .map(|overlay| overlay::overlay_height(overlay, ctx, ascii));

    let (slots, constraints) = build_layout_plan(&LayoutPlanInputs {
        config,
        overlay_height,
        completion,
        has_subagents: !app.subagents().is_empty(),
        has_active_hint: app.active_hint().is_some(),
        hint_height,
        has_activity: app.is_busy(),
        input_height,
        statusline_height,
    });
    let areas = Layout::vertical(constraints).split(frame.area());

    for (slot, area) in slots.into_iter().zip(areas.iter().copied()) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                render_header(app, ctx, config, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                transcript::render_transcript(app, ctx, config, frame, area, &mut hits);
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
                    &mut hits,
                );
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline_with_hits(app, ctx, frame, area, &mut hits);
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
                        &mut hits,
                    );
                }
            }

            ResolvedSlot::CompletionPopup => {
                if let Some(trigger) = completion {
                    render_completion_popup(trigger, ctx, config, frame, area, &mut hits);
                }
            }

            ResolvedSlot::SubagentStrip => {
                render_subagent_strip(app, ctx, config, frame, area);
            }

            ResolvedSlot::ActivityIndicator => {
                render_activity_indicator(app, ctx, config, ascii, frame, area);
            }
        }
    }

    app.set_hit_map(hits);
}

fn render_fullscreen(
    app: &App,
    mode: &FullscreenMode,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    hits: &mut HitMap,
) {
    let [content_area, footer_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    match mode {
        FullscreenMode::Rewind(state) => {
            transcript::render_rewind_transcript(
                app,
                state,
                ctx,
                config,
                frame,
                content_area,
                hits,
            );
            render_rewind_footer(state, ctx, config, frame, footer_area, hits);
        }

        FullscreenMode::Resume(state) => {
            resume::render_resume(
                app,
                state,
                ctx,
                config,
                frame,
                content_area,
                footer_area,
                hits,
            );
        }
    }
}

fn render_rewind_footer(
    state: &RewindState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let selected = state.selected_turn + 1;
    let total = state.turn_count;
    let prefix = format!("Rewind [turn {selected}/{total}]");
    let items = [
        HintItem::new("↑/↓ turn", 2),
        HintItem::new("Shift+↑/↓ scroll", 4),
        HintItem::new("Ctrl+O expand", 5),
        HintItem::new("Enter rewind", 0),
        HintItem::new("f fork", 3),
        HintItem::new("Esc cancel", 1),
    ];
    let actions = [
        None,
        None,
        Some(RewindFooterAction::ToggleExpand),
        Some(RewindFooterAction::Rewind),
        Some(RewindFooterAction::Fork),
        Some(RewindFooterAction::Cancel),
    ];
    let (line, item_rects) = fit_hint_bar_with_rects(
        Some((&prefix, ctx.theme.overlay.title)),
        &items,
        &config.glyphs.status_separator,
        ctx.theme.chrome.muted,
        usize::from(inner.width),
        config.glyphs.is_ascii(),
    );
    for (item_idx, x_off, width) in item_rects {
        if let Some(action) = actions.get(item_idx).copied().flatten() {
            let rect =
                Rect::new(inner.x.saturating_add(x_off), inner.y, width, 1).intersection(inner);
            hits.push(rect, HitTarget::RewindAction(action));
        }
    }
    frame.render_widget(Paragraph::new(line), inner);
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let needs_transient_hint =
        inputs.has_active_hint && !config.layout.slots.contains(&LayoutSlot::Hints);
    let show_activity = inputs.has_activity && config.chrome.activity_indicator;
    let extra = usize::from(inputs.overlay_height.is_some())
        + usize::from(inputs.completion.is_some())
        + usize::from(inputs.has_subagents)
        + usize::from(needs_transient_hint)
        + usize::from(show_activity);
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut overlay_inserted = inputs.overlay_height.is_none();
    let mut completion_inserted = inputs.completion.is_none();
    let mut subagent_inserted = !inputs.has_subagents;
    let mut hint_inserted = !needs_transient_hint;
    let mut activity_inserted = !show_activity;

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

    let overlay_h = inputs.overlay_height.unwrap_or(0);
    let completion_h = inputs.completion.map_or(0, |t| {
        u16::try_from(t.candidates.len().min(MAX_COMPLETION_ROWS) + 1).unwrap_or(u16::MAX)
    });
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => Constraint::Min(3),
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(inputs.input_height),
            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                Constraint::Length(inputs.statusline_height)
            }
            ResolvedSlot::Configured(LayoutSlot::Header)
            | ResolvedSlot::SubagentStrip
            | ResolvedSlot::ActivityIndicator => Constraint::Length(1),
            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                Constraint::Length(inputs.hint_height)
            }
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

fn format_source_tag(tag: &'static str, nerd: bool) -> &'static str {
    if !nerd {
        return tag;
    }
    match tag {
        "[cmd]" => "\u{f120}",
        "[skill]" => "\u{f0e7}",
        "[file]" => "\u{f15b}",
        other => other,
    }
}

struct CompletionRowLayout {
    tag_col_width: usize,
    text_col_width: usize,
    inner_width: usize,
    show_source_tag: bool,
    nerd: bool,
    ascii: bool,
}

fn fit_completion_row(
    candidate: &TriggerCandidate,
    is_selected: bool,
    row_style: Style,
    layout: &CompletionRowLayout,
) -> Line<'static> {
    let marker = if is_selected { "> " } else { "  " };
    let display_tag = layout
        .show_source_tag
        .then(|| format_source_tag(candidate.source_tag, layout.nerd));
    let prefix_width = if layout.show_source_tag {
        2 + layout.tag_col_width + 1
    } else {
        2
    };
    let full_desc_width = if candidate.description.is_empty() {
        0
    } else {
        layout
            .text_col_width
            .saturating_sub(candidate.insert_text.width())
            + 2
            + candidate.description.width()
    };
    let full_width = prefix_width + candidate.insert_text.width() + full_desc_width;

    if full_width <= layout.inner_width {
        let mut spans = vec![Span::styled(marker.to_owned(), row_style)];
        if let Some(tag) = display_tag {
            let tag_pad = " ".repeat(layout.tag_col_width.saturating_sub(tag.width()));
            spans.push(Span::styled(format!("{tag}{tag_pad} "), row_style));
        }
        spans.push(Span::styled(candidate.insert_text.clone(), row_style));
        if !candidate.description.is_empty() {
            let text_pad = " ".repeat(
                layout
                    .text_col_width
                    .saturating_sub(candidate.insert_text.width()),
            );
            spans.push(Span::styled(
                format!("{text_pad}  {}", candidate.description),
                row_style,
            ));
        }
        return Line::from(spans);
    }

    if layout.inner_width == 0 {
        return Line::default();
    }
    if prefix_width >= layout.inner_width {
        let raw = display_tag.map_or_else(|| marker.to_owned(), |tag| format!("{marker}{tag}"));
        let compact = truncate_to_width(&raw, layout.inner_width, layout.ascii);
        return Line::from(Span::styled(compact, row_style));
    }

    let remaining = layout.inner_width - prefix_width;
    let mut spans = vec![Span::styled(marker.to_owned(), row_style)];
    if let Some(tag) = display_tag {
        let tag_pad = " ".repeat(layout.tag_col_width.saturating_sub(tag.width()));
        spans.push(Span::styled(format!("{tag}{tag_pad} "), row_style));
    }
    if candidate.description.is_empty() || layout.text_col_width + 2 >= remaining {
        let fitted_text = truncate_to_width(&candidate.insert_text, remaining, layout.ascii);
        spans.push(Span::styled(fitted_text, row_style));
    } else {
        spans.push(Span::styled(candidate.insert_text.clone(), row_style));
        let text_pad = " ".repeat(
            layout
                .text_col_width
                .saturating_sub(candidate.insert_text.width()),
        );
        let desc_budget = remaining - layout.text_col_width - 2;
        let fitted_desc = truncate_to_width(&candidate.description, desc_budget, layout.ascii);
        spans.push(Span::styled(
            format!("{text_pad}  {fitted_desc}"),
            row_style,
        ));
    }
    Line::from(spans)
}

fn render_completion_popup(
    trigger: &ActiveTrigger,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::CompletionPopup);
    let ascii = config.glyphs.is_ascii();
    let block = bordered_block(Borders::TOP, false, ctx.theme.chrome.border, ascii, 0);
    let inner = inset_horizontal(block.inner(area), config.layout.padding_x);
    frame.render_widget(block, area);
    let range = visible_window(
        trigger.candidates.len(),
        trigger.selected,
        MAX_COMPLETION_ROWS,
    );
    let start = range.start;
    let visible = &trigger.candidates[range];
    let show_source_tag = trigger.candidates.first().is_some_and(|first| {
        trigger
            .candidates
            .iter()
            .any(|candidate| candidate.source_tag != first.source_tag)
    });
    let nerd = config.glyphs.is_nerd();
    let layout = CompletionRowLayout {
        tag_col_width: if show_source_tag {
            visible
                .iter()
                .map(|candidate| format_source_tag(candidate.source_tag, nerd).width())
                .max()
                .unwrap_or(0)
        } else {
            0
        },
        text_col_width: visible
            .iter()
            .map(|candidate| candidate.insert_text.width())
            .max()
            .unwrap_or(0),
        inner_width: usize::from(inner.width),
        show_source_tag,
        nerd,
        ascii,
    };

    let lines: Vec<Line<'static>> = visible
        .iter()
        .enumerate()
        .map(|(offset, candidate)| {
            if offset < usize::from(inner.height) {
                let y = inner
                    .y
                    .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
                hits.push(
                    Rect::new(inner.x, y, inner.width, 1),
                    HitTarget::CompletionRow(start + offset),
                );
            }
            let is_selected = start + offset == trigger.selected;
            let row_style = if is_selected {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.chrome.muted
            };
            fit_completion_row(candidate, is_selected, row_style, &layout)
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
    let inner_width = usize::from(inner.width);
    let ascii = config.glyphs.is_ascii();
    let sep = &config.glyphs.status_separator;
    let model = app.model_display_name();

    let full_width = "ox".width()
        + sep.width()
        + model.width()
        + app.cwd().map_or(0, |cwd| sep.width() + cwd.width());
    if full_width <= inner_width {
        let mut spans = vec![
            Span::styled("ox", ctx.theme.overlay.title),
            Span::styled(sep.clone(), ctx.theme.chrome.muted),
            Span::styled(model.to_owned(), ctx.theme.chrome.muted),
        ];
        if let Some(cwd) = app.cwd() {
            spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
            spans.push(Span::styled(cwd.to_owned(), ctx.theme.chrome.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), inner);
        return;
    }

    if inner_width == 0 {
        return;
    }
    let ox_w = "ox".width();
    if ox_w + sep.width() >= inner_width {
        let fitted = truncate_to_width("ox", inner_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.overlay.title))),
            inner,
        );
        return;
    }

    let mut spans = vec![
        Span::styled("ox", ctx.theme.overlay.title),
        Span::styled(sep.clone(), ctx.theme.chrome.muted),
    ];
    let after_ox = inner_width - ox_w - sep.width();
    if let Some(cwd) = app.cwd()
        && model.width() + sep.width() + 4 <= after_ox
    {
        let cwd_budget = after_ox - model.width() - sep.width();
        spans.push(Span::styled(model.to_owned(), ctx.theme.chrome.muted));
        spans.push(Span::styled(sep.clone(), ctx.theme.chrome.muted));
        spans.push(Span::styled(
            truncate_to_width(cwd, cwd_budget, ascii),
            ctx.theme.chrome.muted,
        ));
    } else {
        spans.push(Span::styled(
            truncate_to_width(model, after_ox, ascii),
            ctx.theme.chrome.muted,
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn contextual_hint_text(hint_text: &str) -> String {
    format!("Tip: {hint_text}  (Esc to dismiss)")
}

fn compute_hint_height(app: &App, config: &TuiConfig, area_width: u16) -> u16 {
    let Some(hint) = app.active_hint() else {
        return 1;
    };
    let inner_width = usize::from(
        inset_horizontal(Rect::new(0, 0, area_width, 1), config.layout.padding_x).width,
    );
    let rows = wrap_raw_line_ranges(&contextual_hint_text(&hint.text), inner_width).len();
    u16::try_from(rows)
        .unwrap_or(MAX_HINT_ROWS)
        .clamp(1, MAX_HINT_ROWS)
}

fn wrap_contextual_hint(text: &str, width: usize, style: Style, ascii: bool) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let line = Line::from(Span::styled(text.to_owned(), style));
    let mut wrapped = wrap_line(&line, &WrapOptions::new(width));
    let max_rows = usize::from(MAX_HINT_ROWS);
    if wrapped.len() <= max_rows {
        return wrapped;
    }

    let overflow_text = wrapped[max_rows - 1..]
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ");
    wrapped.truncate(max_rows - 1);
    wrapped.push(Line::from(Span::styled(
        truncate_to_width(&overflow_text, width, ascii),
        style,
    )));
    wrapped
}

fn render_hints(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    let ascii = config.glyphs.is_ascii();
    if let Some(hint) = app.active_hint() {
        let lines = wrap_contextual_hint(
            &contextual_hint_text(&hint.text),
            inner_width,
            ctx.theme.chrome.muted,
            ascii,
        );
        frame.render_widget(Paragraph::new(lines), inner);
    } else {
        let line = fit_hint_bar(
            None,
            HINT_ITEMS,
            &config.glyphs.status_separator,
            ctx.theme.chrome.muted,
            inner_width,
            ascii,
        );
        frame.render_widget(Paragraph::new(line), inner);
    }
}

fn render_subagent_strip(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    let ascii = config.glyphs.is_ascii();
    let sep = &config.glyphs.status_separator;
    let running_glyph = running_tool_glyph(app);
    let mut spans = Vec::new();

    for (idx, subagent) in app.subagents().iter().enumerate() {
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

    let total_width: usize = spans.iter().map(Span::width).sum();
    if total_width > inner_width {
        let flat: String = spans.iter().map(|span| span.content.as_ref()).collect();
        let fitted = truncate_to_width(&flat, inner_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, ctx.theme.chrome.muted))),
            inner,
        );
    } else {
        frame.render_widget(Paragraph::new(Line::from(spans)), inner);
    }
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
    let spinner = spinner_frame(app);
    let inner = inset_horizontal(area, config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    let spinner_prefix = format!("{spinner} ");
    let elapsed = app.elapsed_turn_secs().map(|secs| format!(" ({secs}s)"));
    let total_width = spinner_prefix.width()
        + label.width()
        + elapsed
            .as_deref()
            .map_or(0, unicode_width::UnicodeWidthStr::width);

    if total_width <= inner_width {
        let mut spans = vec![
            Span::styled(spinner_prefix, ctx.theme.tool.running),
            Span::styled(label, ctx.theme.overlay.title),
        ];
        if let Some(secs_text) = elapsed {
            spans.push(Span::styled(secs_text, ctx.theme.chrome.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), inner);
        return;
    }

    if inner_width == 0 {
        return;
    }
    let prefix_w = spinner_prefix.width();
    if prefix_w >= inner_width {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(spinner, inner_width, ascii),
                ctx.theme.tool.running,
            ))),
            inner,
        );
        return;
    }

    let remaining = inner_width - prefix_w;
    let mut spans = vec![Span::styled(spinner_prefix, ctx.theme.tool.running)];
    if let Some(secs_text) = elapsed
        && secs_text.width() + 4 <= remaining
    {
        let label_budget = remaining - secs_text.width();
        spans.push(Span::styled(
            truncate_to_width(&label, label_budget, ascii),
            ctx.theme.overlay.title,
        ));
        spans.push(Span::styled(secs_text, ctx.theme.chrome.muted));
    } else {
        spans.push(Span::styled(
            truncate_to_width(&label, remaining, ascii),
            ctx.theme.overlay.title,
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

#[cfg(test)]
mod tests;
