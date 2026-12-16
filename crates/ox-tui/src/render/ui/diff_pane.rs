//! Rendering for the right-hand narrow `/diff` git inspector sidebar.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::{bordered_block, render_divider};
use crate::app::{App, DiffPaneState, FocusTarget, NormalFocus};
use crate::diff::{DiffFile, DiffScope};
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_to_width, wrap_lines};
use crate::style::config::TuiConfig;
use crate::style::theme::{RenderCtx, Theme};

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

    let app = view.app;
    let diff = view.diff;
    let config = view.config;
    diff.record_layout_wide(view.wide);
    let ctx = RenderCtx {
        width: area.width,
        ..view.render
    };

    hits.push(area, HitTarget::DiffPane);

    let ascii = config.glyphs.is_ascii();
    let focused = app.focus_target() == FocusTarget::Normal(NormalFocus::DiffPane);
    let border_style = if focused {
        ctx.theme.chrome.border_focused
    } else {
        ctx.theme.chrome.border
    };
    let block = bordered_block(Borders::ALL, true, border_style, ascii, 1);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let file_count = diff.file_count();
    let show_footer = inner.height >= 7;
    let chrome = DiffPaneChrome {
        focused,
        border_style,
        ascii,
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
        render_diff_header(view, ctx, focused, frame, inner, hits);
        diff.record_viewport(0, 0);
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
        render_divider(frame, top_div, chrome.border_style, chrome.ascii, None);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
        render_divider(frame, bottom_div, chrome.border_style, chrome.ascii, None);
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
        render_divider(frame, top_div, chrome.border_style, chrome.ascii, None);
        render_file_list(view.diff, ctx.theme, chrome.ascii, frame, files_area, hits);
        render_divider(frame, mid_div, chrome.border_style, chrome.ascii, None);
        render_diff_body(view.diff, ctx.theme, frame, body_area);
        render_divider(frame, bottom_div, chrome.border_style, chrome.ascii, None);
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
    let title_style = if focused {
        ctx.theme.overlay.title
    } else {
        ctx.theme.chrome.muted
    };

    let spinner_prefix = diff.loading.then(|| {
        let spinner = config.glyphs.spinner_frame(app.spinner_tick());
        format!("{spinner} ")
    });
    let prefix_w = spinner_prefix.as_deref().map_or(0, str::width);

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

    let mut spans = Vec::new();
    if let Some(prefix) = spinner_prefix {
        spans.push(Span::styled(prefix, ctx.theme.tool.running));
    }

    let remaining = width.saturating_sub(prefix_w);
    let show_badge = remaining >= badge_w + stat_w + 4;
    let show_stats = stat_w > 0 && remaining >= stat_w + 3;

    if show_badge {
        let branch_budget = remaining.saturating_sub(badge_w + stat_w + 1);
        let fitted_branch = truncate_to_width(branch, branch_budget, ascii);
        let left_w = fitted_branch.width() + stat_w;
        let gap = remaining.saturating_sub(left_w + badge_w);
        spans.push(Span::styled(fitted_branch, title_style));
        spans.extend(stat_spans);
        spans.push(Span::raw(" ".repeat(gap)));
        let badge_col = prefix_w + left_w + gap;
        spans.push(Span::styled(scope_badge, ctx.theme.chrome.muted));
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
    let prefix = if is_selected { "> " } else { "  " };
    let status = format!("{} ", file.status.indicator());
    let stat_add = (file.additions > 0).then(|| format!(" +{}", file.additions));
    let stat_del = (file.deletions > 0).then(|| format!(" -{}", file.deletions));
    let stats_w =
        stat_add.as_deref().map_or(0, str::width) + stat_del.as_deref().map_or(0, str::width);

    let lead_w = prefix.width() + status.width();
    let path_budget = width.saturating_sub(lead_w + stats_w);
    let display_path = truncate_path_left(&file.path, path_budget, ascii);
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
        let mut style = fg_only(theme.diff.added);
        if is_selected && let Some(bg) = theme.overlay.selected.bg {
            style = style.bg(bg);
        }
        spans.push(Span::styled(add, style));
    }
    if let Some(del) = stat_del {
        let mut style = fg_only(theme.diff.removed);
        if is_selected && let Some(bg) = theme.overlay.selected.bg {
            style = style.bg(bg);
        }
        spans.push(Span::styled(del, style));
    }

    Line::from(spans)
}

fn render_diff_body(diff: &DiffPaneState, theme: &Theme, frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        diff.record_viewport(0, 0);
        return;
    }

    let raw_lines: Vec<Line<'static>> = if let Some(err) = diff.error.as_deref() {
        vec![Line::from(Span::styled(err.to_owned(), theme.chrome.muted))]
    } else if let Some(snapshot) = diff.snapshot.as_ref() {
        if snapshot.files.is_empty() {
            let empty_msg = match snapshot.scope {
                DiffScope::WorkingTree => "Working tree clean".to_owned(),
                DiffScope::BranchVsMain => format!(
                    "No changes vs {}",
                    snapshot.base_branch.as_deref().unwrap_or("main")
                ),
            };
            vec![Line::from(Span::styled(empty_msg, theme.chrome.muted))]
        } else if let Some(file) = diff.selected_diff_file() {
            if file.patch.is_empty() {
                vec![Line::from(Span::styled(
                    "Binary file or no textual diff",
                    theme.chrome.muted,
                ))]
            } else {
                let mut lines: Vec<Line<'static>> = file
                    .patch
                    .lines()
                    .map(|line| style_diff_line(line, theme))
                    .collect();
                if snapshot.truncated {
                    lines.push(Line::from(Span::styled(
                        "(diff output truncated)",
                        theme.chrome.muted,
                    )));
                }
                lines
            }
        } else {
            Vec::new()
        }
    } else if diff.loading {
        vec![Line::from(Span::styled(
            "Loading diff...",
            theme.chrome.muted,
        ))]
    } else {
        vec![Line::from(Span::styled(
            "No diff loaded",
            theme.chrome.muted,
        ))]
    };

    let wrapped = wrap_lines(&raw_lines, usize::from(area.width));
    let total_rows = u16::try_from(wrapped.len()).unwrap_or(u16::MAX);
    let max_scroll = total_rows.saturating_sub(area.height);
    diff.record_viewport(area.height, max_scroll);
    let scroll = diff.scroll_offset.min(max_scroll);

    frame.render_widget(Paragraph::new(wrapped).scroll((scroll, 0)), area);
}

fn render_diff_footer(view: DiffPaneRenderCtx<'_>, theme: &Theme, frame: &mut Frame, area: Rect) {
    let ascii = view.config.glyphs.is_ascii();
    let text = match (view.wide, ascii) {
        (true, false) => "←/→ file · Tab scope · r refresh · Esc main",
        (false, false) => "←/→ file · Tab scope · r refresh · Esc hide · q close",
        (true, true) => "<-/-> file | Tab scope | r refresh | Esc main",
        (false, true) => "<-/-> file | Tab scope | r refresh | Esc hide | q close",
    };
    let fitted = truncate_to_width(text, usize::from(area.width), ascii);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(fitted, theme.chrome.muted))),
        area,
    );
}

fn style_diff_line(line: &str, theme: &Theme) -> Line<'static> {
    let style = if line.starts_with("@@") {
        theme.markdown.bullet
    } else if line.starts_with('\\') {
        theme.chrome.muted
    } else if line.starts_with('+') {
        theme.diff.added
    } else if line.starts_with('-') {
        theme.diff.removed
    } else {
        theme.tool.body
    };
    Line::from(Span::styled(line.to_owned(), style))
}

fn fg_only(style: Style) -> Style {
    match style.fg {
        Some(fg) => Style::default().fg(fg),
        None => Style::default(),
    }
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
    let ellipsis = if ascii { "..." } else { "…" };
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
