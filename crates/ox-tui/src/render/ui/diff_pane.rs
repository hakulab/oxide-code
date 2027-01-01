//! Rendering for the `/diff` git inspector pane.

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, fit_hint_bar, nav_horizontal_key};
use super::primitives::{list_item_prefix, render_divider, render_scrolled_lines};
use super::side_pane::{begin_side_pane_header, push_right_aligned_span, render_side_pane_frame};
use crate::app::{App, DiffPaneState, SidePane};
use crate::diff::{DiffFile, DiffScope};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_left_to_width, truncate_to_width, wrap_lines};
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme, fg_only};

const MAX_VISIBLE_FILE_ROWS: usize = 5;

#[derive(Clone, Copy)]
pub(super) struct DiffPaneRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) diff: &'a DiffPaneState,
    pub(super) render: RenderCtx<'a>,
    pub(super) config: &'a TuiConfig,
    pub(super) wide: bool,
}

#[derive(Clone, Copy)]
struct DiffPaneChrome {
    focused: bool,
    border_style: Style,
    ascii: bool,
    show_footer: bool,
}

pub(super) fn render_diff_pane(
    view: DiffPaneRenderCtx<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let diff = view.diff;
    diff.record_layout_wide(view.wide);

    let Some(pane) = render_side_pane_frame(
        SidePane::Diff,
        view.app,
        view.render,
        view.config,
        frame,
        area,
        hits,
    ) else {
        return;
    };

    let ctx = pane.ctx;
    let inner = pane.inner;
    let file_count = diff.file_count();
    let show_footer = inner.height >= 7;
    let chrome = DiffPaneChrome {
        focused: pane.focused,
        border_style: pane.border_style,
        ascii: pane.ascii,
        show_footer,
    };
    let reserved_for_chrome = 2 + u16::from(show_footer) * 2;
    let max_files_budget = usize::from(inner.height.saturating_sub(reserved_for_chrome + 2));
    let file_rows = if file_count == 0 {
        0
    } else {
        file_count
            .min(MAX_VISIBLE_FILE_ROWS)
            .min(max_files_budget.max(1))
    };

    if inner.height == 1 {
        render_diff_header(view, ctx, pane.focused, frame, inner, hits);
        _ = diff.scroll.record_viewport(0, 0);
        _ = diff.record_horizontal_bounds(0);
        return;
    }

    let file_rows_u16 = u16::try_from(file_rows).unwrap_or(u16::MAX);
    let slots = resolve_diff_pane_slots(inner, file_rows_u16, chrome.show_footer);
    render_diff_header(view, ctx, chrome.focused, frame, slots.header, hits);
    if let Some(top_div) = slots.top_div {
        render_divider(chrome.border_style, chrome.ascii, None, frame, top_div);
    }
    if let Some(files_area) = slots.files {
        render_file_list(view.diff, ctx.theme, chrome.ascii, frame, files_area, hits);
    }
    if let Some(mid_div) = slots.mid_div {
        render_divider(chrome.border_style, chrome.ascii, None, frame, mid_div);
    }
    render_diff_body(view.diff, ctx.theme, chrome.ascii, frame, slots.body);
    if let Some(bottom_div) = slots.bottom_div {
        render_divider(chrome.border_style, chrome.ascii, None, frame, bottom_div);
    }
    if let Some(footer_area) = slots.footer {
        render_diff_footer(view, ctx.theme, frame, footer_area);
    }
}

struct DiffPaneSlots {
    header: Rect,
    top_div: Option<Rect>,
    files: Option<Rect>,
    mid_div: Option<Rect>,
    body: Rect,
    bottom_div: Option<Rect>,
    footer: Option<Rect>,
}

fn resolve_diff_pane_slots(inner: Rect, file_rows: u16, show_footer: bool) -> DiffPaneSlots {
    let with_chrome = show_footer && (file_rows == 0 || inner.height >= file_rows + 6);
    let with_files = file_rows > 0 && (with_chrome || inner.height >= file_rows + 2);
    let [header, top_div, files, mid_div, body, bottom_div, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(with_chrome)),
        Constraint::Length(if with_files { file_rows } else { 0 }),
        Constraint::Length(u16::from(with_chrome && with_files)),
        Constraint::Min(1),
        Constraint::Length(u16::from(with_chrome)),
        Constraint::Length(u16::from(with_chrome)),
    ])
    .areas(inner);
    DiffPaneSlots {
        header,
        top_div: with_chrome.then_some(top_div),
        files: with_files.then_some(files),
        mid_div: (with_chrome && with_files).then_some(mid_div),
        body,
        bottom_div: with_chrome.then_some(bottom_div),
        footer: with_chrome.then_some(footer),
    }
}

fn render_diff_header(
    view: DiffPaneRenderCtx<'_>,
    ctx: RenderCtx<'_>,
    focused: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }

    let app = view.app;
    let diff = view.diff;
    let config = view.config;
    let ascii = config.glyphs.is_ascii();
    let (mut spans, prefix_w, title_style) =
        begin_side_pane_header(app, ctx, config, focused, diff.loading);

    let (branch, additions, deletions, is_empty_snapshot, has_snapshot, base_branch) =
        match diff.snapshot.as_ref() {
            Some(snap) => (
                snap.branch.as_str(),
                snap.total_additions,
                snap.total_deletions,
                snap.files.is_empty(),
                true,
                snap.base_branch.as_deref(),
            ),
            None => ("diff", 0, 0, true, false, None),
        };

    let scope_badge = format!("[{}]", diff.scope.short_label(base_branch));
    let badge_w = scope_badge.width();

    let mut stat_spans: Vec<Span<'static>> = Vec::new();
    let mut stat_w = 0usize;
    if has_snapshot {
        if is_empty_snapshot {
            stat_spans.push(Span::styled(" clean", ctx.theme.chrome.muted));
            stat_w = " clean".width();
        } else {
            let add_text = format!(" +{additions}");
            let del_text = format!(" -{deletions}");
            stat_w = add_text.width() + del_text.width();
            stat_spans.push(Span::styled(add_text, fg_only(ctx.theme.diff.added)));
            stat_spans.push(Span::styled(del_text, fg_only(ctx.theme.diff.removed)));
        }
    }

    let remaining = width.saturating_sub(prefix_w);
    let show_badge = remaining >= badge_w + stat_w + 4;
    let show_stats = stat_w > 0 && remaining >= stat_w + 3;

    if show_badge {
        let branch_budget = remaining.saturating_sub(badge_w + stat_w + 1);
        let fitted_branch = truncate_to_width(branch, branch_budget, ascii);
        let left_w = fitted_branch.width() + stat_w;
        spans.push(Span::styled(fitted_branch, title_style));
        spans.extend(stat_spans);
        let badge_col = prefix_w
            + push_right_aligned_span(
                &mut spans,
                remaining,
                left_w,
                scope_badge,
                ctx.theme.chrome.muted,
            );
        hits.push_row_span(area, 0, badge_col, badge_w, HitTarget::DiffScopeToggle);
    } else if show_stats {
        let branch_budget = remaining.saturating_sub(stat_w);
        let fitted_branch = truncate_to_width(branch, branch_budget, ascii);
        spans.push(Span::styled(fitted_branch, title_style));
        spans.extend(stat_spans);
    } else {
        let fitted_branch = truncate_to_width(branch, remaining, ascii);
        spans.push(Span::styled(fitted_branch, title_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_file_list(
    diff: &DiffPaneState,
    theme: &Theme,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let Some(snapshot) = diff.snapshot.as_ref() else {
        return;
    };
    let visible_rows = usize::from(area.height);
    if visible_rows == 0 || snapshot.files.is_empty() {
        return;
    }

    let total = snapshot.files.len();
    let selected = diff.selected_file.min(total - 1);
    let start = window_start(selected, total, visible_rows);
    let end = (start + visible_rows).min(total);
    let width = usize::from(area.width);

    let mut lines = Vec::with_capacity(end - start);
    for (row_offset, idx) in (start..end).enumerate() {
        let file = &snapshot.files[idx];
        let is_selected = idx == selected;
        lines.push(format_file_row(file, is_selected, width, theme, ascii));
        hits.push_row_span(area, row_offset, 0, width, HitTarget::DiffFileRow(idx));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn format_file_row(
    file: &DiffFile,
    is_selected: bool,
    width: usize,
    theme: &Theme,
    ascii: bool,
) -> Line<'static> {
    let prefix = list_item_prefix(is_selected, 2, ascii);
    let status = format!("{} ", file.status.indicator());
    let stat_add = (file.additions > 0).then(|| format!(" +{}", file.additions));
    let stat_del = (file.deletions > 0).then(|| format!(" -{}", file.deletions));
    let stats_w =
        stat_add.as_deref().map_or(0, str::width) + stat_del.as_deref().map_or(0, str::width);

    let lead_w = prefix.width() + status.width();
    let path_budget = width.saturating_sub(lead_w + stats_w);
    let display_path = truncate_left_to_width(&file.path, path_budget, ascii);
    let used_w = lead_w + display_path.width() + stats_w;
    let pad = width.saturating_sub(used_w);

    let path_style = if is_selected {
        theme.overlay.selected
    } else {
        theme.tool.body
    };
    let status_style = if is_selected {
        theme.overlay.selected
    } else {
        theme.chrome.muted
    };

    let mut spans = vec![
        Span::styled(prefix, status_style),
        Span::styled(status, status_style),
        Span::styled(display_path, path_style),
    ];
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), path_style));
    }
    if let Some(add) = stat_add {
        let style = if is_selected {
            theme.overlay.selected
        } else {
            fg_only(theme.diff.added)
        };
        spans.push(Span::styled(add, style));
    }
    if let Some(del) = stat_del {
        let style = if is_selected {
            theme.overlay.selected
        } else {
            fg_only(theme.diff.removed)
        };
        spans.push(Span::styled(del, style));
    }

    Line::from(spans)
}

fn render_diff_body(
    diff: &DiffPaneState,
    theme: &Theme,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        _ = diff.scroll.record_viewport(0, 0);
        _ = diff.record_horizontal_bounds(0);
        return;
    }

    let width = usize::from(area.width);
    if diff.error.is_none()
        && let Some(snapshot) = diff.snapshot.as_ref()
        && let Some(file) = diff.selected_diff_file()
        && !file.patch.is_empty()
    {
        let sanitized: Vec<Cow<'_, str>> =
            file.patch.lines().map(crate::sanitize_body_line).collect();
        let max_line_w = sanitized.iter().map(|line| line.width()).max().unwrap_or(0);
        let max_scroll_x = u16::try_from(max_line_w.saturating_sub(width)).unwrap_or(u16::MAX);
        let effective_scroll_x = usize::from(diff.record_horizontal_bounds(max_scroll_x));

        let total_rows = sanitized.len() + usize::from(snapshot.truncated);
        let viewport_rows = usize::from(area.height);
        let max_scroll =
            u16::try_from(total_rows.saturating_sub(viewport_rows)).unwrap_or(u16::MAX);
        let effective_scroll = usize::from(diff.scroll.record_viewport(area.height, max_scroll));
        let end = effective_scroll
            .saturating_add(viewport_rows)
            .min(total_rows);

        let mut visible = Vec::with_capacity(end.saturating_sub(effective_scroll));
        for row in effective_scroll..end {
            if let Some(clean) = sanitized.get(row) {
                visible.push(format_diff_line(
                    clean,
                    width,
                    effective_scroll_x,
                    theme,
                    ascii,
                ));
            } else {
                let msg = truncate_to_width("(diff output truncated)", width, ascii);
                visible.push(Line::from(Span::styled(msg, theme.chrome.muted)));
            }
        }
        frame.render_widget(Paragraph::new(visible), area);
        return;
    }

    _ = diff.record_horizontal_bounds(0);
    let wrapped: Vec<Line<'static>> = if let Some(err) = diff.error.as_deref() {
        let clean = crate::sanitize_body_line(err).into_owned();
        wrap_lines(
            &[Line::from(Span::styled(clean, theme.chrome.muted))],
            width,
        )
    } else if let Some(snapshot) = diff.snapshot.as_ref() {
        if snapshot.files.is_empty() {
            let empty_msg = match snapshot.scope {
                DiffScope::WorkingTree => "Working tree clean".to_owned(),
                DiffScope::BranchVsMain => format!(
                    "No changes vs {}",
                    snapshot.base_branch.as_deref().unwrap_or("main")
                ),
            };
            wrap_lines(
                &[Line::from(Span::styled(empty_msg, theme.chrome.muted))],
                width,
            )
        } else if diff.selected_diff_file().is_some() {
            wrap_lines(
                &[Line::from(Span::styled(
                    "Binary file or no textual diff",
                    theme.chrome.muted,
                ))],
                width,
            )
        } else {
            Vec::new()
        }
    } else if diff.loading {
        wrap_lines(
            &[Line::from(Span::styled(
                "Loading diff...",
                theme.chrome.muted,
            ))],
            width,
        )
    } else {
        wrap_lines(
            &[Line::from(Span::styled(
                "No diff loaded",
                theme.chrome.muted,
            ))],
            width,
        )
    };

    _ = render_scrolled_lines(&wrapped, &diff.scroll, frame, area);
}

fn render_diff_footer(view: DiffPaneRenderCtx<'_>, theme: &Theme, frame: &mut Frame, area: Rect) {
    let ascii = view.config.glyphs.is_ascii();
    let nav = nav_horizontal_key(ascii);
    let pan_hint = format!("{nav} pan");
    let esc_hint = if view.wide { "Esc main" } else { "Esc hide" };
    let items = [
        HintItem::new("[/] file", 0),
        HintItem::new("Tab scope", 3),
        HintItem::new(&pan_hint, 4),
        HintItem::new("r refresh", 5),
        HintItem::new(esc_hint, 1),
        HintItem::new("q close", 2),
    ];
    let line = fit_hint_bar(
        None,
        &items,
        theme.chrome.muted,
        usize::from(area.width),
        ascii,
    );
    frame.render_widget(Paragraph::new(line), area);
}

fn format_diff_line(
    clean: &str,
    width: usize,
    scroll_x: usize,
    theme: &Theme,
    ascii: bool,
) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }

    let style = if clean.starts_with("@@") {
        theme.markdown.bullet
    } else if clean.starts_with('\\') {
        theme.chrome.muted
    } else {
        match clean.as_bytes().first() {
            Some(b'+') => theme.diff.added,
            Some(b'-') => theme.diff.removed,
            _ => theme.tool.body,
        }
    };
    let indicator_style = style
        .bg
        .map_or(theme.chrome.muted, |bg| theme.chrome.muted.bg(bg));

    let line_w = clean.width();
    let clip_left = scroll_x > 0 && line_w > 0;
    let clip_right = !(width == 1 && clip_left) && line_w > scroll_x.saturating_add(width);
    let content_start = scroll_x.saturating_add(usize::from(clip_left));
    let content_budget = width.saturating_sub(usize::from(clip_left) + usize::from(clip_right));

    let mut col = 0usize;
    let mut used = 0usize;
    let mut body = String::new();
    if content_budget > 0 {
        for grapheme in Span::raw(clean).styled_graphemes(Style::default()) {
            let sym = grapheme.symbol;
            let sym_w = sym.width();
            let next_col = col + sym_w;

            if next_col <= content_start {
                col = next_col;
                continue;
            }

            if col < content_start {
                let remainder = (next_col - content_start).min(content_budget - used);
                for _ in 0..remainder {
                    body.push(' ');
                }
                used += remainder;
                col = next_col;
                if used >= content_budget {
                    break;
                }
                continue;
            }

            if used + sym_w > content_budget {
                break;
            }

            body.push_str(sym);
            used += sym_w;
            col = next_col;
            if used >= content_budget {
                break;
            }
        }
    }

    let mut spans = Vec::with_capacity(4);
    if clip_left {
        let marker = if ascii { "<" } else { "‹" };
        spans.push(Span::styled(marker, indicator_style));
    }
    if !body.is_empty() {
        spans.push(Span::styled(body, style));
    }
    let pad = content_budget.saturating_sub(used);
    if pad > 0 && (clip_right || style.bg.is_some()) {
        spans.push(Span::styled(" ".repeat(pad), style));
    }
    if clip_right {
        let marker = if ascii { ">" } else { "›" };
        spans.push(Span::styled(marker, indicator_style));
    }

    Line::from(spans)
}

fn window_start(selected: usize, total: usize, visible: usize) -> usize {
    if total <= visible {
        return 0;
    }
    let half = visible / 2;
    selected.saturating_sub(half).min(total - visible)
}
