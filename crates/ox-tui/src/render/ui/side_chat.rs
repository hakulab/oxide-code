//! Rendering for the concurrent multi-turn Side Chat pane.

use ox_protocol::tui::TranscriptViewMode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::chrome::{build_side_chat_activity_parts, render_activity_indicator};
use super::dock::{DockFrame, begin_dock_pane_header, push_right_aligned_span};
use super::hint_bar::hint_separator;
use super::input::{PromptedInput, count_prompted_visual_lines, render_prompted_input};
use super::primitives::render_divider;
use super::transcript::{EntriesView, render_entries};
use crate::app::{App, DockSlot, SideChatState};
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

const SIDE_COMPOSER_MAX_ROWS: u16 = 3;

#[derive(Clone, Copy)]
pub(super) struct SideChatRenderCtx<'a> {
    pub(super) app: &'a App,
    pub(super) side: &'a SideChatState,
    pub(super) pane: DockFrame<'a>,
    pub(super) config: &'a TuiConfig,
    pub(super) wide: bool,
}

pub(super) fn render_side_chat(view: SideChatRenderCtx<'_>, frame: &mut Frame, hits: &mut HitMap) {
    let pane = view.pane;
    let app = view.app;
    let side = view.side;
    let config = view.config;
    let ctx = pane.ctx;
    let inner = pane.inner;
    let ascii = pane.ascii;
    let focused = pane.focused;
    let border_style = pane.border_style;

    let composer_h = compute_side_composer_height(
        side.input(),
        &config.input.prompt,
        inner.width,
        inner.height,
    );

    if inner.height >= composer_h + 4 {
        let show_activity = side.is_streaming()
            && config.chrome.activity_indicator
            && inner.height >= composer_h + 5;
        let [
            header_area,
            top_div,
            transcript_area,
            activity_area,
            bottom_div,
            composer_area,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(u16::from(show_activity)),
            Constraint::Length(1),
            Constraint::Length(composer_h),
        ])
        .areas(inner);

        render_side_header(
            view,
            ctx,
            focused,
            side.is_streaming() && !show_activity,
            frame,
            header_area,
        );
        render_divider(border_style, ascii, None, frame, top_div);
        render_side_transcript(
            app,
            side,
            pane.slot,
            ctx,
            config,
            frame,
            transcript_area,
            hits,
        );
        if show_activity {
            let activity = build_side_chat_activity_parts(app, side, config);
            render_activity_indicator(&activity, ctx, ascii, frame, activity_area);
        }
        render_divider(border_style, ascii, None, frame, bottom_div);
        render_side_composer(side, ctx, config, focused, frame, composer_area);
    } else if inner.height >= 3 {
        let [header_area, transcript_area, composer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        render_side_header(view, ctx, focused, side.is_streaming(), frame, header_area);
        render_side_transcript(
            app,
            side,
            pane.slot,
            ctx,
            config,
            frame,
            transcript_area,
            hits,
        );
        render_side_composer(side, ctx, config, focused, frame, composer_area);
    } else {
        let [header_area, composer_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

        render_side_header(view, ctx, focused, side.is_streaming(), frame, header_area);
        if composer_area.height > 0 {
            render_side_composer(side, ctx, config, focused, frame, composer_area);
        }
    }
}

fn compute_side_composer_height(
    input: &str,
    prompt: &str,
    content_width: u16,
    inner_height: u16,
) -> u16 {
    let max_rows = SIDE_COMPOSER_MAX_ROWS.min(inner_height.saturating_sub(2).max(1));
    let visual_lines = count_prompted_visual_lines(input, prompt, usize::from(content_width));
    u16::try_from(visual_lines)
        .unwrap_or(max_rows)
        .clamp(1, max_rows)
}

fn render_side_header(
    view: SideChatRenderCtx<'_>,
    ctx: RenderCtx<'_>,
    focused: bool,
    show_spinner: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }

    let app = view.app;
    let side = view.side;
    let config = view.config;
    let ascii = config.glyphs.is_ascii();
    let (mut spans, prefix_w, title_style) =
        begin_dock_pane_header(app, ctx, config, focused, show_spinner);
    let clean_title = crate::sanitize_body_line(&side.title);
    let trimmed = clean_title.trim();
    let title_text = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("side chat") {
        "Side chat".to_owned()
    } else if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("side:"))
    {
        trimmed.to_owned()
    } else {
        format!("Side: {trimmed}")
    };

    let remaining = width.saturating_sub(prefix_w);
    let hint = |command, action| {
        app.keymap()
            .compact_label(command)
            .map(|key| format!("{key} {action}"))
    };
    let separator = hint_separator(ascii);
    let mut hints = Vec::new();
    hints.extend(hint(CommandId::ToggleSideChat, "switch"));
    if focused {
        hints.extend(hint(
            CommandId::DismissOverlay,
            if view.wide { "main" } else { "hide" },
        ));
        if view.wide
            && !side.is_streaming()
            && side.input().is_empty()
            && let Some(hide) = hint(CommandId::Interrupt, "hide")
        {
            let hint_width = hints
                .iter()
                .map(|hint| hint.width() + separator.width())
                .sum::<usize>()
                + hide.width();
            if remaining >= hint_width + title_text.width().min(10) + 2 {
                hints.push(hide);
            }
        }
    }
    let hint = hints.join(separator);
    let selected_hint = (!hint.is_empty() && remaining > hint.width() + 6).then_some(hint);

    if let Some(hint) = selected_hint {
        let title_budget = remaining - hint.width() - 2;
        let fitted_title = truncate_to_width(&title_text, title_budget, ascii);
        let left_w = fitted_title.width();
        spans.push(Span::styled(fitted_title, title_style));
        _ = push_right_aligned_span(&mut spans, remaining, left_w, hint, ctx.theme.chrome.muted);
    } else {
        let fitted_title = truncate_to_width(&title_text, remaining, ascii);
        spans.push(Span::styled(fitted_title, title_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[expect(
    clippy::too_many_arguments,
    reason = "transcript helper forwards app, side state, dock slot, render context, frame, and hit map"
)]
fn render_side_transcript(
    app: &App,
    side: &SideChatState,
    slot: DockSlot,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let show_jump_pill =
        !app.is_selecting_text() && app.overlay().is_none() && app.active_trigger().is_none();
    render_entries(
        EntriesView {
            tracked: &side.entries,
            slice_start: 0,
            entry_offset: 0,
            hidden_turns: 0,
            scroll: &side.scroll,
            transcript_view: if ctx.expanded {
                TranscriptViewMode::Expanded
            } else {
                TranscriptViewMode::Normal
            },
            expand_overrides: side.expand_overrides(),
            markdown_caches: side.markdown_caches(),
            render_cache: side.render_cache(),
            spinner_tick: app.spinner_tick(),
            surface: crate::app::CodeBlockSurface::SideChat,
            copied_block: app.copied_code_block(),
            pane_target: Some(HitTarget::DockPane(slot)),
            jump_pill_target: show_jump_pill.then_some(HitTarget::SideChatJumpToBottom),
            pause_auto_follow: app.is_selecting_text(),
            now: app.task_clock_now(),
        },
        ctx,
        config,
        frame,
        area,
        hits,
    );
}

fn render_side_composer(
    side: &SideChatState,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    focused: bool,
    frame: &mut Frame,
    area: Rect,
) {
    let prompt_style = if focused {
        ctx.theme.message.user_prefix
    } else {
        ctx.theme.chrome.muted
    };
    let placeholder = if side.is_streaming() {
        "Working..."
    } else {
        "Ask a side question..."
    };
    render_prompted_input(
        PromptedInput {
            input: side.input(),
            raw_cursor: side.cursor(),
            prompt: &config.input.prompt,
            placeholder,
            ghost_suffix: None,
            inline_tokens: &[],
            prompt_style,
            focused,
            ascii: config.glyphs.is_ascii(),
        },
        ctx,
        frame,
        area,
    );
}
