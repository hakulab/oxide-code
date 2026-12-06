//! Fullscreen searchable `/resume` session picker rendering.

use ox_core::session::SessionSummary;
use ox_core::state::now_millis;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Borders, Paragraph};
use unicode_width::UnicodeWidthStr as _;

use super::hint_bar::{HintItem, fit_hint_bar_with_rects, hint_separator};
use super::transcript::render_preview_entries;
use super::{
    bordered_block, inset_horizontal, list_item_prefix, search_icon_prefix, visible_window,
};
use crate::app::{App, ResumeState};
use crate::render::hit_map::{HitMap, HitTarget, ResumeFooterAction};
use crate::render::wrapping::{truncate_to_width, wrap_lines};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

/// Minimum terminal width for the 2-column list + preview split layout.
const WIDE_SPLIT_MIN_WIDTH: u16 = 100;

#[derive(Clone, Copy)]
struct ResumeRenderCtx<'a> {
    app: &'a App,
    state: &'a ResumeState,
    render: RenderCtx<'a>,
    config: &'a TuiConfig,
}

/// Renders the fullscreen `/resume` session picker into `content_area` and `footer_area`.
#[expect(
    clippy::too_many_arguments,
    reason = "fullscreen renderer takes app state, layout areas, frame, and hit map"
)]
pub(super) fn render_resume(
    app: &App,
    state: &ResumeState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
    hits: &mut HitMap,
) {
    let view = ResumeRenderCtx {
        app,
        state,
        render: ctx,
        config,
    };
    let (search_area, top_divider, body_area, bottom_divider) = if content_area.height >= 4 {
        let [search, top, body, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(content_area);
        (search, Some(top), body, Some(bottom))
    } else {
        let [search, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(content_area);
        (search, None, body, None)
    };

    let filtered = state.filtered_sessions(app.cwd());
    let selected_idx = if filtered.is_empty() {
        0
    } else {
        state.selected.min(filtered.len() - 1)
    };
    let selected_session = filtered.get(selected_idx).copied();

    render_search_bar(view, filtered.len(), frame, search_area, hits);

    let junction_x = if body_area.width >= WIDE_SPLIT_MIN_WIDTH {
        let [list_area, preview_area] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(body_area);
        render_session_list(view, &filtered, selected_idx, frame, list_area, hits);
        render_preview_pane(view, selected_session, true, frame, preview_area, hits);
        Some(preview_area.x)
    } else if state.show_preview {
        render_preview_pane(view, selected_session, false, frame, body_area, hits);
        None
    } else {
        render_session_list(view, &filtered, selected_idx, frame, body_area, hits);
        None
    };

    if let Some(area) = top_divider {
        render_horizontal_divider(view, junction_x, true, frame, area);
    }
    if let Some(area) = bottom_divider {
        render_horizontal_divider(view, junction_x, false, frame, area);
    }

    render_resume_footer(view, body_area.width, frame, footer_area, hits);
}

fn render_horizontal_divider(
    view: ResumeRenderCtx<'_>,
    junction_x: Option<u16>,
    top: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    if inner_width == 0 || inner.height == 0 {
        return;
    }

    let ascii = view.config.glyphs.is_ascii();
    let rule = if ascii { '-' } else { '─' };
    let junction = if ascii {
        '+'
    } else if top {
        '┬'
    } else {
        '┴'
    };

    let split_col = junction_x
        .filter(|&x| x >= inner.x && x < inner.x.saturating_add(inner.width))
        .map(|x| usize::from(x - inner.x));

    let text: String = if let Some(col) = split_col {
        let mut s = String::with_capacity(inner_width * rule.len_utf8());
        for _ in 0..col {
            s.push(rule);
        }
        s.push(junction);
        for _ in (col + 1)..inner_width {
            s.push(rule);
        }
        s
    } else {
        std::iter::repeat_n(rule, inner_width).collect()
    };

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            text,
            view.render.theme.chrome.border,
        ))),
        inner,
    );
}

fn render_search_bar(
    view: ResumeRenderCtx<'_>,
    shown: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    if inner_width == 0 {
        return;
    }

    let ascii = view.config.glyphs.is_ascii();
    let total = view.state.sessions.len();
    let scope_badge = if view.state.all_projects {
        "[All Projects]"
    } else {
        "[Current Folder]"
    };
    let count_text = format!(" ({shown}/{total})");
    let icon_prefix = search_icon_prefix(&view.config.glyphs.search);
    let is_empty = view.state.query.is_empty();
    let full_query = if is_empty {
        "Search sessions by title, id, model, or path..."
    } else {
        view.state.query.as_str()
    };
    let query_style = if is_empty {
        view.render.theme.chrome.muted
    } else {
        view.render.theme.overlay.title
    };

    let full_width =
        icon_prefix.width() + full_query.width() + 2 + scope_badge.width() + count_text.width();
    if full_width <= inner_width {
        push_scope_badge_hit(
            inner,
            icon_prefix.width() + full_query.width() + 2,
            scope_badge,
            hits,
        );
        let spans = vec![
            Span::styled(icon_prefix, view.render.theme.overlay.title),
            Span::styled(full_query.to_owned(), query_style),
            Span::styled("  ", view.render.theme.chrome.muted),
            Span::styled(scope_badge, view.render.theme.overlay.selected),
            Span::styled(count_text, view.render.theme.chrome.muted),
        ];
        frame.render_widget(Paragraph::new(Line::from(spans)), inner);
        return;
    }

    let icon_w = icon_prefix.width();
    if icon_w >= inner_width {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_to_width(&view.config.glyphs.search, inner_width, ascii),
                view.render.theme.overlay.title,
            ))),
            inner,
        );
        return;
    }

    let after_icon = inner_width - icon_w;
    let short_query = if is_empty {
        "Search..."
    } else {
        view.state.query.as_str()
    };
    let badge_and_count_w = 2 + scope_badge.width() + count_text.width();
    let mut spans = vec![Span::styled(icon_prefix, view.render.theme.overlay.title)];

    if badge_and_count_w + 4 <= after_icon {
        let query_budget = after_icon - badge_and_count_w;
        let fitted_query = truncate_to_width(short_query, query_budget, ascii);
        push_scope_badge_hit(inner, icon_w + fitted_query.width() + 2, scope_badge, hits);
        spans.push(Span::styled(fitted_query, query_style));
        spans.push(Span::styled("  ", view.render.theme.chrome.muted));
        spans.push(Span::styled(
            scope_badge,
            view.render.theme.overlay.selected,
        ));
        spans.push(Span::styled(count_text, view.render.theme.chrome.muted));
    } else if count_text.width() + 4 <= after_icon {
        let query_budget = after_icon - count_text.width();
        spans.push(Span::styled(
            truncate_to_width(short_query, query_budget, ascii),
            query_style,
        ));
        spans.push(Span::styled(count_text, view.render.theme.chrome.muted));
    } else {
        spans.push(Span::styled(
            truncate_to_width(short_query, after_icon, ascii),
            query_style,
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn push_scope_badge_hit(inner: Rect, badge_col: usize, badge: &str, hits: &mut HitMap) {
    let badge_rect = Rect::new(
        inner
            .x
            .saturating_add(u16::try_from(badge_col).unwrap_or(u16::MAX)),
        inner.y,
        u16::try_from(badge.width()).unwrap_or(u16::MAX),
        1,
    )
    .intersection(inner);
    hits.push(badge_rect, HitTarget::ResumeScopeToggle);
}

fn render_session_list(
    view: ResumeRenderCtx<'_>,
    filtered: &[&SessionSummary],
    selected_idx: usize,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::ResumeListPane);
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    let ascii = view.config.glyphs.is_ascii();
    let max_rows = (usize::from(inner.height) / 2).max(1);
    view.state.list_page_size.set(max_rows);
    if filtered.is_empty() {
        let mut lines = vec![Line::from(Span::styled(
            truncate_to_width("No matching sessions.", inner_width, ascii),
            view.render.theme.chrome.muted,
        ))];
        if !view.state.all_projects {
            lines.push(Line::from(Span::styled(
                truncate_to_width("Press Tab to search all projects.", inner_width, ascii),
                view.render.theme.chrome.muted,
            )));
        }
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let range = visible_window(filtered.len(), selected_idx, max_rows);
    let now = now_millis();
    let sep = hint_separator(ascii);
    let gutter_width = search_icon_prefix(&view.config.glyphs.search).width();
    let meta_indent = list_item_prefix(false, gutter_width);
    let mut lines = Vec::with_capacity(range.len() * 2);

    for (offset, idx) in range.enumerate() {
        let session = filtered[idx];
        let is_selected = idx == selected_idx;

        lines.push(build_session_title_line(
            view,
            session,
            is_selected,
            gutter_width,
            inner_width,
        ));

        let age = format_relative_age(now, session.updated_at);
        let msg_word = if session.message_count == 1 {
            "msg"
        } else {
            "msgs"
        };
        let short_dir = shorten_path(&session.working_dir);
        let meta = format!(
            "{meta_indent}{age}{sep}{}{sep}{} {msg_word}{sep}{short_dir}",
            session.model, session.message_count
        );
        lines.push(Line::from(Span::styled(
            truncate_to_width(&meta, inner_width, ascii),
            view.render.theme.chrome.muted,
        )));

        let row_y = inner
            .y
            .saturating_add(u16::try_from(offset.saturating_mul(2)).unwrap_or(u16::MAX));
        let row_rect = Rect::new(inner.x, row_y, inner.width, 2).intersection(inner);
        hits.push(row_rect, HitTarget::ResumeSessionRow(idx));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn build_session_title_line(
    view: ResumeRenderCtx<'_>,
    session: &SessionSummary,
    is_selected: bool,
    gutter_width: usize,
    inner_width: usize,
) -> Line<'static> {
    let ascii = view.config.glyphs.is_ascii();
    let is_current = view.app.session_id() == Some(session.id.as_str());
    let is_fork = session.parent_session_id.is_some();
    let title = if session.title.trim().is_empty() {
        "(untitled)"
    } else {
        session.title.as_str()
    };
    let marker = list_item_prefix(is_selected, gutter_width);
    let marker_w = marker.width();
    let title_style = if is_selected {
        view.render.theme.overlay.selected
    } else {
        view.render.theme.overlay.title
    };

    let badges_width =
        usize::from(is_current) * " [current]".width() + usize::from(is_fork) * " [fork]".width();
    let mut row1 = Vec::new();
    if marker_w + title.width() + badges_width <= inner_width {
        row1.push(Span::styled(marker, title_style));
        row1.push(Span::styled(title.to_owned(), title_style));
        if is_current {
            row1.push(Span::styled(" [current]", view.render.theme.chrome.muted));
        }
        if is_fork {
            row1.push(Span::styled(" [fork]", view.render.theme.chrome.muted));
        }
    } else if marker_w + badges_width + 4 <= inner_width {
        let title_budget = inner_width - marker_w - badges_width;
        row1.push(Span::styled(marker, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, title_budget, ascii),
            title_style,
        ));
        if is_current {
            row1.push(Span::styled(" [current]", view.render.theme.chrome.muted));
        }
        if is_fork {
            row1.push(Span::styled(" [fork]", view.render.theme.chrome.muted));
        }
    } else if inner_width > marker_w {
        row1.push(Span::styled(marker, title_style));
        row1.push(Span::styled(
            truncate_to_width(title, inner_width - marker_w, ascii),
            title_style,
        ));
    } else {
        row1.push(Span::styled(
            truncate_to_width(&marker, inner_width, ascii),
            title_style,
        ));
    }
    Line::from(row1)
}

fn render_preview_pane(
    view: ResumeRenderCtx<'_>,
    selected: Option<&SessionSummary>,
    with_left_border: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::ResumePreviewPane);
    let inner = if with_left_border {
        let block = bordered_block(
            Borders::LEFT,
            false,
            view.render.theme.chrome.border,
            view.config.glyphs.is_ascii(),
            1,
        );
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        inset_horizontal(area, view.config.layout.padding_x)
    };

    let Some(session) = selected else {
        view.state.preview_scroll.set(0);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No session selected.",
                view.render.theme.chrome.muted,
            ))),
            inner,
        );
        return;
    };

    let title = if session.title.trim().is_empty() {
        "(untitled)"
    } else {
        session.title.as_str()
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(title.to_owned(), view.render.theme.overlay.title),
            Span::styled(
                format!("  ({})", session.id),
                view.render.theme.chrome.muted,
            ),
        ]),
        Line::from(""),
    ];

    if view.state.preview_entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages in this session yet.",
            view.render.theme.chrome.muted,
        )));
    } else {
        lines.extend(render_preview_entries(
            &view.state.preview_entries,
            view.render,
            view.config,
            inner.width,
        ));
    }

    let wrapped = wrap_lines(&lines, usize::from(inner.width));
    let max_scroll = wrapped.len().saturating_sub(usize::from(inner.height));
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let clamped = view.state.preview_scroll.get().min(max_scroll_u16);
    view.state.preview_scroll.set(clamped);

    frame.render_widget(Paragraph::new(wrapped).scroll((clamped, 0)), inner);
}

fn render_resume_footer(
    view: ResumeRenderCtx<'_>,
    body_width: u16,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    let inner_width = usize::from(inner.width);
    let ascii = view.config.glyphs.is_ascii();

    if let Some(id) = &view.state.confirm_delete {
        render_resume_delete_prompt(view, id, frame, inner, hits);
        return;
    }

    if let Some((_, draft)) = &view.state.renaming {
        let prefix = "Rename: ";
        let draft_text = format!("{draft}_");
        let sep = hint_separator(ascii);
        let suffix = format!("  (Enter save{sep}Esc cancel)");
        let full_w = prefix.width() + draft_text.width() + suffix.width();
        let line = if full_w <= inner_width {
            Line::from(vec![
                Span::styled(prefix, view.render.theme.overlay.title),
                Span::styled(draft_text, view.render.theme.overlay.selected),
                Span::styled(suffix, view.render.theme.chrome.muted),
            ])
        } else if prefix.width() < inner_width {
            let rem = inner_width - prefix.width();
            Line::from(vec![
                Span::styled(prefix, view.render.theme.overlay.title),
                Span::styled(
                    truncate_to_width(&draft_text, rem, ascii),
                    view.render.theme.overlay.selected,
                ),
            ])
        } else {
            Line::from(Span::styled(
                truncate_to_width(prefix, inner_width, ascii),
                view.render.theme.overlay.title,
            ))
        };
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }

    if let Some(notice) = &view.state.notice {
        let line = Line::from(Span::styled(
            truncate_to_width(notice, inner_width, ascii),
            view.render.theme.overlay.selected,
        ));
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }

    let mut items = vec![
        HintItem::new("↑/↓ select", 2),
        HintItem::new("Tab scope", 3),
        HintItem::new("Enter resume", 0),
    ];
    let mut actions = vec![
        None,
        Some(ResumeFooterAction::ToggleScope),
        Some(ResumeFooterAction::Resume),
    ];
    if body_width < WIDE_SPLIT_MIN_WIDTH {
        items.push(HintItem::new("Ctrl+E preview", 4));
        actions.push(Some(ResumeFooterAction::TogglePreview));
    }
    items.extend([
        HintItem::new("Ctrl+F fork", 5),
        HintItem::new("Ctrl+R rename", 6),
        HintItem::new("Ctrl+D delete", 7),
        HintItem::new("Esc close", 1),
    ]);
    actions.extend([
        Some(ResumeFooterAction::Fork),
        Some(ResumeFooterAction::Rename),
        Some(ResumeFooterAction::Delete),
        Some(ResumeFooterAction::Close),
    ]);

    let (line, item_rects) = fit_hint_bar_with_rects(
        None,
        &items,
        view.render.theme.chrome.muted,
        inner_width,
        ascii,
    );
    for (item_idx, x_off, width) in item_rects {
        if let Some(action) = actions.get(item_idx).copied().flatten() {
            let rect =
                Rect::new(inner.x.saturating_add(x_off), inner.y, width, 1).intersection(inner);
            hits.push(rect, HitTarget::ResumeAction(action));
        }
    }
    frame.render_widget(Paragraph::new(line), inner);
}

fn render_resume_delete_prompt(
    view: ResumeRenderCtx<'_>,
    id: &str,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    let prompt = format!("Delete session {id}? [y/N]");
    let rendered = truncate_to_width(
        &prompt,
        usize::from(inner.width),
        view.config.glyphs.is_ascii(),
    );
    if rendered.ends_with("[y/N]") {
        let suffix_col = rendered.width().saturating_sub("[y/N]".width());
        let base_x = inner
            .x
            .saturating_add(u16::try_from(suffix_col).unwrap_or(u16::MAX));
        hits.push(
            Rect::new(base_x, inner.y, 2, 1).intersection(inner),
            HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(true)),
        );
        hits.push(
            Rect::new(base_x.saturating_add(3), inner.y, 2, 1).intersection(inner),
            HitTarget::ResumeAction(ResumeFooterAction::ConfirmDelete(false)),
        );
    }
    let line = Line::from(Span::styled(rendered, view.render.theme.overlay.selected));
    frame.render_widget(Paragraph::new(line), inner);
}

fn format_relative_age(now_ms: i64, updated_at_ms: i64) -> String {
    let diff_secs = now_ms.saturating_sub(updated_at_ms) / 1_000;
    if diff_secs < 60 {
        "just now".to_owned()
    } else if diff_secs < 3_600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{}h ago", diff_secs / 3_600)
    } else {
        format!("{}d ago", diff_secs / 86_400)
    }
}

fn shorten_path(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.len() <= 2 {
        path.to_owned()
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}
