//! Pure unified dock layout engine and shared dock chrome rendering.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::agents_pane::{AgentsPaneRenderCtx, render_agents_pane};
use super::chrome::{build_notice_parts, render_status_message};
use super::diff_pane::{DiffPaneRenderCtx, render_diff_pane};
use super::plugin_view::{PluginViewRenderCtx, render_plugin_view};
use super::primitives::{bordered_block, split_fullscreen_frame};
use super::render_main_layout;
use super::resume::{ResumeRenderCtx, render_resume};
use super::side_chat::{SideChatRenderCtx, render_side_chat};
use crate::app::{App, DockSlot, DockState, FocusTarget, NormalFocus, NoticeSurface, PaneKind};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::plugin_render::plugin_view_body_size;
use crate::render::statusline::{render_statusline_with_hits, statusline_height};
use crate::style::config::{LayoutSlot, TuiConfig, TuiLayoutConfig};
use crate::style::theme::RenderCtx;

pub(crate) const MIN_SIDE_DOCK_COLS: u16 = 16;
pub(crate) const MIN_PRIMARY_ROWS: u16 = 10;
pub(crate) const MIN_BOTTOM_DOCK_ROWS: u16 = 6;
pub(crate) const MIN_PLUGIN_VIEW_BOTTOM_ROWS: u16 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockLayout {
    pub primary: Rect,
    pub left: Option<Rect>,
    pub right: Option<Rect>,
    pub bottom: Option<Rect>,
    /// Logical [`DockSlot`] rendered inside [`Self::bottom`] (either [`DockSlot::Bottom`] or a
    /// responsively demoted [`DockSlot::Left`] / [`DockSlot::Right`]).
    pub bottom_source: Option<DockSlot>,
    pub left_divider: Option<Rect>,
    pub right_divider: Option<Rect>,
    pub bottom_divider: Option<Rect>,
    /// Set when terminal height cannot fit the bottom dock and a focused dock pane takes over the
    /// full frame.
    pub narrow_fullscreen: Option<DockSlot>,
    /// True when [`PaneKind::Agents`] is visibly docked in a non-empty slot rect.
    pub agents_docked_visible: bool,
    /// True when `frame_area.width >= cfg.side_breakpoint` and side-by-side splits fit.
    pub is_wide: bool,
}

impl DockLayout {
    #[must_use]
    fn narrow_fullscreen_for(state: &DockState, slot: DockSlot) -> Self {
        Self {
            primary: Rect::ZERO,
            left: None,
            right: None,
            bottom: None,
            bottom_source: None,
            left_divider: None,
            right_divider: None,
            bottom_divider: None,
            narrow_fullscreen: Some(slot),
            agents_docked_visible: state.slot(slot).active == Some(PaneKind::Agents),
            is_wide: false,
        }
    }

    #[must_use]
    pub const fn slot_rect(&self, slot: DockSlot) -> Option<Rect> {
        match slot {
            DockSlot::Left => self.left,
            DockSlot::Right => self.right,
            DockSlot::Bottom => self.bottom,
        }
    }

    #[must_use]
    pub fn is_slot_visible(&self, slot: DockSlot) -> bool {
        self.slot_rect(slot).is_some()
            || self.bottom_source == Some(slot)
            || self.narrow_fullscreen == Some(slot)
    }
}

/// Computes deterministic dock slot rectangles and dividers without mutating [`DockState`].
///
/// When terminal width cannot fit open side panes alongside `min_primary_cols`, side panes
/// responsively demote into the bottom dock (using `bottom.ratio`) whenever terminal height allows
/// `MIN_PRIMARY_ROWS + MIN_BOTTOM_DOCK_ROWS + 1`. Widening the terminal restores the original side
/// docks automatically without altering persisted state.
#[must_use]
pub fn compute_dock_layout(
    frame_area: Rect,
    state: &DockState,
    focus: NormalFocus,
    cfg: &TuiLayoutConfig,
) -> DockLayout {
    let want_left = state.left.is_renderable();
    let want_right = state.right.is_renderable();
    let want_bottom = state.bottom.is_renderable();
    let physical_min_width = cfg
        .min_primary_cols
        .saturating_add(MIN_SIDE_DOCK_COLS)
        .saturating_add(1);
    let effective_breakpoint = cfg.side_breakpoint.max(physical_min_width);
    let can_fit_side = frame_area.width >= effective_breakpoint;

    if !can_fit_side {
        return compute_narrow_layout(frame_area, state, focus, want_left, want_right, want_bottom);
    }

    let (left_w, right_w) = resolve_side_widths(
        frame_area.width,
        want_left,
        state.left.ratio,
        want_right,
        state.right.ratio,
        focus,
        cfg.min_primary_cols,
    );

    let demoted_side = if want_left && left_w == 0 {
        Some(DockSlot::Left)
    } else if want_right && right_w == 0 {
        Some(DockSlot::Right)
    } else {
        None
    };

    let mut x = frame_area.x;
    let (left, left_divider) = if left_w > 0 {
        let rect = Rect::new(x, frame_area.y, left_w, frame_area.height);
        x = x.saturating_add(left_w);
        let div = Rect::new(x, frame_area.y, 1, frame_area.height);
        x = x.saturating_add(1);
        (Some(rect), Some(div))
    } else {
        (None, None)
    };

    let right_reserved = if right_w > 0 {
        right_w.saturating_add(1)
    } else {
        0
    };
    let center_w = frame_area
        .right()
        .saturating_sub(x)
        .saturating_sub(right_reserved);
    let center = Rect::new(x, frame_area.y, center_w, frame_area.height);
    x = x.saturating_add(center_w);

    let (right_divider, right) = if right_w > 0 {
        let div = Rect::new(x, frame_area.y, 1, frame_area.height);
        x = x.saturating_add(1);
        let rect = Rect::new(x, frame_area.y, right_w, frame_area.height);
        (Some(div), Some(rect))
    } else {
        (None, None)
    };

    let bottom_candidate = if want_bottom {
        Some(DockSlot::Bottom)
    } else {
        demoted_side
    };
    let (primary, bottom_divider, bottom, bottom_source) =
        split_center_with_bottom(center, state, bottom_candidate);

    if bottom.is_none()
        && let NormalFocus::Dock(slot) = focus
        && bottom_candidate == Some(slot)
    {
        return DockLayout::narrow_fullscreen_for(state, slot);
    }

    let agents_docked_visible = is_agents_visible(state, left, right, bottom_source, None);

    DockLayout {
        primary,
        left,
        right,
        bottom,
        bottom_source,
        left_divider,
        right_divider,
        bottom_divider,
        narrow_fullscreen: None,
        agents_docked_visible,
        is_wide: true,
    }
}

fn compute_narrow_layout(
    frame_area: Rect,
    state: &DockState,
    focus: NormalFocus,
    want_left: bool,
    want_right: bool,
    want_bottom: bool,
) -> DockLayout {
    let bottom_candidate = match focus {
        NormalFocus::Dock(slot) if state.slot(slot).is_renderable() => Some(slot),
        _ if want_bottom => Some(DockSlot::Bottom),
        _ if want_right => Some(DockSlot::Right),
        _ if want_left => Some(DockSlot::Left),
        _ => None,
    };

    if let Some(source) = bottom_candidate {
        let (primary, bottom_divider, bottom, bottom_source) =
            split_center_with_bottom(frame_area, state, Some(source));
        if bottom.is_some() {
            let agents_docked_visible = is_agents_visible(state, None, None, bottom_source, None);
            return DockLayout {
                primary,
                left: None,
                right: None,
                bottom,
                bottom_source,
                left_divider: None,
                right_divider: None,
                bottom_divider,
                narrow_fullscreen: None,
                agents_docked_visible,
                is_wide: false,
            };
        }

        if let NormalFocus::Dock(slot) = focus
            && state.slot(slot).is_renderable()
        {
            return DockLayout::narrow_fullscreen_for(state, slot);
        }
    }

    DockLayout {
        primary: frame_area,
        left: None,
        right: None,
        bottom: None,
        bottom_source: None,
        left_divider: None,
        right_divider: None,
        bottom_divider: None,
        narrow_fullscreen: None,
        agents_docked_visible: false,
        is_wide: false,
    }
}

fn resolve_side_widths(
    total_w: u16,
    want_left: bool,
    left_ratio: f32,
    want_right: bool,
    right_ratio: f32,
    focus: NormalFocus,
    min_primary_cols: u16,
) -> (u16, u16) {
    let desired = |ratio: f32| -> u16 {
        scale_u16(total_w, ratio, MIN_SIDE_DOCK_COLS).max(MIN_SIDE_DOCK_COLS)
    };
    let max_single = total_w.saturating_sub(min_primary_cols.saturating_add(1));
    let fit_single = |ratio: f32| -> u16 {
        let w = desired(ratio).min(max_single);
        if w >= MIN_SIDE_DOCK_COLS { w } else { 0 }
    };

    match (want_left, want_right) {
        (false, false) => (0, 0),
        (true, false) => (fit_single(left_ratio), 0),
        (false, true) => (0, fit_single(right_ratio)),
        (true, true) => {
            let dl = desired(left_ratio);
            let dr = desired(right_ratio);
            let avail_both = total_w.saturating_sub(min_primary_cols.saturating_add(2));
            if dl.saturating_add(dr) <= avail_both {
                return (dl, dr);
            }
            if avail_both >= MIN_SIDE_DOCK_COLS.saturating_mul(2) {
                let sum = u32::from(dl) + u32::from(dr);
                let shrunk_l = u16::try_from(u32::from(avail_both) * u32::from(dl) / sum)
                    .unwrap_or(MIN_SIDE_DOCK_COLS)
                    .clamp(
                        MIN_SIDE_DOCK_COLS,
                        avail_both.saturating_sub(MIN_SIDE_DOCK_COLS),
                    );
                let shrunk_r = avail_both.saturating_sub(shrunk_l);
                if shrunk_l >= MIN_SIDE_DOCK_COLS && shrunk_r >= MIN_SIDE_DOCK_COLS {
                    return (shrunk_l, shrunk_r);
                }
            }
            if focus == NormalFocus::Dock(DockSlot::Left) {
                (fit_single(left_ratio), 0)
            } else {
                (0, fit_single(right_ratio))
            }
        }
    }
}

fn min_bottom_dock_rows(state: &DockState, source: DockSlot) -> u16 {
    if state.slot(source).active == Some(PaneKind::PluginView) {
        MIN_PLUGIN_VIEW_BOTTOM_ROWS
    } else {
        MIN_BOTTOM_DOCK_ROWS
    }
}

fn split_center_with_bottom(
    center: Rect,
    state: &DockState,
    source: Option<DockSlot>,
) -> (Rect, Option<Rect>, Option<Rect>, Option<DockSlot>) {
    let Some(source) = source else {
        return (center, None, None, None);
    };
    let min_bottom = min_bottom_dock_rows(state, source);
    if center.height
        < MIN_PRIMARY_ROWS
            .saturating_add(min_bottom)
            .saturating_add(1)
    {
        return (center, None, None, None);
    }
    let desired_h = scale_u16(center.height, state.bottom.ratio, min_bottom);
    let max_bottom = center
        .height
        .saturating_sub(MIN_PRIMARY_ROWS.saturating_add(1));
    let bottom_h = desired_h.clamp(min_bottom, max_bottom);
    let primary_h = center.height.saturating_sub(bottom_h.saturating_add(1));

    let primary = Rect::new(center.x, center.y, center.width, primary_h);
    let div = Rect::new(
        center.x,
        center.y.saturating_add(primary_h),
        center.width,
        1,
    );
    let bottom = Rect::new(
        center.x,
        center.y.saturating_add(primary_h).saturating_add(1),
        center.width,
        bottom_h,
    );
    (primary, Some(div), Some(bottom), Some(source))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "scaled value is checked finite, positive, and bounded by u16 total"
)]
fn scale_u16(total: u16, ratio: f32, fallback: u16) -> u16 {
    let px = (f32::from(total) * ratio).round();
    if px.is_finite() && px > 0.0 {
        (px as u16).min(total)
    } else {
        fallback
    }
}

fn is_agents_visible(
    state: &DockState,
    left: Option<Rect>,
    right: Option<Rect>,
    bottom_source: Option<DockSlot>,
    narrow_fullscreen: Option<DockSlot>,
) -> bool {
    (left.is_some() && state.left.active == Some(PaneKind::Agents))
        || (right.is_some() && state.right.active == Some(PaneKind::Agents))
        || bottom_source.is_some_and(|slot| state.slot(slot).active == Some(PaneKind::Agents))
        || narrow_fullscreen.is_some_and(|slot| state.slot(slot).active == Some(PaneKind::Agents))
}

#[derive(Clone, Copy)]
pub(super) struct DockFrame<'a> {
    pub(super) slot: DockSlot,
    pub(super) inner: Rect,
    pub(super) ctx: RenderCtx<'a>,
    pub(super) focused: bool,
    pub(super) border_style: Style,
    pub(super) ascii: bool,
}

#[must_use]
fn narrow_fullscreen_statusline_height(app: &App, cfg: &TuiLayoutConfig, frame_height: u16) -> u16 {
    let sl_h = if cfg.slots.contains(&LayoutSlot::Statusline) {
        statusline_height(app)
    } else {
        0
    };
    if sl_h > 0 && frame_height > sl_h {
        sl_h
    } else {
        0
    }
}

#[must_use]
pub(crate) fn plugin_view_dock_body_size(app: &App, terminal_size: (u16, u16)) -> (u16, u16) {
    let frame_area = Rect::new(0, 0, terminal_size.0, terminal_size.1);
    let mut projected = app.dock().clone();
    let cfg = &app.tui_config().layout;
    let target_slot = projected.open_pane(PaneKind::PluginView, cfg.panes.plugin_view);
    let layout = compute_dock_layout(frame_area, &projected, NormalFocus::Dock(target_slot), cfg);
    let slot_area = if layout.narrow_fullscreen == Some(target_slot) {
        let used_sl_h = narrow_fullscreen_statusline_height(app, cfg, frame_area.height);
        Rect::new(
            frame_area.x,
            frame_area.y,
            frame_area.width,
            frame_area.height.saturating_sub(used_sl_h),
        )
    } else if layout.bottom_source == Some(target_slot) {
        layout.bottom.unwrap_or(frame_area)
    } else {
        layout.slot_rect(target_slot).unwrap_or(frame_area)
    };
    let inner = bordered_block(Borders::ALL, true, Style::default(), true, 1).inner(slot_area);
    plugin_view_body_size((inner.width, inner.height))
}

#[must_use]
pub fn statusline_slot_width(app: &App, terminal_width: u16) -> u16 {
    let focus = match app.focus_target() {
        FocusTarget::Normal(normal) => normal,
        FocusTarget::Fullscreen | FocusTarget::Overlay => NormalFocus::Primary,
    };
    let layout = compute_dock_layout(
        Rect::new(0, 0, terminal_width, 40),
        app.dock(),
        focus,
        &app.tui_config().layout,
    );
    if layout.narrow_fullscreen.is_some() {
        terminal_width
    } else {
        layout.primary.width
    }
}

pub(super) fn render_docked_workspace(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    frame_area: Rect,
    hits: &mut HitMap,
) {
    let focus = match app.focus_target() {
        FocusTarget::Normal(normal) => normal,
        FocusTarget::Fullscreen | FocusTarget::Overlay => NormalFocus::Primary,
    };
    let layout = compute_dock_layout(frame_area, app.dock(), focus, &config.layout);
    app.record_dock_layout(frame_area, layout);

    if let Some(slot) = layout.narrow_fullscreen {
        render_narrow_fullscreen(app, slot, ctx, config, frame, frame_area, hits);
        return;
    }

    let hidden_side_chat =
        app.side_chat().is_some() && !app.dock().is_pane_active(PaneKind::SideChat);
    let show_side_badge = hidden_side_chat
        || (!layout.is_wide
            && (app.side_chat().is_some()
                || app.is_diff_pane_open()
                || app.is_agents_pane_open()
                || app.is_resume_picker_open()
                || app.is_plugin_view_open()));
    render_main_layout(
        app,
        config,
        show_side_badge,
        layout.agents_docked_visible,
        frame,
        layout.primary,
        hits,
    );

    let ascii = config.glyphs.is_ascii();
    if let Some(div) = layout.left_divider {
        render_dock_divider(app, DockSlot::Left, ctx, ascii, frame, div, hits);
    }
    if let Some(div) = layout.right_divider {
        render_dock_divider(app, DockSlot::Right, ctx, ascii, frame, div, hits);
    }
    if let Some(div) = layout.bottom_divider {
        render_dock_divider(app, DockSlot::Bottom, ctx, ascii, frame, div, hits);
    }

    let slot_ctx = DockSlotRenderCtx {
        app,
        render: ctx,
        config,
        wide: layout.is_wide,
    };
    if let Some(rect) = layout.left {
        render_dock_slot(slot_ctx, DockSlot::Left, frame, rect, hits);
    }
    if let Some(rect) = layout.right {
        render_dock_slot(slot_ctx, DockSlot::Right, frame, rect, hits);
    }
    if let Some(rect) = layout.bottom {
        let source = layout.bottom_source.unwrap_or(DockSlot::Bottom);
        render_dock_slot(slot_ctx, source, frame, rect, hits);
    }
}

fn render_narrow_fullscreen(
    app: &App,
    slot: DockSlot,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    frame_area: Rect,
    hits: &mut HitMap,
) {
    let ascii = config.glyphs.is_ascii();
    let notice_parts = build_notice_parts(app, ctx, config);
    let used_sl_h = narrow_fullscreen_statusline_height(app, &config.layout, frame_area.height);
    let notice = notice_parts
        .as_ref()
        .filter(|_| frame_area.height > used_sl_h.saturating_add(1));

    let [pane_area, notice_area, sl_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(u16::from(notice.is_some())),
        Constraint::Length(used_sl_h),
    ])
    .areas(frame_area);
    render_dock_slot(
        DockSlotRenderCtx {
            app,
            render: ctx,
            config,
            wide: false,
        },
        slot,
        frame,
        pane_area,
        hits,
    );
    if let Some(notice) = notice {
        _ = render_status_message(notice, ctx, ascii, frame, notice_area, hits);
    }
    if used_sl_h > 0 {
        render_statusline_with_hits(app, frame, sl_area, hits);
    }
}

fn render_dock_divider(
    app: &App,
    slot: DockSlot,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = if app.is_dragging_divider(slot) {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    if slot.is_horizontal_split() {
        let ch = if ascii { "|" } else { "│" };
        let lines: Vec<Line<'static>> = (0..area.height)
            .map(|_| Line::from(Span::styled(ch, style)))
            .collect();
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        let ch = if ascii { "-" } else { "─" };
        let line = Line::from(Span::styled(ch.repeat(usize::from(area.width)), style));
        frame.render_widget(Paragraph::new(line), area);
    }
    hits.push(area, HitTarget::DockDivider(slot));
}

#[derive(Clone, Copy)]
struct DockSlotRenderCtx<'a> {
    app: &'a App,
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
    wide: bool,
}

fn render_dock_slot(
    view: DockSlotRenderCtx<'_>,
    slot: DockSlot,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let DockSlotRenderCtx {
        app,
        render,
        config,
        wide,
    } = view;
    let Some(active) = app.dock().slot(slot).active else {
        return;
    };
    let Some(pane) = render_dock_frame(slot, app, render, config, frame, area, hits) else {
        return;
    };

    match active {
        PaneKind::Agents => {
            render_agents_pane(AgentsPaneRenderCtx { app, pane, config }, frame, hits);
        }
        PaneKind::SideChat => {
            if let Some(side) = app.side_chat() {
                render_side_chat(
                    SideChatRenderCtx {
                        app,
                        side,
                        pane,
                        config,
                        wide,
                    },
                    frame,
                    hits,
                );
            }
        }
        PaneKind::Diff => {
            if let Some(diff) = app.diff_pane() {
                render_diff_pane(
                    DiffPaneRenderCtx {
                        app,
                        diff,
                        pane,
                        config,
                        wide,
                    },
                    frame,
                    hits,
                );
            }
        }
        PaneKind::Sessions => {
            if let Some(state) = app.resume() {
                let [content_area, footer_area] = split_fullscreen_frame(pane.inner);
                render_resume(
                    ResumeRenderCtx {
                        app,
                        state,
                        render: pane.ctx,
                        config,
                    },
                    frame,
                    content_area,
                    footer_area,
                    hits,
                );
            }
        }
        PaneKind::PluginView => {
            if let Some(state) = app.plugin_view() {
                let [content_area, footer_area] = split_fullscreen_frame(pane.inner);
                render_plugin_view(
                    PluginViewRenderCtx {
                        state,
                        notice: app.fullscreen_notice_for(NoticeSurface::PluginView),
                        render: pane.ctx,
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
}

fn render_dock_frame<'a>(
    slot: DockSlot,
    app: &App,
    render: RenderCtx<'a>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Option<DockFrame<'a>> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let ctx = RenderCtx {
        width: area.width,
        ..render
    };
    hits.push(area, HitTarget::DockPane(slot));

    let ascii = config.glyphs.is_ascii();
    let focused = app.focus_target() == FocusTarget::Normal(NormalFocus::Dock(slot));
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    let block = bordered_block(Borders::ALL, true, border_style, ascii, 1);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let dock_frame = DockFrame {
        slot,
        inner,
        ctx,
        focused,
        border_style,
        ascii,
    };
    render_dock_top_bar(&dock_frame, app, frame, area, hits);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    hits.push_selectable(inner);

    Some(dock_frame)
}

fn render_dock_top_bar(
    dock: &DockFrame<'_>,
    app: &App,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width < 6 {
        return;
    }
    let slot = dock.slot;
    let slot_state = app.dock().slot(slot);
    if slot_state.tabs.is_empty() {
        return;
    }

    let bar_area = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(2),
        1,
    );
    let bar_w = usize::from(bar_area.width);
    let close_glyph = if dock.ascii { "x" } else { "×" };
    let close_label = format!(" {close_glyph} ");
    let close_w = close_label.width();
    let tabs_budget = bar_w.saturating_sub(close_w);

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;

    for (idx, &pane) in slot_state.tabs.iter().enumerate() {
        let is_active = slot_state.active == Some(pane);
        let pane_label = pane.label();
        let label = format!(" {pane_label} ");
        let label_w = label.width();
        let sep_w = usize::from(idx > 0);
        if col + sep_w + label_w > tabs_budget {
            break;
        }
        if idx > 0 {
            let sep = if dock.ascii { "|" } else { "│" };
            spans.push(Span::styled(sep, dock.border_style));
            col += 1;
        }
        let style = if is_active {
            if dock.focused {
                dock.ctx.theme.overlay.title.add_modifier(Modifier::BOLD)
            } else {
                dock.ctx.theme.overlay.item.add_modifier(Modifier::BOLD)
            }
        } else {
            dock.ctx.theme.chrome.muted
        };
        hits.push_row_span(bar_area, 0, col, label_w, HitTarget::DockTab { slot, pane });
        spans.push(Span::styled(label, style));
        col += label_w;
    }

    let fill_w = bar_w.saturating_sub(col + close_w);
    if fill_w > 0 {
        let fill = if dock.ascii { "-" } else { "─" };
        spans.push(Span::styled(fill.repeat(fill_w), dock.border_style));
        col += fill_w;
    }
    if col + close_w <= bar_w {
        hits.push_row_span(bar_area, 0, col, close_w, HitTarget::DockClose(slot));
        spans.push(Span::styled(close_label, dock.ctx.theme.chrome.muted));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), bar_area);
}

pub(super) fn begin_dock_pane_header(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    focused: bool,
    busy: bool,
) -> (Vec<Span<'static>>, usize, Style) {
    let title_style = if focused {
        ctx.theme.overlay.title
    } else {
        ctx.theme.chrome.muted
    };
    let mut spans = Vec::new();
    let prefix_w = if busy {
        let spinner = config.glyphs.spinner_frame(app.spinner_tick());
        let prefix = format!("{spinner} ");
        let w = prefix.width();
        spans.push(Span::styled(prefix, ctx.theme.tool.running));
        w
    } else {
        0
    };
    (spans, prefix_w, title_style)
}

pub(super) fn push_right_aligned_span(
    spans: &mut Vec<Span<'static>>,
    remaining: usize,
    left_w: usize,
    text: impl Into<Cow<'static, str>>,
    style: Style,
) -> usize {
    let text = text.into();
    let gap = remaining.saturating_sub(left_w + text.width());
    spans.push(Span::raw(" ".repeat(gap)));
    spans.push(Span::styled(text, style));
    left_w + gap
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::{MIN_SIDE_DOCK_COLS, compute_dock_layout};
    use crate::app::{DockSlot, DockState, NormalFocus, PaneKind};
    use crate::style::config::TuiLayoutConfig;

    #[test]
    fn wide_layout_splits_left_primary_right_and_bottom_with_dividers() {
        let cfg = TuiLayoutConfig::default();
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);
        state.open_pane(PaneKind::Diff, DockSlot::Right);
        state.open_pane(PaneKind::SideChat, DockSlot::Bottom);

        let area = Rect::new(0, 0, 140, 40);
        let layout = compute_dock_layout(area, &state, NormalFocus::Primary, &cfg);

        assert!(layout.is_wide);
        assert!(layout.narrow_fullscreen.is_none());
        assert!(layout.agents_docked_visible);
        let left = layout.left.expect("left dock");
        let right = layout.right.expect("right dock");
        let bottom = layout.bottom.expect("bottom dock");
        assert!(layout.left_divider.is_some());
        assert!(layout.right_divider.is_some());
        assert!(layout.bottom_divider.is_some());
        assert!(layout.primary.width >= cfg.min_primary_cols);
        assert_eq!(
            left.width + 1 + layout.primary.width + 1 + right.width,
            area.width
        );
        assert_eq!(layout.primary.height + 1 + bottom.height, area.height);
    }

    #[test]
    fn narrow_terminal_demotes_side_pane_to_bottom_and_restores_when_widened() {
        let cfg = TuiLayoutConfig::default();
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);

        let wide_area = Rect::new(0, 0, 120, 30);
        let wide = compute_dock_layout(wide_area, &state, NormalFocus::Primary, &cfg);
        assert!(wide.is_wide);
        assert!(wide.left.is_some());
        assert!(wide.bottom.is_none());
        assert!(wide.agents_docked_visible);

        let narrow_tall = Rect::new(0, 0, cfg.side_breakpoint - 1, 30);
        let demoted = compute_dock_layout(narrow_tall, &state, NormalFocus::Primary, &cfg);
        assert!(!demoted.is_wide);
        assert!(demoted.left.is_none());
        assert!(demoted.bottom.is_some());
        assert_eq!(demoted.bottom_source, Some(DockSlot::Left));
        assert!(demoted.bottom_divider.is_some());
        assert!(demoted.agents_docked_visible);
        assert_eq!(
            demoted.primary.height + 1 + demoted.bottom.expect("bottom").height,
            narrow_tall.height
        );
        assert!(
            state.left.open,
            "responsive demotion must not mutate DockSlotState::open"
        );
        assert_eq!(
            state.slot_of(PaneKind::Agents),
            Some(DockSlot::Left),
            "responsive demotion must not mutate configured slot"
        );

        let restored = compute_dock_layout(wide_area, &state, NormalFocus::Primary, &cfg);
        assert!(restored.is_wide);
        assert!(restored.left.is_some());
        assert!(restored.bottom.is_none());
        assert_eq!(restored.bottom_source, None);
    }

    #[test]
    fn narrow_and_short_terminal_falls_back_to_primary_only_without_mutating_state() {
        let cfg = TuiLayoutConfig::default();
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);
        state.open_pane(PaneKind::Diff, DockSlot::Right);

        let area = Rect::new(0, 0, cfg.side_breakpoint - 1, 12);
        let layout = compute_dock_layout(area, &state, NormalFocus::Primary, &cfg);

        assert!(!layout.is_wide);
        assert!(layout.left.is_none());
        assert!(layout.right.is_none());
        assert!(layout.bottom.is_none());
        assert!(!layout.agents_docked_visible);
        assert_eq!(layout.primary, area);
        assert!(state.left.open);
        assert!(state.right.open);
    }

    #[test]
    fn wide_layout_shrinks_both_sides_proportionally_and_demotes_non_focused_when_tight() {
        let cfg = TuiLayoutConfig::default();
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);
        state.open_pane(PaneKind::Diff, DockSlot::Right);
        state.set_ratio(DockSlot::Left, 0.40);
        state.set_ratio(DockSlot::Right, 0.40);

        let mid = Rect::new(0, 0, 104, 30);
        let shrunk = compute_dock_layout(mid, &state, NormalFocus::Primary, &cfg);
        let left = shrunk.left.expect("left fits when shrunk");
        let right = shrunk.right.expect("right fits when shrunk");
        assert!(left.width >= MIN_SIDE_DOCK_COLS);
        assert!(right.width >= MIN_SIDE_DOCK_COLS);
        assert!(shrunk.primary.width >= cfg.min_primary_cols);

        let tight_cfg = TuiLayoutConfig {
            side_breakpoint: 80,
            min_primary_cols: 60,
            ..cfg
        };
        let tight = Rect::new(0, 0, 82, 30);
        let focused_left =
            compute_dock_layout(tight, &state, NormalFocus::Dock(DockSlot::Left), &tight_cfg);
        assert!(focused_left.left.is_some());
        assert!(focused_left.right.is_none());
        assert!(focused_left.bottom.is_some());
        assert_eq!(focused_left.bottom_source, Some(DockSlot::Right));

        let focused_right = compute_dock_layout(
            tight,
            &state,
            NormalFocus::Dock(DockSlot::Right),
            &tight_cfg,
        );
        assert!(focused_right.left.is_none());
        assert!(focused_right.right.is_some());
        assert!(focused_right.bottom.is_some());
        assert_eq!(focused_right.bottom_source, Some(DockSlot::Left));
    }

    #[test]
    fn custom_side_breakpoint_controls_demotion_without_starving_primary() {
        let mut state = DockState::default();
        state.open_pane(PaneKind::Agents, DockSlot::Left);

        let high_bp = TuiLayoutConfig {
            side_breakpoint: 140,
            ..TuiLayoutConfig::default()
        };
        let laptop = compute_dock_layout(
            Rect::new(0, 0, 120, 30),
            &state,
            NormalFocus::Primary,
            &high_bp,
        );
        assert!(!laptop.is_wide);
        assert!(laptop.left.is_none());
        assert_eq!(laptop.bottom_source, Some(DockSlot::Left));

        let monitor = compute_dock_layout(
            Rect::new(0, 0, 150, 30),
            &state,
            NormalFocus::Primary,
            &high_bp,
        );
        assert!(monitor.is_wide);
        assert!(monitor.left.is_some());
        assert!(monitor.bottom.is_none());

        let tiny_bp = TuiLayoutConfig {
            side_breakpoint: 20,
            min_primary_cols: 52,
            ..TuiLayoutConfig::default()
        };
        let cramped = compute_dock_layout(
            Rect::new(0, 0, 60, 30),
            &state,
            NormalFocus::Primary,
            &tiny_bp,
        );
        assert!(
            !cramped.is_wide,
            "physical minimum width must prevent starving primary"
        );
        assert!(cramped.left.is_none());
        assert_eq!(cramped.bottom_source, Some(DockSlot::Left));
        assert_eq!(cramped.primary.width, 60);
    }
}
