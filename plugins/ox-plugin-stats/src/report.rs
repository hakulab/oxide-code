//! Markdown table and compact metric formatting for usage reports and views.

use std::fmt::Write as _;

use crate::db::{StatsRange, UsageSummary, compute_cache_hit_pct, u64_to_f64};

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
    let total_cost = summary
        .cost_micros
        .map_or_else(|| "--".to_owned(), format_cost_usd);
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
        let cost = row
            .cost_micros
            .map_or_else(|| "--".to_owned(), format_cost_usd);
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

fn format_cache_hit(
    explicit_pct: Option<f64>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> String {
    explicit_pct
        .or_else(|| compute_cache_hit_pct(input_tokens, cache_read_tokens, cache_write_tokens))
        .map_or_else(|| "--".to_owned(), format_pct)
}

pub(crate) fn format_cost_usd(cost_micros: i64) -> String {
    let scaled = cost_micros.unsigned_abs().saturating_add(50) / 100;
    let sign = if cost_micros < 0 && scaled > 0 {
        "-"
    } else {
        ""
    };
    let dollars = scaled / 10_000;
    let frac = scaled % 10_000;
    format!("{sign}${dollars}.{frac:04}")
}

pub(crate) fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        format!("{:.2}B", u64_to_f64(tokens) / 1_000_000_000.0)
    } else if tokens >= 1_000_000 {
        format!("{:.2}M", u64_to_f64(tokens) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", u64_to_f64(tokens) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub(crate) fn format_duration_ms(ms: f64) -> String {
    if ms >= 60_000.0 {
        let total_secs = (ms / 1_000.0).round();
        let mins = (total_secs / 60.0).floor();
        let secs = total_secs - mins * 60.0;
        format!("{mins:.0}m {secs:.0}s")
    } else if ms >= 1_000.0 {
        format!("{:.2}s", ms / 1_000.0)
    } else {
        format!("{ms:.0}ms")
    }
}

pub(crate) fn format_bytes(bytes: f64) -> String {
    if bytes >= 1_048_576.0 {
        format!("{:.1} MB", bytes / 1_048_576.0)
    } else if bytes >= 1_024.0 {
        format!("{:.1} KB", bytes / 1_024.0)
    } else {
        format!("{bytes:.0} B")
    }
}

pub(crate) fn format_pct(pct: f64) -> String {
    format!("{pct:.1}%")
}

#[cfg(test)]
mod tests {
    use super::{
        format_bytes, format_cost_usd, format_duration_ms, format_tokens, format_usage_markdown,
    };
    use crate::db::{ModelUsageSummary, StatsRange, UsageSummary};

    #[test]
    fn format_usage_markdown_renders_populated_summary_table() {
        let summary = UsageSummary {
            turns: 3,
            input_tokens: 1_500,
            output_tokens: 750,
            cache_read_tokens: 3_000,
            cache_write_tokens: 200,
            cost_micros: Some(12_500),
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
        | **Total** | **3** | **1500** | **750** | **3000** | **200** | **63.8%** | **$0.0125** |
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
    fn compact_formatters_scale_units() {
        for (micros, expected) in [
            (0, "$0.0000"),
            (49, "$0.0000"),
            (50, "$0.0001"),
            (-49, "$0.0000"),
            (-50, "-$0.0001"),
            (12_500, "$0.0125"),
            (12_550, "$0.0126"),
            (999_950, "$1.0000"),
            (-250_000, "-$0.2500"),
            (-12_550, "-$0.0126"),
        ] {
            assert_eq!(format_cost_usd(micros), expected, "micros={micros}");
        }
        for (tokens, expected) in [
            (850, "850"),
            (42_500, "42.5K"),
            (1_250_000, "1.25M"),
            (2_500_000_000, "2.50B"),
        ] {
            assert_eq!(format_tokens(tokens), expected, "tokens={tokens}");
        }
        for (ms, expected) in [
            (420.0, "420ms"),
            (1_450.0, "1.45s"),
            (119_600.0, "2m 0s"),
            (125_000.0, "2m 5s"),
        ] {
            assert_eq!(format_duration_ms(ms), expected, "ms={ms}");
        }
        for (bytes, expected) in [
            (512.0, "512 B"),
            (1_536.0, "1.5 KB"),
            (2_097_152.0, "2.0 MB"),
        ] {
            assert_eq!(format_bytes(bytes), expected, "bytes={bytes}");
        }
    }
}
