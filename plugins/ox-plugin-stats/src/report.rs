//! Markdown report renderers for `/stats --plain` and `/stats report --format md`.

use std::fmt::Write as _;

use crate::db::{
    AgentProfileUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange, StatsReport,
    SubagentSummary, ToolUsageSummary, UsageSummary, compute_share_pct,
};
use crate::format::{
    EMPTY_METRIC, format_bytes, format_cache_hit, format_cost_coverage, format_days,
    format_display_timestamp, format_duration_ms, format_hour_range, format_int,
    format_nonzero_active_duration_ms, format_opt, format_pct, format_tokens, format_weekday,
    shorten_project_labels,
};

/// Renders a [`UsageSummary`] for `range` as a Markdown report.
pub fn format_usage_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = range.label();
    let mut out = String::new();
    _ = writeln!(out, "## Usage Summary ({heading})\n");

    if summary.turns == 0 {
        out.push_str("No usage events recorded for this period.\n");
        return out;
    }

    let total_cache_hit = format_cache_hit(
        summary.cache_hit_pct,
        summary.input_tokens,
        summary.cache_read_tokens,
        summary.cache_write_tokens,
    );
    let total_cost = format_cost_coverage(summary.cost_coverage());
    _ = writeln!(
        out,
        "| Model | Turns | Input | Output | Cache Read | Cache Write | Cache Hit | Est. Cost |"
    );
    _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );

    for row in &summary.by_model {
        let model = escape_md_cell(&row.model);
        let turns = row.turns;
        let input = row.input_tokens;
        let output = row.output_tokens;
        let cache_read = row.cache_read_tokens;
        let cache_write = row.cache_write_tokens;
        let cache_hit = format_cache_hit(
            row.cache_hit_pct,
            row.input_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        );
        let cost = format_cost_coverage(row.cost_coverage());
        _ = writeln!(
            out,
            "| `{model}` | {turns} | {input} | {output} | {cache_read} | {cache_write} | {cache_hit} | {cost} |"
        );
    }

    let turns = summary.turns;
    let input = summary.input_tokens;
    let output = summary.output_tokens;
    let cache_read = summary.cache_read_tokens;
    let cache_write = summary.cache_write_tokens;
    _ = writeln!(
        out,
        "| **Total** | **{turns}** | **{input}** | **{output}** | **{cache_read}** | **{cache_write}** | **{total_cache_hit}** | **{total_cost}** |"
    );

    out
}

/// Renders a full GitHub Flavored Markdown analytics report for `/stats report --format md`.
pub fn format_full_markdown(range: StatsRange, report: &StatsReport, now_ms: i64) -> String {
    let mut out = String::new();
    match range {
        StatsRange::CalendarYear { year } => {
            _ = writeln!(out, "# oxide-code {year:04} Wrapped\n");
        }
        StatsRange::CalendarMonth { .. } => {
            let label = range.label();
            _ = writeln!(out, "# oxide-code {label} Summary\n");
        }
        _ => {
            let label = range.label();
            _ = writeln!(out, "# oxide-code Usage Report ({label})\n");
        }
    }

    let generated = format_display_timestamp(now_ms);
    _ = writeln!(out, "Generated: {generated}\n");

    write_overview_section(&mut out, report);
    write_models_section(&mut out, &report.usage);
    write_providers_section(&mut out, &report.by_provider);
    write_projects_section(&mut out, &report.by_project);
    write_subagents_section(&mut out, &report.subagents);
    write_tools_section(&mut out, &report.tools);

    out
}

fn write_overview_section(out: &mut String, report: &StatsReport) {
    let usage = &report.usage;
    let sessions = format_int(usage.sessions);
    let turns = if usage.error_turns > 0 {
        format!(
            "{} ({} failed)",
            format_int(usage.turns),
            format_int(usage.error_turns)
        )
    } else {
        format_int(usage.turns)
    };
    let total_tokens = format!(
        "{} ({} in / {} out)",
        format_tokens(usage.total_tokens()),
        format_tokens(usage.input_tokens),
        format_tokens(usage.output_tokens)
    );
    let cache_hit = format!(
        "{} ({} cached / {} write)",
        format_cache_hit(
            usage.cache_hit_pct,
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ),
        format_tokens(usage.cache_read_tokens),
        format_tokens(usage.cache_write_tokens)
    );
    let active_time = format_nonzero_active_duration_ms(usage.active_duration_ms);
    let cost = format_cost_coverage(usage.cost_coverage());
    let streaks = format!(
        "{} current, {} longest",
        format_days(report.current_streak_days),
        format_days(report.longest_streak_days)
    );
    let peak_day = report.peak_day.as_ref().map_or_else(
        || EMPTY_METRIC.to_owned(),
        |(date, tokens)| format!("{date} ({} tokens)", format_tokens(*tokens)),
    );
    let peak_hour = match (
        report.activity_rhythm.peak_hour,
        report.activity_rhythm.peak_weekday,
    ) {
        (Some(hour), Some(weekday)) => {
            format!("{} ({})", format_hour_range(hour), format_weekday(weekday))
        }
        (Some(hour), None) => format_hour_range(hour),
        (None, _) => EMPTY_METRIC.to_owned(),
    };

    _ = writeln!(out, "## Overview\n");
    _ = writeln!(out, "- **Sessions**: {sessions}");
    _ = writeln!(out, "- **Turns**: {turns}");
    _ = writeln!(out, "- **Total Tokens**: {total_tokens}");
    _ = writeln!(out, "- **Cache Hit Rate**: {cache_hit}");
    _ = writeln!(out, "- **Active Time**: {active_time}");
    _ = writeln!(out, "- **Est. Cost**: {cost}");
    _ = writeln!(out, "- **Streaks**: {streaks}");
    _ = writeln!(out, "- **Peak Day**: {peak_day}");
    _ = writeln!(out, "- **Peak Hour**: {peak_hour}\n");
}

fn write_models_section(out: &mut String, usage: &UsageSummary) {
    _ = writeln!(out, "## Models\n");
    if usage.by_model.is_empty() {
        _ = writeln!(out, "No model usage recorded for this period.\n");
        return;
    }

    _ = writeln!(
        out,
        "| Model | Turns | Share | Input | Output | Cache Read | Cache Hit | Est. Cost |"
    );
    _ = writeln!(
        out,
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    );
    for row in &usage.by_model {
        let model = escape_md_cell(&row.model);
        let turns = format_int(row.turns);
        let share = format_pct(row.share_pct);
        let input = format_tokens(row.input_tokens);
        let output = format_tokens(row.output_tokens);
        let cache_read = format_tokens(row.cache_read_tokens);
        let cache_hit = format_cache_hit(
            row.cache_hit_pct,
            row.input_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        );
        let cost = format_cost_coverage(row.cost_coverage());
        _ = writeln!(
            out,
            "| `{model}` | {turns} | {share} | {input} | {output} | {cache_read} | {cache_hit} | {cost} |"
        );
    }
    out.push('\n');
}

fn write_providers_section(out: &mut String, providers: &[ProviderUsageSummary]) {
    _ = writeln!(out, "## Providers\n");
    if providers.is_empty() {
        _ = writeln!(out, "No provider usage recorded for this period.\n");
        return;
    }

    _ = writeln!(
        out,
        "| Provider | Turns | Errors | Share | Total Tokens | Cache Hit | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for row in providers {
        let provider = escape_md_cell(&row.provider);
        let turns = format_int(row.turns);
        let errors = format_int(row.error_turns);
        let share = format_pct(row.share_pct);
        let total_tokens = format_tokens(row.total_tokens());
        let cache_hit = format_cache_hit(
            row.cache_hit_pct,
            row.input_tokens,
            row.cache_read_tokens,
            row.cache_write_tokens,
        );
        let cost = format_cost_coverage(row.cost_coverage());
        _ = writeln!(
            out,
            "| `{provider}` | {turns} | {errors} | {share} | {total_tokens} | {cache_hit} | {cost} |"
        );
    }
    out.push('\n');
}

fn write_projects_section(out: &mut String, projects: &[ProjectUsageSummary]) {
    _ = writeln!(out, "## Projects\n");
    if projects.is_empty() {
        _ = writeln!(out, "No project usage recorded for this period.\n");
        return;
    }

    let roots: Vec<Option<&str>> = projects
        .iter()
        .map(|row| row.project_root.as_deref())
        .collect();
    let labels = shorten_project_labels(&roots);

    _ = writeln!(
        out,
        "| Project | Sessions | Turns | Share | Total Tokens | Active Time | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for (row, label) in projects.iter().zip(labels) {
        let name = escape_md_cell(&label);
        let sessions = format_int(row.sessions);
        let turns = format_int(row.turns);
        let share = format_pct(row.share_pct);
        let total_tokens = format_tokens(row.total_tokens());
        let active_time = format_nonzero_active_duration_ms(row.active_duration_ms);
        let cost = format_cost_coverage(row.cost_coverage());
        _ = writeln!(
            out,
            "| `{name}` | {sessions} | {turns} | {share} | {total_tokens} | {active_time} | {cost} |"
        );
    }
    out.push('\n');
}

fn write_subagents_section(out: &mut String, subagents: &SubagentSummary) {
    _ = writeln!(out, "## Subagents\n");
    let total_turns = subagents
        .main
        .turns
        .saturating_add(subagents.subagent.turns);
    if total_turns == 0 {
        _ = writeln!(out, "No turn attribution recorded for this period.\n");
        return;
    }

    let total_tokens = subagents
        .main
        .total_tokens()
        .saturating_add(subagents.subagent.total_tokens());
    let main_share = compute_share_pct(
        subagents.main.total_tokens(),
        total_tokens,
        subagents.main.turns,
        total_turns,
    );
    let sub_share = compute_share_pct(
        subagents.subagent.total_tokens(),
        total_tokens,
        subagents.subagent.turns,
        total_turns,
    );

    _ = writeln!(
        out,
        "| Role | Turns | Share | Total Tokens | Active Time | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: |");
    for (role, bucket, share) in [
        ("Main agent", &subagents.main, main_share),
        ("Subagents", &subagents.subagent, sub_share),
    ] {
        let turns = format_int(bucket.turns);
        let share_str = format_pct(share);
        let tokens = format_tokens(bucket.total_tokens());
        let active = format_nonzero_active_duration_ms(bucket.active_duration_ms);
        let cost = format_cost_coverage(bucket.cost_coverage());
        _ = writeln!(
            out,
            "| {role} | {turns} | {share_str} | {tokens} | {active} | {cost} |"
        );
    }
    out.push('\n');

    if subagents.by_profile.is_empty() {
        _ = writeln!(out, "No subagent profile turns recorded for this period.\n");
        return;
    }

    write_subagent_profiles_table(out, &subagents.by_profile);
}

fn write_subagent_profiles_table(out: &mut String, profiles: &[AgentProfileUsageSummary]) {
    _ = writeln!(
        out,
        "| Profile | Turns | Errors | Share | Total Tokens | Active Time | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for row in profiles {
        let profile = escape_md_cell(row.agent_profile.as_deref().unwrap_or("(default)"));
        let turns = format_int(row.turns);
        let errors = format_int(row.error_turns);
        let share = format_pct(row.share_pct);
        let tokens = format_tokens(row.total_tokens());
        let active = format_nonzero_active_duration_ms(row.active_duration_ms);
        let cost = format_cost_coverage(row.cost_coverage());
        _ = writeln!(
            out,
            "| `{profile}` | {turns} | {errors} | {share} | {tokens} | {active} | {cost} |"
        );
    }
    out.push('\n');
}

fn write_tools_section(out: &mut String, tools: &[ToolUsageSummary]) {
    _ = writeln!(out, "## Tools\n");
    if tools.is_empty() {
        _ = writeln!(out, "No tool calls recorded for this period.\n");
        return;
    }

    _ = writeln!(
        out,
        "| Tool | Calls | Share | Errors | Error Rate | Avg Duration | Avg Output |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");
    for tool in tools {
        let name = escape_md_cell(&tool.tool_name);
        let calls = format_int(tool.calls);
        let share = format_pct(tool.share_pct);
        let errors = format_int(tool.error_count);
        let error_rate = format_pct(tool.error_pct);
        let avg_dur = format_opt(tool.avg_duration_ms, format_duration_ms);
        let avg_out = format_opt(tool.avg_output_bytes, format_bytes);
        _ = writeln!(
            out,
            "| `{name}` | {calls} | {share} | {errors} | {error_rate} | {avg_dur} | {avg_out} |"
        );
    }
    out.push('\n');
}

fn escape_md_cell(value: &str) -> String {
    value
        .replace('|', "\\|")
        .replace('`', "'")
        .replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::{format_full_markdown, format_usage_markdown};
    use crate::db::{ModelUsageSummary, StatsRange, StatsReport, UsageSummary};
    use crate::test_support::sample_stats_report;

    #[test]
    fn format_usage_markdown_renders_populated_summary_table() {
        let summary = UsageSummary {
            turns: 3,
            input_tokens: 1_500,
            output_tokens: 750,
            cache_read_tokens: 3_000,
            cache_write_tokens: 200,
            cost_micros: Some(12_500),
            priced_turns: 2,
            by_model: vec![
                ModelUsageSummary {
                    model: "test-model".to_owned(),
                    turns: 2,
                    error_turns: 0,
                    share_pct: 75.0,
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_read_tokens: 3_000,
                    cache_write_tokens: 200,
                    cache_hit_pct: None,
                    output_tps: None,
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: Some(12_500),
                    priced_turns: 2,
                },
                ModelUsageSummary {
                    model: "test-model-alt".to_owned(),
                    turns: 1,
                    error_turns: 0,
                    share_pct: 25.0,
                    input_tokens: 500,
                    output_tokens: 250,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cache_hit_pct: None,
                    output_tps: None,
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: None,
                    priced_turns: 0,
                },
            ],
            ..UsageSummary::default()
        };

        insta::assert_snapshot!(
            format_usage_markdown(StatsRange::Week, &summary),
            @"
        ## Usage Summary (Last 7 Days)

        | Model | Turns | Input | Output | Cache Read | Cache Write | Cache Hit | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
        | `test-model` | 2 | 1000 | 500 | 3000 | 200 | 71.4% | $0.0125 |
        | `test-model-alt` | 1 | 500 | 250 | 0 | 0 | 0.0% | -- |
        | **Total** | **3** | **1500** | **750** | **3000** | **200** | **63.8%** | **~$0.0125** |
        "
        );
    }

    #[test]
    fn format_usage_markdown_handles_empty_summary_and_escapes_model_cells() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));

        let mut hostile = sample_stats_report().usage;
        hostile.by_model[0].model = "evil|name`row\r\ninject".to_owned();
        let escaped = format_usage_markdown(StatsRange::Week, &hostile);
        assert!(escaped.contains("| `evil\\|name'row  inject` |"));
    }

    #[test]
    fn format_full_markdown_renders_sections_and_wrapped_year_heading() {
        let report = sample_stats_report();

        insta::assert_snapshot!(
            format_full_markdown(
                StatsRange::CalendarYear { year: 2026 },
                &report,
                1_750_000_000_000,
            ),
            @"
        # oxide-code 2026 Wrapped

        Generated: 2025-06-15 15:06:40 UTC

        ## Overview

        - **Sessions**: 4
        - **Turns**: 12 (2 failed)
        - **Total Tokens**: 240.0K (120.0K in / 30.0K out)
        - **Cache Hit Rate**: 38.1% (80.0K cached / 10.0K write)
        - **Active Time**: 22.2s
        - **Est. Cost**: $1.2500
        - **Streaks**: 2 days current, 5 days longest
        - **Peak Day**: 2026-12-01 (145.0K tokens)
        - **Peak Hour**: 14:00-15:00 (Tue)

        ## Models

        | Model | Turns | Share | Input | Output | Cache Read | Cache Hit | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
        | `test-model` | 12 | 100.0% | 120.0K | 30.0K | 80.0K | 38.1% | $1.2500 |

        ## Providers

        | Provider | Turns | Errors | Share | Total Tokens | Cache Hit | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: |
        | `test-provider` | 12 | 2 | 100.0% | 240.0K | 38.1% | $1.2500 |

        ## Projects

        | Project | Sessions | Turns | Share | Total Tokens | Active Time | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: |
        | `work/api` | 2 | 7 | 58.3% | 140.0K | 13.0s | $0.7500 |
        | `personal/api` | 1 | 3 | 25.0% | 60.0K | 6.0s | $0.3000 |
        | `(unattributed)` | 1 | 2 | 16.7% | 40.0K | 3.2s | $0.2000 |

        ## Subagents

        | Role | Turns | Share | Total Tokens | Active Time | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: |
        | Main agent | 9 | 75.0% | 180.0K | 16.2s | $0.9500 |
        | Subagents | 3 | 25.0% | 60.0K | 6.0s | $0.3000 |

        | Profile | Turns | Errors | Share | Total Tokens | Active Time | Est. Cost |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: |
        | `reviewer` | 3 | 0 | 100.0% | 60.0K | 6.0s | $0.3000 |

        ## Tools

        | Tool | Calls | Share | Errors | Error Rate | Avg Duration | Avg Output |
        | --- | ---: | ---: | ---: | ---: | ---: | ---: |
        | `bash` | 6 | 100.0% | 1 | 16.7% | 2.40s | 2.0 KB |
        "
        );
    }

    #[test]
    fn format_full_markdown_covers_month_heading_hostile_cells_and_subagent_edge_cases() {
        let mut report = sample_stats_report();
        report.usage.by_model[0].model = "m|1`a\nb".to_owned();
        report.by_provider[0].provider = "p|1`a\rb".to_owned();
        report.subagents.by_profile[0].agent_profile = None;
        report.tools[0].tool_name = "t|1`a\r\nb".to_owned();

        let month_md = format_full_markdown(
            StatsRange::CalendarMonth {
                year: 2026,
                month: 4,
            },
            &report,
            0,
        );
        assert!(month_md.starts_with("# oxide-code April 2026 Summary\n"));
        assert!(month_md.contains("| `m\\|1'a b` |"));
        assert!(month_md.contains("| `p\\|1'a b` |"));
        assert!(month_md.contains("| `(default)` |"));
        assert!(month_md.contains("| `t\\|1'a  b` |"));

        report.subagents.by_profile.clear();
        let main_only = format_full_markdown(StatsRange::Month, &report, 0);
        assert!(main_only.contains("Main agent"));
        assert!(main_only.contains("No subagent profile turns recorded for this period."));
    }

    #[test]
    fn format_full_markdown_handles_empty_report() {
        let rendered = format_full_markdown(StatsRange::Month, &StatsReport::default(), 0);
        assert!(rendered.starts_with("# oxide-code Usage Report (Last 30 Days)\n"));
        assert!(rendered.contains("No model usage recorded for this period."));
        assert!(rendered.contains("No provider usage recorded for this period."));
        assert!(rendered.contains("No project usage recorded for this period."));
        assert!(rendered.contains("No turn attribution recorded for this period."));
        assert!(rendered.contains("No tool calls recorded for this period."));
    }
}
