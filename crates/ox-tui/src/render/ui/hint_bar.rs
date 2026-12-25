//! Priority-fitting single-line hint and footer bar layout.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::primitives::{CHROME_LEFT_RAIL, inset_left};
use crate::app::{App, FocusTarget, NormalFocus, TaskStripItem};
use crate::input::dismiss::DismissPolicy;
use crate::input::keymap::CommandId;
use crate::render::hit_map::{HitMap, HitTarget};
use crate::render::wrapping::truncate_to_width;
use crate::style::config::TuiConfig;
use crate::style::theme::RenderCtx;

/// Lower `priority` values are kept first when space is tight.
#[derive(Debug, Clone, Copy)]
pub(super) struct HintItem<'a> {
    pub(super) text: &'a str,
    pub(super) priority: u8,
}

impl<'a> HintItem<'a> {
    pub(super) const fn new(text: &'a str, priority: u8) -> Self {
        Self { text, priority }
    }
}

pub(super) const fn hint_separator(ascii: bool) -> &'static str {
    if ascii { " | " } else { " · " }
}

pub(super) const fn nav_vertical_key(ascii: bool) -> &'static str {
    if ascii { "Up/Down" } else { "↑/↓" }
}

pub(super) const fn nav_horizontal_key(ascii: bool) -> &'static str {
    if ascii { "<-/->" } else { "←/→" }
}

pub(super) fn join_hints(items: &[&str], ascii: bool) -> String {
    items.join(hint_separator(ascii))
}

pub(super) fn render_focus_hint_bar(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    frame: &mut Frame,
    area: Rect,
) {
    let area = inset_left(area, CHROME_LEFT_RAIL);
    let width = usize::from(area.width);
    if width == 0 || area.height == 0 {
        return;
    }

    let ascii = config.glyphs.is_ascii();
    let muted = ctx.theme.chrome.muted;

    match app.focus_target() {
        FocusTarget::Normal(NormalFocus::TaskStrip) => {
            let selected_item = app
                .selected_task_strip_index()
                .and_then(|idx| app.task_strip_items().get(idx).copied());
            let nav = nav_vertical_key(ascii);
            let select_hint = format!("{nav} select");
            let back_hint = DismissPolicy::EscOrQ.hint_label("back");
            let line = if let Some(TaskStripItem::FinishedGroup { expanded, .. }) = selected_item {
                let enter_hint = if expanded {
                    "Enter collapse"
                } else {
                    "Enter expand"
                };
                let items = [
                    HintItem::new(&select_hint, 2),
                    HintItem::new(enter_hint, 0),
                    HintItem::new("x dismiss all", 3),
                    HintItem::new(&back_hint, 1),
                ];
                fit_hint_bar(None, &items, muted, width, ascii)
            } else {
                let items = [
                    HintItem::new(&select_hint, 2),
                    HintItem::new("Enter open", 0),
                    HintItem::new("k cancel", 3),
                    HintItem::new("x dismiss", 4),
                    HintItem::new(&back_hint, 1),
                ];
                fit_hint_bar(None, &items, muted, width, ascii)
            };
            frame.render_widget(Paragraph::new(line), area);
        }

        FocusTarget::Normal(NormalFocus::Composer) => {
            let line = build_composer_focus_hint_line(app, ctx, config, width, ascii);
            frame.render_widget(Paragraph::new(line), area);
        }

        FocusTarget::Fullscreen
        | FocusTarget::Overlay
        | FocusTarget::Normal(NormalFocus::SideChat | NormalFocus::DiffPane) => {}
    }
}

fn build_composer_focus_hint_line(
    app: &App,
    ctx: RenderCtx<'_>,
    config: &TuiConfig,
    width: usize,
    ascii: bool,
) -> Line<'static> {
    let muted = ctx.theme.chrome.muted;
    let cmd = config.input.triggers.command;

    if app.is_busy() && !app.pending_steering().is_empty() {
        let mut owned = Vec::with_capacity(3);
        push_key_hint(&mut owned, app, CommandId::HistoryPrev, "edit", 1);
        push_key_hint(&mut owned, app, CommandId::SteerInterrupt, "send now", 0);
        push_key_hint(&mut owned, app, CommandId::Interrupt, "stop", 2);
        return fit_owned_hints(&owned, muted, width, ascii);
    }

    if app.can_detach_running_task() {
        let mut owned = Vec::with_capacity(3);
        push_key_hint(&mut owned, app, CommandId::DetachTask, "background", 0);
        push_key_hint(&mut owned, app, CommandId::Interrupt, "stop", 1);
        push_key_hint(&mut owned, app, CommandId::CycleSessionMode, "mode", 2);
        return fit_owned_hints(&owned, muted, width, ascii);
    }

    if let Some(hint) = app.active_hint() {
        let sanitized_glyph = crate::sanitize_body_line(&config.glyphs.tip);
        let glyph = sanitized_glyph.trim();
        let prefix = (!glyph.is_empty()).then(|| format!("{glyph} "));
        let prefix_w = prefix.as_deref().map_or(0, str::width);
        let text = crate::sanitize_body_line(&hint.text);
        let dismiss = DismissPolicy::EscOnly.hint_label("dismiss");
        let sep = hint_separator(ascii);
        let full_w = prefix_w + text.width() + sep.width() + dismiss.width();
        return if full_w <= width {
            let mut spans = Vec::with_capacity(4);
            if let Some(prefix) = prefix {
                spans.push(Span::styled(prefix, ctx.theme.overlay.title));
            }
            spans.push(Span::styled(text.into_owned(), ctx.theme.overlay.item));
            spans.push(Span::styled(sep, ctx.theme.chrome.border));
            spans.push(Span::styled(dismiss, muted));
            Line::from(spans)
        } else if let Some(text_budget) =
            width.checked_sub(prefix_w + sep.width() + dismiss.width())
            && text_budget >= 4
        {
            let mut spans = Vec::with_capacity(4);
            if let Some(prefix) = prefix {
                spans.push(Span::styled(prefix, ctx.theme.overlay.title));
            }
            spans.push(Span::styled(
                truncate_to_width(&text, text_budget, ascii),
                ctx.theme.overlay.item,
            ));
            spans.push(Span::styled(sep, ctx.theme.chrome.border));
            spans.push(Span::styled(dismiss, muted));
            Line::from(spans)
        } else {
            let combined = match prefix {
                Some(prefix) => format!("{prefix}{text}"),
                None => text.into_owned(),
            };
            Line::from(Span::styled(
                truncate_to_width(&combined, width, ascii),
                ctx.theme.overlay.item,
            ))
        };
    }

    if !app.background_tasks().is_empty() {
        let mut owned = Vec::with_capacity(4);
        push_key_hint(&mut owned, app, CommandId::CycleSessionMode, "mode", 1);
        let tasks_hint = if ascii {
            "Down manage tasks"
        } else {
            "↓ manage tasks"
        };
        owned.push((tasks_hint.to_owned(), 0));
        push_key_hint(&mut owned, app, CommandId::ToggleExpand, "expand", 2);
        owned.push((format!("{cmd}help"), 3));
        return fit_owned_hints(&owned, muted, width, ascii);
    }

    let mut owned = Vec::with_capacity(4);
    owned.push((format!("{cmd}help"), 0));
    push_key_hint(&mut owned, app, CommandId::CycleSessionMode, "mode", 1);
    push_key_hint(&mut owned, app, CommandId::ToggleExpand, "expand", 2);
    push_key_hint(&mut owned, app, CommandId::OpenPalette, "palette", 3);
    fit_owned_hints(&owned, muted, width, ascii)
}

fn push_key_hint(
    out: &mut Vec<(String, u8)>,
    app: &App,
    command: CommandId,
    verb: &str,
    priority: u8,
) {
    if let Some(seq) = app.keymap().sequences_for(command).into_iter().next() {
        out.push((format!("{seq} {verb}"), priority));
    }
}

fn fit_owned_hints(
    owned: &[(String, u8)],
    style: Style,
    max_width: usize,
    ascii: bool,
) -> Line<'static> {
    let items: Vec<HintItem<'_>> = owned
        .iter()
        .map(|(text, priority)| HintItem::new(text.as_str(), *priority))
        .collect();
    fit_hint_bar(None, &items, style, max_width, ascii)
}

/// Always shows `prefix` (truncated if needed), selects remaining items by ascending `priority`,
/// and emits them in slice order.
pub(super) fn fit_hint_bar(
    prefix: Option<(&str, Style)>,
    items: &[HintItem<'_>],
    hint_style: Style,
    max_width: usize,
    ascii: bool,
) -> Line<'static> {
    fit_hint_bar_with_rects(prefix, items, hint_style, max_width, ascii).0
}

pub(super) fn render_interactive_hint_bar(
    prefix: Option<(&str, Style)>,
    items: &[(HintItem<'_>, Option<HitTarget>)],
    hint_style: Style,
    ascii: bool,
    frame: &mut Frame,
    inner: Rect,
    hits: &mut HitMap,
) {
    let hint_items: Vec<HintItem<'_>> = items.iter().map(|&(item, _)| item).collect();
    let (line, item_rects) = fit_hint_bar_with_rects(
        prefix,
        &hint_items,
        hint_style,
        usize::from(inner.width),
        ascii,
    );
    for (item_idx, x_off, width) in item_rects {
        if let Some(target) = items.get(item_idx).and_then(|&(_, target)| target) {
            hits.push_row_span(inner, 0, usize::from(x_off), usize::from(width), target);
        }
    }
    frame.render_widget(Paragraph::new(line), inner);
}

/// Returns the rendered line and `(item_index, x_offset, width)` spans for each included item.
fn fit_hint_bar_with_rects(
    prefix: Option<(&str, Style)>,
    items: &[HintItem<'_>],
    hint_style: Style,
    max_width: usize,
    ascii: bool,
) -> (Line<'static>, Vec<(usize, u16, u16)>) {
    if max_width == 0 {
        return (Line::default(), Vec::new());
    }

    let separator = hint_separator(ascii);
    let mut spans = Vec::new();
    let mut used = 0usize;
    let has_prefix = if let Some((prefix_text, prefix_style)) = prefix {
        let fitted = truncate_to_width(prefix_text, max_width, ascii);
        used = fitted.width();
        spans.push(Span::styled(fitted, prefix_style));
        true
    } else {
        false
    };

    let sep_width = separator.width();
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&idx| (items[idx].priority, idx));

    let mut included = vec![false; items.len()];
    let mut included_count = 0usize;

    for idx in order {
        let item_width = items[idx].text.width();
        let needs_sep = has_prefix || included_count > 0;
        let extra = item_width + if needs_sep { sep_width } else { 0 };
        if used + extra <= max_width {
            included[idx] = true;
            used += extra;
            included_count += 1;
        }
    }

    let mut item_rects = Vec::with_capacity(included_count);
    if included_count > 0 {
        let mut col = if has_prefix {
            spans.push(Span::styled(separator, hint_style));
            spans[0].width() + sep_width
        } else {
            0
        };
        let mut joined = String::new();
        let mut emitted = 0usize;
        for (idx, item) in items.iter().enumerate() {
            if !included[idx] {
                continue;
            }
            if emitted > 0 {
                joined.push_str(separator);
                col += sep_width;
            }
            let item_w = item.text.width();
            item_rects.push((
                idx,
                u16::try_from(col).unwrap_or(u16::MAX),
                u16::try_from(item_w).unwrap_or(u16::MAX),
            ));
            joined.push_str(item.text);
            col += item_w;
            emitted += 1;
        }
        spans.push(Span::styled(joined, hint_style));
    }

    (Line::from(spans), item_rects)
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;
    use unicode_width::UnicodeWidthStr as _;

    use super::{HintItem, fit_hint_bar};
    use crate::test_support::line_text;

    #[test]
    fn fit_hint_bar_drops_lower_priority_items_and_preserves_display_order() {
        let items = [
            HintItem::new("↑/↓ turn", 2),
            HintItem::new("Shift+↑/↓ scroll", 4),
            HintItem::new("Ctrl+O expand", 5),
            HintItem::new("Enter rewind", 0),
            HintItem::new("f fork", 3),
            HintItem::new("Esc cancel", 1),
        ];
        let prefix = Some(("Rewind [turn 2/3]", Style::default()));

        let cases = [
            (
                100,
                "Rewind [turn 2/3] · ↑/↓ turn · Shift+↑/↓ scroll · Ctrl+O expand · Enter rewind · f fork · Esc cancel",
            ),
            (
                60,
                "Rewind [turn 2/3] · ↑/↓ turn · Enter rewind · Esc cancel",
            ),
            (50, "Rewind [turn 2/3] · Enter rewind · Esc cancel"),
            (40, "Rewind [turn 2/3] · Enter rewind"),
            (20, "Rewind [turn 2/3]"),
            (12, "Rewind [tur…"),
            (0, ""),
        ];

        for (width, expected) in cases {
            let line = fit_hint_bar(prefix, &items, Style::default(), width, false);
            let actual = line_text(&line);
            assert_eq!(actual, expected, "width={width}");
            assert!(actual.width() <= width, "width={width}, actual={actual:?}");
        }
    }

    #[test]
    fn fit_hint_bar_without_prefix_handles_narrow_widths_and_ascii_mode() {
        let items = [
            HintItem::new("Enter send", 0),
            HintItem::new("Shift+Enter newline", 3),
            HintItem::new("Ctrl+O expand", 4),
            HintItem::new("/help", 2),
            HintItem::new("Ctrl+C quit", 1),
        ];

        let cases = [
            (
                80,
                "Enter send | Shift+Enter newline | Ctrl+O expand | /help | Ctrl+C quit",
            ),
            (40, "Enter send | /help | Ctrl+C quit"),
            (20, "Enter send | /help"),
            (12, "Enter send"),
            (5, "/help"),
            (4, ""),
        ];

        for (width, expected) in cases {
            let line = fit_hint_bar(None, &items, Style::default(), width, true);
            let actual = line_text(&line);
            assert_eq!(actual, expected, "width={width}");
            assert!(actual.width() <= width, "width={width}, actual={actual:?}");
        }
    }
}
