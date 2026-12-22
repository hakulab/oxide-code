//! Self-contained, zero-CDN HTML analytics report renderer and private file writer.

mod charts;
mod dom;
mod heatmap;
mod highlights;
mod tables;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ox_sys::{fs as ox_fs, xdg};

use self::charts::render_trends;
use self::dom::{HtmlWriter, escape_html};
use self::heatmap::render_heatmap;
use self::highlights::derive_highlights;
use self::tables::{render_models_table, render_tools_table};
use crate::db::{StatsRange, StatsReport, UsageSummary};
use crate::format::{
    EMPTY_METRIC, format_cost_usd, format_display_timestamp, format_duration_ms,
    format_filename_timestamp, format_int, format_opt, format_pct, format_tokens, format_tps,
};
use crate::metrics::optional_ratio_pct;

const OX_STATS_REPORT_DIR_ENV: &str = "OX_STATS_REPORT_DIR";
const REPORT_HTML_TEMPLATE: &str = include_str!("../assets/report.html");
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
    let escaped_title = escape_html(&title);
    let generated_at = format_display_timestamp(now_ms);

    let mut w = HtmlWriter::with_capacity(16 * 1024);
    render_header(&mut w, range, &generated_at);
    render_kpis(&mut w, &report.usage);
    render_highlights(&mut w, report);
    render_heatmap(&mut w, report);
    render_trends(&mut w, &report.daily_trends);
    render_models_table(&mut w, &report.usage);
    render_tools_table(&mut w, &report.tools);
    render_footer(&mut w, range);
    let main_html = w.finish();

    substitute_template(
        REPORT_HTML_TEMPLATE,
        &[
            ("{{TITLE}}", &escaped_title),
            ("{{STYLES}}", REPORT_CSS),
            ("{{MAIN}}", &main_html),
            ("{{SCRIPT}}", REPORT_JS),
        ],
    )
}

fn render_header(w: &mut HtmlWriter, range: StatsRange, generated_at: &str) {
    let generated_text = format!("Generated {generated_at}");
    w.el("header", &[("class", "report-header")], |w| {
        w.text_el(
            "h1",
            &[("class", "report-title")],
            "oxide-code usage analytics",
        );
        w.el("div", &[("class", "report-meta")], |w| {
            w.text_el("span", &[("class", "range-badge")], range.label());
            w.text_el("span", &[], &generated_text);
        });
    });
}

fn render_kpis(w: &mut HtmlWriter, usage: &UsageSummary) {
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
        (
            "Est. cost",
            format_opt(usage.cost_micros, format_cost_usd),
            if usage.cost_micros.is_none() {
                "Unpriced turns".to_owned()
            } else {
                "Recorded provider spend".to_owned()
            },
        ),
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

    w.el(
        "section",
        &[
            ("class", "report-section"),
            ("aria-labelledby", "kpi-heading"),
        ],
        |w| {
            w.text_el(
                "h2",
                &[("id", "kpi-heading"), ("class", "section-heading")],
                "Overview",
            );
            w.el("div", &[("class", "kpi-grid")], |w| {
                for (label, value, sub) in &cards {
                    w.el("div", &[("class", "kpi-card")], |w| {
                        w.text_el("div", &[("class", "kpi-label")], label);
                        w.text_el("div", &[("class", "kpi-value")], value);
                        w.text_el("div", &[("class", "kpi-sub")], sub);
                    });
                }
            });
        },
    );
}

fn render_highlights(w: &mut HtmlWriter, report: &StatsReport) {
    let highlights = derive_highlights(report);
    if highlights.is_empty() {
        return;
    }

    w.el(
        "section",
        &[
            ("class", "report-section"),
            ("aria-labelledby", "highlights-heading"),
        ],
        |w| {
            w.text_el(
                "h2",
                &[("id", "highlights-heading"), ("class", "section-heading")],
                "Highlights and friction",
            );
            w.el("div", &[("class", "highlights-grid")], |w| {
                for item in &highlights {
                    let heading = format!("{} - {}", item.severity.badge_label(), item.category);
                    w.el("article", &[("class", item.severity.card_class())], |w| {
                        w.el("div", &[("class", "highlight-head")], |w| {
                            w.text_el(
                                "span",
                                &[("class", "highlight-glyph"), ("aria-hidden", "true")],
                                item.severity.badge_icon(),
                            );
                            w.text_el("span", &[], &heading);
                        });
                        w.text_el("div", &[("class", "highlight-title")], &item.title);
                        w.text_el("p", &[("class", "highlight-detail")], &item.detail);
                    });
                }
            });
        },
    );
}

fn render_footer(w: &mut HtmlWriter, range: StatsRange) {
    let window_text = format!("Window: {} ({})", range.label(), range.filter_id());
    w.el("footer", &[("class", "report-footer")], |w| {
        w.text_el(
            "span",
            &[],
            "Self-contained offline report generated by ox-plugin-stats",
        );
        w.text_el("span", &[], &window_text);
    });
}

fn substitute_template(template: &str, replacements: &[(&str, &str)]) -> String {
    let extra: usize = replacements.iter().map(|(_, value)| value.len()).sum();
    let mut out = String::with_capacity(template.len().saturating_add(extra));
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("}}") {
            let token = &rest[open..open + 2 + close + 2];
            if let Some((_, value)) = replacements.iter().find(|&&(key, _)| key == token) {
                out.push_str(value);
            } else {
                out.push_str(token);
            }
            rest = &after_open[close + 2..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests;
