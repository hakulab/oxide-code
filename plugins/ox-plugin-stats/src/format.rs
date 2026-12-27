//! Shared metric, unit, and timestamp formatters for Markdown, TUI, JSON, and HTML reports.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use jiff::tz::Offset;

use crate::db::{CostCoverage, compute_cache_hit_pct};
use crate::metrics::u64_to_f64;

pub(crate) const EMPTY_METRIC: &str = "--";

pub(crate) fn format_int(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let commas = (len - 1) / 3;
    let mut out = String::with_capacity(len + commas);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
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

pub(crate) fn format_cost_coverage(cov: CostCoverage) -> String {
    match cov {
        CostCoverage::None | CostCoverage::Partial { cost_micros: 0, .. } => {
            EMPTY_METRIC.to_owned()
        }
        CostCoverage::Partial { cost_micros, .. } => format!("~{}", format_cost_usd(cost_micros)),
        CostCoverage::Complete(cost_micros) => format_cost_usd(cost_micros),
    }
}

pub(crate) fn format_pct(pct: f64) -> String {
    format!("{pct:.1}%")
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

pub(crate) fn format_active_duration_ms(ms: u64) -> String {
    if ms >= 60_000 {
        let total_secs = ms.saturating_add(500) / 1_000;
        if total_secs >= 3_600 {
            let total_mins = ms.saturating_add(30_000) / 60_000;
            format!("{}h {}m", total_mins / 60, total_mins % 60)
        } else {
            format!("{}m {}s", total_secs / 60, total_secs % 60)
        }
    } else if ms >= 1_000 {
        format!("{:.1}s", u64_to_f64(ms) / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

pub(crate) fn format_nonzero_active_duration_ms(ms: u64) -> String {
    if ms == 0 {
        EMPTY_METRIC.to_owned()
    } else {
        format_active_duration_ms(ms)
    }
}

pub(crate) fn format_hour_range(hour: u8) -> String {
    let start = hour % 24;
    let end = (start + 1) % 24;
    format!("{start:02}:00-{end:02}:00")
}

pub(crate) fn format_weekday(weekday: u8) -> &'static str {
    match weekday {
        0 => "Mon",
        1 => "Tue",
        2 => "Wed",
        3 => "Thu",
        4 => "Fri",
        5 => "Sat",
        6 => "Sun",
        _ => "Unknown",
    }
}

pub(crate) fn shorten_project_labels(roots: &[Option<&str>]) -> Vec<String> {
    const UNATTRIBUTED: &str = "(unattributed)";

    let parsed: Vec<Option<Vec<&str>>> = roots
        .iter()
        .map(|root| {
            let trimmed = root.map(str::trim).filter(|s| !s.is_empty())?;
            let parts: Vec<&str> = trimmed
                .split(['/', '\\'])
                .filter(|seg| !seg.is_empty())
                .collect();
            Some(parts)
        })
        .collect();

    let mut depths: Vec<usize> = parsed
        .iter()
        .map(|entry| {
            entry
                .as_ref()
                .map_or(0, |parts| usize::from(!parts.is_empty()))
        })
        .collect();

    loop {
        let labels: Vec<String> = parsed
            .iter()
            .zip(&depths)
            .map(|(entry, &depth)| match entry {
                None => UNATTRIBUTED.to_owned(),
                Some(parts) if parts.is_empty() => "/".to_owned(),
                Some(parts) => {
                    let take = depth.clamp(1, parts.len());
                    parts[parts.len() - take..].join("/")
                }
            })
            .collect();

        let mut distinct_by_label: HashMap<&str, HashSet<Option<&[&str]>>> = HashMap::new();
        for (idx, label) in labels.iter().enumerate() {
            distinct_by_label
                .entry(label.as_str())
                .or_default()
                .insert(parsed[idx].as_deref());
        }

        let mut grew = false;
        for (idx, label) in labels.iter().enumerate() {
            let collides = distinct_by_label
                .get(label.as_str())
                .is_some_and(|group| group.len() > 1);
            if collides
                && let Some(parts) = &parsed[idx]
                && depths[idx] < parts.len()
            {
                depths[idx] += 1;
                grew = true;
            }
        }

        if !grew {
            return labels;
        }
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

pub(crate) fn format_tps(tps: f64) -> String {
    format!("{tps:.1} tok/s")
}

pub(crate) fn format_tps_value(tps: f64) -> String {
    format!("{tps:.1}")
}

pub(crate) fn format_opt<T>(value: Option<T>, format: impl FnOnce(T) -> String) -> String {
    value.map_or_else(|| EMPTY_METRIC.to_owned(), format)
}

pub(crate) fn format_cache_hit(
    explicit_pct: Option<f64>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> String {
    format_opt(
        explicit_pct
            .or_else(|| compute_cache_hit_pct(input_tokens, cache_read_tokens, cache_write_tokens)),
        format_pct,
    )
}

pub(crate) fn format_days(days: u64) -> String {
    format_count(days, "day", "days")
}

pub(crate) fn format_calls(calls: u64) -> String {
    format_count(calls, "call", "calls")
}

pub(crate) fn format_turns(turns: u64) -> String {
    format_count(turns, "turn", "turns")
}

fn format_count(count: u64, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

pub(crate) fn format_display_timestamp(now_ms: i64) -> String {
    timestamp_to_datetime(now_ms)
        .strftime("%Y-%m-%d %H:%M:%S UTC")
        .to_string()
}

pub(crate) fn format_iso_timestamp(now_ms: i64) -> String {
    timestamp_to_datetime(now_ms)
        .strftime("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

pub(crate) fn format_filename_timestamp(now_ms: i64) -> String {
    timestamp_to_datetime(now_ms)
        .strftime("%Y%m%d-%H%M%S")
        .to_string()
}

fn timestamp_to_datetime(now_ms: i64) -> jiff::civil::DateTime {
    let ts = Timestamp::from_millisecond(now_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    Offset::UTC.to_datetime(ts)
}

#[cfg(test)]
mod tests {
    use super::{
        format_active_duration_ms, format_bytes, format_calls, format_cost_coverage,
        format_cost_usd, format_days, format_display_timestamp, format_duration_ms,
        format_filename_timestamp, format_hour_range, format_int, format_iso_timestamp, format_opt,
        format_pct, format_tokens, format_tps, format_tps_value, format_turns, format_weekday,
        shorten_project_labels,
    };
    use crate::db::CostCoverage;

    #[test]
    fn format_int_groups_us_thousands() {
        for (value, expected) in [
            (0, "0"),
            (9, "9"),
            (999, "999"),
            (1_000, "1,000"),
            (12_345, "12,345"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(format_int(value), expected, "value={value}");
        }
    }

    #[test]
    fn format_tokens_scales_units() {
        for (tokens, expected) in [
            (850, "850"),
            (42_500, "42.5K"),
            (1_250_000, "1.25M"),
            (2_500_000_000, "2.50B"),
        ] {
            assert_eq!(format_tokens(tokens), expected, "tokens={tokens}");
        }
    }

    #[test]
    fn format_cost_usd_rounds_half_up_without_negative_zero() {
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
    }

    #[test]
    fn format_duration_ms_scales_units() {
        for (ms, expected) in [
            (420.0, "420ms"),
            (1_450.0, "1.45s"),
            (119_600.0, "2m 0s"),
            (125_000.0, "2m 5s"),
        ] {
            assert_eq!(format_duration_ms(ms), expected, "ms={ms}");
        }
    }

    #[test]
    fn format_active_duration_hour_and_weekday_helpers() {
        for (ms, expected) in [
            (0, "0ms"),
            (450, "450ms"),
            (1_500, "1.5s"),
            (65_000, "1m 5s"),
            (3_599_600, "1h 0m"),
            (3_600_000, "1h 0m"),
            (5_400_000, "1h 30m"),
        ] {
            assert_eq!(format_active_duration_ms(ms), expected, "ms={ms}");
        }

        assert_eq!(format_hour_range(0), "00:00-01:00");
        assert_eq!(format_hour_range(14), "14:00-15:00");
        assert_eq!(format_hour_range(23), "23:00-00:00");

        assert_eq!(format_weekday(0), "Mon");
        assert_eq!(format_weekday(4), "Fri");
        assert_eq!(format_weekday(6), "Sun");
        assert_eq!(format_weekday(9), "Unknown");
    }

    #[test]
    fn shorten_project_labels_disambiguates_collisions_and_handles_none() {
        let labels = shorten_project_labels(&[
            Some("/Users/dev/work/api"),
            Some("/Users/dev/personal/api"),
            Some("/Users/dev/work/web"),
            None,
        ]);
        assert_eq!(
            labels,
            vec!["work/api", "personal/api", "web", "(unattributed)"]
        );

        let shallow_vs_nested = shorten_project_labels(&[Some("/app"), Some("/work/app")]);
        assert_eq!(shallow_vs_nested, vec!["app", "work/app"]);

        let deeper = shorten_project_labels(&[
            Some("/a/shared/app"),
            Some("/b/shared/app"),
            Some("/"),
            Some(""),
        ]);
        assert_eq!(
            deeper,
            vec!["a/shared/app", "b/shared/app", "/", "(unattributed)"]
        );
    }

    #[test]
    fn format_bytes_scales_units() {
        for (bytes, expected) in [
            (512.0, "512 B"),
            (1_536.0, "1.5 KB"),
            (2_097_152.0, "2.0 MB"),
        ] {
            assert_eq!(format_bytes(bytes), expected, "bytes={bytes}");
        }
    }

    #[test]
    fn format_rates_labels_and_timestamps() {
        assert_eq!(format_pct(42.34), "42.3%");
        assert_eq!(format_tps(45.24), "45.2 tok/s");
        assert_eq!(format_tps_value(45.24), "45.2");
        assert_eq!(format_opt(None::<u64>, format_int), "--");
        assert_eq!(format_opt(Some(1_000), format_int), "1,000");
        assert_eq!(format_days(1), "1 day");
        assert_eq!(format_days(3), "3 days");
        assert_eq!(format_calls(1), "1 call");
        assert_eq!(format_calls(7), "7 calls");
        assert_eq!(format_turns(0), "0 turns");
        assert_eq!(format_turns(1), "1 turn");
        assert_eq!(format_turns(2), "2 turns");
        assert_eq!(format_cost_coverage(CostCoverage::None), "--");
        assert_eq!(
            format_cost_coverage(CostCoverage::Partial {
                cost_micros: 0,
                priced_turns: 1,
                total_turns: 2,
            }),
            "--"
        );
        assert_eq!(
            format_cost_coverage(CostCoverage::Partial {
                cost_micros: 12_500,
                priced_turns: 1,
                total_turns: 2,
            }),
            "~$0.0125"
        );
        assert_eq!(format_cost_coverage(CostCoverage::Complete(0)), "$0.0000");

        assert_eq!(format_display_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_iso_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_filename_timestamp(0), "19700101-000000");
        assert_eq!(
            format_display_timestamp(1_750_000_000_000),
            "2025-06-15 15:06:40 UTC"
        );
        assert_eq!(
            format_iso_timestamp(1_750_000_000_000),
            "2025-06-15T15:06:40Z"
        );
        assert_eq!(
            format_filename_timestamp(1_750_000_000_000),
            "20250615-150640"
        );
        assert_eq!(
            format_display_timestamp(i64::MAX),
            "1970-01-01 00:00:00 UTC"
        );
        assert_eq!(format_iso_timestamp(i64::MAX), "1970-01-01T00:00:00Z");
        assert_eq!(format_filename_timestamp(i64::MAX), "19700101-000000");
    }
}
