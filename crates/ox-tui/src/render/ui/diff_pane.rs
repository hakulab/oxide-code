//! Rendering for the `/diff` git inspector pane.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::hint_bar::{HintItem, fit_hint_bar, nav_horizontal_key};
use super::primitives::{list_item_prefix, render_divider};
use super::side_pane::{begin_side_pane_header, push_right_aligned_span, render_side_pane_frame};
use crate::app::{App, DiffPaneState, SidePane};
use crate::diff::{DiffFile, DiffScope};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{
    WrapOptions, ellipsis_str, truncate_to_width, wrap_lines, wrap_owned_line,
};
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
        return;
    }

    if file_rows == 0 {
        render_diff_pane_empty_files(view, ctx, chrome, frame, inner, hits);
    } else {
        let file_rows_u16 = u16::try_from(file_rows).unwrap_or(u16::MAX);
        render_diff_pane_with_files(view, ctx, chrome, file_rows_u16, frame, inner, hits);
    }
}

fn render_diff_pane_empty_files(
    view: DiffPaneRenderCtx<'_>,
    ctx: RenderCtx<'_>,
    chrome: DiffPaneChrome,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    if chrome.show_footer {
        let [header_area, top_div, body_area, bottom_div, footer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        render_diff_header(view, ctx, chrome.focused, frame, header_area, hits);
        render_divider(chrome.border_style, chrome.ascii, None, frame, top_div);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
        render_divider(chrome.border_style, chrome.ascii, None, frame, bottom_div);
        render_diff_footer(view, ctx.theme, frame, footer_area);
    } else {
        let [header_area, body_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
        render_diff_header(view, ctx, chrome.focused, frame, header_area, hits);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
    }
}

fn render_diff_pane_with_files(
    view: DiffPaneRenderCtx<'_>,
    ctx: RenderCtx<'_>,
    chrome: DiffPaneChrome,
    file_rows_u16: u16,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    if chrome.show_footer && inner.height >= file_rows_u16 + 6 {
        let [
            header_area,
            top_div,
            files_area,
            mid_div,
            body_area,
            bottom_div,
            footer_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(file_rows_u16),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        render_diff_header(view, ctx, chrome.focused, frame, header_area, hits);
        render_divider(chrome.border_style, chrome.ascii, None, frame, top_div);
        render_file_list(view.diff, ctx.theme, chrome.ascii, frame, files_area, hits);
        render_divider(chrome.border_style, chrome.ascii, None, frame, mid_div);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
        render_divider(chrome.border_style, chrome.ascii, None, frame, bottom_div);
        render_diff_footer(view, ctx.theme, frame, footer_area);
    } else if inner.height >= file_rows_u16 + 2 {
        let [header_area, files_area, body_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(file_rows_u16),
            Constraint::Min(1),
        ])
        .areas(inner);
        render_diff_header(view, ctx, chrome.focused, frame, header_area, hits);
        render_file_list(view.diff, ctx.theme, chrome.ascii, frame, files_area, hits);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
    } else {
        let [header_area, body_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
        render_diff_header(view, ctx, chrome.focused, frame, header_area, hits);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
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
    let clean_path = crate::sanitize_body_line(&file.path);
    let display_path = truncate_path_left(&clean_path, path_budget, ascii);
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

fn render_diff_body(diff: &DiffPaneState, theme: &Theme, frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        _ = diff.scroll.record_viewport(0, 0);
        return;
    }

    let width = usize::from(area.width);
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
        } else if let Some(file) = diff.selected_diff_file() {
            if file.patch.is_empty() {
                wrap_lines(
                    &[Line::from(Span::styled(
                        "Binary file or no textual diff",
                        theme.chrome.muted,
                    ))],
                    width,
                )
            } else {
                let mut lines: Vec<Line<'static>> = file
                    .patch
                    .lines()
                    .flat_map(|line| wrap_diff_line(line, width, theme))
                    .collect();
                if snapshot.truncated {
                    lines.extend(wrap_owned_line(
                        Line::from(Span::styled("(diff output truncated)", theme.chrome.muted)),
                        &WrapOptions::new(width),
                    ));
                }
                lines
            }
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

    let total_rows = u16::try_from(wrapped.len()).unwrap_or(u16::MAX);
    let max_scroll = total_rows.saturating_sub(area.height);
    let scroll = diff.scroll.record_viewport(area.height, max_scroll);

    frame.render_widget(Paragraph::new(wrapped).scroll((scroll, 0)), area);
}

fn render_diff_footer(view: DiffPaneRenderCtx<'_>, theme: &Theme, frame: &mut Frame, area: Rect) {
    let ascii = view.config.glyphs.is_ascii();
    let nav = nav_horizontal_key(ascii);
    let file_hint = format!("{nav} file");
    let esc_hint = if view.wide { "Esc main" } else { "Esc hide" };
    let items = [
        HintItem::new(&file_hint, 0),
        HintItem::new("Tab scope", 1),
        HintItem::new("r refresh", 3),
        HintItem::new(esc_hint, 4),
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

fn wrap_diff_line(line: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let clean = crate::sanitize_body_line(line);
    if clean.starts_with("@@") {
        let styled = Line::from(Span::styled(clean.into_owned(), theme.markdown.bullet));
        return wrap_owned_line(styled, &WrapOptions::new(width));
    }
    if clean.starts_with('\\') {
        let styled = Line::from(Span::styled(clean.into_owned(), theme.chrome.muted));
        return wrap_owned_line(styled, &WrapOptions::new(width));
    }

    let sigil_and_style = match clean.as_bytes().first() {
        Some(b'+') => Some(("+", theme.diff.added)),
        Some(b'-') => Some(("-", theme.diff.removed)),
        Some(b' ') => Some((" ", theme.tool.body)),
        _ => None,
    };

    // Require > 2 columns so a 1-col sigil indent still leaves room for 2-column CJK characters.
    if let Some((sigil, style)) = sigil_and_style
        && width > 2
    {
        let body = Line::from(Span::styled(clean[1..].to_owned(), style));
        let options = WrapOptions::new(width)
            .initial_indent(vec![Span::styled(sigil, style)])
            .subsequent_indent(vec![Span::styled(" ", style)]);
        return wrap_owned_line(body, &options);
    }

    let style = sigil_and_style.map_or(theme.tool.body, |(_, style)| style);
    wrap_owned_line(
        Line::from(Span::styled(clean.into_owned(), style)),
        &WrapOptions::new(width),
    )
}

fn window_start(selected: usize, total: usize, visible: usize) -> usize {
    if total <= visible {
        return 0;
    }
    let half = visible / 2;
    selected.saturating_sub(half).min(total - visible)
}

fn truncate_path_left(path: &str, max_width: usize, ascii: bool) -> String {
    if max_width == 0 {
        return String::new();
    }
    if path.width() <= max_width {
        return path.to_owned();
    }
    let ellipsis = ellipsis_str(ascii);
    let ellipsis_w = ellipsis.width();
    if max_width <= ellipsis_w {
        return truncate_to_width(path, max_width, ascii);
    }
    let budget = max_width - ellipsis_w;
    let mut kept_rev = Vec::new();
    let mut used = 0usize;
    for ch in path.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        kept_rev.push(ch);
        used += w;
    }
    let suffix: String = kept_rev.into_iter().rev().collect();
    format!("{ellipsis}{suffix}")
}
