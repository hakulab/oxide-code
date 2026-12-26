//! Deterministic HTML analytics report exporter for `/stats report` documentation previews.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use ox_plugin_stats::{
    DailyActivity, DailyTrendPoint, ModelUsageSummary, StatsRange, StatsReport, ToolUsageSummary,
    UsageSummary, render_html_report,
};

const FIXED_NOW_MS: i64 = 1_766_394_000_000;

fn main() -> ExitCode {
    let out_path = match parse_output_path(env::args_os().skip(1)) {
        Ok(path) => path,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let report = preview_report();
    let html = render_html_report(StatsRange::Month, &report, FIXED_NOW_MS);

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!("failed to create {}: {err}", parent.display());
        return ExitCode::FAILURE;
    }

    if let Err(err) = fs::write(&out_path, html) {
        eprintln!("failed to write {}: {err}", out_path.display());
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn parse_output_path(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<PathBuf, String> {
    let Some(path) = args.next().filter(|arg| !arg.is_empty()) else {
        return Err("usage: render_preview_html <output.html>".to_owned());
    };
    if args.next().is_some() {
        return Err("usage: render_preview_html <output.html>".to_owned());
    }
    Ok(PathBuf::from(path))
}

fn preview_report() -> StatsReport {
    let by_model = preview_models();
    let tools = preview_tools();
    let daily_trends = preview_daily_trends();
    let heatmap = preview_heatmap();

    let input_tokens = by_model.iter().map(|m| m.input_tokens).sum();
    let output_tokens = by_model.iter().map(|m| m.output_tokens).sum();
    let cache_read_tokens = by_model.iter().map(|m| m.cache_read_tokens).sum();
    let cache_write_tokens = by_model.iter().map(|m| m.cache_write_tokens).sum();
    let turns = by_model.iter().map(|m| m.turns).sum();
    let error_turns = by_model.iter().map(|m| m.error_turns).sum();
    let cost_micros = Some(by_model.iter().filter_map(|m| m.cost_micros).sum());
    let priced_turns = by_model.iter().map(|m| m.priced_turns).sum();

    StatsReport {
        usage: UsageSummary {
            sessions: 41,
            turns,
            error_turns,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cost_micros,
            priced_turns,
            active_duration_ms: 413_000,
            avg_duration_ms: Some(1_750.0),
            avg_ttft_ms: Some(306.0),
            output_tps: Some(48.6),
            cache_hit_pct: Some(69.2),
            by_model,
        },
        heatmap,
        daily_trends,
        current_streak_days: 15,
        longest_streak_days: 20,
        peak_day: Some(("2025-12-08".to_owned(), 264_200)),
        favorite_model: Some(("claude-sonnet-4-6".to_owned(), 53.0)),
        tools,
        ..StatsReport::default()
    }
}

fn preview_models() -> Vec<ModelUsageSummary> {
    vec![
        ModelUsageSummary {
            model: "claude-sonnet-4-6".to_owned(),
            turns: 112,
            error_turns: 1,
            share_pct: 53.0,
            input_tokens: 430_000,
            output_tokens: 132_000,
            cache_read_tokens: 1_320_000,
            cache_write_tokens: 158_000,
            cache_hit_pct: Some(69.7),
            output_tps: Some(52.4),
            avg_duration_ms: Some(1_980.0),
            avg_ttft_ms: Some(340.0),
            cost_micros: Some(2_550_100),
            priced_turns: 112,
        },
        ModelUsageSummary {
            model: "gpt-5.4".to_owned(),
            turns: 68,
            error_turns: 2,
            share_pct: 27.2,
            input_tokens: 221_000,
            output_tokens: 68_000,
            cache_read_tokens: 680_000,
            cache_write_tokens: 81_000,
            cache_hit_pct: Some(68.7),
            output_tps: Some(46.8),
            avg_duration_ms: Some(1_690.0),
            avg_ttft_ms: Some(294.0),
            cost_micros: Some(1_423_500),
            priced_turns: 68,
        },
        ModelUsageSummary {
            model: "gemini-3.1-pro".to_owned(),
            turns: 42,
            error_turns: 1,
            share_pct: 15.0,
            input_tokens: 121_400,
            output_tokens: 37_200,
            cache_read_tokens: 374_000,
            cache_write_tokens: 43_600,
            cache_hit_pct: Some(68.6),
            output_tps: Some(44.1),
            avg_duration_ms: Some(1_590.0),
            avg_ttft_ms: Some(260.0),
            cost_micros: Some(690_800),
            priced_turns: 42,
        },
        ModelUsageSummary {
            model: "local-llama-3.3".to_owned(),
            turns: 14,
            error_turns: 0,
            share_pct: 4.8,
            input_tokens: 40_000,
            output_tokens: 10_600,
            cache_read_tokens: 116_000,
            cache_write_tokens: 15_400,
            cache_hit_pct: Some(67.7),
            output_tps: None,
            avg_duration_ms: None,
            avg_ttft_ms: None,
            cost_micros: None,
            priced_turns: 0,
        },
    ]
}

fn preview_tools() -> Vec<ToolUsageSummary> {
    vec![
        ToolUsageSummary {
            tool_name: "bash".to_owned(),
            calls: 145,
            share_pct: 30.5,
            error_count: 13,
            error_pct: 9.0,
            avg_duration_ms: Some(2_680.0),
            max_duration_ms: Some(11_800),
            duration_samples: 145,
            avg_output_bytes: Some(3_788.0),
            output_bytes_samples: 145,
        },
        ToolUsageSummary {
            tool_name: "read".to_owned(),
            calls: 122,
            share_pct: 25.7,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: Some(47.0),
            max_duration_ms: Some(220),
            duration_samples: 122,
            avg_output_bytes: Some(6_656.0),
            output_bytes_samples: 122,
        },
        ToolUsageSummary {
            tool_name: "edit".to_owned(),
            calls: 87,
            share_pct: 18.3,
            error_count: 3,
            error_pct: 3.4,
            avg_duration_ms: Some(101.0),
            max_duration_ms: Some(410),
            duration_samples: 87,
            avg_output_bytes: Some(829.0),
            output_bytes_samples: 87,
        },
        ToolUsageSummary {
            tool_name: "grep".to_owned(),
            calls: 81,
            share_pct: 17.1,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: Some(153.0),
            max_duration_ms: Some(760),
            duration_samples: 81,
            avg_output_bytes: Some(2_560.0),
            output_bytes_samples: 81,
        },
        ToolUsageSummary {
            tool_name: "glob".to_owned(),
            calls: 40,
            share_pct: 8.4,
            error_count: 0,
            error_pct: 0.0,
            avg_duration_ms: None,
            max_duration_ms: None,
            duration_samples: 0,
            avg_output_bytes: None,
            output_bytes_samples: 0,
        },
    ]
}

fn preview_daily_trends() -> Vec<DailyTrendPoint> {
    const SAMPLES: [(&str, u64, u64, u64, u64, i64, f64); 25] = [
        ("2025-11-24", 18_200, 5_600, 46_000, 7_200, 98_000, 64.4),
        ("2025-11-25", 24_500, 7_100, 63_000, 9_400, 134_000, 65.0),
        ("2025-11-26", 39_000, 12_200, 124_000, 14_800, 248_000, 69.7),
        ("2025-11-27", 45_200, 14_100, 142_000, 16_500, 292_000, 69.7),
        ("2025-11-28", 21_000, 6_400, 58_000, 8_100, 126_000, 66.6),
        ("2025-11-30", 33_400, 10_200, 104_000, 12_200, 214_000, 69.5),
        ("2025-12-01", 41_800, 12_900, 132_000, 15_100, 268_000, 69.9),
        ("2025-12-02", 29_600, 8_900, 84_000, 10_800, 179_000, 67.5),
        ("2025-12-03", 19_400, 6_100, 54_000, 7_600, 118_000, 66.7),
        ("2025-12-04", 46_100, 14_600, 149_000, 16_900, 304_000, 70.3),
        ("2025-12-05", 37_500, 11_400, 118_000, 13_600, 238_000, 69.8),
        ("2025-12-07", 26_200, 8_100, 79_000, 9_800, 162_000, 68.7),
        ("2025-12-08", 52_400, 16_800, 176_000, 19_000, 342_000, 71.1),
        ("2025-12-09", 31_800, 9_500, 98_000, 11_400, 198_000, 69.4),
        ("2025-12-10", 22_400, 6_900, 67_000, 8_500, 141_000, 68.4),
        ("2025-12-11", 34_900, 10_700, 111_000, 12_800, 224_000, 69.9),
        ("2025-12-12", 42_100, 13_100, 136_000, 15_400, 276_000, 70.3),
        ("2025-12-14", 27_600, 8_400, 86_000, 10_200, 174_000, 69.5),
        ("2025-12-15", 38_400, 11_800, 125_000, 14_100, 252_000, 70.4),
        ("2025-12-16", 29_100, 9_000, 91_000, 10_900, 186_000, 69.5),
        ("2025-12-17", 44_600, 13_800, 147_000, 16_200, 294_000, 70.7),
        ("2025-12-18", 35_200, 10_900, 115_000, 12_900, 228_000, 70.5),
        ("2025-12-19", 47_800, 15_100, 158_000, 17_400, 316_000, 70.8),
        ("2025-12-21", 30_400, 9_400, 96_000, 11_200, 194_000, 69.8),
        ("2025-12-22", 25_800, 7_900, 81_000, 9_600, 164_000, 69.6),
    ];

    SAMPLES
        .into_iter()
        .map(
            |(date, input, output, cache_read, cache_write, cost_micros, cache_hit_pct)| {
                DailyTrendPoint {
                    date: date.to_owned(),
                    turns: 9,
                    error_turns: 0,
                    sessions: 2,
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: cache_write,
                    reasoning_tokens: output / 4,
                    cost_micros: Some(cost_micros),
                    cache_hit_pct: Some(cache_hit_pct),
                    avg_duration_ms: Some(1_720.0),
                }
            },
        )
        .collect()
}

fn preview_heatmap() -> Vec<DailyActivity> {
    const TOTAL_DAYS: usize = 168;
    const LEVELS: [u8; 28] = [
        0, 2, 3, 2, 4, 3, 1, 0, 1, 2, 4, 3, 2, 0, 1, 3, 2, 3, 4, 2, 1, 0, 2, 3, 4, 2, 3, 1,
    ];

    (0..TOTAL_DAYS)
        .map(|idx| {
            let level = if idx + 15 >= TOTAL_DAYS {
                LEVELS[idx % LEVELS.len()].max(1)
            } else {
                LEVELS[idx % LEVELS.len()]
            };
            let value = match level {
                0 => 0,
                1 => 42_000,
                2 => 108_000,
                3 => 176_000,
                _ => 248_000,
            };
            DailyActivity {
                date: format_heatmap_date(idx),
                value,
                level,
            }
        })
        .collect()
}

fn format_heatmap_date(day_index: usize) -> String {
    const MONTH_DAYS: [(u8, usize); 6] = [(7, 24), (8, 31), (9, 30), (10, 31), (11, 30), (12, 22)];
    let mut rem = day_index;
    for (month, count) in MONTH_DAYS {
        if rem < count {
            let day = if month == 7 { 8 + rem } else { 1 + rem };
            return format!("2025-{month:02}-{day:02}");
        }
        rem -= count;
    }
    "2025-12-22".to_owned()
}
