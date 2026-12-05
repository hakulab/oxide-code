//! Fullscreen searchable `/resume` session picker rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use ox_core::session::SessionSummary;
use ox_core::state::now_millis;

use crate::app::{App, ResumeState};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

use super::{ASCII_BORDER_SET, inset_horizontal, visible_window};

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
pub(super) fn render_resume(
    app: &App,
    state: &ResumeState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    content_area: Rect,
    footer_area: Rect,
) {
    let view = ResumeRenderCtx {
        app,
        state,
        render: ctx,
        config,
    };
    let [search_area, body_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(content_area);

    let filtered = state.filtered_sessions(app.cwd());
    let selected_idx = if filtered.is_empty() {
        0
    } else {
        state.selected.min(filtered.len() - 1)
    };
    let selected_session = filtered.get(selected_idx).copied();

    render_search_bar(view, filtered.len(), frame, search_area);

    if body_area.width >= WIDE_SPLIT_MIN_WIDTH {
        let [list_area, preview_area] =
            Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)])
                .areas(body_area);
        render_session_list(view, &filtered, selected_idx, frame, list_area);
        render_preview_pane(view, selected_session, true, frame, preview_area);
    } else if state.show_preview {
        render_preview_pane(view, selected_session, false, frame, body_area);
    } else {
        render_session_list(view, &filtered, selected_idx, frame, body_area);
    }

    render_resume_footer(view, body_area.width, frame, footer_area);
}

fn render_search_bar(view: ResumeRenderCtx<'_>, shown: usize, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    let total = view.state.sessions.len();
    let scope_badge = if view.state.all_projects {
        "[All Projects]"
    } else {
        "[Current Folder]"
    };

    let mut spans = vec![Span::styled(
        format!("{} ", view.config.glyphs.search),
        view.render.theme.overlay.title,
    )];
    if view.state.query.is_empty() {
        spans.push(Span::styled(
            "Search sessions by title, id, model, or path...",
            view.render.theme.chrome.muted,
        ));
    } else {
        spans.push(Span::styled(
            view.state.query.clone(),
            view.render.theme.overlay.title,
        ));
    }
    spans.push(Span::styled("  ", view.render.theme.chrome.muted));
    spans.push(Span::styled(
        scope_badge,
        view.render.theme.overlay.selected,
    ));
    spans.push(Span::styled(
        format!(" ({shown}/{total})"),
        view.render.theme.chrome.muted,
    ));

    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

fn render_session_list(
    view: ResumeRenderCtx<'_>,
    filtered: &[&SessionSummary],
    selected_idx: usize,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);
    if filtered.is_empty() {
        let mut lines = vec![Line::from(Span::styled(
            "No matching sessions.",
            view.render.theme.chrome.muted,
        ))];
        if !view.state.all_projects {
            lines.push(Line::from(Span::styled(
                "Press Tab to search all projects.",
                view.render.theme.chrome.muted,
            )));
        }
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let max_rows = (usize::from(inner.height) / 2).max(1);
    let range = visible_window(filtered.len(), selected_idx, max_rows);
    let now = now_millis();
    let sep = &view.config.glyphs.status_separator;
    let active_id = view.app.session_id();
    let mut lines = Vec::with_capacity(range.len() * 2);

    for idx in range {
        let session = filtered[idx];
        let is_selected = idx == selected_idx;
        let is_current = active_id == Some(session.id.as_str());
        let is_fork = session.parent_session_id.is_some();

        let title = if session.title.trim().is_empty() {
            "(untitled)"
        } else {
            session.title.as_str()
        };
        let marker = if is_selected { "> " } else { "  " };
        let title_style = if is_selected {
            view.render.theme.overlay.selected
        } else {
            view.render.theme.overlay.title
        };

        let mut row1 = vec![
            Span::styled(marker, title_style),
            Span::styled(title.to_owned(), title_style),
        ];
        if is_current {
            row1.push(Span::styled(" [current]", view.render.theme.chrome.muted));
        }
        if is_fork {
            row1.push(Span::styled(" [fork]", view.render.theme.chrome.muted));
        }
        lines.push(Line::from(row1));

        let age = format_relative_age(now, session.updated_at);
        let msg_word = if session.message_count == 1 {
            "msg"
        } else {
            "msgs"
        };
        let short_dir = shorten_path(&session.working_dir);
        let meta = format!(
            "  {age}{sep}{}{sep}{} {msg_word}{sep}{short_dir}",
            session.model, session.message_count
        );
        lines.push(Line::from(Span::styled(
            meta,
            view.render.theme.chrome.muted,
        )));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_preview_pane(
    view: ResumeRenderCtx<'_>,
    selected: Option<&SessionSummary>,
    with_left_border: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let inner = if with_left_border {
        let mut block = Block::default()
            .borders(Borders::LEFT)
            .border_style(view.render.theme.chrome.muted);
        if view.config.glyphs.is_ascii() {
            block = block.border_set(ASCII_BORDER_SET);
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inset_horizontal(inner, 1)
    } else {
        inset_horizontal(area, view.config.layout.padding_x)
    };

    let Some(session) = selected else {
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

    if view.state.preview_lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages in this session yet.",
            view.render.theme.chrome.muted,
        )));
    } else {
        for line in &view.state.preview_lines {
            let style = if line.starts_with("You: ") {
                view.render.theme.overlay.title
            } else {
                view.render.theme.chrome.muted
            };
            lines.push(Line::from(Span::styled(line.clone(), style)));
        }
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_resume_footer(view: ResumeRenderCtx<'_>, body_width: u16, frame: &mut Frame, area: Rect) {
    let inner = inset_horizontal(area, view.config.layout.padding_x);

    if let Some(id) = &view.state.confirm_delete {
        let line = Line::from(Span::styled(
            format!("Delete session {id}? [y/N]"),
            view.render.theme.overlay.selected,
        ));
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }

    if let Some((_, draft)) = &view.state.renaming {
        let line = Line::from(vec![
            Span::styled("Rename: ", view.render.theme.overlay.title),
            Span::styled(format!("{draft}_"), view.render.theme.overlay.selected),
            Span::styled(
                "  (Enter save · Esc cancel)",
                view.render.theme.chrome.muted,
            ),
        ]);
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }

    if let Some(notice) = &view.state.notice {
        let line = Line::from(Span::styled(
            notice.clone(),
            view.render.theme.overlay.selected,
        ));
        frame.render_widget(Paragraph::new(line), inner);
        return;
    }

    let sep = &view.config.glyphs.status_separator;
    let mut items = vec!["↑/↓ select", "Tab scope", "Enter resume"];
    if body_width < WIDE_SPLIT_MIN_WIDTH {
        items.push("Ctrl+E preview");
    }
    items.extend(["Ctrl+F fork", "Ctrl+R rename", "Ctrl+D delete", "Esc close"]);

    let line = Line::from(Span::styled(
        items.join(sep),
        view.render.theme.chrome.muted,
    ));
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
