//! Pure Ratatui rendering for [`App`].

mod agents_pane;
mod chrome;
mod completion;
mod diff_pane;
mod disclosure;
mod dock;
mod entry_viewer;
mod hint_bar;
mod input;
mod overlay;
mod plugin_view;
mod primitives;
mod resume;
mod side_chat;
mod task_preview;
mod task_strip;
pub(crate) mod tool_call;
mod transcript;
mod welcome;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::Line;
use ratatui::widgets::Clear;

use self::chrome::{
    AboveInputChromePlan, AboveInputChromeRenderCtx, ActivityParts, StatusMessageParts,
    build_activity_parts, build_status_message_parts, plan_above_input_chrome,
    prepare_contextual_hint, prepared_hint_height, render_above_input_chrome, render_header,
    render_hints, render_session_breadcrumb,
};
use self::completion::{MAX_COMPLETION_ROWS, render_completion_popup};
pub(crate) use self::dock::MIN_PRIMARY_ROWS;
pub use self::dock::{DockLayout, compute_dock_layout, statusline_slot_width};
use self::hint_bar::{HintItem, nav_vertical_key, render_interactive_hint_bar};
#[cfg(test)]
pub(crate) use self::primitives::WIDE_SPLIT_MIN_WIDTH;
use self::primitives::{CHROME_LEFT_RAIL, inset_left, render_fullscreen_notice_footer};
pub(crate) use self::primitives::{inset_x, split_fullscreen_content, split_fullscreen_frame};
use self::task_strip::{TaskStripPlan, plan_task_strip, render_background_task_strip};
pub(crate) use self::transcript::is_focus_collapsible;
use crate::app::{App, FullscreenMode, RewindState, SessionTarget};
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget, RewindFooterAction};
use crate::render::selection::apply_selection_highlight;
use crate::render::statusline::{render_statusline_with_hits, statusline_height};
use crate::style::config::{Density, LayoutSlot, TuiConfig};
use crate::style::theme::RenderCtx;

const MIN_TRANSCRIPT_ROWS: u16 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedSlot {
    Configured(LayoutSlot),
    SessionBreadcrumb,
    AboveInputGap,
    AboveInputChrome,
    BackgroundTaskStrip,
    StatuslineGap,
}

struct LayoutPlanInputs<'a> {
    config: &'a TuiConfig,
    session_breadcrumb: bool,
    hint_height: u16,
    above_input_gap: bool,
    above_input_height: u16,
    input_height: u16,
    task_strip_height: u16,
    statusline_gap: bool,
    statusline_height: u16,
}

impl LayoutPlanInputs<'_> {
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
        let mut rows = 0u16;
        for &slot in &self.config.layout.slots {
            rows = rows.saturating_add(self.configured_slot_min_height(slot));
        }
        rows.saturating_add(u16::from(self.session_breadcrumb))
            .saturating_add(u16::from(self.above_input_gap))
            .saturating_add(self.above_input_height)
            .saturating_add(self.task_strip_height)
            .saturating_add(u16::from(self.statusline_gap))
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
    } else {
        dock::render_docked_workspace(app, ctx, config, frame, frame_area, &mut hits);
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
    let [content_area, footer_area] = split_fullscreen_frame(frame.area());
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
                render_rewind_footer(app, state, ctx, config, frame, footer_area, hits);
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
    app: &App,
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
    let expand_verb = if state.expand.default_expanded() {
        "collapse"
    } else {
        "expand"
    };
    let expand_hint = app
        .keymap()
        .compact_label(CommandId::ToggleExpand)
        .map(|key| format!("{key} {expand_verb}"));
    let cancel_hint = DismissPolicy::EscOrQ.hint_label("cancel");
    let mut items = Vec::with_capacity(6);
    items.push((HintItem::new(&turn_hint, 2), None));
    items.push((HintItem::new(&scroll_hint, 4), None));
    if let Some(hint) = expand_hint.as_deref() {
        items.push((
            HintItem::new(hint, 5),
            Some(HitTarget::RewindAction(RewindFooterAction::ToggleExpand)),
        ));
    }
    items.push((
        HintItem::new("Enter rewind", 0),
        Some(HitTarget::RewindAction(RewindFooterAction::Rewind)),
    ));
    items.push((
        HintItem::new("f fork", 3),
        Some(HitTarget::RewindAction(RewindFooterAction::Fork)),
    ));
    items.push((
        HintItem::new(&cancel_hint, 1),
        Some(HitTarget::RewindAction(RewindFooterAction::Cancel)),
    ));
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
    suppress_task_strip: bool,
    frame: &mut Frame,
    root_area: Rect,
    hits: &mut HitMap,
) {
    let ctx = RenderCtx {
        width: root_area.width,
        theme: app.theme(),
        expanded: app.expanded(),
    };
    let pending_steering = app.pending_steering();
    let has_explicit_hints_slot = config.layout.slots.contains(&LayoutSlot::Hints);
    let activity_parts = (app.is_busy() && config.chrome.activity_indicator)
        .then(|| build_activity_parts(app, config))
        .flatten();
    let status_message = build_status_message_parts(
        app,
        ctx,
        config,
        !pending_steering.is_empty(),
        !has_explicit_hints_slot,
    );

    let hint = has_explicit_hints_slot
        .then(|| prepare_contextual_hint(app, ctx, config))
        .flatten();
    let (slots, constraints, chrome_plan, task_strip_plan) = plan_main_layout(MainLayoutPlanCtx {
        app,
        config,
        root_area,
        hint_height: prepared_hint_height(hint.as_deref()),
        activity: activity_parts.as_ref(),
        status_message: status_message.as_ref(),
        pending_steering_len: pending_steering.len(),
        suppress_task_strip,
    });
    let areas = Layout::vertical(constraints).split(root_area);
    let (slots_out, show_jump_pill) = render_main_slots(
        MainSlotsCtx {
            app,
            ctx,
            config,
            show_side_badge,
            hint: hint.as_deref(),
            task_strip_plan: task_strip_plan.as_ref(),
        },
        &slots,
        &areas,
        frame,
        hits,
    );

    render_above_input_chrome(
        AboveInputChromeRenderCtx {
            app,
            ctx,
            config,
            plan: chrome_plan,
            pending_steering: &pending_steering,
            show_jump_pill,
            chrome_area: slots_out.above_input_chrome,
            transcript_area: slots_out.transcript,
        },
        frame,
        hits,
    );

    render_floating_pass(
        FloatingPassCtx {
            app,
            ctx,
            config,
            root_area,
            header_area: slots_out.header,
            input_area: slots_out.input,
        },
        frame,
        hits,
    );
}

#[derive(Clone, Copy)]
struct MainLayoutPlanCtx<'a> {
    app: &'a App,
    config: &'a TuiConfig,
    root_area: Rect,
    hint_height: u16,
    activity: Option<&'a ActivityParts<'a>>,
    status_message: Option<&'a StatusMessageParts<'a>>,
    pending_steering_len: usize,
    suppress_task_strip: bool,
}

fn plan_main_layout(
    ctx: MainLayoutPlanCtx<'_>,
) -> (
    Vec<ResolvedSlot>,
    Vec<Constraint>,
    AboveInputChromePlan<'_>,
    Option<TaskStripPlan>,
) {
    let MainLayoutPlanCtx {
        app,
        config,
        root_area,
        hint_height,
        activity,
        status_message,
        pending_steering_len,
        suppress_task_strip,
    } = ctx;
    let show_root_perm_banner = *app.focused_target() == SessionTarget::Root
        && !config.layout.slots.contains(&LayoutSlot::Header)
        && app.unfocused_pending_permission_count() > 0;
    let mut layout_inputs = LayoutPlanInputs {
        config,
        session_breadcrumb: *app.focused_target() != SessionTarget::Root || show_root_perm_banner,
        hint_height,
        above_input_gap: false,
        above_input_height: 0,
        input_height: input::compute_input_height(app.input(), &config.input, root_area.width),
        task_strip_height: 0,
        statusline_gap: false,
        statusline_height: statusline_height(app),
    };
    let chrome_budget = root_area
        .height
        .saturating_sub(layout_inputs.reserved_rows())
        .max(1);
    let rail_width = inset_left(root_area, CHROME_LEFT_RAIL).width;
    let chrome_plan = plan_above_input_chrome(
        activity,
        pending_steering_len,
        status_message,
        rail_width,
        chrome_budget,
    );
    layout_inputs.above_input_height = chrome_plan.height();
    let task_strip_budget = root_area
        .height
        .saturating_sub(layout_inputs.reserved_rows());
    let task_strip_plan = if suppress_task_strip {
        None
    } else {
        plan_task_strip(app, config, task_strip_budget)
    };
    layout_inputs.task_strip_height = task_strip_plan.as_ref().map_or(0, TaskStripPlan::height);
    layout_inputs.above_input_gap = config.chrome.density == Density::Normal
        && config.layout.slots.contains(&LayoutSlot::Transcript)
        && !app.entries().is_empty()
        && layout_inputs.reserved_rows().saturating_add(1) <= root_area.height;
    layout_inputs.statusline_gap = config.layout.slots.contains(&LayoutSlot::Statusline)
        && layout_inputs.statusline_height > 0
        && layout_inputs.task_strip_height > 0
        && layout_inputs.reserved_rows().saturating_add(1) <= root_area.height;
    let (slots, constraints) = build_layout_plan(&layout_inputs);
    (slots, constraints, chrome_plan, task_strip_plan)
}

fn build_layout_plan(inputs: &LayoutPlanInputs<'_>) -> (Vec<ResolvedSlot>, Vec<Constraint>) {
    let config = inputs.config;
    let above_input = [
        (inputs.above_input_gap, ResolvedSlot::AboveInputGap),
        (true, ResolvedSlot::AboveInputChrome),
    ];
    let below_input = [(
        inputs.task_strip_height > 0,
        ResolvedSlot::BackgroundTaskStrip,
    )];
    let extra = above_input.iter().filter(|&&(active, _)| active).count()
        + below_input.iter().filter(|&&(active, _)| active).count()
        + usize::from(inputs.session_breadcrumb)
        + usize::from(inputs.statusline_gap);
    let mut slots = Vec::with_capacity(config.layout.slots.len() + extra);
    let mut breadcrumb_inserted = !inputs.session_breadcrumb;
    let mut above_input_inserted = false;
    let mut below_input_inserted = false;

    for &slot in &config.layout.slots {
        if slot == LayoutSlot::Hints && inputs.hint_height == 0 {
            continue;
        }
        if slot == LayoutSlot::Input && !above_input_inserted {
            extend_active_slots(&mut slots, &above_input);
            above_input_inserted = true;
        }
        if slot == LayoutSlot::Statusline
            && inputs.statusline_gap
            && slots.last() == Some(&ResolvedSlot::BackgroundTaskStrip)
        {
            slots.push(ResolvedSlot::StatuslineGap);
        }
        slots.push(ResolvedSlot::Configured(slot));
        if slot == LayoutSlot::Header && !breadcrumb_inserted {
            slots.push(ResolvedSlot::SessionBreadcrumb);
            breadcrumb_inserted = true;
        }
        if slot == LayoutSlot::Input && !below_input_inserted {
            extend_active_slots(&mut slots, &below_input);
            below_input_inserted = true;
        }
    }

    if !breadcrumb_inserted {
        slots.insert(0, ResolvedSlot::SessionBreadcrumb);
    }

    if !above_input_inserted {
        extend_active_slots(&mut slots, &above_input);
    }
    if !below_input_inserted {
        extend_active_slots(&mut slots, &below_input);
    }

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
            | ResolvedSlot::SessionBreadcrumb
            | ResolvedSlot::AboveInputGap
            | ResolvedSlot::StatuslineGap => Constraint::Length(1),
            ResolvedSlot::Configured(LayoutSlot::Hints) => Constraint::Length(inputs.hint_height),
            ResolvedSlot::AboveInputChrome => Constraint::Length(inputs.above_input_height),
            ResolvedSlot::BackgroundTaskStrip => Constraint::Length(inputs.task_strip_height),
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

#[derive(Clone, Copy)]
struct MainSlotsCtx<'a> {
    app: &'a App,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    show_side_badge: bool,
    hint: Option<&'a [Line<'static>]>,
    task_strip_plan: Option<&'a TaskStripPlan>,
}

fn render_main_slots(
    render: MainSlotsCtx<'_>,
    slots: &[ResolvedSlot],
    areas: &[Rect],
    frame: &mut Frame,
    hits: &mut HitMap,
) -> (MainSlotAreas, bool) {
    let mut slots_out = MainSlotAreas::default();
    let mut show_jump_pill = false;

    for (&slot, &area) in slots.iter().zip(areas) {
        match slot {
            ResolvedSlot::Configured(LayoutSlot::Header) => {
                slots_out.header = Some(area);
                render_header(
                    render.app,
                    render.ctx,
                    render.config,
                    render.show_side_badge,
                    frame,
                    area,
                    hits,
                );
            }
            ResolvedSlot::SessionBreadcrumb => {
                render_session_breadcrumb(render.app, render.ctx, render.config, frame, area, hits);
            }
            ResolvedSlot::Configured(LayoutSlot::Transcript) => {
                slots_out.transcript = Some(area);
                show_jump_pill = transcript::render_transcript(
                    render.app,
                    render.ctx,
                    render.config,
                    frame,
                    area,
                    hits,
                );
            }
            ResolvedSlot::Configured(LayoutSlot::Input) => {
                slots_out.input = Some(area);
                input::render_input(render.app, render.ctx, render.config, frame, area, hits);
            }
            ResolvedSlot::Configured(LayoutSlot::Statusline) => {
                render_statusline_with_hits(render.app, frame, area, hits);
            }
            ResolvedSlot::Configured(LayoutSlot::Hints) => {
                render_hints(render.hint, frame, area);
            }
            ResolvedSlot::AboveInputChrome => {
                slots_out.above_input_chrome = Some(area);
            }
            ResolvedSlot::BackgroundTaskStrip => {
                if let Some(plan) = render.task_strip_plan {
                    render_background_task_strip(
                        render.app,
                        render.ctx,
                        render.config,
                        plan,
                        frame,
                        area,
                        hits,
                    );
                }
            }
            ResolvedSlot::AboveInputGap | ResolvedSlot::StatuslineGap => {}
        }
    }

    (slots_out, show_jump_pill)
}

#[derive(Clone, Copy, Default)]
struct MainSlotAreas {
    header: Option<Rect>,
    transcript: Option<Rect>,
    above_input_chrome: Option<Rect>,
    input: Option<Rect>,
}

#[derive(Clone, Copy)]
struct FloatingPassCtx<'a> {
    app: &'a App,
    ctx: RenderCtx<'a>,
    config: &'a TuiConfig,
    root_area: Rect,
    header_area: Option<Rect>,
    input_area: Option<Rect>,
}

enum FloatingAnchor {
    Above { top_y: u16, bottom_y: u16 },
    Below { top_y: u16, bottom_y: u16 },
}

fn render_floating_pass(pass: FloatingPassCtx<'_>, frame: &mut Frame, hits: &mut HitMap) {
    let FloatingPassCtx {
        app,
        ctx,
        config,
        root_area,
        header_area,
        input_area,
    } = pass;
    let (top_bound_y, bottom_bound_y, below_input) =
        match floating_anchor(root_area, header_area, input_area) {
            FloatingAnchor::Above { top_y, bottom_y } => (top_y, bottom_y, false),
            FloatingAnchor::Below { top_y, bottom_y } => (top_y, bottom_y, true),
        };
    let max_float_h = bottom_bound_y.saturating_sub(top_bound_y);
    if max_float_h == 0 || root_area.width == 0 {
        return;
    }

    let ascii = config.glyphs.is_ascii();
    if let Some(overlay) = app.overlay() {
        let chrome = overlay::OverlayChrome {
            search_icon: &config.glyphs.search,
            spinner: config.glyphs.spinner_frame(app.spinner_tick()),
            dismiss: overlay.dismiss_policy(),
            ascii,
        };
        let prepared = overlay::prepare_overlay(app, overlay, ctx, chrome, max_float_h);
        let h = prepared.height().min(max_float_h);
        let gap = u16::from(max_float_h > h);
        let y = if below_input {
            top_bound_y.saturating_add(gap)
        } else {
            bottom_bound_y
                .saturating_sub(h.saturating_add(gap))
                .max(top_bound_y)
        };
        let float_rect = Rect::new(root_area.x, y, root_area.width, h);
        let occlude_y = if below_input { top_bound_y } else { y };
        let occlude_rect = Rect::new(
            root_area.x,
            occlude_y,
            root_area.width,
            h.saturating_add(gap),
        );
        frame.render_widget(Clear, occlude_rect);
        hits.push(occlude_rect, HitTarget::OverlaySurface);
        prepared.render(frame, float_rect, hits);
        return;
    }

    if let Some(trigger) = app.active_trigger() {
        let desired_h = u16::try_from(trigger.candidates.len().min(MAX_COMPLETION_ROWS) + 1)
            .unwrap_or(u16::MAX);
        let h = desired_h.min(max_float_h);
        let y = if below_input {
            top_bound_y
        } else {
            bottom_bound_y.saturating_sub(h).max(top_bound_y)
        };
        let float_rect = Rect::new(root_area.x, y, root_area.width, h);
        frame.render_widget(Clear, float_rect);
        render_completion_popup(trigger, ctx, config, frame, float_rect, hits);
    }
}

fn floating_anchor(
    root_area: Rect,
    header_area: Option<Rect>,
    input_area: Option<Rect>,
) -> FloatingAnchor {
    let Some(input) = input_area else {
        let top_y = header_area
            .filter(|h| h.y == root_area.y && h.bottom() < root_area.bottom())
            .map_or(root_area.y, Rect::bottom);
        let bottom_y = header_area
            .filter(|h| h.bottom() == root_area.bottom() && h.y > top_y)
            .map_or(root_area.bottom(), |h| h.y);
        return FloatingAnchor::Above { top_y, bottom_y };
    };

    let top_above = header_area
        .filter(|h| h.bottom() <= input.y)
        .map_or(root_area.y, Rect::bottom);
    let avail_above = input.y.saturating_sub(top_above);

    let top_below = input.bottom();
    let bottom_below = header_area
        .filter(|h| h.y >= top_below)
        .map_or(root_area.bottom(), |h| h.y);
    let avail_below = bottom_below.saturating_sub(top_below);

    if avail_above < 3 && avail_below > avail_above {
        FloatingAnchor::Below {
            top_y: top_below,
            bottom_y: bottom_below,
        }
    } else {
        FloatingAnchor::Above {
            top_y: top_above,
            bottom_y: input.y,
        }
    }
}

#[cfg(test)]
mod tests;
