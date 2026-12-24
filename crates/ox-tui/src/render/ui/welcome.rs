//! Ephemeral high-density welcome screen rendered when the transcript is empty.

use ox_core::session::SessionSummary;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::primitives::format_relative_age;
use crate::app::App;
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::{truncate_spans_to_width, truncate_to_width};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const FALLBACK_PROMPT: &str = "Type a prompt below and press Enter to begin (/help for commands).";
const COMPACT_MIN_WIDTH: u16 = 52;
const COMPACT_MIN_HEIGHT: u16 = 4;
const WIDE_MIN_WIDTH: u16 = 76;
const WIDE_MIN_HEIGHT: u16 = 10;
const TOP_MARGIN_MIN_HEIGHT: u16 = 12;
const COMPACT_LEFT_INSET: usize = 1;
const WIDE_LEFT_INSET: usize = 2;
const RECENT_ROW_CAP: u16 = 76;
const MAX_RECENT_ROWS: usize = 3;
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
        let fitted = truncate_to_width(FALLBACK_PROMPT, max_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, muted))),
            area,
        );
        return;
    }

    if area.width < WIDE_MIN_WIDTH || area.height < WIDE_MIN_HEIGHT {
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

    let mut lines = Vec::new();
    if area.height >= TOP_MARGIN_MIN_HEIGHT {
        lines.push(Line::default());
    }

    lines.push(fit_indented_line(
        build_identity_spans(app, ctx, config),
        WIDE_LEFT_INSET,
        max_width,
        ascii,
        muted,
    ));
    lines.push(fit_indented_line(
        build_workspace_spans(app, ctx, config),
        WIDE_LEFT_INSET,
        max_width,
        ascii,
        muted,
    ));

    let recent = app.recent_sessions();
    if !recent.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("Recent", muted),
        ]));
        let row_cap = usize::from(area.width.saturating_sub(2).min(RECENT_ROW_CAP));
        let now_ms = app.wall_clock_now_ms();
        for (idx, session) in recent.iter().take(MAX_RECENT_ROWS).enumerate() {
            let row_offset = lines.len();
            let (line, row_width) = build_recent_session_line(session, now_ms, row_cap, ascii, ctx);
            lines.push(line);
            hits.push_row_span(
                area,
                row_offset,
                WIDE_LEFT_INSET,
                row_width,
                HitTarget::WelcomeSession(idx),
            );
        }
    }

    lines.push(Line::default());
    lines.push(fit_indented_line(
        build_entry_points_spans(app, ctx, config),
        WIDE_LEFT_INSET,
        max_width,
        ascii,
        muted,
    ));

    frame.render_widget(Paragraph::new(lines), area);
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
    let model_name = app.model_display_name();
    let model_text = match app.provider().filter(|p| !p.is_empty()) {
        Some(provider) => format!("{provider}/{model_name}"),
        None => model_name.to_owned(),
    };
    spans.push(Span::styled(model_text, model_style));

    if let Some(effort) = app.reasoning_effort() {
        spans.push(Span::styled(format!(" ({effort})"), muted));
    }

    spans.push(Span::styled(sep.to_owned(), muted));

    let (sandbox_text, sandbox_style) = if app.sandbox_enabled() {
        (
            if ascii { "sandbox on" } else { "● sandbox" },
            theme.tool.ok,
        )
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
        let ellipsis = if ascii { "..." } else { "…" };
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
    session: &SessionSummary,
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

    let line = Line::from(vec![
        Span::raw("  "),
        Span::styled(prefix, muted),
        Span::styled(fitted_title, ctx.theme.overlay.item),
        Span::raw(" ".repeat(pad)),
        Span::styled(age, muted),
    ]);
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
