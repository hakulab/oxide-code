//! Self-contained, zero-CDN HTML analytics report renderer.

mod charts;
mod heatmap;
mod highlights;
mod rhythm;
mod tables;

use maud::{DOCTYPE, Html, html};

use self::charts::render_trends;
use self::heatmap::render_heatmap;
use self::highlights::derive_highlights;
use self::rhythm::render_rhythm;
use self::tables::{
    render_models_table, render_projects_table, render_providers_table, render_subagents_section,
    render_tools_table,
};
use crate::db::{CostCoverage, StatsRange, StatsReport};
use crate::format::{
    EMPTY_METRIC, format_active_duration_ms, format_cost_coverage, format_days,
    format_display_timestamp, format_duration_ms, format_int, format_opt, format_pct,
    format_tokens, format_tps,
};
use crate::metrics::{active_days_count, optional_ratio_pct};

const REPORT_CSS: &str = include_str!("../assets/report.css");
const REPORT_JS: &str = include_str!("../assets/report.js");

/// Renders a self-contained single-file HTML analytics report for `report` over `range`.
pub fn render_html_report(range: StatsRange, report: &StatsReport, now_ms: i64) -> String {
    let (doc_title, hero_heading, hero_badge) = hero_copy(range);
    let generated_at = format_display_timestamp(now_ms);

    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta http-equiv="Content-Security-Policy"
                    content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;";
                title { (doc_title) }
                style { (Html::from_already_escaped_const(REPORT_CSS)) }
            }
            body class="report-body" {
                a class="skip-link" href="#app" { "Skip to report content" }
                main id="app" tabindex="-1" class="report-main" {
                    (render_header(&hero_heading, &hero_badge, &generated_at))
                    (render_kpis(report))
                    (render_highlights(report))
                    (render_heatmap(report))
                    (render_rhythm(&report.activity_rhythm))
                    (render_trends(&report.daily_trends))
                    (render_models_table(&report.usage))
                    (render_providers_table(&report.by_provider, &report.usage))
                    (render_projects_table(&report.by_project, &report.usage))
                    (render_subagents_section(&report.subagents))
                    (render_tools_table(&report.tools))
                    (render_footer(range))
                }
                script { (Html::from_already_escaped_const(REPORT_JS)) }
            }
        }
    }
    .into_string()
}

fn hero_copy(range: StatsRange) -> (String, String, String) {
    match range {
        StatsRange::CalendarYear { year } => {
            let title = format!("oxide-code {year:04} Wrapped");
            let badge = format!("{year:04} Yearly Wrapped");
            (title.clone(), title, badge)
        }
        StatsRange::CalendarMonth { .. } => {
            let label = range.label();
            let title = format!("oxide-code {label} Summary");
            let badge = format!("{label} Monthly Summary");
            (title.clone(), title, badge)
        }
        _ => {
            let label = range.label();
            (
                format!("oxide-code Usage Analytics ({label})"),
                "oxide-code usage analytics".to_owned(),
                label.into_owned(),
            )
        }
    }
}

fn render_header(heading: &str, badge: &str, generated_at: &str) -> Html {
    html! {
        header class="report-header" {
            h1 class="report-title" { (heading) }
            div class="report-meta" {
                span class="range-badge" { (badge) }
                span { "Generated " (generated_at) }
            }
        }
    }
}

fn render_kpis(report: &StatsReport) -> Html {
    let usage = &report.usage;
    let error_rate_pct = optional_ratio_pct(usage.error_turns, usage.turns);
    let reliability_value = if usage.turns > 0 {
        format_pct(100.0 - error_rate_pct.unwrap_or(0.0))
    } else {
        EMPTY_METRIC.to_owned()
    };
    let reliability_sub = if usage.turns > 0 {
        format!(
            "{} failed turns ({})",
            format_int(usage.error_turns),
            format_opt(error_rate_pct, format_pct)
        )
    } else {
        "No turns recorded".to_owned()
    };

    let cost_coverage = usage.cost_coverage();
    let cost_value = format_cost_coverage(cost_coverage);
    let cost_sub = match cost_coverage {
        CostCoverage::None | CostCoverage::Partial { cost_micros: 0, .. } => {
            "Unpriced turns".to_owned()
        }
        CostCoverage::Partial {
            priced_turns,
            total_turns,
            ..
        } => format!(
            "{} / {} turns priced",
            format_int(priced_turns),
            format_int(total_turns)
        ),
        CostCoverage::Complete(_) => "Recorded provider spend".to_owned(),
    };

    let active_days = active_days_count(&report.heatmap);
    let active_time_value = if usage.active_duration_ms > 0 {
        format_active_duration_ms(usage.active_duration_ms)
    } else {
        EMPTY_METRIC.to_owned()
    };
    let active_time_sub = if usage.active_duration_ms > 0 && active_days > 0 {
        format!("Across {}", format_days(active_days))
    } else if usage.active_duration_ms > 0 {
        "Sum of recorded turn durations".to_owned()
    } else {
        "No timed turns recorded".to_owned()
    };

    let cards = [
        (
            "Sessions",
            format_int(usage.sessions),
            format!("{} turns recorded", format_int(usage.turns)),
        ),
        (
            "Total tokens",
            format_tokens(usage.total_tokens()),
            format!(
                "{} in / {} out",
                format_tokens(usage.input_tokens),
                format_tokens(usage.output_tokens)
            ),
        ),
        ("Est. cost", cost_value, cost_sub),
        (
            "Cache hit rate",
            format_opt(usage.cache_hit_pct, format_pct),
            format!(
                "{} cached / {} write",
                format_tokens(usage.cache_read_tokens),
                format_tokens(usage.cache_write_tokens)
            ),
        ),
        ("Active time", active_time_value, active_time_sub),
        (
            "Avg turn latency",
            format_opt(usage.avg_duration_ms, format_duration_ms),
            format!(
                "TTFT {} | {}",
                format_opt(usage.avg_ttft_ms, format_duration_ms),
                format_opt(usage.output_tps, format_tps)
            ),
        ),
        ("Reliability", reliability_value, reliability_sub),
    ];

    html! {
        section class="report-section" aria-labelledby="kpi-heading" {
            h2 id="kpi-heading" class="section-heading" { "Overview" }
            div class="kpi-grid" {
                @for (label, value, sub) in &cards {
                    div class="kpi-card" {
                        div class="kpi-label" { (label) }
                        div class="kpi-value" { (value) }
                        div class="kpi-sub" { (sub) }
                    }
                }
            }
        }
    }
}

fn render_highlights(report: &StatsReport) -> Html {
    let highlights = derive_highlights(report);
    if highlights.is_empty() {
        return html! {};
    }

    html! {
        section class="report-section" aria-labelledby="highlights-heading" {
            h2 id="highlights-heading" class="section-heading" { "Highlights and friction" }
            div class="highlights-grid" {
                @for item in &highlights {
                    article class=(item.severity.card_class()) {
                        div class="highlight-head" {
                            span class="highlight-glyph" aria-hidden="true" {
                                (item.severity.badge_icon())
                            }
                            span { (item.severity.badge_label()) " - " (item.category) }
                        }
                        div class="highlight-title" { (item.title) }
                        p class="highlight-detail" { (item.detail) }
                    }
                }
            }
        }
    }
}

fn render_footer(range: StatsRange) -> Html {
    html! {
        footer class="report-footer" {
            span { "Self-contained offline report generated by ox-plugin-stats" }
            span { "Window: " (range.label()) " (" (range.filter_id()) ")" }
        }
    }
}

#[cfg(test)]
mod tests;
