//! Confirmation and permission prompt overlay renderers.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::{
    OVERLAY_HORIZONTAL_CHROME, OverlayChrome, apply_overlay_footer, format_overlay_title,
    overlay_block, scroll_position_indicator,
};
use crate::app::TopScrollState;
use crate::input::overlay::PermissionChoice;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::markdown::{MarkdownOptions, render_markdown};
use crate::render::ui::hint_bar::{join_hints, nav_vertical_key};
use crate::render::wrapping::{truncate_to_width, wrap_lines, wrap_markdown_lines};
use crate::style::theme::RenderCtx;

const CONFIRM_BUTTON_GAP: &str = "  ";
const MIN_SCROLLABLE_ARG_ROWS: usize = 3;

pub(super) struct PreparedConfirm<'a> {
    pub(super) title: &'a str,
    pub(super) message_lines: Vec<Line<'static>>,
    pub(super) selected: bool,
    pub(super) button_rows: Vec<Vec<(bool, String)>>,
    pub(super) scroll: &'a TopScrollState,
    pub(super) guarded: bool,
}

pub(super) struct PreparedPermission<'a> {
    pub(super) title: &'a str,
    pub(super) pinned_lines: Vec<Line<'static>>,
    pub(super) message_lines: Vec<Line<'static>>,
    pub(super) session_rule: Option<&'a str>,
    pub(super) allow_session: bool,
    pub(super) selected: PermissionChoice,
    pub(super) button_rows: Vec<Vec<(PermissionChoice, String)>>,
    pub(super) scroll: &'a TopScrollState,
    pub(super) guarded: bool,
}

struct ButtonPromptView<'a, T> {
    title: &'a str,
    hint: &'a str,
    pinned_lines: Vec<Line<'static>>,
    message_lines: Vec<Line<'static>>,
    session_rule: Option<&'a str>,
    selected: T,
    scroll: &'a TopScrollState,
    button_rows: Vec<Vec<(T, String)>>,
    guarded: bool,
}

pub(super) fn render_confirm_overlay(
    view: PreparedConfirm<'_>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let hint = join_hints(&["y/n", &cancel_hint], chrome.ascii);
    let prompt = ButtonPromptView {
        title: view.title,
        hint: &hint,
        pinned_lines: Vec::new(),
        message_lines: view.message_lines,
        session_rule: None,
        selected: view.selected,
        scroll: view.scroll,
        button_rows: view.button_rows,
        guarded: view.guarded,
    };
    render_button_prompt_overlay(
        prompt,
        HitTarget::ConfirmButton,
        ctx,
        chrome.ascii,
        frame,
        area,
        hits,
    );
}

pub(super) fn render_permission_overlay(
    view: PreparedPermission<'_>,
    ctx: RenderCtx<'_>,
    chrome: OverlayChrome<'_>,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let cancel_hint = chrome.dismiss.hint_label("cancel");
    let hint = join_hints(
        &[
            if view.allow_session { "y/a/n/d" } else { "y/n" },
            &cancel_hint,
        ],
        chrome.ascii,
    );
    let prompt = ButtonPromptView {
        title: view.title,
        hint: &hint,
        pinned_lines: view.pinned_lines,
        message_lines: view.message_lines,
        session_rule: view.session_rule,
        selected: view.selected,
        scroll: view.scroll,
        button_rows: view.button_rows,
        guarded: view.guarded,
    };
    render_button_prompt_overlay(
        prompt,
        HitTarget::PermissionButton,
        ctx,
        chrome.ascii,
        frame,
        area,
        hits,
    );
}

fn render_button_prompt_overlay<T: Copy + Eq>(
    view: ButtonPromptView<'_, T>,
    to_hit_target: impl Fn(T) -> HitTarget,
    ctx: RenderCtx<'_>,
    ascii: bool,
    frame: &mut Frame,
    area: Rect,
    hits: &mut HitMap,
) {
    let hint = if view.guarded {
        "keys guarded"
    } else {
        view.hint
    };
    let border_budget = usize::from(area.width.saturating_sub(2));
    let block_title = format_overlay_title(view.title, hint, border_budget, ascii);
    let mut block = overlay_block(block_title, ctx.theme.chrome.border_focused, ascii);
    let inner = block.inner(area);
    hits.push_selectable(inner);

    let content_width = area.width.saturating_sub(OVERLAY_HORIZONTAL_CHROME);
    let has_body = !view.pinned_lines.is_empty() || !view.message_lines.is_empty();
    let footer = prompt_footer_layout(
        usize::from(inner.height),
        view.button_rows.len(),
        view.session_rule.is_some(),
        has_body,
    );
    let available_body_rows = usize::from(inner.height).saturating_sub(footer.rows);
    let (pinned_lines, body_lines) = if view.pinned_lines.is_empty()
        || view.pinned_lines.len() + MIN_SCROLLABLE_ARG_ROWS <= available_body_rows
    {
        (view.pinned_lines, view.message_lines)
    } else {
        let mut merged = view.pinned_lines;
        merged.extend(view.message_lines);
        (Vec::new(), merged)
    };
    let pinned_rows = pinned_lines.len();
    let visible_body_rows = available_body_rows.saturating_sub(pinned_rows);
    let total_body_rows = body_lines.len();
    let max_scroll = total_body_rows.saturating_sub(visible_body_rows);
    let max_scroll_u16 = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let visible_u16 = u16::try_from(visible_body_rows).unwrap_or(u16::MAX);
    let clamped_scroll = view.scroll.record_viewport(visible_u16, max_scroll_u16);

    let scrollable = total_body_rows > visible_body_rows && visible_body_rows > 0;
    if scrollable {
        let indicator = scroll_position_indicator(
            clamped_scroll,
            max_scroll_u16,
            visible_body_rows,
            total_body_rows,
            ascii,
        );
        let nav = nav_vertical_key(ascii);
        let scroll_hint = format!("{nav} scroll");
        block = apply_overlay_footer(
            block,
            &scroll_hint,
            Some(&indicator),
            border_budget,
            ctx.theme.chrome.muted,
            ctx.theme.chrome.border_focused,
            ascii,
        );
    }

    let mut lines: Vec<Line<'static>> = pinned_lines;
    lines.extend(
        body_lines
            .into_iter()
            .skip(usize::from(clamped_scroll))
            .take(visible_body_rows),
    );
    append_prompt_footer_chrome(
        &mut lines,
        footer,
        view.session_rule,
        content_width,
        ctx,
        ascii,
    );
    append_button_rows(
        &mut lines,
        PromptButtons {
            rows: view.button_rows,
            selected: view.selected,
            guarded: view.guarded,
        },
        &to_hit_target,
        ctx,
        inner,
        hits,
    );

    let widget = Paragraph::new(lines).block(block);
    frame.render_widget(widget, area);

    if scrollable {
        paint_border_scrollbar(
            frame,
            area,
            BorderScrollbar {
                top_offset: pinned_rows,
                visible_rows: visible_body_rows,
                total_rows: total_body_rows,
                scroll_offset: usize::from(clamped_scroll),
                style: ctx.theme.chrome.border_focused,
                ascii,
            },
        );
    }
}

#[derive(Clone, Copy)]
struct PromptFooterLayout {
    show_rule: bool,
    show_rule_spacer: bool,
    show_button_spacer: bool,
    rows: usize,
}

fn append_prompt_footer_chrome(
    lines: &mut Vec<Line<'static>>,
    footer: PromptFooterLayout,
    session_rule: Option<&str>,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) {
    if footer.show_rule
        && let Some(rule) = session_rule
    {
        if footer.show_rule_spacer {
            lines.push(Line::default());
        }
        lines.push(session_rule_line(rule, content_width, ctx, ascii));
    }
    if footer.show_button_spacer {
        lines.push(Line::default());
    }
}

const fn prompt_footer_layout(
    inner_height: usize,
    button_rows: usize,
    has_session_rule: bool,
    has_body: bool,
) -> PromptFooterLayout {
    let extra_rows = inner_height.saturating_sub(button_rows);
    let show_rule = has_session_rule && extra_rows >= 1;
    let remaining_after_rule = extra_rows.saturating_sub(show_rule as usize);
    let has_visible_body = has_body && remaining_after_rule >= 1;
    let spacer_budget = remaining_after_rule.saturating_sub(has_visible_body as usize);
    let show_button_spacer = (show_rule || has_visible_body) && spacer_budget >= 1;
    let show_rule_spacer = show_rule && has_visible_body && spacer_budget >= 2;
    let rows = button_rows
        + (show_rule as usize)
        + (show_button_spacer as usize)
        + (show_rule_spacer as usize);
    PromptFooterLayout {
        show_rule,
        show_rule_spacer,
        show_button_spacer,
        rows,
    }
}

struct PromptButtons<T> {
    rows: Vec<Vec<(T, String)>>,
    selected: T,
    guarded: bool,
}

fn append_button_rows<T: Copy + Eq>(
    lines: &mut Vec<Line<'static>>,
    buttons: PromptButtons<T>,
    to_hit_target: &impl Fn(T) -> HitTarget,
    ctx: RenderCtx<'_>,
    inner: Rect,
    hits: &mut HitMap,
) {
    let gap_width = CONFIRM_BUTTON_GAP.width();
    for row in buttons.rows {
        let row_offset = lines.len();
        let mut spans = Vec::new();
        let mut col_offset = 0usize;
        for (idx, (choice, label)) in row.into_iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(CONFIRM_BUTTON_GAP));
                col_offset += gap_width;
            }
            let style = if buttons.guarded {
                ctx.theme.chrome.muted
            } else if buttons.selected == choice {
                ctx.theme.overlay.selected
            } else {
                ctx.theme.overlay.item
            };
            let label_width = label.width();
            spans.push(Span::styled(label, style));
            hits.push_row_span(
                inner,
                row_offset,
                col_offset,
                label_width,
                to_hit_target(choice),
            );
            col_offset += label_width;
        }
        lines.push(Line::from(spans));
    }
}

#[derive(Clone, Copy)]
struct BorderScrollbar {
    top_offset: usize,
    visible_rows: usize,
    total_rows: usize,
    scroll_offset: usize,
    style: ratatui::style::Style,
    ascii: bool,
}

fn paint_border_scrollbar(frame: &mut Frame, area: Rect, bar: BorderScrollbar) {
    let max_scroll = bar.total_rows.saturating_sub(bar.visible_rows);
    if area.width < 2 || bar.visible_rows < 2 || max_scroll == 0 {
        return;
    }
    let thumb_len =
        (bar.visible_rows * bar.visible_rows / bar.total_rows).clamp(1, bar.visible_rows - 1);
    let max_thumb_offset = bar.visible_rows - thumb_len;
    let clamped = bar.scroll_offset.min(max_scroll);
    let thumb_offset = (clamped * max_thumb_offset + max_scroll / 2) / max_scroll;
    let thumb_glyph = if bar.ascii { "#" } else { "┃" };
    let x = area.right() - 1;
    let track_start = area
        .y
        .saturating_add(1)
        .saturating_add(u16::try_from(bar.top_offset).unwrap_or(u16::MAX));
    let buf = frame.buffer_mut();
    for offset in thumb_offset..(thumb_offset + thumb_len) {
        let y = track_start.saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        if y < area.bottom().saturating_sub(1)
            && let Some(cell) = buf.cell_mut((x, y))
        {
            cell.set_symbol(thumb_glyph).set_style(bar.style);
        }
    }
}

pub(super) fn confirm_button_rows(
    confirm_label: &str,
    cancel_label: &str,
    content_width: u16,
) -> Vec<Vec<(bool, String)>> {
    let buttons = vec![
        (true, format!(" {confirm_label} ")),
        (false, format!(" {cancel_label} ")),
    ];
    wrap_button_rows(buttons, content_width)
}

pub(super) fn permission_button_rows(
    allow_session: bool,
    content_width: u16,
) -> Vec<Vec<(PermissionChoice, String)>> {
    let buttons = PermissionChoice::options(allow_session)
        .iter()
        .map(|&choice| {
            let label = choice.label();
            (choice, format!(" {label} "))
        })
        .collect();
    wrap_button_rows(buttons, content_width)
}

fn wrap_button_rows<T: Copy>(
    buttons: Vec<(T, String)>,
    content_width: u16,
) -> Vec<Vec<(T, String)>> {
    let max_width = usize::from(content_width);
    let gap_width = CONFIRM_BUTTON_GAP.width();
    let mut rows: Vec<Vec<(T, String)>> = Vec::new();
    let mut current_row: Vec<(T, String)> = Vec::new();
    let mut current_width = 0usize;

    for (choice, label) in buttons {
        let label_width = label.width();
        let added = if current_row.is_empty() {
            label_width
        } else {
            gap_width + label_width
        };
        if !current_row.is_empty() && current_width + added > max_width {
            rows.push(current_row);
            current_row = vec![(choice, label)];
            current_width = label_width;
        } else {
            current_row.push((choice, label));
            current_width += added;
        }
    }
    if !current_row.is_empty() {
        rows.push(current_row);
    }
    rows
}

pub(super) fn confirm_message_lines(
    message: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    non_empty_lines(render_prompt_markdown(message, content_width, ctx, ascii))
}

pub(super) fn permission_body_lines(
    message: &str,
    arguments: Option<&str>,
    content_width: u16,
    max_body_rows: usize,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let mut header_lines = render_prompt_markdown(message, content_width, ctx, ascii);
    let Some(arguments) = arguments else {
        return (Vec::new(), non_empty_lines(header_lines));
    };

    let raw_arg_lines: Vec<Line<'_>> = arguments
        .lines()
        .map(|line| {
            Line::from(Span::styled(
                crate::sanitize_body_line(line),
                ctx.theme.markdown.inline_code,
            ))
        })
        .collect();
    let arg_lines = wrap_lines(&raw_arg_lines, usize::from(content_width));
    let needs_separator =
        !header_lines.is_empty() && !header_lines.last().is_some_and(|l| l.spans.is_empty());

    if header_lines.len() + arg_lines.len() <= max_body_rows {
        if needs_separator && header_lines.len() + 1 + arg_lines.len() <= max_body_rows {
            header_lines.push(Line::default());
        }
        header_lines.extend(arg_lines);
        return (Vec::new(), non_empty_lines(header_lines));
    }

    if needs_separator {
        header_lines.push(Line::default());
    }
    (header_lines, arg_lines)
}

fn render_prompt_markdown(
    message: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Vec<Line<'static>> {
    let width_opt = (content_width > 0).then_some(content_width);
    let md_opts = MarkdownOptions::new(ctx.theme)
        .base_style(ctx.theme.overlay.title)
        .width(width_opt)
        .ascii(ascii);
    let rendered = render_markdown(message, &md_opts);
    wrap_markdown_lines(&rendered, usize::from(content_width))
}

fn non_empty_lines(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    if lines.is_empty() {
        vec![Line::default()]
    } else {
        lines
    }
}

fn session_rule_line(
    rule: &str,
    content_width: u16,
    ctx: RenderCtx<'_>,
    ascii: bool,
) -> Line<'static> {
    const PREFIX: &str = "Session rule: ";
    let max_width = usize::from(content_width);
    let prefix_width = PREFIX.width();
    if max_width <= prefix_width {
        return Line::from(Span::styled(
            truncate_to_width(PREFIX, max_width, ascii),
            ctx.theme.chrome.muted,
        ));
    }
    let rule_budget = max_width - prefix_width;
    let clean_rule = crate::sanitize_body_line(rule);
    let truncated_rule = truncate_to_width(&clean_rule, rule_budget, ascii);
    Line::from(vec![
        Span::styled(PREFIX, ctx.theme.chrome.muted),
        Span::styled(truncated_rule, ctx.theme.overlay.title),
    ])
}
