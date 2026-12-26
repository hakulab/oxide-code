//! Markdown report renderers for `/stats --plain` and `/stats report --format md`.

use std::fmt::Write as _;

use crate::db::{
    AgentProfileUsageSummary, ProjectUsageSummary, ProviderUsageSummary, StatsRange, StatsReport,
    SubagentSummary, ToolUsageSummary, UsageSummary,
};
use crate::format::{
    EMPTY_METRIC, format_active_duration_ms, format_bytes, format_cache_hit, format_cost_coverage,
    format_days, format_display_timestamp, format_duration_ms, format_hour_range, format_int,
    format_opt, format_pct, format_tokens, format_weekday, shorten_project_labels,
};
use crate::metrics::ratio_pct;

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
        let model = &row.model;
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
    if let StatsRange::CalendarYear { year } = range {
        _ = writeln!(out, "# oxide-code {year:04} Wrapped\n");
    } else {
        let label = range.label();
        _ = writeln!(out, "# oxide-code Usage Report — {label}\n");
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
    let active_time = if usage.active_duration_ms > 0 {
        format_active_duration_ms(usage.active_duration_ms)
    } else {
        EMPTY_METRIC.to_owned()
    };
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
        let active_time = if row.active_duration_ms > 0 {
            format_active_duration_ms(row.active_duration_ms)
        } else {
            EMPTY_METRIC.to_owned()
        };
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
    let main_share = if total_tokens > 0 {
        ratio_pct(subagents.main.total_tokens(), total_tokens)
    } else {
        ratio_pct(subagents.main.turns, total_turns)
    };
    let sub_share = if total_tokens > 0 {
        ratio_pct(subagents.subagent.total_tokens(), total_tokens)
    } else {
        ratio_pct(subagents.subagent.turns, total_turns)
    };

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
        let active = if bucket.active_duration_ms > 0 {
            format_active_duration_ms(bucket.active_duration_ms)
        } else {
            EMPTY_METRIC.to_owned()
        };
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
        let active = if row.active_duration_ms > 0 {
            format_active_duration_ms(row.active_duration_ms)
        } else {
            EMPTY_METRIC.to_owned()
        };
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
    use crate::db::{
        ActivityRhythm, AgentProfileUsageSummary, ModelUsageSummary, ProjectUsageSummary,
        ProviderUsageSummary, StatsRange, StatsReport, SubagentBucket, SubagentSummary,
        ToolUsageSummary, UsageSummary,
    };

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
    fn format_usage_markdown_handles_empty_summary() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));
    }

    #[test]
    fn format_full_markdown_renders_sections_and_wrapped_year_heading() {
        let report = sample_full_report();
        let wrapped = format_full_markdown(
            StatsRange::CalendarYear { year: 2026 },
            &report,
            1_750_000_000_000,
        );
        assert!(wrapped.starts_with("# oxide-code 2026 Wrapped\n"));
        assert!(wrapped.contains("Generated: 2025-06-15 15:06:40 UTC"));
        assert!(wrapped.contains("- **Sessions**: 4"));
        assert!(wrapped.contains("- **Turns**: 10 (1 failed)"));
        assert!(wrapped.contains("- **Active Time**: 1m 35s"));
        assert!(wrapped.contains("- **Streaks**: 3 days current, 9 days longest"));
        assert!(wrapped.contains("- **Peak Day**: 2026-04-12 (180.0K tokens)"));
        assert!(wrapped.contains("- **Peak Hour**: 14:00-15:00 (Wed)"));
        assert!(wrapped.contains("## Models"));
        assert!(wrapped.contains("`test-model`"));
        assert!(wrapped.contains("## Providers"));
        assert!(wrapped.contains("`test-provider`"));
        assert!(wrapped.contains("## Projects"));
        assert!(wrapped.contains("`api`"));
        assert!(wrapped.contains("`(unattributed)`"));
        assert!(wrapped.contains("## Subagents"));
        assert!(wrapped.contains("Main agent"));
        assert!(wrapped.contains("`reviewer`"));
        assert!(wrapped.contains("## Tools"));
        assert!(wrapped.contains("`bash`"));
    }

    fn sample_full_report() -> StatsReport {
        StatsReport {
            usage: UsageSummary {
                sessions: 4,
                turns: 10,
                error_turns: 1,
                input_tokens: 120_000,
                output_tokens: 30_000,
                cache_read_tokens: 80_000,
                cache_write_tokens: 10_000,
                cost_micros: Some(1_250_000),
                priced_turns: 10,
                active_duration_ms: 95_000,
                cache_hit_pct: Some(38.1),
                by_model: vec![ModelUsageSummary {
                    model: "test-model".to_owned(),
                    turns: 10,
                    error_turns: 1,
                    share_pct: 100.0,
                    input_tokens: 120_000,
                    output_tokens: 30_000,
                    cache_read_tokens: 80_000,
                    cache_write_tokens: 10_000,
                    cache_hit_pct: Some(38.1),
                    output_tps: Some(45.0),
                    avg_duration_ms: Some(9_500.0),
                    avg_ttft_ms: Some(300.0),
                    cost_micros: Some(1_250_000),
                    priced_turns: 10,
                }],
                ..UsageSummary::default()
            },
            by_provider: vec![ProviderUsageSummary {
                provider: "test-provider".to_owned(),
                turns: 10,
                error_turns: 1,
                share_pct: 100.0,
                input_tokens: 120_000,
                output_tokens: 30_000,
                cache_read_tokens: 80_000,
                cache_write_tokens: 10_000,
                cache_hit_pct: Some(38.1),
                output_tps: Some(45.0),
                avg_duration_ms: Some(9_500.0),
                cost_micros: Some(1_250_000),
                priced_turns: 10,
            }],
            by_project: sample_projects(),
            subagents: sample_subagents(),
            activity_rhythm: ActivityRhythm {
                peak_hour: Some(14),
                peak_weekday: Some(2),
                ..ActivityRhythm::default()
            },
            current_streak_days: 3,
            longest_streak_days: 9,
            peak_day: Some(("2026-04-12".to_owned(), 180_000)),
            tools: vec![ToolUsageSummary {
                tool_name: "bash".to_owned(),
                calls: 5,
                share_pct: 100.0,
                error_count: 1,
                error_pct: 20.0,
                avg_duration_ms: Some(1_200.0),
                max_duration_ms: Some(3_000),
                duration_samples: 5,
                avg_output_bytes: Some(2_048.0),
                output_bytes_samples: 5,
            }],
            ..StatsReport::default()
        }
    }

    fn sample_projects() -> Vec<ProjectUsageSummary> {
        vec![
            ProjectUsageSummary {
                project_root: Some("/workspace/api".to_owned()),
                sessions: 3,
                turns: 8,
                error_turns: 1,
                share_pct: 80.0,
                input_tokens: 96_000,
                output_tokens: 24_000,
                cache_read_tokens: 64_000,
                cache_write_tokens: 8_000,
                cache_hit_pct: Some(38.1),
                active_duration_ms: 75_000,
                cost_micros: Some(1_000_000),
                priced_turns: 8,
            },
            ProjectUsageSummary {
                project_root: None,
                sessions: 1,
                turns: 2,
                error_turns: 0,
                share_pct: 20.0,
                input_tokens: 24_000,
                output_tokens: 6_000,
                cache_read_tokens: 16_000,
                cache_write_tokens: 2_000,
                cache_hit_pct: Some(38.1),
                active_duration_ms: 20_000,
                cost_micros: Some(250_000),
                priced_turns: 2,
            },
        ]
    }

    fn sample_subagents() -> SubagentSummary {
        SubagentSummary {
            main: SubagentBucket {
                turns: 7,
                error_turns: 1,
                input_tokens: 84_000,
                output_tokens: 21_000,
                cache_read_tokens: 56_000,
                cache_write_tokens: 7_000,
                active_duration_ms: 65_000,
                cost_micros: Some(875_000),
                priced_turns: 7,
            },
            subagent: SubagentBucket {
                turns: 3,
                error_turns: 0,
                input_tokens: 36_000,
                output_tokens: 9_000,
                cache_read_tokens: 24_000,
                cache_write_tokens: 3_000,
                active_duration_ms: 30_000,
                cost_micros: Some(375_000),
                priced_turns: 3,
            },
            by_profile: vec![AgentProfileUsageSummary {
                agent_profile: Some("reviewer".to_owned()),
                turns: 3,
                error_turns: 0,
                share_pct: 100.0,
                input_tokens: 36_000,
                output_tokens: 9_000,
                cache_read_tokens: 24_000,
                cache_write_tokens: 3_000,
                cache_hit_pct: Some(38.1),
                active_duration_ms: 30_000,
                cost_micros: Some(375_000),
                priced_turns: 3,
            }],
        }
    }

    #[test]
    fn format_full_markdown_handles_empty_report() {
        let rendered = format_full_markdown(StatsRange::Month, &StatsReport::default(), 0);
        assert!(rendered.starts_with("# oxide-code Usage Report — Last 30 Days\n"));
        assert!(rendered.contains("No model usage recorded for this period."));
        assert!(rendered.contains("No provider usage recorded for this period."));
        assert!(rendered.contains("No project usage recorded for this period."));
        assert!(rendered.contains("No turn attribution recorded for this period."));
        assert!(rendered.contains("No tool calls recorded for this period."));
    }
}
