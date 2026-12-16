//! Unified right-hand [`SidePane`] split and narrow-terminal fallback layout.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};

use super::diff_pane::{DiffPaneRenderCtx, render_diff_pane};
use super::side_chat::{SideChatRenderCtx, render_side_chat};
use super::{WIDE_SPLIT_MIN_WIDTH, render_main_layout};
use crate::app::{App, FocusTarget, NormalFocus, SidePane};
use crate::render::hit_map::HitMap;
use crate::render::statusline::{render_statusline, statusline_height};
use crate::style::config::{LayoutSlot, TuiConfig};
use crate::style::theme::RenderCtx;

const NARROW_SPLIT_MIN_HEIGHT: u16 = 20;
const CHAT_PANE_WIDTH_PERCENT: u16 = 42;
const DIFF_PANE_WIDTH_PERCENT: u16 = 33;
const DIFF_PANE_MIN_WIDTH: u16 = 34;
const DIFF_PANE_MAX_WIDTH: u16 = 64;

/// Computes the horizontal `[main_area, side_area]` split for `pane` on a wide terminal.
#[must_use]
pub(super) fn split_wide(pane: SidePane, area: Rect) -> [Rect; 2] {
    match pane {
        SidePane::Chat => Layout::horizontal([
            Constraint::Percentage(100 - CHAT_PANE_WIDTH_PERCENT),
            Constraint::Percentage(CHAT_PANE_WIDTH_PERCENT),
        ])
        .areas(area),
        SidePane::Diff => {
            let target =
                u16::try_from(u32::from(area.width) * u32::from(DIFF_PANE_WIDTH_PERCENT) / 100)
                    .unwrap_or(DIFF_PANE_MAX_WIDTH);
            let side_width = target
                .clamp(DIFF_PANE_MIN_WIDTH, DIFF_PANE_MAX_WIDTH)
                .min(area.width.saturating_sub(1));
            Layout::horizontal([Constraint::Min(1), Constraint::Length(side_width)]).areas(area)
        }
    }
}

/// Renders the active [`SidePane`] alongside or over the main layout when visible.
///
/// Returns `true` when this function rendered the frame, or `false` when the caller should render
/// the normal full-width main layout (with an optional header badge).
pub(super) fn render_side_pane_layout(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    frame_area: Rect,
    hits: &mut HitMap,
) -> bool {
    let Some(pane) = app.active_side_pane() else {
        return false;
    };

    let is_wide = frame_area.width >= WIDE_SPLIT_MIN_WIDTH;
    if is_wide {
        let [main_area, side_area] = split_wide(pane, frame_area);
        render_main_layout(app, config, frame, main_area, hits, false);
        render_pane_content(pane, app, ctx, config, true, frame, side_area, hits);
        return true;
    }

    match pane {
        SidePane::Chat if app.focus_target() == FocusTarget::Normal(NormalFocus::SideChat) => {
            if frame_area.height >= NARROW_SPLIT_MIN_HEIGHT {
                let [main_area, side_area] =
                    Layout::vertical([Constraint::Percentage(35), Constraint::Percentage(65)])
                        .areas(frame_area);
                render_main_layout(app, config, frame, main_area, hits, false);
                render_pane_content(pane, app, ctx, config, false, frame, side_area, hits);
            } else {
                render_narrow_fullscreen(pane, app, ctx, config, frame, frame_area, hits);
            }
            true
        }
        SidePane::Diff if app.focus_target() == FocusTarget::Normal(NormalFocus::DiffPane) => {
            render_narrow_fullscreen(pane, app, ctx, config, frame, frame_area, hits);
            true
        }
        SidePane::Chat | SidePane::Diff => false,
    }
}

fn render_narrow_fullscreen(
    pane: SidePane,
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    frame_area: Rect,
    hits: &mut HitMap,
) {
    let sl_h = if config.layout.slots.contains(&LayoutSlot::Statusline) {
        statusline_height(app)
    } else {
        0
    };
    if sl_h > 0 && frame_area.height > sl_h {
        let [side_area, sl_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(sl_h)]).areas(frame_area);
        render_pane_content(pane, app, ctx, config, false, frame, side_area, hits);
        render_statusline(app, frame, sl_area);
    } else {
        render_pane_content(pane, app, ctx, config, false, frame, frame_area, hits);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal render helper threading frame, layout area, hit map, and shared theme context"
)]
fn render_pane_content(
    pane: SidePane,
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    wide: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    match pane {
        SidePane::Chat => {
            if let Some(side) = app.side_chat() {
                render_side_chat(
                    SideChatRenderCtx {
                        app,
                        side,
                        render: ctx,
                        config,
                        wide,
                    },
                    frame,
                    area,
                    hits,
                );
            }
        }
        SidePane::Diff => {
            if let Some(diff) = app.diff_pane() {
                render_diff_pane(
                    DiffPaneRenderCtx {
                        app,
                        diff,
                        render: ctx,
                        config,
                        wide,
                    },
                    frame,
                    area,
                    hits,
                );
            }
        }
    }
}
