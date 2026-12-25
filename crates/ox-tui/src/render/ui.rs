//! Pure Ratatui rendering for [`App`].

mod chrome;
mod completion;
mod diff_pane;
mod disclosure;
mod entry_viewer;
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
pub(crate) mod tool_call;
mod transcript;
mod welcome;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};

use self::chrome::{
    ActivityNoticeLayout, HintPadding, build_activity_parts, build_notice_bar_parts,
    pending_steering_height, prepare_contextual_hint, prepared_hint_height,
    render_activity_and_notice_row, render_activity_indicator, render_header, render_hints,
    render_notice_bar, render_pending_steering, resolve_activity_notice_layout,
};
use self::completion::{MAX_COMPLETION_ROWS, render_completion_popup};
use self::hint_bar::{HintItem, nav_vertical_key, render_interactive_hint_bar};
pub(crate) use self::primitives::WIDE_SPLIT_MIN_WIDTH;
use self::primitives::render_fullscreen_notice_footer;
pub(crate) use self::side_pane::statusline_slot_width;
use self::task_strip::{
    plan_task_strip_for_viewport, planned_task_strip_height, render_background_task_strip,
};
use crate::app::{App, FullscreenMode, RewindState};
use crate::input::trigger::ActiveTrigger;
use crate::render::hit_map::{HitMap, HitTarget, RewindFooterAction};
use crate::render::selection::apply_selection_highlight;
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
    activity_top_margin: bool,
    pending_steering_rows: u16,
    input_height: u16,
    statusline_height: u16,
}

impl LayoutPlanInputs<'_> {
    fn has_transient_contextual_hint(&self) -> bool {
        self.has_active_hint && !self.config.layout.slots.contains(&LayoutSlot::Hints)
    }

    fn configured_slot_min_height(&self, slot: LayoutSlot) -> u16 {
        match slot {
            LayoutSlot::Header => 1,
            LayoutSlot::Transcript => MIN_TRANSCRIPT_ROWS,
            LayoutSlot::Input => self.input_height,
            LayoutSlot::Statusline => self.statusline_height,
            LayoutSlot::Hints => self.hint_height,
        }
    }

    fn reserved_rows(&self) -> u16 {
        reserved_rows_without_task_strip(self).saturating_add(self.task_strip_height)
    }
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
    } else if !side_pane::render_side_pane_layout(app, ctx, config, frame, frame_area, &mut hits) {
        let show_side_badge = app.side_chat().is_some() || app.is_diff_pane_open();
        render_main_layout(app, config, show_side_badge, frame, frame_area, &mut hits);
    }

    if app.mouse_capture() {
        app.update_screen_snapshot(frame.buffer_mut());
        if let Some(range) = app.active_selection() {
            apply_selection_highlight(frame.buffer_mut(), range);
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

        FullscreenMode::EntryViewer(state) => {
            entry_viewer::render_entry_viewer(
                entry_viewer::EntryViewerRenderCtx {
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
    let ascii = config.glyphs.is_ascii();
    let nav = nav_vertical_key(ascii);
    let turn_hint = format!("{nav} turn");
    let scroll_hint = format!("Shift+{nav} scroll");
    let items = [
        (HintItem::new(&turn_hint, 2), None),
        (HintItem::new(&scroll_hint, 4), None),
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
        ascii,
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
    let completion = app
        .overlay()
        .is_none()
        .then(|| app.active_trigger())
        .flatten();
    let pending_steering = app.pending_steering();
    let activity_parts = (app.is_busy() && config.chrome.activity_indicator)
        .then(|| build_activity_parts(app, config))
        .flatten();
    let notice_parts = build_notice_bar_parts(app, ctx, config, ascii);
    let activity_notice = resolve_activity_notice_layout(
        activity_parts.as_ref(),
        notice_parts.as_ref(),
        root_area.width,
    );

    let hint = prepare_contextual_hint(app, ctx, config);
    let mut layout_inputs = LayoutPlanInputs {
        config,
        overlay_height: None,
        completion,
        task_strip_height: 0,
        has_active_hint: hint.is_some(),
        hint_height: prepared_hint_height(hint.as_deref()),
        activity_notice,
        activity_top_margin: false,
        pending_steering_rows: pending_steering_height(&pending_steering),
        input_height: input::compute_input_height(app.input(), &config.input, root_area.width),
        statusline_height: statusline_height(app),
    };
    plan_overlay_height(app, ctx, root_area.height, &mut layout_inputs);
    let task_strip_plan = plan_task_strip_for_viewport(app, root_area.height, &mut layout_inputs);
    let overlay_top_margin =
        apply_optional_overlay_top_margin(root_area.height, &mut layout_inputs);
    let hint_padding = apply_optional_hint_padding(app, root_area.height, &mut layout_inputs);
    let activity_top_margin =
        apply_optional_activity_top_margin(app, root_area.height, &mut layout_inputs);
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
                render_hints(hint.as_deref(), ctx, config, hint_padding, frame, area);
            }

            ResolvedSlot::Overlay => {
                render_overlay_slot(app, ctx, config, overlay_top_margin, frame, area, hits);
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
                    let area = area_after_top_margin(area, activity_top_margin);
                    render_activity_and_notice_row(activity, notice, ctx, ascii, frame, area, hits);
                }
            }

            ResolvedSlot::ActivityIndicator => {
                if let Some(activity) = &activity_parts {
                    let area = area_after_top_margin(area, activity_top_margin);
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

fn plan_overlay_height(
    app: &App,
    ctx: RenderCtx<'_>,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) {
    let Some(overlay) = app.overlay() else {
        return;
    };
    let ascii = inputs.config.glyphs.is_ascii();
    let base_reserved = inputs.reserved_rows();
    let task_strip_reserve = if app.background_tasks().is_empty() {
        0
    } else {
        let min_overlay_height = overlay::overlay_height(app, overlay, ctx, 0, ascii);
        let task_strip_budget = viewport_height
            .saturating_sub(base_reserved)
            .saturating_sub(min_overlay_height);
        planned_task_strip_height(app, inputs.config, task_strip_budget)
    };
    let reserve = base_reserved
        .saturating_add(task_strip_reserve)
        .saturating_add(u16::from(overlay_has_preceding_slot(inputs)));
    let max_overlay_height = viewport_height.saturating_sub(reserve);
    inputs.overlay_height = Some(overlay::overlay_height(
        app,
        overlay,
        ctx,
        max_overlay_height,
        ascii,
    ));
}

fn apply_optional_overlay_top_margin(
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> bool {
    let Some(overlay_h) = inputs.overlay_height else {
        return false;
    };
    let fits = overlay_has_preceding_slot(inputs)
        && inputs.reserved_rows().saturating_add(1) <= viewport_height;
    if fits {
        inputs.overlay_height = Some(overlay_h.saturating_add(1));
    }
    fits
}

fn overlay_has_preceding_slot(inputs: &LayoutPlanInputs<'_>) -> bool {
    inputs
        .config
        .layout
        .slots
        .iter()
        .take_while(|&&slot| slot != LayoutSlot::Input)
        .any(|&slot| inputs.configured_slot_min_height(slot) > 0)
}

fn apply_optional_hint_padding(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> HintPadding {
    if !inputs.has_transient_contextual_hint() {
        return HintPadding::default();
    }
    let mut min_rows = inputs.reserved_rows();
    let top = !app.entries().is_empty() && min_rows.saturating_add(1) <= viewport_height;
    if top {
        inputs.hint_height = inputs.hint_height.saturating_add(1);
        min_rows = min_rows.saturating_add(1);
    }
    let has_lower_transient_row =
        inputs.activity_notice != ActivityNoticeLayout::None || inputs.pending_steering_rows > 0;
    let bottom = has_lower_transient_row && min_rows.saturating_add(1) <= viewport_height;
    if bottom {
        inputs.hint_height = inputs.hint_height.saturating_add(1);
    }
    HintPadding { top, bottom }
}

fn apply_optional_activity_top_margin(
    app: &App,
    viewport_height: u16,
    inputs: &mut LayoutPlanInputs<'_>,
) -> bool {
    let fits = activity_preceded_by_transcript(app, inputs)
        && inputs.reserved_rows().saturating_add(1) <= viewport_height;
    inputs.activity_top_margin = fits;
    fits
}

fn activity_preceded_by_transcript(app: &App, inputs: &LayoutPlanInputs<'_>) -> bool {
    if !matches!(
        inputs.activity_notice,
        ActivityNoticeLayout::ActivityOnly | ActivityNoticeLayout::CoLocated
    ) {
        return false;
    }
    if app.entries().is_empty()
        || inputs.overlay_height.is_some()
        || inputs.completion.is_some()
        || inputs.has_transient_contextual_hint()
    {
        return false;
    }
    inputs
        .config
        .layout
        .slots
        .iter()
        .copied()
        .take_while(|&slot| slot != LayoutSlot::Input)
        .filter(|&slot| inputs.configured_slot_min_height(slot) > 0)
        .last()
        == Some(LayoutSlot::Transcript)
}

fn reserved_rows_without_task_strip(inputs: &LayoutPlanInputs<'_>) -> u16 {
    let mut rows = 0u16;
    for &slot in &inputs.config.layout.slots {
        rows = rows.saturating_add(inputs.configured_slot_min_height(slot));
    }
    if inputs.has_transient_contextual_hint() {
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
        ActivityNoticeLayout::NoticeOnly => 1,
        ActivityNoticeLayout::ActivityOnly | ActivityNoticeLayout::CoLocated => {
            1 + u16::from(inputs.activity_top_margin)
        }
        ActivityNoticeLayout::Stacked => 2,
    };
    rows.saturating_add(activity_notice_h)
        .saturating_add(inputs.pending_steering_rows)
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let transient = [
        (inputs.overlay_height.is_some(), ResolvedSlot::Overlay),
        (inputs.completion.is_some(), ResolvedSlot::CompletionPopup),
        (
            inputs.has_transient_contextual_hint(),
            ResolvedSlot::ContextualHint,
        ),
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
            ResolvedSlot::Configured(LayoutSlot::Header) | ResolvedSlot::NoticeBar => {
                Constraint::Length(1)
            }
            ResolvedSlot::ActivityNoticeRow | ResolvedSlot::ActivityIndicator => {
                Constraint::Length(1 + u16::from(inputs.activity_top_margin))
            }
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
    top_margin: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if let Some(overlay) = app.overlay() {
        let overlay_area = area_after_top_margin(area, top_margin);
        overlay::render_overlay(
            app,
            overlay,
            ctx,
            overlay::OverlayChrome {
                search_icon: &config.glyphs.search,
                spinner: config.glyphs.spinner_frame(app.spinner_tick()),
                ascii: config.glyphs.is_ascii(),
            },
            frame,
            overlay_area,
            hits,
        );
    }
}

fn area_after_top_margin(area: Rect, top_margin: bool) -> Rect {
    if top_margin && area.height > 1 {
        Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        )
    } else {
        area
    }
}

#[cfg(test)]
mod tests;
