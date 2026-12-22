//! Pure Ratatui rendering for [`App`].

mod chrome;
mod completion;
mod diff_pane;
mod hint_bar;
mod input;
mod overlay;
mod plugin_view;
mod primitives;
mod resume;
mod side_chat;
mod side_pane;
mod task_preview;
mod task_strip;
mod tool_call;
mod transcript;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};

use self::chrome::{
    ActivityNoticeLayout, HintPadding, build_activity_parts, build_notice_bar_parts,
    compute_hint_height, contextual_hint_wants_bottom_pad, contextual_hint_wants_top_pad,
    pending_steering_height, render_activity_and_notice_row, render_activity_indicator,
    render_header, render_hints, render_notice_bar, render_pending_steering,
    resolve_activity_notice_layout,
};
use self::completion::{MAX_COMPLETION_ROWS, render_completion_popup};
use self::hint_bar::{HintItem, render_interactive_hint_bar};
pub(crate) use self::primitives::WIDE_SPLIT_MIN_WIDTH;
use self::primitives::render_fullscreen_notice_footer;
pub(crate) use self::side_pane::statusline_slot_width;
use self::task_strip::{plan_task_strip_for_viewport, render_background_task_strip};
use crate::app::{App, FullscreenMode, RewindState};
use crate::input::trigger::ActiveTrigger;
use crate::render::hit_map::{HitMap, HitTarget, RewindFooterAction};
use crate::render::statusline::{render_statusline_with_hits, statusline_height};
use crate::style::config::{LayoutSlot, TuiConfig};
use crate::style::theme::RenderCtx;

const MIN_TRANSCRIPT_ROWS: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    Overlay,
    CompletionPopup,
    BackgroundTaskStrip,
    ContextualHint,
    ActivityNoticeRow,
    ActivityIndicator,
    PendingSteering,
    NoticeBar,
}

struct LayoutPlanInputs<'a> {
    config: &'a TuiConfig,
    overlay_height: Option<u16>,
    completion: Option<&'a ActiveTrigger>,
    task_strip_height: u16,
    has_active_hint: bool,
    hint_height: u16,
    activity_notice: ActivityNoticeLayout,
    pending_steering_rows: u16,
    input_height: u16,
    statusline_height: u16,
}

pub fn render(app: &App, frame: &mut Frame) {
    let mut hits = app.take_hit_map();
    hits.clear();

    let frame_area = frame.area();
    let ctx = RenderCtx {
        width: frame_area.width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let config = app.tui_config();
    if let Some(mode) = app.fullscreen() {
        render_fullscreen(app, mode, ctx, config, frame, &mut hits);
        app.set_hit_map(hits);
        return;
    }

    if side_pane::render_side_pane_layout(app, ctx, config, frame, frame_area, &mut hits) {
        app.set_hit_map(hits);
        return;
    }

    let show_side_badge = app.side_chat().is_some() || app.is_diff_pane_open();
    render_main_layout(app, config, show_side_badge, frame, frame_area, &mut hits);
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
            if let Some(notice) = app.fullscreen_notice() {
                render_fullscreen_notice_footer(notice, ctx, config, frame, footer_area);
            } else {
                render_rewind_footer(state, ctx, config, frame, footer_area, hits);
            }
        }

        FullscreenMode::Resume(state) => {
            resume::render_resume(
                resume::ResumeRenderCtx {
                    app,
                    state,
                    render: ctx,
                    config,
                },
                frame,
                content_area,
                footer_area,
                hits,
            );
        }

        FullscreenMode::PluginView(state) => {
            plugin_view::render_plugin_view(
                plugin_view::PluginViewRenderCtx {
                    state,
                    notice: app.fullscreen_notice(),
                    render: ctx,
                    config,
                },
                frame,
                content_area,
                footer_area,
                hits,
            );
        }

        FullscreenMode::TaskPreview(state) => {
            task_preview::render_task_preview(
                task_preview::TaskPreviewRenderCtx {
                    app,
                    state,
                    render: ctx,
                    config,
                },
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
    let selected = state.selected_turn + 1;
    let total = state.turn_count;
    let file_count = state.cumulative_files_for_selected();
    let prefix = if file_count > 0 {
        let file_word = crate::pluralize(file_count, "file", "files");
        format!("Rewind [turn {selected}/{total}, {file_count} {file_word} to restore]")
    } else {
        format!("Rewind [turn {selected}/{total}]")
    };
    let items = [
        (HintItem::new("↑/↓ turn", 2), None),
        (HintItem::new("Shift+↑/↓ scroll", 4), None),
        (
            HintItem::new("Ctrl+O expand", 5),
            Some(HitTarget::RewindAction(RewindFooterAction::ToggleExpand)),
        ),
        (
            HintItem::new("Enter rewind", 0),
            Some(HitTarget::RewindAction(RewindFooterAction::Rewind)),
        ),
        (
            HintItem::new("f fork", 3),
            Some(HitTarget::RewindAction(RewindFooterAction::Fork)),
        ),
        (
            HintItem::new("Esc cancel", 1),
            Some(HitTarget::RewindAction(RewindFooterAction::Cancel)),
        ),
    ];
    render_interactive_hint_bar(
        Some((&prefix, ctx.theme.overlay.title)),
        &items,
        ctx.theme.chrome.muted,
        config.glyphs.is_ascii(),
        frame,
        area,
        hits,
    );
}

fn render_main_layout(
    app: &App,
    config: &TuiConfig,
    show_side_badge: bool,
    frame: &mut Frame,
    root_area: Rect,
    hits: &mut HitMap,
) {
    let ctx = RenderCtx {
        width: root_area.width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let ascii = config.glyphs.is_ascii();
    let input_height = input::compute_input_height(
        app.input(),
        app.pending_attachments(),
        &config.input,
        &config.glyphs.attachment,
        root_area.width,
    );
    let hint_height = compute_hint_height(app, ctx, config, root_area.width);
    let statusline_height = statusline_height(app);
    let completion = if app.overlay().is_none() {
        app.active_trigger()
    } else {
        None
    };

    let overlay_height = app
        .overlay()
        .map(|overlay| overlay::overlay_height(app, overlay, ctx, root_area.height, ascii));
    let pending_steering = app.pending_steering();
    let pending_steering_rows = pending_steering_height(&pending_steering);
    let activity_parts = (app.is_busy() && config.chrome.activity_indicator)
        .then(|| build_activity_parts(app, config))
        .flatten();
    let notice_parts = build_notice_bar_parts(app, ctx, config, ascii);
    let activity_notice = resolve_activity_notice_layout(
        activity_parts.as_ref(),
        notice_parts.as_ref(),
        root_area.width,
    );

    let mut layout_inputs = LayoutPlanInputs {
        config,
        overlay_height,
        completion,
        task_strip_height: 0,
        has_active_hint: app.active_hint().is_some(),
        hint_height,
        activity_notice,
        pending_steering_rows,
        input_height,
        statusline_height,
    };
    let task_strip_plan = plan_task_strip_for_viewport(app, root_area.height, &mut layout_inputs);
    let hint_padding = apply_optional_hint_padding(app, root_area.height, &mut layout_inputs);
    let (slots, constraints) = build_layout_plan(&layout_inputs);
    let areas = Layout::vertical(constraints).split(root_area);

    for (slot, area) in slots.into_iter().zip(areas.iter().copied()) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                render_header(app, ctx, config, show_side_badge, frame, area);
            }

            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                transcript::render_transcript(app, ctx, config, frame, area, hits);
            }

            ResolvedSlot::Configured(LayoutSlot::Input) => {
                input::render_input(app, ctx, config, frame, area, hits);
            }

            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline_with_hits(app, frame, area, hits);
            }

            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                render_hints(app, ctx, config, hint_padding, frame, area);
            }

            ResolvedSlot::Overlay => {
                render_overlay_slot(app, ctx, config, ascii, frame, area, hits);
            }

            ResolvedSlot::CompletionPopup => {
                if let Some(trigger) = completion {
                    render_completion_popup(trigger, ctx, config, frame, area, hits);
                }
            }

            ResolvedSlot::BackgroundTaskStrip => {
                if let Some(plan) = &task_strip_plan {
                    render_background_task_strip(app, ctx, config, plan, frame, area, hits);
                }
            }

            ResolvedSlot::ActivityNoticeRow => {
                if let (Some(activity), Some(notice)) = (&activity_parts, &notice_parts) {
                    render_activity_and_notice_row(activity, notice, ctx, ascii, frame, area, hits);
                }
            }

            ResolvedSlot::ActivityIndicator => {
                if let Some(activity) = &activity_parts {
                    render_activity_indicator(activity, ctx, ascii, frame, area);
                }
            }

            ResolvedSlot::PendingSteering => {
                render_pending_steering(&pending_steering, ctx, ascii, frame, area);
            }

            ResolvedSlot::NoticeBar => {
                if let Some(notice) = &notice_parts {
                    render_notice_bar(notice, ctx, ascii, frame, area, hits);
                }
            }
        }
    }
}

fn apply_optional_hint_padding(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> HintPadding {
    let mut min_rows =
        reserved_rows_without_task_strip(inputs).saturating_add(inputs.task_strip_height);
    let top = contextual_hint_wants_top_pad(app, inputs.config)
        && min_rows.saturating_add(1) <= viewport_height;
    if top {
        inputs.hint_height = inputs.hint_height.saturating_add(1);
        min_rows = min_rows.saturating_add(1);
    }
    let has_lower_transient_row =
        inputs.activity_notice != ActivityNoticeLayout::None || inputs.pending_steering_rows > 0;
    let bottom = contextual_hint_wants_bottom_pad(app, inputs.config, has_lower_transient_row)
        && min_rows.saturating_add(1) <= viewport_height;
    if bottom {
        inputs.hint_height = inputs.hint_height.saturating_add(1);
    }
    HintPadding { top, bottom }
}

fn reserved_rows_without_task_strip(inputs: &LayoutPlanInputs<'_>) -> u16 {
    let mut rows = 0u16;
    for &slot in &inputs.config.layout.slots {
        let slot_h = match slot {
            LayoutSlot::Header => 1,
            LayoutSlot::Transcript => MIN_TRANSCRIPT_ROWS,
            LayoutSlot::Input => inputs.input_height,
            LayoutSlot::Statusline => inputs.statusline_height,
            LayoutSlot::Hints => inputs.hint_height,
        };
        rows = rows.saturating_add(slot_h);
    }
    if inputs.has_active_hint && !inputs.config.layout.slots.contains(&LayoutSlot::Hints) {
        rows = rows.saturating_add(inputs.hint_height);
    }
    if let Some(overlay_h) = inputs.overlay_height {
        rows = rows.saturating_add(overlay_h);
    }
    if let Some(trigger) = inputs.completion {
        let completion_h = u16::try_from(trigger.candidates.len().min(MAX_COMPLETION_ROWS) + 1)
            .unwrap_or(u16::MAX);
        rows = rows.saturating_add(completion_h);
    }
    let activity_notice_h = match inputs.activity_notice {
        ActivityNoticeLayout::None => 0,
        ActivityNoticeLayout::NoticeOnly
        | ActivityNoticeLayout::ActivityOnly
        | ActivityNoticeLayout::CoLocated => 1,
        ActivityNoticeLayout::Stacked => 2,
    };
    rows.saturating_add(activity_notice_h)
        .saturating_add(inputs.pending_steering_rows)
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let needs_transient_hint =
        inputs.has_active_hint && !config.layout.slots.contains(&LayoutSlot::Hints);
    let transient = [
        (inputs.overlay_height.is_some(), ResolvedSlot::Overlay),
        (inputs.completion.is_some(), ResolvedSlot::CompletionPopup),
        (needs_transient_hint, ResolvedSlot::ContextualHint),
        (
            inputs.activity_notice == ActivityNoticeLayout::CoLocated,
            ResolvedSlot::ActivityNoticeRow,
        ),
        (
            matches!(
                inputs.activity_notice,
                ActivityNoticeLayout::NoticeOnly | ActivityNoticeLayout::Stacked
            ),
            ResolvedSlot::NoticeBar,
        ),
        (
            matches!(
                inputs.activity_notice,
                ActivityNoticeLayout::ActivityOnly | ActivityNoticeLayout::Stacked
            ),
            ResolvedSlot::ActivityIndicator,
        ),
        (
            inputs.pending_steering_rows > 0,
            ResolvedSlot::PendingSteering,
        ),
    ];
    let below_input = [(
        inputs.task_strip_height > 0,
        ResolvedSlot::BackgroundTaskStrip,
    )];
    let extra = transient.iter().filter(|&&(active, _)| active).count()
        + below_input.iter().filter(|&&(active, _)| active).count();
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut transients_inserted = false;
    let mut below_input_inserted = false;

    for &slot in &config.layout.slots {
        if slot == LayoutSlot::Input && !transients_inserted {
            extend_active_slots(&mut slots, &transient);
            transients_inserted = true;
        }
        slots.push(ResolvedSlot::Configured(slot));
        if slot == LayoutSlot::Input && !below_input_inserted {
            extend_active_slots(&mut slots, &below_input);
            below_input_inserted = true;
        }
    }

    if !transients_inserted {
        extend_active_slots(&mut slots, &transient);
    }
    if !below_input_inserted {
        extend_active_slots(&mut slots, &below_input);
    }

    let overlay_h = inputs.overlay_height.unwrap_or(0);
    let completion_h = inputs.completion.map_or(0, |t| {
        u16::try_from(t.candidates.len().min(MAX_COMPLETION_ROWS) + 1).unwrap_or(u16::MAX)
    });
    let constraints = slots
        .iter()
        .map(|slot| match slot {
            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                Constraint::Min(MIN_TRANSCRIPT_ROWS)
            }
            ResolvedSlot::Configured(LayoutSlot::Input) => Constraint::Length(inputs.input_height),
            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                Constraint::Length(inputs.statusline_height)
            }
            ResolvedSlot::Configured(LayoutSlot::Header)
            | ResolvedSlot::ActivityNoticeRow
            | ResolvedSlot::ActivityIndicator
            | ResolvedSlot::NoticeBar => Constraint::Length(1),
            ResolvedSlot::BackgroundTaskStrip => Constraint::Length(inputs.task_strip_height),
            ResolvedSlot::Configured(LayoutSlot::Hints) | ResolvedSlot::ContextualHint => {
                Constraint::Length(inputs.hint_height)
            }
            ResolvedSlot::Overlay => Constraint::Length(overlay_h),
            ResolvedSlot::CompletionPopup => Constraint::Length(completion_h),
            ResolvedSlot::PendingSteering => Constraint::Length(inputs.pending_steering_rows),
        })
        .collect();

    (slots, constraints)
}

fn extend_active_slots(slots: &mut Vec<ResolvedSlot>, entries: &[(bool, ResolvedSlot)]) {
    slots.extend(
        entries
            .iter()
            .filter(|&&(active, _)| active)
            .map(|&(_, slot)| slot),
    );
}

fn render_overlay_slot(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if let Some(overlay) = app.overlay() {
        overlay::render_overlay(
            app,
            overlay,
            ctx,
            overlay::OverlayChrome {
                search_icon: &config.glyphs.search,
                spinner: config.glyphs.spinner_frame(app.spinner_tick()),
                ascii,
            },
            frame,
            area,
            hits,
        );
    }
}

#[cfg(test)]
mod tests;
