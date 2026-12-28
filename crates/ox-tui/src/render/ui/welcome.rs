//! Ephemeral high-density welcome screen rendered when the transcript is empty.

use ox_core::session::SessionRecord;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::primitives::format_relative_age;
use super::transcript::empty_transcript_prompt;
use crate::app::App;
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget, WelcomeAction};
use crate::render::wrapping::{ellipsis_str, truncate_spans_to_width, truncate_to_width};
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const COMPACT_MIN_WIDTH: u16 = 52;
const COMPACT_MIN_HEIGHT: u16 = 4;
const WIDE_MIN_WIDTH: u16 = 76;
const WIDE_MIN_HEIGHT: u16 = 10;
const CONTAINER_MAX_WIDTH: u16 = 80;
const COMPACT_LEFT_INSET: usize = 1;
const WIDE_LEFT_INSET: u16 = 2;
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
        let prompt = empty_transcript_prompt(config.input.triggers.command);
        let fitted = truncate_to_width(&prompt, max_width, ascii);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(fitted, muted))),
            area,
        );
        return;
    }

    let is_wide = area.width >= WIDE_MIN_WIDTH && area.height >= WIDE_MIN_HEIGHT;
    if !is_wide {
        render_compact_welcome(app, ctx, config, frame, area, hits);
        return;
    }

    let container_w = area
        .width
        .saturating_sub(WIDE_LEFT_INSET * 2)
        .min(CONTAINER_MAX_WIDTH);
    let left_pad = area.width.saturating_sub(container_w) / 2;
    let container_width = usize::from(container_w);

    let (identity_line, identity_hits) = fit_welcome_line(
        build_identity_spans(app, ctx, config),
        0,
        container_width,
        ascii,
        muted,
    );
    let (workspace_line, workspace_hits) = fit_welcome_line(
        build_workspace_spans(app, ctx, config),
        0,
        container_width,
        ascii,
        muted,
    );
    let mut lines = vec![identity_line, workspace_line];
    let mut line_hits = vec![(0, identity_hits), (1, workspace_hits)];

    let recent = app.recent_sessions();
    let mut recent_hits = Vec::with_capacity(recent.len());
    if !recent.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled("Recent", muted)));
        let row_cap = usize::from(container_w.min(RECENT_ROW_CAP));
        let now_ms = app.wall_clock_now_ms();
        for (idx, session) in recent.iter().enumerate() {
            let row_offset = lines.len();
            let (line, row_width) = build_recent_session_line(session, now_ms, row_cap, ascii, ctx);
            lines.push(line);
            recent_hits.push((row_offset, row_width, idx));
        }
    }

    lines.push(Line::default());
    let entry_row = lines.len();
    let (entry_line, entry_hits) = fit_welcome_items(
        build_entry_points_items(app, ctx, config),
        config.glyphs.status_separator.as_str(),
        0,
        container_width,
        ascii,
        muted,
    );
    lines.push(entry_line);
    line_hits.push((entry_row, entry_hits));

    let content_h = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let top_pad = area.height.saturating_sub(content_h) / 3;
    let container_rect = Rect::new(
        area.x.saturating_add(left_pad),
        area.y.saturating_add(top_pad),
        container_w,
        area.height.saturating_sub(top_pad),
    );
    for (row_offset, spans) in line_hits {
        push_line_hits(hits, container_rect, row_offset, spans);
    }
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

fn render_compact_welcome(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let ascii = config.glyphs.is_ascii();
    let max_width = usize::from(area.width);
    let muted = ctx.theme.chrome.muted;
    let (identity_line, identity_hits) = fit_welcome_line(
        build_identity_spans(app, ctx, config),
        COMPACT_LEFT_INSET,
        max_width,
        ascii,
        muted,
    );
    let (workspace_line, workspace_hits) = fit_welcome_line(
        build_workspace_spans(app, ctx, config),
        COMPACT_LEFT_INSET,
        max_width,
        ascii,
        muted,
    );
    let (entry_line, entry_hits) = fit_welcome_items(
        build_entry_points_items(app, ctx, config),
        config.glyphs.status_separator.as_str(),
        COMPACT_LEFT_INSET,
        max_width,
        ascii,
        muted,
    );
    let lines = vec![identity_line, workspace_line, Line::default(), entry_line];
    push_line_hits(hits, area, 0, identity_hits);
    push_line_hits(hits, area, 1, workspace_hits);
    push_line_hits(hits, area, 3, entry_hits);

    frame.render_widget(Paragraph::new(lines), area);
}

struct WelcomeSpan {
    span: Span<'static>,
    hit: Option<HitTarget>,
}

impl WelcomeSpan {
    fn plain(span: Span<'static>) -> Self {
        Self { span, hit: None }
    }

    fn interactive(span: Span<'static>, target: HitTarget) -> Self {
        Self {
            span,
            hit: Some(target),
        }
    }
}

fn push_line_hits(
    hits: &mut HitMap,
    area: Rect,
    row_offset: usize,
    spans: Vec<(usize, usize, HitTarget)>,
) {
    for (col_offset, width, target) in spans {
        hits.push_row_span(area, row_offset, col_offset, width, target);
    }
}

fn fit_welcome_line(
    spans: Vec<WelcomeSpan>,
    inset: usize,
    max_width: usize,
    ascii: bool,
    ellipsis_style: Style,
) -> (Line<'static>, Vec<(usize, usize, HitTarget)>) {
    let (prefix_width, content_budget) = if inset > 0 && max_width > inset {
        (inset, max_width - inset)
    } else {
        (0, max_width)
    };
    let mut raw_spans = Vec::with_capacity(spans.len());
    let mut raw_targets = Vec::with_capacity(spans.len());
    let mut total_width = 0usize;
    for item in spans {
        total_width += item.span.width();
        raw_spans.push(item.span);
        raw_targets.push(item.hit);
    }
    let fitted = truncate_spans_to_width(raw_spans, content_budget, ascii, ellipsis_style);
    let content_span_count = if total_width <= content_budget {
        fitted.len()
    } else {
        fitted.len().saturating_sub(1)
    };

    let mut hit_spans = Vec::new();
    let mut col = prefix_width;
    for (span, target) in fitted[..content_span_count].iter().zip(raw_targets) {
        let span_w = span.width();
        if span_w > 0
            && let Some(target) = target
        {
            hit_spans.push((col, span_w, target));
        }
        col += span_w;
    }

    let mut out = Vec::with_capacity(fitted.len() + usize::from(prefix_width > 0));
    if prefix_width > 0 {
        out.push(Span::raw(" ".repeat(prefix_width)));
    }
    out.extend(fitted);
    (Line::from(out), hit_spans)
}

fn fit_welcome_items(
    items: Vec<Vec<WelcomeSpan>>,
    sep: &str,
    inset: usize,
    max_width: usize,
    ascii: bool,
    muted: Style,
) -> (Line<'static>, Vec<(usize, usize, HitTarget)>) {
    let (prefix_width, content_budget) = if inset > 0 && max_width > inset {
        (inset, max_width - inset)
    } else {
        (0, max_width)
    };
    let sep_w = sep.width();
    let mut kept = Vec::new();
    let mut used = 0usize;
    let mut items_iter = items.into_iter();
    let Some(first) = items_iter.next() else {
        return (Line::default(), Vec::new());
    };
    let first_w: usize = first.iter().map(|s| s.span.width()).sum();
    if first_w > content_budget {
        return fit_welcome_line(first, inset, max_width, ascii, muted);
    }
    kept.push(first);
    used += first_w;

    for item in items_iter {
        let item_w: usize = item.iter().map(|s| s.span.width()).sum();
        if used + sep_w + item_w > content_budget {
            break;
        }
        used += sep_w + item_w;
        kept.push(item);
    }

    let mut out = Vec::new();
    let mut hit_spans = Vec::new();
    let mut col = prefix_width;
    if prefix_width > 0 {
        out.push(Span::raw(" ".repeat(prefix_width)));
    }
    for (idx, item) in kept.into_iter().enumerate() {
        if idx > 0 {
            out.push(Span::styled(sep.to_owned(), muted));
            col += sep_w;
        }
        for part in item {
            let span_w = part.span.width();
            if span_w > 0
                && let Some(target) = part.hit
            {
                hit_spans.push((col, span_w, target));
            }
            col += span_w;
            out.push(part.span);
        }
    }
    (Line::from(out), hit_spans)
}

fn build_identity_spans(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig) -> Vec<WelcomeSpan> {
    let theme = ctx.theme;
    let muted = theme.chrome.muted;
    let sep = config.glyphs.status_separator.as_str();
    let ascii = config.glyphs.is_ascii();

    let mut spans = vec![
        WelcomeSpan::plain(Span::styled(
            "oxide-code",
            theme.overlay.title.add_modifier(Modifier::BOLD),
        )),
        WelcomeSpan::plain(Span::styled(format!(" v{}", app.app_version()), muted)),
        WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)),
    ];

    let model_style = theme.statusline.model.unwrap_or(theme.message.user_body);
    let model_name = crate::sanitize_single_line_text(app.model_display_name()).unwrap_or_default();
    spans.push(WelcomeSpan::interactive(
        Span::styled(model_name, model_style),
        HitTarget::WelcomeAction(WelcomeAction::Model),
    ));

    if let Some(effort) = app.reasoning_effort() {
        spans.push(WelcomeSpan::plain(Span::styled(" ", muted)));
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("({effort})"), muted),
            HitTarget::WelcomeAction(WelcomeAction::Effort),
        ));
    }

    spans.push(WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)));

    let active_badge_style = theme
        .diff
        .added
        .fg
        .or(theme.code.string.fg)
        .map_or(theme.tool.ok, |fg| Style::default().fg(fg));
    let (sandbox_text, sandbox_style) = if app.sandbox_enabled() {
        (
            if ascii { "sandbox on" } else { "● sandbox" },
            active_badge_style,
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
    spans.push(WelcomeSpan::interactive(
        Span::styled(sandbox_text, sandbox_style),
        HitTarget::WelcomeAction(WelcomeAction::Doctor),
    ));

    if app.is_daemon_mode() {
        let daemon_text = if ascii { "daemon" } else { "● daemon" };
        spans.push(WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)));
        spans.push(WelcomeSpan::plain(Span::styled(
            daemon_text,
            active_badge_style,
        )));
    }

    spans
}

fn build_workspace_spans(app: &App, ctx: RenderCtx<'_>, config: &TuiConfig) -> Vec<WelcomeSpan> {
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
        spans.push(WelcomeSpan::plain(Span::styled(
            format!("{spinner} Loading plugins{ellipsis}"),
            theme.tool.running,
        )));
        spans.push(WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)));
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("{skill_count} {skill_word}"), muted),
            HitTarget::WelcomeAction(WelcomeAction::HelpSkills),
        ));
    } else {
        let plugin_count = app.plugin_count();
        let plugin_word = crate::pluralize(plugin_count, "plugin", "plugins");
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("{plugin_count} {plugin_word}"), muted),
            HitTarget::WelcomeAction(WelcomeAction::Plugin),
        ));
        spans.push(WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)));
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("{skill_count} {skill_word}"), muted),
            HitTarget::WelcomeAction(WelcomeAction::HelpSkills),
        ));
    }

    let unavailable = app.unavailable_plugin_count();
    if unavailable > 0 {
        let cmd = config.input.triggers.command;
        spans.push(WelcomeSpan::plain(Span::styled(sep.to_owned(), muted)));
        spans.push(WelcomeSpan::plain(Span::styled(
            format!("{unavailable} unavailable ("),
            theme.tool.error,
        )));
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("{cmd}doctor"), theme.tool.error),
            HitTarget::WelcomeAction(WelcomeAction::Doctor),
        ));
        spans.push(WelcomeSpan::plain(Span::styled(
            sep.to_owned(),
            theme.tool.error,
        )));
        spans.push(WelcomeSpan::interactive(
            Span::styled(format!("{cmd}plugin"), theme.tool.error),
            HitTarget::WelcomeAction(WelcomeAction::Plugin),
        ));
        spans.push(WelcomeSpan::plain(Span::styled(")", theme.tool.error)));
    }

    spans
}

fn build_recent_session_line(
    session: &SessionRecord,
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
        Span::styled(prefix, muted),
        Span::styled(fitted_title, ctx.theme.overlay.item),
        Span::raw(" ".repeat(pad)),
        Span::styled(age, muted),
    ]);
    (line, row_width)
}

fn build_entry_points_items(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
) -> Vec<Vec<WelcomeSpan>> {
    let muted = ctx.theme.chrome.muted;
    let accent = ctx.theme.message.user_prefix;
    let cmd = config.input.triggers.command;
    let shell = config.input.triggers.shell;

    let help_hit = HitTarget::WelcomeAction(WelcomeAction::Help);
    let resume_hit = HitTarget::WelcomeAction(WelcomeAction::Resume);
    let model_hit = HitTarget::WelcomeAction(WelcomeAction::Model);
    let session_mode_hit = HitTarget::WelcomeAction(WelcomeAction::Mode);
    let shell_hit = HitTarget::WelcomeAction(WelcomeAction::ShellHint);

    let mut items = vec![
        vec![
            WelcomeSpan::interactive(Span::styled(format!("{cmd}help"), accent), help_hit.clone()),
            WelcomeSpan::interactive(Span::styled(" commands", muted), help_hit),
        ],
        vec![
            WelcomeSpan::interactive(
                Span::styled(format!("{cmd}resume"), accent),
                resume_hit.clone(),
            ),
            WelcomeSpan::interactive(Span::styled(" sessions", muted), resume_hit),
        ],
        vec![
            WelcomeSpan::interactive(
                Span::styled(format!("{cmd}model"), accent),
                model_hit.clone(),
            ),
            WelcomeSpan::interactive(Span::styled(" switch", muted), model_hit),
        ],
    ];

    if let Some(seq) = app
        .keymap()
        .sequences_for(CommandId::CycleSessionMode)
        .first()
    {
        items.push(vec![
            WelcomeSpan::interactive(
                Span::styled(seq.to_string(), accent),
                session_mode_hit.clone(),
            ),
            WelcomeSpan::interactive(Span::styled(" mode", muted), session_mode_hit),
        ]);
    }

    items.push(vec![
        WelcomeSpan::interactive(
            Span::styled(format!("{shell}cmd"), accent),
            shell_hit.clone(),
        ),
        WelcomeSpan::interactive(Span::styled(" shell", muted), shell_hit),
    ]);

    items
}
