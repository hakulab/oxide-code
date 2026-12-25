//! Unified right-hand [`SidePane`] split and narrow-terminal fallback layout.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Borders;
use unicode_width::UnicodeWidthStr as _;

use super::chrome::{build_notice_bar_parts, render_notice_bar};
use super::diff_pane::{DiffPaneRenderCtx, render_diff_pane};
use super::primitives::{CHROME_LEFT_RAIL, WIDE_SPLIT_MIN_WIDTH, bordered_block, inset_left};
use super::render_main_layout;
use super::side_chat::{SideChatRenderCtx, render_side_chat};
use crate::app::{App, FocusTarget, NormalFocus, SidePane};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::statusline::{render_statusline_with_hits, statusline_height};
use crate::style::config::{LayoutSlot, TuiConfig};
use crate::style::theme::RenderCtx;

const NARROW_SPLIT_MIN_HEIGHT: u16 = 20;
const CHAT_PANE_WIDTH_PERCENT: u16 = 42;
const DIFF_PANE_WIDTH_PERCENT: u16 = 33;
const DIFF_PANE_MIN_WIDTH: u16 = 34;
const DIFF_PANE_MAX_WIDTH: u16 = 64;

#[derive(Clone, Copy)]
pub(super) struct SidePaneFrame<'a> {
    pub(super) inner: Rect,
    pub(super) ctx: RenderCtx<'a>,
    pub(super) focused: bool,
    pub(super) border_style: Style,
    pub(super) ascii: bool,
}

#[derive(Clone, Copy)]
struct PaneContentCtx<'a> {
    pane: SidePane,
    app: &'a App,
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
    wide: bool,
}

pub(super) fn render_side_pane_frame<'a>(
    pane: SidePane,
    app: &App,
    render: RenderCtx<'a>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) -> Option<SidePaneFrame<'a>> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let (focus, target) = match pane {
        SidePane::Chat => (NormalFocus::SideChat, HitTarget::SideChatPane),
        SidePane::Diff => (NormalFocus::DiffPane, HitTarget::DiffPane),
    };
    let ctx = RenderCtx {
        width: area.width,
        ..render
    };
    hits.push(area, target);

    let ascii = config.glyphs.is_ascii();
    let focused = app.focus_target() == FocusTarget::Normal(focus);
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    let block = bordered_block(Borders::ALL, true, border_style, ascii, 1);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    hits.push_selectable(inner);

    Some(SidePaneFrame {
        inner,
        ctx,
        focused,
        border_style,
        ascii,
    })
}

pub(super) fn begin_side_pane_header(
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
        let prefix = format!("{} ", config.glyphs.spinner_frame(app.spinner_tick()));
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

#[must_use]
pub(crate) fn statusline_slot_width(app: &App, terminal_width: u16) -> u16 {
    let slot_width = if terminal_width >= WIDE_SPLIT_MIN_WIDTH
        && let Some(pane) = app.active_side_pane()
    {
        let [main_area, _] = split_wide(pane, Rect::new(0, 0, terminal_width, 1));
        main_area.width
    } else {
        terminal_width
    };
    inset_left(Rect::new(0, 0, slot_width, 1), CHROME_LEFT_RAIL).width
}

#[must_use]
pub(super) fn split_wide(pane: SidePane, area: Rect) -> [Rect; 2] {
    match pane {
        SidePane::Chat => Layout::horizontal([
            Constraint::Percentage(100 - CHAT_PANE_WIDTH_PERCENT),
            Constraint::Percentage(CHAT_PANE_WIDTH_PERCENT),
        ])
        .spacing(1)
        .areas(area),
        SidePane::Diff => {
            let target =
                u16::try_from(u32::from(area.width) * u32::from(DIFF_PANE_WIDTH_PERCENT) / 100)
                    .unwrap_or(DIFF_PANE_MAX_WIDTH);
            let side_width = target
                .clamp(DIFF_PANE_MIN_WIDTH, DIFF_PANE_MAX_WIDTH)
                .min(area.width.saturating_sub(2));
            Layout::horizontal([Constraint::Min(1), Constraint::Length(side_width)])
                .spacing(1)
                .areas(area)
        }
    }
}

/// Returns `true` if this call rendered the frame, or `false` if the caller should render the
/// full-width main layout.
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
    if let Some(diff) = app.diff_pane() {
        diff.record_layout_wide(is_wide);
    }
    let pane_ctx = PaneContentCtx {
        pane,
        app,
        render: ctx,
        config,
        wide: is_wide,
    };
    if is_wide {
        let [main_area, side_area] = split_wide(pane, frame_area);
        render_main_layout(app, config, false, frame, main_area, hits);
        render_pane_content(pane_ctx, frame, side_area, hits);
        return true;
    }

    match pane {
        SidePane::Chat if app.focus_target() == FocusTarget::Normal(NormalFocus::SideChat) => {
            if frame_area.height >= NARROW_SPLIT_MIN_HEIGHT {
                let [main_area, side_area] =
                    Layout::vertical([Constraint::Percentage(35), Constraint::Percentage(65)])
                        .areas(frame_area);
                render_main_layout(app, config, false, frame, main_area, hits);
                render_pane_content(pane_ctx, frame, side_area, hits);
            } else {
                render_narrow_fullscreen(pane_ctx, frame, frame_area, hits);
            }
            true
        }
        SidePane::Diff if app.focus_target() == FocusTarget::Normal(NormalFocus::DiffPane) => {
            render_narrow_fullscreen(pane_ctx, frame, frame_area, hits);
            true
        }
        SidePane::Chat | SidePane::Diff => false,
    }
}

fn render_narrow_fullscreen(
    ctx: PaneContentCtx<'_>,
    frame: &mut Frame,
    frame_area: Rect,
    hits: &mut HitMap,
) {
    let ascii = ctx.config.glyphs.is_ascii();
    let notice_parts = build_notice_bar_parts(ctx.app, ctx.render, ctx.config, ascii);
    let sl_h = if ctx.config.layout.slots.contains(&LayoutSlot::Statusline) {
        statusline_height(ctx.app)
    } else {
        0
    };
    let used_sl_h = if sl_h > 0 && frame_area.height > sl_h {
        sl_h
    } else {
        0
    };
    let notice = notice_parts
        .as_ref()
        .filter(|_| frame_area.height > used_sl_h.saturating_add(1));

    match (notice, used_sl_h > 0) {
        (Some(notice), true) => {
            let [side_area, notice_area, sl_area] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(used_sl_h),
            ])
            .areas(frame_area);
            render_pane_content(ctx, frame, side_area, hits);
            render_notice_bar(notice, ctx.render, ascii, frame, notice_area, hits);
            render_statusline_with_hits(ctx.app, frame, sl_area, hits);
        }
        (Some(notice), false) => {
            let [side_area, notice_area] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame_area);
            render_pane_content(ctx, frame, side_area, hits);
            render_notice_bar(notice, ctx.render, ascii, frame, notice_area, hits);
        }
        (None, true) => {
            let [side_area, sl_area] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(used_sl_h)])
                    .areas(frame_area);
            render_pane_content(ctx, frame, side_area, hits);
            render_statusline_with_hits(ctx.app, frame, sl_area, hits);
        }
        (None, false) => {
            render_pane_content(ctx, frame, frame_area, hits);
        }
    }
}

fn render_pane_content(ctx: PaneContentCtx<'_>, frame: &mut Frame, area: Rect, hits: &mut HitMap) {
    match ctx.pane {
        SidePane::Chat => {
            if let Some(side) = ctx.app.side_chat() {
                render_side_chat(
                    SideChatRenderCtx {
                        app: ctx.app,
                        side,
                        render: ctx.render,
                        config: ctx.config,
                        wide: ctx.wide,
                    },
                    frame,
                    area,
                    hits,
                );
            }
        }
        SidePane::Diff => {
            if let Some(diff) = ctx.app.diff_pane() {
                render_diff_pane(
                    DiffPaneRenderCtx {
                        app: ctx.app,
                        diff,
                        render: ctx.render,
                        config: ctx.config,
                        wide: ctx.wide,
                    },
                    frame,
                    area,
                    hits,
                );
            }
        }
    }
}
