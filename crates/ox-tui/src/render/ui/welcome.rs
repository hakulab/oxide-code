//! Ephemeral high-density welcome screen rendered when the transcript is empty.

use ox_core::session::SessionRecord;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::primitives::format_relative_age;
use super::transcript::EMPTY_TRANSCRIPT_PROMPT;
use crate::app::App;
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{ellipsis_str, truncate_spans_to_width, truncate_to_width};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const COMPACT_MIN_WIDTH: u16 = 52;
const COMPACT_MIN_HEIGHT: u16 = 4;
const WIDE_MIN_WIDTH: u16 = 76;
const WIDE_MIN_HEIGHT: u16 = 10;
const CONTAINER_MAX_WIDTH: u16 = 80;
const COMPACT_LEFT_INSET: usize = 1;
const WIDE_LEFT_INSET: usize = 2;
const RECENT_ROW_CAP: u16 = 76;
const RECENT_AGE_GAP: usize = 2;

pub(super) fn render_welcome(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    hits.push(area, HitTarget::TranscriptPane);
    hits.push_selectable(area);
    app.scroll_state().set_viewport_height(area.height);
    _ = app.scroll_state().resolve_offset(0, false);

    if area.width == 0 || area.height == 0 {
        return;
    }

    let ascii = config.glyphs.is_ascii();
    let max_width = usize::from(area.width);
    let muted = ctx.theme.chrome.muted;

    if area.width < COMPACT_MIN_WIDTH || area.height < COMPACT_MIN_HEIGHT {
        let fitted = truncate_to_width(EMPTY_TRANSCRIPT_PROMPT, max_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, muted))),
            area,
        );
        return;
    }

    let is_wide = area.width >= WIDE_MIN_WIDTH && area.height >= WIDE_MIN_HEIGHT;
    if !is_wide {
        let lines = vec![
            fit_indented_line(
                build_identity_spans(app, ctx, config),
                COMPACT_LEFT_INSET,
                max_width,
                ascii,
                muted,
            ),
            fit_indented_line(
                build_workspace_spans(app, ctx, config),
                COMPACT_LEFT_INSET,
                max_width,
                ascii,
                muted,
            ),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let min_side = u16::try_from(WIDE_LEFT_INSET).unwrap_or(2);
    let container_w = area
        .width
        .saturating_sub(min_side * 2)
        .min(CONTAINER_MAX_WIDTH);
    let left_pad = area.width.saturating_sub(container_w) / 2;
    let container_width = usize::from(container_w);

    let mut lines = vec![
        Line::from(truncate_spans_to_width(
            build_identity_spans(app, ctx, config),
            container_width,
            ascii,
            muted,
        )),
        Line::from(truncate_spans_to_width(
            build_workspace_spans(app, ctx, config),
            container_width,
            ascii,
            muted,
        )),
    ];

    let recent = app.recent_sessions();
    let mut recent_hits = Vec::with_capacity(recent.len());
    if !recent.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Recent", muted)));
        let row_cap = usize::from(container_w.min(RECENT_ROW_CAP));
        let now_ms = app.wall_clock_now_ms();
        for (idx, session) in recent.iter().enumerate() {
            let row_offset = lines.len();
            let (line, row_width) =
                build_recent_session_line(session, "", now_ms, row_cap, ascii, ctx);
            lines.push(line);
            recent_hits.push((row_offset, row_width, idx));
        }
    }

    lines.push(Line::default());
    lines.push(Line::from(truncate_spans_to_width(
        build_entry_points_spans(app, ctx, config),
        container_width,
        ascii,
        muted,
    )));

    let content_h = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let top_pad = area.height.saturating_sub(content_h) / 3;
    let container_rect = Rect::new(
        area.x.saturating_add(left_pad),
        area.y.saturating_add(top_pad),
        container_w,
        area.height.saturating_sub(top_pad),
    );
    for (row_offset, row_width, idx) in recent_hits {
        hits.push_row_span(
            container_rect,
            row_offset,
            0,
            row_width,
            HitTarget::WelcomeSession(idx),
        );
    }

    frame.render_widget(Paragraph::new(lines), container_rect);
}

fn fit_indented_line(
    spans: Vec<Span<'static>>,
    inset: usize,
    max_width: usize,
    ascii: bool,
    ellipsis_style: Style,
) -> Line<'static> {
    let mut out = Vec::with_capacity(spans.len() + 1);
    if inset > 0 && max_width > inset {
        out.push(Span::raw(" ".repeat(inset)));
        out.extend(truncate_spans_to_width(
            spans,
            max_width - inset,
            ascii,
            ellipsis_style,
        ));
    } else {
        out.extend(truncate_spans_to_width(
            spans,
            max_width,
            ascii,
            ellipsis_style,
        ));
    }
    Line::from(out)
}

fn build_identity_spans(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig) -> Vec<Span<'static>> {
    let theme = ctx.theme;
    let muted = theme.chrome.muted;
    let sep = config.glyphs.status_separator.as_str();
    let ascii = config.glyphs.is_ascii();

    let mut spans = vec![
        Span::styled(
            "oxide-code",
            theme.overlay.title.add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" v{}", app.app_version()), muted),
        Span::styled(sep.to_owned(), muted),
    ];

    let model_style = theme.statusline.model.unwrap_or(theme.message.user_body);
    let model_name = crate::sanitize_single_line_text(app.model_display_name()).unwrap_or_default();
    spans.push(Span::styled(model_name, model_style));

    if let Some(effort) = app.reasoning_effort() {
        spans.push(Span::styled(format!(" ({effort})"), muted));
    }

    spans.push(Span::styled(sep.to_owned(), muted));

    let (sandbox_text, sandbox_style) = if app.sandbox_enabled() {
        let style = theme
            .diff
            .added
            .fg
            .or(theme.code.string.fg)
            .map_or(theme.tool.ok, |fg| Style::default().fg(fg));
        (if ascii { "sandbox on" } else { "● sandbox" }, style)
    } else {
        (
            if ascii {
                "sandbox off"
            } else {
                "○ sandbox off"
            },
            muted,
        )
    };
    spans.push(Span::styled(sandbox_text, sandbox_style));

    spans
}

fn build_workspace_spans(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig) -> Vec<Span<'static>> {
    let theme = ctx.theme;
    let muted = theme.chrome.muted;
    let sep = config.glyphs.status_separator.as_str();
    let ascii = config.glyphs.is_ascii();
    let skill_count = app.skill_count();
    let skill_word = crate::pluralize(skill_count, "skill", "skills");

    let mut spans = Vec::new();
    if app.is_loading_plugins() {
        let spinner = config.glyphs.spinner_frame(app.spinner_tick());
        let ellipsis = ellipsis_str(ascii);
        spans.push(Span::styled(
            format!("{spinner} Loading plugins{ellipsis}"),
            theme.tool.running,
        ));
        spans.push(Span::styled(
            format!("{sep}{skill_count} {skill_word}"),
            muted,
        ));
    } else {
        let plugin_count = app.plugin_count();
        let plugin_word = crate::pluralize(plugin_count, "plugin", "plugins");
        spans.push(Span::styled(
            format!("{plugin_count} {plugin_word}{sep}{skill_count} {skill_word}"),
            muted,
        ));
    }

    let unavailable = app.unavailable_plugin_count();
    if unavailable > 0 {
        let cmd = config.input.triggers.command;
        spans.push(Span::styled(sep.to_owned(), muted));
        spans.push(Span::styled(
            format!("{unavailable} unavailable ({cmd}doctor{sep}{cmd}plugin)"),
            theme.tool.error,
        ));
    }

    spans
}

fn build_recent_session_line(
    session: &SessionRecord,
    indent: &str,
    now_ms: i64,
    row_cap: usize,
    ascii: bool,
    ctx: RenderCtx<'_>,
) -> (Line<'static>, usize) {
    let muted = ctx.theme.chrome.muted;
    let prefix = if ascii { "> " } else { "› " };
    let clean_title = crate::sanitize_body_line(&session.title);
    let title = if clean_title.trim().is_empty() {
        "(untitled)"
    } else {
        clean_title.trim()
    };
    let age = format_relative_age(now_ms, session.updated_at);

    let prefix_w = prefix.width();
    let age_w = age.width();
    let title_budget = row_cap.saturating_sub(prefix_w + age_w + RECENT_AGE_GAP);
    let fitted_title = truncate_to_width(title, title_budget, ascii);
    let fitted_w = fitted_title.width();
    let pad = row_cap
        .saturating_sub(prefix_w + fitted_w + age_w)
        .max(RECENT_AGE_GAP);
    let row_width = prefix_w + fitted_w + pad + age_w;

    let mut spans = Vec::with_capacity(5);
    if !indent.is_empty() {
        spans.push(Span::raw(indent.to_owned()));
    }
    spans.extend([
        Span::styled(prefix, muted),
        Span::styled(fitted_title, ctx.theme.overlay.item),
        Span::raw(" ".repeat(pad)),
        Span::styled(age, muted),
    ]);
    let line = Line::from(spans);
    (line, row_width)
}

fn build_entry_points_spans(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
) -> Vec<Span<'static>> {
    let muted = ctx.theme.chrome.muted;
    let accent = ctx.theme.message.user_prefix;
    let sep = config.glyphs.status_separator.as_str();
    let cmd = config.input.triggers.command;
    let shell = config.input.triggers.shell;

    let mut spans = vec![
        Span::styled(format!("{cmd}help"), accent),
        Span::styled(" commands", muted),
        Span::styled(sep.to_owned(), muted),
        Span::styled(format!("{cmd}resume"), accent),
        Span::styled(" sessions", muted),
        Span::styled(sep.to_owned(), muted),
        Span::styled(format!("{cmd}model"), accent),
        Span::styled(" model", muted),
    ];

    if let Some(seq) = app
        .keymap()
        .sequences_for(CommandId::CycleSessionMode)
        .first()
    {
        spans.push(Span::styled(sep.to_owned(), muted));
        spans.push(Span::styled(seq.to_string(), accent));
        spans.push(Span::styled(" mode", muted));
    }

    spans.push(Span::styled(sep.to_owned(), muted));
    spans.push(Span::styled(format!("{shell}cmd"), accent));
    spans.push(Span::styled(" shell", muted));

    spans
}
