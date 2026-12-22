//! 24-week activity heatmap section renderer.

use super::dom::HtmlWriter;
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

pub(super) fn render_heatmap(w: &mut HtmlWriter, report: &StatsReport) {
    w.el(
        "section",
        &[
            ("class", "report-section"),
            ("aria-labelledby", "heatmap-heading"),
        ],
        |w| {
            w.text_el(
                "h2",
                &[("id", "heatmap-heading"), ("class", "section-heading")],
                "Activity heatmap (last 24 weeks)",
            );

            if active_days_count(&report.heatmap) == 0 {
                w.el("div", &[("class", "surface-card")], |w| {
                    w.text_el(
                        "div",
                        &[("class", "chart-empty")],
                        "No daily activity recorded yet. Run sessions in oxide-code to populate the 24-week heatmap.",
                    );
                });
                return;
            }

            w.el(
                "div",
                &[("class", "surface-card"), ("data-heatmap", "")],
                |w| {
                    render_heatmap_header(w, report);
                    render_heatmap_grid(w, report);
                    w.text_el(
                        "div",
                        &[
                            ("id", "heatmap-detail"),
                            ("class", "heatmap-detail"),
                            ("aria-live", "polite"),
                        ],
                        "Select or focus a day cell to inspect its token volume.",
                    );
                },
            );
        },
    );
}

fn render_heatmap_header(w: &mut HtmlWriter, report: &StatsReport) {
    let active_days = active_days_count(&report.heatmap);
    let active_text = format!("Active days: {}", format_int(active_days));
    let current_text = format!(
        "Current streak: {}d",
        format_int(report.current_streak_days)
    );
    let longest_text = format!(
        "Longest streak: {}d",
        format_int(report.longest_streak_days)
    );

    w.el("div", &[("class", "heatmap-header")], |w| {
        w.el("div", &[("class", "heatmap-stats")], |w| {
            w.text_el("span", &[], &active_text);
            w.text_el("span", &[], &current_text);
            w.text_el("span", &[], &longest_text);
            if let Some((date, tokens)) = &report.peak_day {
                let peak_text = format!("Peak day: {date} ({})", format_tokens(*tokens));
                w.text_el("span", &[], &peak_text);
            }
        });

        w.el(
            "div",
            &[
                ("class", "heatmap-legend"),
                ("aria-label", "Activity intensity scale"),
            ],
            |w| {
                w.text_el("span", &[], "Less");
                for style in LEGEND_STYLES {
                    w.leaf_el(
                        "span",
                        &[
                            ("class", "legend-swatch"),
                            ("style", style),
                            ("aria-hidden", "true"),
                        ],
                    );
                }
                w.text_el("span", &[], "More");
            },
        );
    });
}

fn render_heatmap_grid(w: &mut HtmlWriter, report: &StatsReport) {
    let last_idx = report.heatmap.len().saturating_sub(1);

    w.el(
        "div",
        &[("class", "heatmap-scroll"), ("data-heatmap-scroll", "")],
        |w| {
            w.el(
                "div",
                &[
                    ("class", "heatmap-grid"),
                    ("role", "group"),
                    (
                        "aria-label",
                        "Daily token activity grid, use arrow keys to navigate days",
                    ),
                ],
                |w| {
                    for (idx, day) in report.heatmap.iter().enumerate() {
                        let level_str = day.level.to_string();
                        let tokens_int = format_int(day.value);
                        let tokens_compact = format_tokens(day.value);
                        let detail = format!(
                            "{}: {tokens_int} tokens ({tokens_compact}), intensity {}/4",
                            day.date, day.level
                        );
                        let aria_label = format!("{}, {tokens_int} tokens", day.date);
                        let tabindex = if idx == last_idx { "0" } else { "-1" };

                        w.leaf_el(
                            "button",
                            &[
                                ("type", "button"),
                                ("class", "heat-cell"),
                                ("data-level", &level_str),
                                ("data-date", &day.date),
                                ("data-detail", &detail),
                                ("title", &detail),
                                ("tabindex", tabindex),
                                ("aria-pressed", "false"),
                                ("aria-label", &aria_label),
                            ],
                        );
                    }
                },
            );
        },
    );
}
