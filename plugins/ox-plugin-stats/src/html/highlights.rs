//! HTML report highlight and friction card derivation.

use crate::db::StatsReport;
use crate::format::{format_duration_ms, format_pct};
use crate::metrics::{i64_to_f64, optional_ratio_pct};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HighlightSeverity {
    Info,
    Warn,
    Danger,
}

impl HighlightSeverity {
    pub(super) const fn badge_icon(self) -> &'static str {
        match self {
            Self::Info => "i",
            Self::Warn => "!",
            Self::Danger => "x",
        }
    }

    pub(super) const fn badge_label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warn => "Warning",
            Self::Danger => "Alert",
        }
    }

    pub(super) const fn card_class(self) -> &'static str {
        match self {
            Self::Info => "highlight-card highlight-info",
            Self::Warn => "highlight-card highlight-warn",
            Self::Danger => "highlight-card highlight-danger",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct HighlightItem {
    pub(super) severity: HighlightSeverity,
    pub(super) category: &'static str,
    pub(super) title: String,
    pub(super) detail: String,
}

pub(super) fn derive_highlights(report: &StatsReport) -> Vec<HighlightItem> {
    let error_rate_pct = optional_ratio_pct(report.usage.error_turns, report.usage.turns);
    let mut items = Vec::new();
    push_turn_error_highlight(report, error_rate_pct, &mut items);
    push_tool_highlights(report, &mut items);
    push_latency_and_cache_highlights(report, &mut items);

    if items.is_empty() && report.usage.turns > 0 {
        items.push(HighlightItem {
            severity: HighlightSeverity::Info,
            category: "Health",
            title: "Healthy usage window".to_owned(),
            detail: "No elevated error rates or latency anomalies detected in this window."
                .to_owned(),
        });
    }

    items
}

fn push_turn_error_highlight(
    report: &StatsReport,
    error_rate_pct: Option<f64>,
    items: &mut Vec<HighlightItem>,
) {
    let usage = &report.usage;
    if usage.error_turns == 0 {
        return;
    }
    let rate = error_rate_pct.unwrap_or(0.0);
    let severity = if rate >= 10.0 {
        HighlightSeverity::Danger
    } else {
        HighlightSeverity::Warn
    };
    let rate_text = format_pct(rate);
    items.push(HighlightItem {
        severity,
        category: "Reliability",
        title: format!("{} failed turns ({rate_text})", usage.error_turns),
        detail: format!(
            "{} of {} recorded model turns ended in an error during this window.",
            usage.error_turns, usage.turns
        ),
    });
}

fn push_tool_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    if let Some(tool) = report
        .tools
        .iter()
        .filter(|t| t.error_count > 0)
        .max_by(|a, b| {
            a.error_count
                .cmp(&b.error_count)
                .then_with(|| a.error_pct.total_cmp(&b.error_pct))
        })
    {
        let severity = if tool.error_pct >= 15.0 {
            HighlightSeverity::Danger
        } else {
            HighlightSeverity::Warn
        };
        let error_pct = format_pct(tool.error_pct);
        items.push(HighlightItem {
            severity,
            category: "Tool Friction",
            title: format!(
                "{} had {} errors ({error_pct})",
                tool.tool_name, tool.error_count
            ),
            detail: format!(
                "Highest tool failure volume across {} invocations in this window.",
                tool.calls
            ),
        });
    }

    if let Some(slow_tool) = report
        .tools
        .iter()
        .filter(|t| {
            t.avg_duration_ms.is_some_and(|avg| avg >= 2_000.0)
                || t.max_duration_ms.is_some_and(|max| max >= 10_000)
        })
        .max_by(|a, b| {
            a.avg_duration_ms
                .unwrap_or(0.0)
                .total_cmp(&b.avg_duration_ms.unwrap_or(0.0))
        })
    {
        let avg_ms = slow_tool.avg_duration_ms.unwrap_or(0.0);
        let avg_text = format_duration_ms(avg_ms);
        let max_note = slow_tool
            .max_duration_ms
            .map(|ms| format!(" (max {})", format_duration_ms(i64_to_f64(ms))))
            .unwrap_or_default();
        items.push(HighlightItem {
            severity: HighlightSeverity::Warn,
            category: "Tool Latency",
            title: format!("{} averaged {avg_text}{max_note}", slow_tool.tool_name),
            detail: format!(
                "Slowest tool by mean duration across {} timed calls.",
                slow_tool.duration_samples
            ),
        });
    }
}

fn push_latency_and_cache_highlights(report: &StatsReport, items: &mut Vec<HighlightItem>) {
    let usage = &report.usage;

    if let Some(avg_ms) = usage.avg_duration_ms {
        let slow_turn = avg_ms >= 10_000.0 || usage.avg_ttft_ms.is_some_and(|ttft| ttft >= 2_000.0);
        if slow_turn {
            let avg_text = format_duration_ms(avg_ms);
            let ttft_note = usage
                .avg_ttft_ms
                .map(|ttft| format!(" with {} average TTFT", format_duration_ms(ttft)))
                .unwrap_or_default();
            items.push(HighlightItem {
                severity: HighlightSeverity::Warn,
                category: "Latency",
                title: format!("Elevated turn latency ({avg_text})"),
                detail: format!("Average turn duration reached {avg_text}{ttft_note}."),
            });
        }
    }

    if let Some(hit_pct) = usage.cache_hit_pct {
        let hit_text = format_pct(hit_pct);
        if hit_pct < 25.0 && usage.turns >= 5 {
            items.push(HighlightItem {
                severity: HighlightSeverity::Warn,
                category: "Prompt Cache",
                title: format!("Low cache hit rate ({hit_text})"),
                detail: "Fewer than a quarter of prompt tokens were served from provider cache."
                    .to_owned(),
            });
        } else if hit_pct >= 60.0 {
            items.push(HighlightItem {
                severity: HighlightSeverity::Info,
                category: "Prompt Cache",
                title: format!("Strong cache hit rate ({hit_text})"),
                detail: "Most prompt tokens were served from provider cache in this window."
                    .to_owned(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HighlightSeverity, derive_highlights};
    use crate::db::{StatsReport, ToolUsageSummary, UsageSummary};

    fn make_tool(
        name: &str,
        calls: u64,
        error_count: u64,
        error_pct: f64,
        avg_duration_ms: Option<f64>,
        max_duration_ms: Option<i64>,
    ) -> ToolUsageSummary {
        ToolUsageSummary {
            tool_name: name.to_owned(),
            calls,
            share_pct: 100.0,
            error_count,
            error_pct,
            avg_duration_ms,
            max_duration_ms,
            duration_samples: calls,
            avg_output_bytes: None,
            output_bytes_samples: 0,
        }
    }

    #[test]
    fn empty_report_emits_no_highlights_and_healthy_report_emits_health_card() {
        assert_eq!(derive_highlights(&StatsReport::default()), Vec::new());

        let healthy = StatsReport {
            usage: UsageSummary {
                turns: 10,
                cache_hit_pct: Some(40.0),
                avg_duration_ms: Some(1_500.0),
                avg_ttft_ms: Some(300.0),
                ..UsageSummary::default()
            },
            ..StatsReport::default()
        };
        let items = derive_highlights(&healthy);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].severity, HighlightSeverity::Info);
        assert_eq!(items[0].category, "Health");
    }

    #[test]
    fn turn_error_thresholds_transition_from_warn_to_danger() {
        for (turns, error_turns, expected_severity) in [
            (20, 1, HighlightSeverity::Warn),
            (10, 1, HighlightSeverity::Danger),
        ] {
            let report = StatsReport {
                usage: UsageSummary {
                    turns,
                    error_turns,
                    ..UsageSummary::default()
                },
                ..StatsReport::default()
            };
            let items = derive_highlights(&report);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].category, "Reliability");
            assert_eq!(items[0].severity, expected_severity);
        }
    }

    #[test]
    fn tool_error_thresholds_transition_from_warn_to_danger() {
        for (error_pct, expected_severity) in [
            (10.0, HighlightSeverity::Warn),
            (15.0, HighlightSeverity::Danger),
        ] {
            let report = StatsReport {
                tools: vec![make_tool("bash", 10, 1, error_pct, None, None)],
                ..StatsReport::default()
            };
            let items = derive_highlights(&report);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].category, "Tool Friction");
            assert_eq!(items[0].severity, expected_severity);
        }
    }

    #[test]
    fn tail_latency_tool_is_not_shadowed_by_higher_mean_healthy_tool() {
        let report = StatsReport {
            tools: vec![
                make_tool("healthy-tool", 10, 0, 0.0, Some(1_800.0), Some(3_000)),
                make_tool("spiky-tool", 10, 0, 0.0, Some(1_200.0), Some(15_000)),
            ],
            ..StatsReport::default()
        };
        let items = derive_highlights(&report);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].category, "Tool Latency");
        assert_eq!(items[0].severity, HighlightSeverity::Warn);
        assert!(items[0].title.contains("spiky-tool"));
        assert!(items[0].title.contains("max 15.00s"));
    }

    #[test]
    fn cache_and_turn_latency_thresholds_respect_guards() {
        let low_cache_small_sample = StatsReport {
            usage: UsageSummary {
                turns: 4,
                cache_hit_pct: Some(10.0),
                ..UsageSummary::default()
            },
            ..StatsReport::default()
        };
        let items = derive_highlights(&low_cache_small_sample);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].category, "Health");

        let low_cache_large_sample = StatsReport {
            usage: UsageSummary {
                turns: 5,
                cache_hit_pct: Some(24.9),
                avg_duration_ms: Some(12_000.0),
                avg_ttft_ms: Some(2_500.0),
                ..UsageSummary::default()
            },
            ..StatsReport::default()
        };
        let items = derive_highlights(&low_cache_large_sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].category, "Latency");
        assert_eq!(items[0].severity, HighlightSeverity::Warn);
        assert!(items[0].detail.contains("2.50s average TTFT"));
        assert_eq!(items[1].category, "Prompt Cache");
        assert_eq!(items[1].severity, HighlightSeverity::Warn);

        let strong_cache = StatsReport {
            usage: UsageSummary {
                turns: 2,
                cache_hit_pct: Some(60.0),
                ..UsageSummary::default()
            },
            ..StatsReport::default()
        };
        let items = derive_highlights(&strong_cache);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].category, "Prompt Cache");
        assert_eq!(items[0].severity, HighlightSeverity::Info);
    }
}
