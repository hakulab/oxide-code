//! Self-contained, zero-CDN HTML analytics report renderer and private file writer.

mod charts;
mod heatmap;
mod highlights;
mod tables;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use maud::{DOCTYPE, Html, html};
use ox_sys::{fs as ox_fs, xdg};

use self::charts::render_trends;
use self::heatmap::render_heatmap;
use self::highlights::derive_highlights;
use self::tables::{render_models_table, render_tools_table};
use crate::db::{CostCoverage, StatsRange, StatsReport, UsageSummary};
use crate::format::{
    EMPTY_METRIC, format_cost_coverage, format_display_timestamp, format_duration_ms,
    format_filename_timestamp, format_int, format_opt, format_pct, format_tokens, format_tps,
};
use crate::metrics::optional_ratio_pct;

const OX_STATS_REPORT_DIR_ENV: &str = "OX_STATS_REPORT_DIR";
const REPORT_CSS: &str = include_str!("../assets/report.css");
const REPORT_JS: &str = include_str!("../assets/report.js");

/// Returns the default directory for generated HTML reports (`$XDG_STATE_HOME/ox/reports`).
pub fn default_report_dir() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("reports"))
}

pub(crate) fn resolve_report_dir(config_report_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = config_report_dir
        && !path.as_os_str().is_empty()
    {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(OX_STATS_REPORT_DIR_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_report_dir()
}

pub(crate) fn report_filename(range: StatsRange, now_ms: i64) -> String {
    let stamp = format_filename_timestamp(now_ms);
    let filter_id = range.filter_id();
    format!("stats-report-{filter_id}-{stamp}.html")
}

pub(crate) fn write_html_report(
    report_dir: &Path,
    filename: &str,
    html: &str,
) -> io::Result<PathBuf> {
    ox_fs::ensure_private_dir(report_dir)?;
    let target = report_dir.join(filename);
    ox_fs::atomic_write_private(&target, html.as_bytes())?;
    match fs::canonicalize(&target) {
        Ok(canonical) => Ok(canonical),
        Err(_) if target.is_absolute() => Ok(target),
        Err(_) => std::env::current_dir().map(|cwd| cwd.join(&target)),
    }
}

/// Renders a self-contained single-file HTML analytics report for `report` over `range`.
pub fn render_html_report(range: StatsRange, report: &StatsReport, now_ms: i64) -> String {
    let title = format!("oxide-code Usage Analytics ({})", range.label());
    let generated_at = format_display_timestamp(now_ms);

    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta http-equiv="Content-Security-Policy"
                    content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:;";
                title { (title) }
                style { (Html::from_already_escaped_const(REPORT_CSS)) }
            }
            body class="report-body" {
                a class="skip-link" href="#app" { "Skip to report content" }
                main id="app" tabindex="-1" class="report-main" {
                    (render_header(range, &generated_at))
                    (render_kpis(&report.usage))
                    (render_highlights(report))
                    (render_heatmap(report))
                    (render_trends(&report.daily_trends))
                    (render_models_table(&report.usage))
                    (render_tools_table(&report.tools))
                    (render_footer(range))
                }
                script { (Html::from_already_escaped_const(REPORT_JS)) }
            }
        }
    }
    .into_string()
}

fn render_header(range: StatsRange, generated_at: &str) -> Html {
    html! {
        header class="report-header" {
            h1 class="report-title" { "oxide-code usage analytics" }
            div class="report-meta" {
                span class="range-badge" { (range.label()) }
                span { "Generated " (generated_at) }
            }
        }
    }
}

fn render_kpis(usage: &UsageSummary) -> Html {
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
                "{} read / {} write",
                format_tokens(usage.cache_read_tokens),
                format_tokens(usage.cache_write_tokens)
            ),
        ),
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
