//! 24-week daily activity heatmap renderer for the `/stats` Overview tab.

use std::collections::HashMap;

use jiff::civil::Date;
use ox_protocol::tui::{HitRegionAction, SurfaceHitRegion};
use ox_tui_ansi::render_widget_to_ansi;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr as _;

use super::table::{TableSpec, render_table_widget, table_height};
use super::theme::{DrawCtx, StatsTheme, fg_only};
use super::{section_heading_line, wide_vertical_divider};
use crate::db::{DailyActivity, DailyTrendPoint, HEATMAP_DAYS};
use crate::format::{format_cost_usd, format_tokens, format_turns};
use crate::metrics::active_days_count;

const HEATMAP_GUTTER_WIDTH: usize = 4;
const MAX_HEATMAP_WEEKS: usize = HEATMAP_DAYS / 7;

pub(super) fn render_heatmap(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<String> {
    let lines = heatmap_lines(days, width, ctx);
    let height = u16::try_from(lines.len()).unwrap_or(0);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        frame.render_widget(Paragraph::new(lines), frame.area());
    })
}

pub(super) fn render_heatmap_and_table(
    days: &[DailyActivity],
    table: &TableSpec,
    width: u16,
    left_w: u16,
    ctx: DrawCtx,
) -> Vec<String> {
    let (divider, divider_w) = wide_vertical_divider(ctx);
    let left_lines = heatmap_lines(days, left_w, ctx);
    let left_h = u16::try_from(left_lines.len()).unwrap_or(0);
    let height = left_h.max(table_height(table));
    if width == 0 || height == 0 {
        return Vec::new();
    }
    render_widget_to_ansi(width, height, |frame| {
        let cols = Layout::horizontal([
            Constraint::Length(left_w),
            Constraint::Length(divider_w),
            Constraint::Min(0),
        ])
        .split(frame.area());
        frame.render_widget(Paragraph::new(left_lines), cols[0]);
        let rule_lines: Vec<Line<'static>> = (0..height)
            .map(|_| Line::styled(divider.clone(), ctx.theme.border))
            .collect();
        frame.render_widget(Paragraph::new(rule_lines), cols[1]);
        render_table_widget(frame, cols[2], table, ctx);
    })
}

pub(super) fn heatmap_day_regions(
    days: &[DailyActivity],
    daily_trend: &[DailyTrendPoint],
    width: u16,
    ctx: DrawCtx,
    row_offset: u16,
) -> Vec<SurfaceHitRegion> {
    if days.is_empty() || width == 0 {
        return Vec::new();
    }
    let width_usize = usize::from(width);
    let weeks = build_heatmap_weeks(days);
    let visible = visible_heatmap_weeks(&weeks, width_usize);
    let has_month_header = build_month_header(visible, width_usize, ctx).is_some();
    let grid_start_row = row_offset
        .saturating_add(1)
        .saturating_add(u16::from(has_month_header));
    let trend_by_date: HashMap<&str, &DailyTrendPoint> = daily_trend
        .iter()
        .map(|point| (point.date.as_str(), point))
        .collect();

    let mut regions = Vec::new();
    for dow in 0..7usize {
        let row = grid_start_row.saturating_add(u16::try_from(dow).unwrap_or(0));
        for (week_idx, week) in visible.iter().enumerate() {
            let col = HEATMAP_GUTTER_WIDTH + week_idx * 2;
            if col >= width_usize {
                break;
            }
            let Some(day) = week.slots[dow] else {
                continue;
            };
            let content =
                format_day_inspect(day, trend_by_date.get(day.date.as_str()).copied(), ctx);
            regions.push(SurfaceHitRegion {
                row,
                col: u16::try_from(col).unwrap_or(u16::MAX),
                width: 1,
                height: 1,
                action: HitRegionAction::Inspect {
                    title: Some(day.date.clone()),
                    content,
                },
            });
        }
    }
    regions
}

fn format_day_inspect(
    day: &DailyActivity,
    trend: Option<&DailyTrendPoint>,
    ctx: DrawCtx,
) -> String {
    let sep = ctx.glyphs.sep;
    if let Some(point) = trend {
        let mut parts = vec![format!("{} tokens", format_tokens(point.total_tokens()))];
        if let Some(cost_micros) = point.cost_micros {
            parts.push(format_cost_usd(cost_micros));
        }
        if point.sessions > 0 {
            let noun = if point.sessions == 1 {
                "session"
            } else {
                "sessions"
            };
            parts.push(format!("{} {noun}", point.sessions));
        }
        parts.push(format_turns(point.turns));
        parts.join(sep)
    } else if day.value > 0 {
        format!("{} tokens", format_tokens(day.value))
    } else {
        "No activity".to_owned()
    }
}

fn visible_heatmap_weeks<'a>(
    weeks: &'a [HeatmapWeek<'a>],
    width_usize: usize,
) -> &'a [HeatmapWeek<'a>] {
    let max_weeks = (width_usize.saturating_sub(HEATMAP_GUTTER_WIDTH) / 2).min(MAX_HEATMAP_WEEKS);
    if max_weeks == 0 {
        &weeks[weeks.len().saturating_sub(1)..]
    } else if weeks.len() > max_weeks {
        &weeks[weeks.len() - max_weeks..]
    } else {
        weeks
    }
}

struct HeatmapWeek<'a> {
    month: Option<u32>,
    slots: [Option<&'a DailyActivity>; 7],
}

fn heatmap_lines(days: &[DailyActivity], width: u16, ctx: DrawCtx) -> Vec<Line<'static>> {
    let active_days = active_days_count(days);
    let subtitle = if active_days == 1 {
        "1 active day".to_owned()
    } else {
        format!("{active_days} active days")
    };
    let width_usize = usize::from(width);
    let mut lines = vec![section_heading_line(
        "Activity (last 24 weeks)",
        Some(&subtitle),
        ctx,
    )];
    if days.is_empty() {
        lines.push(Line::styled("No activity data.", ctx.theme.muted));
        return lines;
    }

    let weeks = build_heatmap_weeks(days);
    let visible = visible_heatmap_weeks(&weeks, width_usize);

    if let Some(month_line) = build_month_header(visible, width_usize, ctx) {
        lines.push(month_line);
    }

    let day_labels = ["Mon ", "    ", "Wed ", "    ", "Fri ", "    ", "    "];
    for (dow, label) in day_labels.iter().enumerate() {
        let mut spans = vec![Span::styled(*label, ctx.theme.muted)];
        for (week_idx, week) in visible.iter().enumerate() {
            if week_idx > 0 {
                spans.push(Span::raw(" "));
            }
            if let Some(day) = week.slots[dow] {
                let level = usize::from(day.level.min(4));
                spans.push(Span::styled(
                    ctx.glyphs.heatmap_levels[level],
                    heatmap_level_style(level, ctx.theme),
                ));
            } else {
                spans.push(Span::raw(" "));
            }
        }
        lines.push(Line::from(spans));
    }

    let mut legend = vec![Span::styled("Less ", ctx.theme.muted)];
    for (level, glyph) in ctx.glyphs.heatmap_levels.iter().enumerate() {
        if level > 0 {
            legend.push(Span::raw(" "));
        }
        legend.push(Span::styled(*glyph, heatmap_level_style(level, ctx.theme)));
    }
    legend.push(Span::styled(" More", ctx.theme.muted));
    let used: usize = legend.iter().map(Span::width).sum();
    if used + " (tokens)".width() <= width_usize {
        legend.push(Span::styled(" (tokens)", ctx.theme.muted));
    }
    lines.push(Line::from(legend));
    lines
}

#[derive(PartialEq, Eq)]
enum HeatmapWeekKey {
    Iso(i16, i8),
    Index(usize),
}

fn build_heatmap_weeks(days: &[DailyActivity]) -> Vec<HeatmapWeek<'_>> {
    let mut weeks: Vec<HeatmapWeek<'_>> = Vec::new();
    let mut current_week: Option<HeatmapWeekKey> = None;

    for (idx, day) in days.iter().enumerate() {
        let (week_key, dow, month) = if let Ok(date) = day.date.parse::<Date>() {
            let iso = date.iso_week_date();
            let dow = usize::try_from(date.weekday().to_monday_zero_offset()).unwrap_or(0);
            let month = u32::try_from(date.month()).ok();
            (HeatmapWeekKey::Iso(iso.year(), iso.week()), dow, month)
        } else {
            (HeatmapWeekKey::Index(idx / 7), idx % 7, None)
        };

        if current_week.as_ref() != Some(&week_key) {
            weeks.push(HeatmapWeek {
                month,
                slots: [None; 7],
            });
            current_week = Some(week_key);
        }
        if let Some(week) = weeks.last_mut() {
            if week.month.is_none() {
                week.month = month;
            }
            week.slots[dow] = Some(day);
        }
    }
    weeks
}

fn build_month_header(
    weeks: &[HeatmapWeek<'_>],
    width: usize,
    ctx: DrawCtx,
) -> Option<Line<'static>> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut header = " ".repeat(HEATMAP_GUTTER_WIDTH);
    let mut prev_month = None;
    for (week_idx, week) in weeks.iter().enumerate() {
        let target_col = HEATMAP_GUTTER_WIDTH + week_idx * 2;
        if let Some(month) = week.month
            && prev_month != Some(month)
            && let Some(label) = MONTHS.get(usize::try_from(month.saturating_sub(1)).unwrap_or(12))
            && header.len() <= target_col
            && target_col + label.len() <= width
        {
            header.push_str(&" ".repeat(target_col - header.len()));
            header.push_str(label);
            prev_month = Some(month);
        }
    }
    (!header.trim().is_empty()).then(|| Line::styled(header, ctx.theme.muted))
}

fn heatmap_level_style(level: usize, theme: StatsTheme) -> Style {
    match level {
        0 => theme.muted,
        1 => fg_only(theme.border_focused),
        2 => fg_only(theme.link),
        3 => fg_only(theme.ok),
        _ => fg_only(theme.ok).add_modifier(Modifier::BOLD),
    }
}

#[cfg(test)]
mod tests {
    use super::super::theme::{ASCII_GLYPHS, Breakpoint};
    use super::*;

    #[test]
    fn build_heatmap_weeks_groups_iso_week_year_boundary_and_falls_back_on_invalid_date() {
        let days = [
            "2025-12-29",
            "2025-12-30",
            "2025-12-31",
            "2026-01-01",
            "2026-01-02",
            "2026-01-03",
            "2026-01-04",
            "2026-01-05",
            "not-a-date",
        ]
        .into_iter()
        .enumerate()
        .map(|(idx, date)| DailyActivity {
            date: date.to_owned(),
            value: u64::try_from(idx + 1).expect("small index fits u64"),
            level: 1,
        })
        .collect::<Vec<_>>();

        let weeks = build_heatmap_weeks(&days);
        assert_eq!(weeks.len(), 3);

        assert_eq!(weeks[0].month, Some(12));
        let week0_dates = weeks[0].slots.map(|slot| slot.map(|day| day.date.as_str()));
        assert_eq!(
            week0_dates,
            [
                Some("2025-12-29"),
                Some("2025-12-30"),
                Some("2025-12-31"),
                Some("2026-01-01"),
                Some("2026-01-02"),
                Some("2026-01-03"),
                Some("2026-01-04"),
            ]
        );

        assert_eq!(weeks[1].month, Some(1));
        assert_eq!(
            weeks[1].slots.map(|slot| slot.map(|day| day.date.as_str())),
            [Some("2026-01-05"), None, None, None, None, None, None]
        );

        assert_eq!(weeks[2].month, None);
        assert_eq!(
            weeks[2].slots.map(|slot| slot.map(|day| day.date.as_str())),
            [None, Some("not-a-date"), None, None, None, None, None]
        );
    }

    #[test]
    fn heatmap_lines_drops_partial_leading_week_to_align_24_weeks_flush_left() {
        let ctx = DrawCtx {
            theme: StatsTheme::default(),
            glyphs: &ASCII_GLYPHS,
            breakpoint: Breakpoint::Wide,
        };
        let make_168_days = |end_date: Date| -> Vec<DailyActivity> {
            let span = i64::try_from(HEATMAP_DAYS).expect("HEATMAP_DAYS fits i64");
            (0..span)
                .rev()
                .map(|offset| {
                    let date = end_date - jiff::ToSpan::days(offset);
                    DailyActivity {
                        date: date.to_string(),
                        value: 100,
                        level: 2,
                    }
                })
                .collect()
        };

        for (label, end_date, width, expected_raw_weeks, expected_visible_weeks) in [
            (
                "wednesday_end_drops_partial_leading_week",
                Date::constant(2026, 4, 15),
                80u16,
                25usize,
                MAX_HEATMAP_WEEKS,
            ),
            (
                "sunday_end_keeps_all_24_weeks",
                Date::constant(2026, 4, 19),
                80,
                24,
                MAX_HEATMAP_WEEKS,
            ),
            (
                "narrow_width_caps_below_24_weeks",
                Date::constant(2026, 4, 15),
                30,
                25,
                13,
            ),
        ] {
            let days = make_168_days(end_date);
            assert_eq!(
                build_heatmap_weeks(&days).len(),
                expected_raw_weeks,
                "{label}"
            );

            let lines = heatmap_lines(&days, width, ctx);
            let mon_idx = lines
                .iter()
                .position(|line| {
                    line.spans
                        .first()
                        .is_some_and(|span| span.content.as_ref() == "Mon ")
                })
                .expect("Mon row");
            let grid_rows = &lines[mon_idx..(mon_idx + 7)];
            for (dow, row) in grid_rows.iter().enumerate() {
                let row_text: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
                let cells = &row_text[HEATMAP_GUTTER_WIDTH..];
                assert!(
                    cells.starts_with('+'),
                    "{label}: dow={dow} must start flush-left with a cell, got {row_text:?}"
                );
                assert_eq!(
                    cells.len(),
                    expected_visible_weeks * 2 - 1,
                    "{label}: dow={dow} should span {expected_visible_weeks} week columns, got {row_text:?}"
                );
            }
        }
    }
}
