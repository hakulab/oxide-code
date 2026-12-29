//! Background notification transcript entry rendering.

use std::borrow::Cow;
use std::time::Duration;

use ox_core::message::{
    BackgroundNotification, BackgroundTaskNotification, SubagentNotificationStatus,
};
use ox_core::plugin::TaskFinalState;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr as _;

use super::super::disclosure::{BoundedBodySpec, bound_inline_body_lines};
use super::super::tool_call::{
    GutterCtx, HeaderBadge, HeaderParts, build_header_line, format_duration, push_gutter_line,
};
use super::TranscriptCtx;
use super::entries::{push_gutter_markdown_lines_with_offset, render_entry_markdown_with_offset};
use crate::render::markdown::MarkdownCache;
use crate::render::transcript_cache::{CachedActionHit, CachedCodeBlockHit};
use crate::style::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::render::ui) enum NotificationBatchTone {
    Ok,
    Cancelled,
    Failed,
}

pub(super) fn render_background_notification_entry(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    notifications: &[BackgroundNotification],
    entry_idx: usize,
    cache: &mut MarkdownCache,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let glyphs = &ctx.config.glyphs;
    let theme = ctx.render.theme;
    let marker = if ctx.render.expanded {
        glyphs.tool_expanded.as_str()
    } else {
        glyphs.tool_collapsed.as_str()
    };
    let tone = notification_batch_tone(notifications);
    let any_failed = tone == NotificationBatchTone::Failed;
    let icon = match tone {
        NotificationBatchTone::Failed | NotificationBatchTone::Cancelled => {
            glyphs.tool_error.as_str()
        }
        NotificationBatchTone::Ok => glyphs.tool_ok.as_str(),
    };
    let header_style = match tone {
        NotificationBatchTone::Failed => theme.tool.error,
        NotificationBatchTone::Cancelled => theme.chrome.muted,
        NotificationBatchTone::Ok => theme.tool.ok,
    };

    let (name, target, badge_text, duration) = notification_header(notifications);
    let badge_style = if any_failed {
        theme.tool.error
    } else {
        theme.chrome.muted
    };

    out.push(build_header_line(
        HeaderParts {
            marker,
            marker_style: theme.chrome.muted,
            icon,
            name: &name,
            header_style,
            target: target.as_deref(),
            target_style: theme.tool.body,
            badge: (!badge_text.is_empty())
                .then_some(HeaderBadge::Text(Cow::Borrowed(&badge_text), badge_style)),
            duration: duration.as_deref(),
        },
        theme,
        usize::from(ctx.inner_width),
        ctx.ascii,
    ));

    if !ctx.render.expanded {
        return None;
    }

    let gutter_ctx = GutterCtx::new(theme, marker, any_failed, ctx.inner_width, ctx.ascii, None);
    render_expanded_background_notifications(
        out,
        code_hits,
        notifications,
        entry_idx,
        cache,
        gutter_ctx,
        ctx,
    )
}

pub(in crate::render::ui) fn notification_batch_tone(
    notifications: &[BackgroundNotification],
) -> NotificationBatchTone {
    if notifications.iter().any(notification_is_failed) {
        NotificationBatchTone::Failed
    } else if !notifications.is_empty() && notifications.iter().all(notification_is_cancelled) {
        NotificationBatchTone::Cancelled
    } else {
        NotificationBatchTone::Ok
    }
}

fn notification_is_failed(item: &BackgroundNotification) -> bool {
    match item {
        BackgroundNotification::Subagent(n) => n.status == SubagentNotificationStatus::Failed,
        BackgroundNotification::Task(t) => t.status == TaskFinalState::Failed,
    }
}

fn notification_is_cancelled(item: &BackgroundNotification) -> bool {
    matches!(
        item,
        BackgroundNotification::Task(t) if t.status == TaskFinalState::Cancelled
    )
}

fn notification_header(
    notifications: &[BackgroundNotification],
) -> (String, Option<String>, String, Option<String>) {
    match notifications {
        [BackgroundNotification::Subagent(single)] => {
            let name = crate::sanitize_body_line(&single.agent_name).into_owned();
            let raw_target = if single.summary.trim().is_empty() {
                single.description.as_str()
            } else {
                single.summary.as_str()
            };
            let target = (!raw_target.trim().is_empty())
                .then(|| crate::sanitize_body_line(raw_target).into_owned());
            let badge = single.status.as_str().to_owned();
            (name, target, badge, None)
        }
        [BackgroundNotification::Task(single)] => {
            let raw_name = if single.kind.trim().is_empty() {
                "task"
            } else {
                single.kind.as_str()
            };
            let name = crate::sanitize_body_line(raw_name).into_owned();
            let raw_target = crate::transcript::task_notification_label(single);
            let target = (!raw_target.trim().is_empty())
                .then(|| crate::sanitize_body_line(raw_target).into_owned());
            let badge = single.status_label();
            let duration = single
                .duration_ms
                .and_then(|ms| format_duration(Duration::from_millis(ms)));
            (name, target, badge, duration)
        }
        many => {
            let header_name = notification_group_label(many);
            let names: Vec<String> = many.iter().map(notification_short_name).collect();
            let target = (!names.is_empty()).then(|| names.join(", "));
            let failed_count = many.iter().filter(|n| notification_is_failed(n)).count();
            let cancelled_count = many.iter().filter(|n| notification_is_cancelled(n)).count();
            let ok_count = many
                .len()
                .saturating_sub(failed_count.saturating_add(cancelled_count));
            let mut parts = Vec::with_capacity(3);
            if failed_count > 0 {
                parts.push(format!("{failed_count} failed"));
            }
            if cancelled_count > 0 {
                parts.push(format!("{cancelled_count} cancelled"));
            }
            if ok_count > 0 {
                parts.push(format!("{ok_count} completed"));
            }
            (header_name.to_owned(), target, parts.join(", "), None)
        }
    }
}

pub(in crate::render::ui) fn notification_group_label(
    items: &[BackgroundNotification],
) -> &'static str {
    if items
        .iter()
        .all(|item| matches!(item, BackgroundNotification::Subagent(_)))
    {
        "Subagents"
    } else if items
        .iter()
        .all(|item| matches!(item, BackgroundNotification::Task(_)))
    {
        "Background tasks"
    } else {
        "Background"
    }
}

fn notification_short_name(item: &BackgroundNotification) -> String {
    match item {
        BackgroundNotification::Subagent(n) => {
            crate::sanitize_body_line(&n.agent_name).into_owned()
        }
        BackgroundNotification::Task(t) => {
            let raw = crate::transcript::task_notification_label(t);
            crate::sanitize_body_line(raw).into_owned()
        }
    }
}

fn render_expanded_background_notifications(
    out: &mut Vec<Line<'static>>,
    code_hits: &mut Vec<CachedCodeBlockHit>,
    notifications: &[BackgroundNotification],
    entry_idx: usize,
    cache: &mut MarkdownCache,
    gutter_ctx: GutterCtx<'_>,
    ctx: TranscriptCtx<'_>,
) -> Option<CachedActionHit> {
    let theme = ctx.render.theme;
    let mut body_lines = Vec::new();
    let mut body_code_hits = Vec::new();
    let mut code_block_offset = 0usize;
    let is_batched = notifications.len() > 1;
    let body_width = u16::try_from(gutter_ctx.body_width).unwrap_or(u16::MAX);
    let mut item_cache = MarkdownCache::new();

    _ = push_background_notification_body(
        &mut body_lines,
        notifications,
        &gutter_ctx,
        None,
        |dst, trimmed| {
            let active_cache = if is_batched {
                item_cache.clear();
                &mut item_cache
            } else {
                &mut *cache
            };
            let rendered = render_entry_markdown_with_offset(
                trimmed,
                (body_width > 0).then_some(body_width),
                entry_idx,
                code_block_offset,
                active_cache,
                ctx,
            );
            let block_count = rendered
                .copy_anchors
                .iter()
                .map(|anchor| anchor.block_idx + 1)
                .max()
                .unwrap_or(0);
            push_gutter_markdown_lines_with_offset(
                dst,
                rendered,
                &gutter_ctx,
                ctx.surface,
                entry_idx,
                code_block_offset,
                &mut body_code_hits,
            );
            code_block_offset += block_count;
            0
        },
    );

    let prefix_width = gutter_ctx.gutter.content.width();
    let action = bound_inline_body_lines(
        out,
        body_lines,
        Some(&mut body_code_hits),
        &BoundedBodySpec {
            prefix: gutter_ctx.gutter,
            prefix_width,
            inner_width: ctx.inner_width,
            pre_omitted: 0,
            theme,
            ascii: ctx.ascii,
            show_action: ctx.show_expand_hint,
        },
    );
    code_hits.extend(body_code_hits);
    action
}

/// Renders a batch of background notifications into `out`, stopping emission once `max_lines` is
/// reached and returning the count of omitted lines across all remaining items.
pub(in crate::render::ui) fn push_background_notification_body(
    out: &mut Vec<Line<'static>>,
    notifications: &[BackgroundNotification],
    gutter_ctx: &GutterCtx<'_>,
    max_lines: Option<usize>,
    mut push_markdown: impl FnMut(&mut Vec<Line<'static>>, &str) -> usize,
) -> usize {
    let theme = gutter_ctx.theme;
    let is_batched = notifications.len() > 1;
    let mut omitted = 0usize;

    for (idx, item) in notifications.iter().enumerate() {
        if max_lines.is_some_and(|limit| out.len() >= limit) {
            omitted = omitted.saturating_add(estimate_notification_lines(item, theme));
            continue;
        }
        if idx > 0 {
            if gutter_ctx.gutter.content.is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from(gutter_ctx.gutter.clone()));
            }
        }
        if is_batched {
            if max_lines.is_some_and(|limit| out.len() >= limit) {
                omitted = omitted.saturating_add(estimate_notification_lines(item, theme));
                continue;
            }
            push_gutter_line(
                out,
                background_notification_subheader(item, theme),
                gutter_ctx,
            );
        }
        let item_omitted =
            push_single_notification_body(out, item, gutter_ctx, max_lines, &mut push_markdown);
        omitted = omitted.saturating_add(item_omitted);
    }

    omitted
}

fn push_single_notification_body(
    out: &mut Vec<Line<'static>>,
    item: &BackgroundNotification,
    gutter_ctx: &GutterCtx<'_>,
    max_lines: Option<usize>,
    push_markdown: &mut impl FnMut(&mut Vec<Line<'static>>, &str) -> usize,
) -> usize {
    let theme = gutter_ctx.theme;
    match item {
        BackgroundNotification::Subagent(subagent) => match subagent.status {
            SubagentNotificationStatus::Completed => {
                let trimmed = subagent.detail.trim();
                if trimmed.is_empty() {
                    push_bounded_placeholder(out, "(no text output)", gutter_ctx, max_lines)
                } else {
                    push_markdown(out, trimmed)
                }
            }
            SubagentNotificationStatus::Failed => {
                let text = crate::transcript::subagent_notification_body(subagent);
                if text.trim().is_empty() {
                    push_bounded_placeholder(out, "(no error detail)", gutter_ctx, max_lines)
                } else {
                    let error_lines = text.lines().map(|raw_line| {
                        let clean = crate::sanitize_body_line(raw_line);
                        Line::from(Span::styled(clean.into_owned(), theme.tool.error))
                    });
                    push_bounded_gutter_lines(out, error_lines, gutter_ctx, max_lines)
                }
            }
        },
        BackgroundNotification::Task(task) => push_bounded_gutter_lines(
            out,
            task_notification_lines(task, theme),
            gutter_ctx,
            max_lines,
        ),
    }
}

fn push_bounded_placeholder(
    out: &mut Vec<Line<'static>>,
    label: &'static str,
    gutter_ctx: &GutterCtx<'_>,
    max_lines: Option<usize>,
) -> usize {
    push_bounded_gutter_lines(
        out,
        std::iter::once(Line::from(Span::styled(
            label,
            gutter_ctx.theme.chrome.muted,
        ))),
        gutter_ctx,
        max_lines,
    )
}

fn push_bounded_gutter_lines(
    out: &mut Vec<Line<'static>>,
    lines: impl IntoIterator<Item = Line<'static>>,
    gutter_ctx: &GutterCtx<'_>,
    max_lines: Option<usize>,
) -> usize {
    let mut iter = lines.into_iter();
    for line in iter.by_ref() {
        if max_lines.is_some_and(|limit| out.len() >= limit) {
            return iter.count().saturating_add(1);
        }
        push_gutter_line(out, line, gutter_ctx);
    }
    0
}

fn estimate_notification_lines(item: &BackgroundNotification, theme: &Theme) -> usize {
    match item {
        BackgroundNotification::Subagent(subagent) => match subagent.status {
            SubagentNotificationStatus::Completed => subagent.detail.trim().lines().count().max(1),
            SubagentNotificationStatus::Failed => {
                crate::transcript::subagent_notification_body(subagent)
                    .lines()
                    .count()
                    .max(1)
            }
        },
        BackgroundNotification::Task(task) => task_notification_lines(task, theme).count().max(1),
    }
}

fn background_notification_subheader(
    item: &BackgroundNotification,
    theme: &Theme,
) -> Line<'static> {
    let style = if notification_is_failed(item) {
        theme.tool.error
    } else if notification_is_cancelled(item) {
        theme.chrome.muted
    } else {
        theme.tool.ok
    };
    Line::from(Span::styled(notification_label(item), style))
}

pub(in crate::render::ui) fn notification_label(item: &BackgroundNotification) -> String {
    let name = notification_short_name(item);
    let badge = match item {
        BackgroundNotification::Subagent(agent) => agent.status.as_str().to_owned(),
        BackgroundNotification::Task(task) => task.status_label(),
    };
    format!("{name} ({badge})")
}

fn task_notification_lines<'a>(
    task: &'a BackgroundTaskNotification,
    theme: &Theme,
) -> impl Iterator<Item = Line<'static>> + 'a {
    let failed = task.status == TaskFinalState::Failed;
    let style = if failed {
        theme.tool.error
    } else {
        theme.tool.body
    };
    let detail = task.detail.trim_end();
    let path = crate::transcript::task_notification_output_path(task);
    let footer = if let Some(path) = path {
        let clean = crate::sanitize_body_line(path);
        Some(format!("Output log: {clean}"))
    } else if detail.is_empty() {
        Some(
            if failed {
                "(no error detail)"
            } else {
                "(no output)"
            }
            .to_owned(),
        )
    } else {
        None
    };
    let footer = footer.map(|text| Line::from(Span::styled(text, theme.chrome.muted)));
    detail
        .lines()
        .map(move |line| {
            let clean = crate::sanitize_body_line(line);
            Line::from(Span::styled(clean.into_owned(), style))
        })
        .chain(footer)
}
