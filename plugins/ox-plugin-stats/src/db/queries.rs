//! Read-only SQLite usage and tool aggregation queries for `/stats`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use indoc::indoc;
use jiff::civil::{Date, date};
use jiff::{Span, ZonedDateTime};
use ox_protocol::plugin::{StatsSummaryParams, StatsSummaryResult, StatsWindow};
use rusqlite::{Connection, OpenFlags, ToSql, params, params_from_iter};

use super::{
    BUSY_TIMEOUT, CURRENT_SCHEMA_VERSION, DailyActivity, DailyTrendPoint, HEATMAP_DAYS, MS_PER_DAY,
    ModelUsageSummary, StatsDbError, StatsRange, StatsReport, ToolUsageSummary, UsageSummary,
};

const EPOCH_DATE: Date = date(1970, 1, 1);

type DailyActivityQuery = (Vec<DailyActivity>, u64, u64, Option<(String, u64)>);

struct SummaryWindowBounds {
    date: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    resets_at_ms: Option<i64>,
}

/// Queries the SQLite stats database at `db_path` for a complete [`StatsReport`] over `range`.
///
/// Missing or uninitialized (`user_version == 0`) database files return an empty [`StatsReport`]
/// without mutating the filesystem.
pub fn query_stats_report(
    db_path: &Path,
    range: StatsRange,
    now_ms: i64,
) -> Result<StatsReport, StatsDbError> {
    let Some((conn, _)) = open_readonly_db(db_path)? else {
        return Ok(StatsReport::default());
    };

    let since_ms = range.since_ms(now_ms);
    let usage = query_usage_summary(&conn, since_ms)?;
    let favorite_model = usage
        .by_model
        .first()
        .map(|m| (m.model.clone(), m.share_pct));
    let (heatmap, current_streak_days, longest_streak_days, peak_day) =
        query_daily_activity(&conn, since_ms, now_ms)?;
    let daily_trends = query_daily_trends(&conn, since_ms)?;
    let tools = query_tool_summary(&conn, since_ms)?;

    Ok(StatsReport {
        usage,
        heatmap,
        daily_trends,
        current_streak_days,
        longest_streak_days,
        peak_day,
        favorite_model,
        tools,
    })
}

/// Queries the SQLite stats database at `db_path` for aggregated usage and spend matching
/// `params` relative to `now`.
///
/// Missing or uninitialized (`user_version == 0`) database files return zeroed counts and `$0.00`
/// without mutating the filesystem. When matching turns exist without recorded pricing, `cost_usd`
/// is `None`.
#[expect(
    clippy::cast_precision_loss,
    reason = "display-only USD conversion from accumulated micro-dollars"
)]
pub fn query_stats_summary(
    db_path: &Path,
    params: &StatsSummaryParams,
    now: &ZonedDateTime,
) -> Result<StatsSummaryResult, StatsDbError> {
    let bounds = resolve_summary_window(params.window, now);

    let Some((conn, schema_version)) = open_readonly_db(db_path)? else {
        return Ok(empty_stats_summary(
            params.window,
            bounds.date,
            bounds.resets_at_ms,
        ));
    };

    if params.project_root.is_some() && schema_version < 2 {
        return Ok(empty_stats_summary(
            params.window,
            bounds.date,
            bounds.resets_at_ms,
        ));
    }

    let mut conditions: Vec<&'static str> = Vec::new();
    let mut values: Vec<&dyn ToSql> = Vec::new();
    if let Some(start_ms) = &bounds.start_ms {
        conditions.push("ts_ms >= ?");
        values.push(start_ms);
    }
    if let Some(end_ms) = &bounds.end_ms {
        conditions.push("ts_ms < ?");
        values.push(end_ms);
    }
    if let Some(session_id) = &params.session_id {
        conditions.push("session_id = ?");
        values.push(session_id);
    }
    if let Some(project_root) = &params.project_root {
        conditions.push("project_root = ?");
        values.push(project_root);
    }

    let mut sql = indoc! {"
        SELECT
            COUNT(*) AS turns,
            SUM(cost_micros) AS cost_micros,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens
        FROM usage_events
    "}
    .to_owned();
    if !conditions.is_empty() {
        sql.push_str("WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }

    let (turns, cost_micros, input_tokens, output_tokens) =
        conn.query_row(&sql, params_from_iter(values), |row| {
            Ok((
                non_neg_u64(row.get(0)?),
                row.get::<_, Option<i64>>(1)?,
                non_neg_u64(row.get(2)?),
                non_neg_u64(row.get(3)?),
            ))
        })?;

    let cost_usd = if turns == 0 {
        Some(0.0)
    } else {
        cost_micros.map(|micros| (micros as f64) / 1_000_000.0)
    };

    Ok(StatsSummaryResult {
        window: params.window,
        date: bounds.date,
        turns,
        cost_usd,
        input_tokens,
        output_tokens,
        resets_at_ms: bounds.resets_at_ms,
    })
}

fn resolve_summary_window(window: StatsWindow, now: &ZonedDateTime) -> SummaryWindowBounds {
    let now_ms = now.timestamp().as_millisecond();
    match window {
        StatsWindow::Today => {
            let today = now.date();
            let tz = now.time_zone().clone();
            let start_ms = today
                .at(0, 0, 0, 0)
                .to_zoned_datetime(tz.clone())
                .map_or(now_ms, |z| z.timestamp().as_millisecond());
            let next_day_ms = today
                .tomorrow()
                .and_then(|next_day| next_day.at(0, 0, 0, 0).to_zoned_datetime(tz))
                .map(|z| z.timestamp().as_millisecond())
                .ok();
            SummaryWindowBounds {
                date: Some(today.to_string()),
                start_ms: Some(start_ms),
                end_ms: next_day_ms,
                resets_at_ms: next_day_ms,
            }
        }
        StatsWindow::Days7 => SummaryWindowBounds {
            date: None,
            start_ms: Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            end_ms: None,
            resets_at_ms: None,
        },
        StatsWindow::Days30 => SummaryWindowBounds {
            date: None,
            start_ms: Some(now_ms.saturating_sub(30 * MS_PER_DAY)),
            end_ms: None,
            resets_at_ms: None,
        },
        StatsWindow::All => SummaryWindowBounds {
            date: None,
            start_ms: None,
            end_ms: None,
            resets_at_ms: None,
        },
    }
}

fn open_readonly_db(db_path: &Path) -> Result<Option<(Connection, u32)>, StatsDbError> {
    if !db_path.exists() {
        return Ok(None);
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;

    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 {
        return Ok(None);
    }
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StatsDbError::UnsupportedSchemaVersion {
            version,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }

    Ok(Some((conn, version)))
}

fn empty_stats_summary(
    window: StatsWindow,
    date: Option<String>,
    resets_at_ms: Option<i64>,
) -> StatsSummaryResult {
    StatsSummaryResult {
        window,
        date,
        turns: 0,
        cost_usd: Some(0.0),
        input_tokens: 0,
        output_tokens: 0,
        resets_at_ms,
    }
}

pub(crate) fn compute_cache_hit_pct(
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
) -> Option<f64> {
    let denom = input_tokens
        .saturating_add(cache_read_tokens)
        .saturating_add(cache_write_tokens);
    if denom == 0 {
        None
    } else {
        Some((u64_to_f64(cache_read_tokens) / u64_to_f64(denom)) * 100.0)
    }
}

pub(super) fn parse_ymd(ymd: &str) -> Option<i64> {
    let parsed: Date = ymd.parse().ok()?;
    let days = i64::from(parsed.since(EPOCH_DATE).ok()?.get_days());
    Some(days)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display percentages, token shares, and throughput rates tolerate f64 precision"
)]
pub(crate) fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

fn query_usage_summary(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<UsageSummary, rusqlite::Error> {
    let mut summary = conn.query_row(
        indoc! {"
            SELECT
                COUNT(DISTINCT session_id) AS sessions,
                COUNT(*) AS turns,
                COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
                COALESCE(SUM(input_tokens), 0) AS input_tokens,
                COALESCE(SUM(output_tokens), 0) AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
                COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
                SUM(cost_micros) AS cost_micros,
                COUNT(cost_micros) AS priced_turns,
                COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
                COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms,
                AVG(duration_ms) AS avg_duration_ms,
                AVG(ttft_ms) AS avg_ttft_ms
            FROM usage_events
            WHERE (?1 IS NULL OR ts_ms >= ?1)
        "},
        params![since_ms],
        |row| {
            let sessions = non_neg_u64(row.get(0)?);
            let turns = non_neg_u64(row.get(1)?);
            let error_turns = non_neg_u64(row.get(2)?);
            let input_tokens = non_neg_u64(row.get(3)?);
            let output_tokens = non_neg_u64(row.get(4)?);
            let cache_read_tokens = non_neg_u64(row.get(5)?);
            let cache_write_tokens = non_neg_u64(row.get(6)?);
            let cost_micros: Option<i64> = row.get(7)?;
            let priced_turns = non_neg_u64(row.get(8)?);
            let timed_output_tokens = non_neg_u64(row.get(9)?);
            let total_duration_ms = non_neg_u64(row.get(10)?);
            let avg_duration_ms: Option<f64> = row.get(11)?;
            let avg_ttft_ms: Option<f64> = row.get(12)?;

            Ok(UsageSummary {
                sessions,
                turns,
                error_turns,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cost_micros,
                priced_turns,
                avg_duration_ms,
                avg_ttft_ms,
                output_tps: compute_output_tps(timed_output_tokens, total_duration_ms),
                cache_hit_pct: compute_cache_hit_pct(
                    input_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                ),
                by_model: Vec::new(),
            })
        },
    )?;

    if summary.turns > 0 {
        summary.by_model =
            query_model_summaries(conn, since_ms, summary.total_tokens(), summary.turns)?;
    }

    Ok(summary)
}

fn query_model_summaries(
    conn: &Connection,
    since_ms: Option<i64>,
    total_tokens: u64,
    total_turns: u64,
) -> Result<Vec<ModelUsageSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            model,
            COUNT(*) AS turns,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            SUM(cost_micros) AS cost_micros,
            COUNT(cost_micros) AS priced_turns,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN output_tokens ELSE 0 END), 0) AS timed_output_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS total_duration_ms,
            AVG(duration_ms) AS avg_duration_ms,
            AVG(ttft_ms) AS avg_ttft_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY model
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            model ASC
    "})?;
    let rows = stmt.query_map(params![since_ms], |row| {
        let model: String = row.get(0)?;
        let turns = non_neg_u64(row.get(1)?);
        let error_turns = non_neg_u64(row.get(2)?);
        let input_tokens = non_neg_u64(row.get(3)?);
        let output_tokens = non_neg_u64(row.get(4)?);
        let cache_read_tokens = non_neg_u64(row.get(5)?);
        let cache_write_tokens = non_neg_u64(row.get(6)?);
        let cost_micros: Option<i64> = row.get(7)?;
        let priced_turns = non_neg_u64(row.get(8)?);
        let timed_output_tokens = non_neg_u64(row.get(9)?);
        let model_duration_ms = non_neg_u64(row.get(10)?);
        let avg_duration_ms: Option<f64> = row.get(11)?;
        let avg_ttft_ms: Option<f64> = row.get(12)?;

        let model_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let share_pct = if total_tokens > 0 {
            (u64_to_f64(model_tokens) / u64_to_f64(total_tokens)) * 100.0
        } else if total_turns > 0 {
            (u64_to_f64(turns) / u64_to_f64(total_turns)) * 100.0
        } else {
            0.0
        };

        Ok(ModelUsageSummary {
            model,
            turns,
            error_turns,
            share_pct,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cache_hit_pct: compute_cache_hit_pct(
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
            output_tps: compute_output_tps(timed_output_tokens, model_duration_ms),
            avg_duration_ms,
            avg_ttft_ms,
            cost_micros,
            priced_turns,
        })
    })?;

    let mut models = Vec::new();
    for row in rows {
        models.push(row?);
    }
    Ok(models)
}

fn query_daily_activity(
    conn: &Connection,
    since_ms: Option<i64>,
    now_ms: i64,
) -> Result<DailyActivityQuery, rusqlite::Error> {
    let today_str: String = conn.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime')",
        params![now_ms],
        |row| row.get(0),
    )?;

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            date(ts_ms / 1000, 'unixepoch', 'localtime') AS day,
            COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_write_tokens), 0) AS all_tokens,
            COALESCE(SUM(CASE WHEN ?1 IS NULL OR ts_ms >= ?1 THEN input_tokens + output_tokens + cache_read_tokens + cache_write_tokens ELSE 0 END), 0) AS range_tokens,
            SUM(CASE WHEN ?1 IS NULL OR ts_ms >= ?1 THEN 1 ELSE 0 END) AS range_events
        FROM usage_events
        GROUP BY day
        ORDER BY day ASC
    "})?;

    let mut tokens_by_day: HashMap<i64, u64> = HashMap::new();
    let mut active_days: Vec<i64> = Vec::new();
    let mut peak_day: Option<(String, u64)> = None;
    let rows = stmt.query_map(params![since_ms], |row| {
        let day: Option<String> = row.get(0)?;
        let all_tokens = non_neg_u64(row.get(1)?);
        let range_tokens = non_neg_u64(row.get(2)?);
        let range_events = non_neg_u64(row.get(3)?);
        Ok((day, all_tokens, range_tokens, range_events))
    })?;

    for row in rows {
        let (day_opt, all_tokens, range_tokens, range_events) = row?;
        let Some(day_str) = day_opt else {
            continue;
        };
        if range_events > 0
            && peak_day
                .as_ref()
                .is_none_or(|(_, best)| range_tokens >= *best)
        {
            peak_day = Some((day_str.clone(), range_tokens));
        }
        if let Some(epoch_day) = parse_ymd(&day_str) {
            tokens_by_day.insert(epoch_day, all_tokens);
            if all_tokens > 0 {
                active_days.push(epoch_day);
            }
        }
    }

    let Some(today_epoch) = parse_ymd(&today_str) else {
        return Ok((Vec::new(), 0, 0, peak_day));
    };
    let (current_streak, longest_streak) = compute_streaks(&active_days, today_epoch);
    let heatmap = build_heatmap(&tokens_by_day, today_epoch);

    Ok((heatmap, current_streak, longest_streak, peak_day))
}

fn query_daily_trends(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<Vec<DailyTrendPoint>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            date(ts_ms / 1000, 'unixepoch', 'localtime') AS day,
            COUNT(*) AS turns,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
            COUNT(DISTINCT session_id) AS sessions,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(reasoning_tokens), 0) AS reasoning_tokens,
            SUM(cost_micros) AS cost_micros,
            AVG(duration_ms) AS avg_duration_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY day
        ORDER BY day ASC
    "})?;

    let rows = stmt.query_map(params![since_ms], |row| {
        let day: Option<String> = row.get(0)?;
        let turns = non_neg_u64(row.get(1)?);
        let error_turns = non_neg_u64(row.get(2)?);
        let sessions = non_neg_u64(row.get(3)?);
        let input_tokens = non_neg_u64(row.get(4)?);
        let output_tokens = non_neg_u64(row.get(5)?);
        let cache_read_tokens = non_neg_u64(row.get(6)?);
        let cache_write_tokens = non_neg_u64(row.get(7)?);
        let reasoning_tokens = non_neg_u64(row.get(8)?);
        let cost_micros: Option<i64> = row.get(9)?;
        let avg_duration_ms: Option<f64> = row.get(10)?;

        Ok(day.map(|date| DailyTrendPoint {
            date,
            turns,
            error_turns,
            sessions,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cost_micros,
            cache_hit_pct: compute_cache_hit_pct(
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
            ),
            avg_duration_ms,
        }))
    })?;

    let mut points = Vec::new();
    for row in rows {
        if let Some(point) = row? {
            points.push(point);
        }
    }
    Ok(points)
}

fn query_tool_summary(
    conn: &Connection,
    since_ms: Option<i64>,
) -> Result<Vec<ToolUsageSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            tool_name,
            COUNT(*) AS calls,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_count,
            AVG(duration_ms) AS avg_duration_ms,
            MAX(duration_ms) AS max_duration_ms,
            COUNT(duration_ms) AS duration_samples,
            AVG(output_bytes) AS avg_output_bytes,
            COUNT(output_bytes) AS output_bytes_samples
        FROM tool_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY tool_name
        ORDER BY calls DESC, tool_name ASC
    "})?;

    let mut raw_rows = Vec::new();
    let mut total_calls: u64 = 0;
    let rows = stmt.query_map(params![since_ms], |row| {
        let tool_name: String = row.get(0)?;
        let calls = non_neg_u64(row.get(1)?);
        let error_count = non_neg_u64(row.get(2)?);
        let avg_duration_ms: Option<f64> = row.get(3)?;
        let max_duration_ms: Option<i64> = row.get(4)?;
        let duration_samples = non_neg_u64(row.get(5)?);
        let avg_output_bytes: Option<f64> = row.get(6)?;
        let output_bytes_samples = non_neg_u64(row.get(7)?);
        Ok((
            tool_name,
            calls,
            error_count,
            avg_duration_ms,
            max_duration_ms,
            duration_samples,
            avg_output_bytes,
            output_bytes_samples,
        ))
    })?;

    for row in rows {
        let entry = row?;
        total_calls = total_calls.saturating_add(entry.1);
        raw_rows.push(entry);
    }

    Ok(raw_rows
        .into_iter()
        .map(
            |(
                tool_name,
                calls,
                error_count,
                avg_duration_ms,
                max_duration_ms,
                duration_samples,
                avg_output_bytes,
                output_bytes_samples,
            )| {
                let share_pct = if total_calls > 0 {
                    (u64_to_f64(calls) / u64_to_f64(total_calls)) * 100.0
                } else {
                    0.0
                };
                let error_pct = if calls > 0 {
                    (u64_to_f64(error_count) / u64_to_f64(calls)) * 100.0
                } else {
                    0.0
                };
                ToolUsageSummary {
                    tool_name,
                    calls,
                    share_pct,
                    error_count,
                    error_pct,
                    avg_duration_ms,
                    max_duration_ms,
                    duration_samples,
                    avg_output_bytes,
                    output_bytes_samples,
                }
            },
        )
        .collect())
}

fn non_neg_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn compute_output_tps(output_tokens: u64, total_duration_ms: u64) -> Option<f64> {
    if total_duration_ms == 0 {
        None
    } else {
        Some(u64_to_f64(output_tokens) / (u64_to_f64(total_duration_ms) / 1000.0))
    }
}

pub(super) fn compute_streaks(sorted_active_days: &[i64], today_epoch: i64) -> (u64, u64) {
    if sorted_active_days.is_empty() {
        return (0, 0);
    }

    let mut longest: u64 = 1;
    let mut run: u64 = 1;
    for pair in sorted_active_days.windows(2) {
        if pair[1] == pair[0] + 1 {
            run = run.saturating_add(1);
            longest = longest.max(run);
        } else if pair[1] > pair[0] + 1 {
            run = 1;
        }
    }

    let active_set: HashSet<i64> = sorted_active_days.iter().copied().collect();
    let start = if active_set.contains(&today_epoch) {
        Some(today_epoch)
    } else if active_set.contains(&(today_epoch - 1)) {
        Some(today_epoch - 1)
    } else {
        None
    };

    let mut current: u64 = 0;
    if let Some(mut cursor) = start {
        while active_set.contains(&cursor) {
            current = current.saturating_add(1);
            cursor -= 1;
        }
    }

    (current, longest)
}

fn build_heatmap(tokens_by_day: &HashMap<i64, u64>, today_epoch: i64) -> Vec<DailyActivity> {
    let span = i64::try_from(HEATMAP_DAYS).expect("HEATMAP_DAYS fits in i64");
    let start_epoch = today_epoch - (span - 1);

    let raw_days: Vec<(i64, u64)> = (start_epoch..=today_epoch)
        .map(|day| (day, tokens_by_day.get(&day).copied().unwrap_or(0)))
        .collect();

    let mut non_zero: Vec<u64> = raw_days
        .iter()
        .map(|&(_, value)| value)
        .filter(|&v| v > 0)
        .collect();
    non_zero.sort_unstable();

    raw_days
        .into_iter()
        .map(|(epoch_day, value)| DailyActivity {
            date: format_days_to_ymd(epoch_day),
            value,
            level: quantize_intensity(value, &non_zero),
        })
        .collect()
}

pub(super) fn format_days_to_ymd(days: i64) -> String {
    let resolved = Span::new()
        .try_days(days)
        .ok()
        .and_then(|span| EPOCH_DATE.checked_add(span).ok())
        .unwrap_or(EPOCH_DATE);
    resolved.to_string()
}

pub(super) fn quantize_intensity(value: u64, sorted_non_zero: &[u64]) -> u8 {
    if value == 0 || sorted_non_zero.is_empty() {
        return 0;
    }

    if sorted_non_zero.len() >= 4 {
        let last = sorted_non_zero.len() - 1;
        let p25 = sorted_non_zero[last / 4];
        let p50 = sorted_non_zero[last / 2];
        let p75 = sorted_non_zero[(last * 3) / 4];
        if value <= p25 {
            1
        } else if value <= p50 {
            2
        } else if value <= p75 {
            3
        } else {
            4
        }
    } else {
        let max_val = sorted_non_zero[sorted_non_zero.len() - 1];
        let ratio = u64_to_f64(value) / u64_to_f64(max_val);
        if ratio <= 0.25 {
            1
        } else if ratio <= 0.50 {
            2
        } else if ratio <= 0.75 {
            3
        } else {
            4
        }
    }
}
