//! 24-week activity heatmap section renderer.

use maud::{Markup, html};

use crate::db::StatsReport;
use crate::format::{format_int, format_tokens};
use crate::metrics::active_days_count;

const LEGEND_STYLES: [&str; 5] = [
    "background: var(--heat-0)",
    "background: var(--heat-1)",
    "background: var(--heat-2)",
    "background: var(--heat-3)",
    "background: var(--heat-4)",
];

pub(super) fn render_heatmap(report: &StatsReport) -> Markup {
    let active_days = active_days_count(&report.heatmap);

    html! {
        section class="report-section" aria-labelledby="heatmap-heading" {
            h2 id="heatmap-heading" class="section-heading" { "Activity heatmap (last 24 weeks)" }
            @if active_days == 0 {
                div class="surface-card" {
                    div class="chart-empty" {
                        "No daily activity recorded yet. Run sessions in oxide-code to populate the 24-week heatmap."
                    }
                }
            } @else {
                div class="surface-card" data-heatmap="" {
                    (render_heatmap_header(report, active_days))
                    (render_heatmap_grid(report))
                    div id="heatmap-detail" class="heatmap-detail" aria-live="polite" {
                        "Select or focus a day cell to inspect its token volume."
                    }
                }
            }
        }
    }
}

fn render_heatmap_header(report: &StatsReport, active_days: u64) -> Markup {
    html! {
        div class="heatmap-header" {
            div class="heatmap-stats" {
                span { "Active days: " (format_int(active_days)) }
                span { "Current streak: " (format_int(report.current_streak_days)) "d" }
                span { "Longest streak: " (format_int(report.longest_streak_days)) "d" }
                @if let Some((date, tokens)) = &report.peak_day {
                    span { "Peak day: " (date) " (" (format_tokens(*tokens)) ")" }
                }
            }
            div class="heatmap-legend" aria-label="Activity intensity scale" {
                span { "Less" }
                @for style in LEGEND_STYLES {
                    span class="legend-swatch" style=(style) aria-hidden="true" {}
                }
                span { "More" }
            }
        }
    }
}

fn render_heatmap_grid(report: &StatsReport) -> Markup {
    let last_idx = report.heatmap.len().saturating_sub(1);

    html! {
        div class="heatmap-scroll" data-heatmap-scroll="" {
            div class="heatmap-grid"
                role="group"
                aria-label="Daily token activity grid, use arrow keys to navigate days" {
                @for (idx, day) in report.heatmap.iter().enumerate() {
                    @let tokens_int = format_int(day.value);
                    @let tokens_compact = format_tokens(day.value);
                    @let detail = format!(
                        "{}: {tokens_int} tokens ({tokens_compact}), intensity {}/4",
                        day.date, day.level
                    );
                    @let aria_label = format!("{}, {tokens_int} tokens", day.date);
                    @let tabindex = if idx == last_idx { "0" } else { "-1" };
                    button type="button"
                        class="heat-cell"
                        data-level=(day.level)
                        data-date=(day.date)
                        data-detail=(detail)
                        title=(detail)
                        tabindex=(tabindex)
                        aria-pressed="false"
                        aria-label=(aria_label) {}
                }
            }
        }
    }
}
