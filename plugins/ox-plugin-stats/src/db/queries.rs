//! Read-only SQLite usage and tool aggregation queries for `/stats`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use indoc::indoc;
use jiff::civil::{Date, date};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ZonedDateTime};
use ox_protocol::plugin::{StatsSummaryParams, StatsSummaryResult, StatsWindow};
use rusqlite::{Connection, OpenFlags, ToSql, params, params_from_iter};

use super::{
    ActivityRhythm, AgentProfileUsageSummary, BUSY_TIMEOUT, CURRENT_SCHEMA_VERSION, DailyActivity,
    DailyTrendPoint, HEATMAP_DAYS, HourlyActivity, MS_PER_DAY, ModelUsageSummary,
    ProjectUsageSummary, ProviderUsageSummary, StatsDbError, StatsRange, StatsReport,
    SubagentBucket, SubagentSummary, ToolUsageSummary, UsageSummary, WeekdayActivity,
};

const EPOCH_DATE: Date = date(1970, 1, 1);

type DailyActivityQuery = (Vec<DailyActivity>, u64, u64, Option<(String, u64)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueryBounds {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

impl QueryBounds {
    fn contains(self, ts_ms: i64) -> bool {
        self.start_ms.is_none_or(|start| ts_ms >= start)
            && self.end_ms.is_none_or(|end| ts_ms < end)
    }
}

struct SummaryWindowBounds {
    date: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    resets_at_ms: Option<i64>,
}

/// Queries the SQLite stats database at `db_path` for a complete [`StatsReport`] over `range`
/// using the host system timezone.
///
/// Missing or uninitialized (`user_version == 0`) database files return an empty [`StatsReport`]
/// without mutating the filesystem.
pub fn query_stats_report(
    db_path: &Path,
    range: StatsRange,
    now_ms: i64,
) -> Result<StatsReport, StatsDbError> {
    let ts = Timestamp::from_millisecond(now_ms).unwrap_or(Timestamp::UNIX_EPOCH);
    let now = ts.to_zoned_datetime(TimeZone::system());
    query_stats_report_in_tz(db_path, range, &now)
}

/// Queries the SQLite stats database at `db_path` for a complete [`StatsReport`] over `range`
/// using `now` and its timezone for local calendar boundaries and activity bucketing.
///
/// Missing or uninitialized (`user_version == 0`) database files return an empty [`StatsReport`]
/// without mutating the filesystem.
pub fn query_stats_report_in_tz(
    db_path: &Path,
    range: StatsRange,
    now: &ZonedDateTime,
) -> Result<StatsReport, StatsDbError> {
    let Some((conn, schema_version)) = open_readonly_db(db_path)? else {
        return Ok(StatsReport::default());
    };

    let bounds = resolve_query_bounds(range, now);
    let usage = query_usage_summary(&conn, bounds)?;
    let favorite_model = usage
        .by_model
        .first()
        .map(|m| (m.model.clone(), m.share_pct));
    let by_provider = if usage.turns > 0 {
        query_provider_summaries(&conn, bounds, usage.total_tokens(), usage.turns)?
    } else {
        Vec::new()
    };
    let by_project = if usage.turns > 0 {
        query_project_summaries(&conn, schema_version, bounds, &usage)?
    } else {
        Vec::new()
    };
    let subagents = if usage.turns > 0 {
        query_subagent_summary(&conn, schema_version, bounds, &usage)?
    } else {
        SubagentSummary::default()
    };
    let activity_rhythm = query_activity_rhythm(&conn, bounds, now.time_zone())?;
    let (heatmap, current_streak_days, longest_streak_days, peak_day) =
        query_daily_activity(&conn, bounds, range, now)?;
    let daily_trends = query_daily_trends(&conn, bounds, now.time_zone())?;
    let tools = query_tool_summary(&conn, bounds)?;

    Ok(StatsReport {
        usage,
        by_provider,
        by_project,
        subagents,
        activity_rhythm,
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

fn resolve_query_bounds(range: StatsRange, now: &ZonedDateTime) -> QueryBounds {
    let now_ms = now.timestamp().as_millisecond();
    let tz = now.time_zone();

    match range {
        StatsRange::Day => QueryBounds {
            start_ms: Some(now_ms.saturating_sub(MS_PER_DAY)),
            end_ms: None,
        },
        StatsRange::Week => QueryBounds {
            start_ms: Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            end_ms: None,
        },
        StatsRange::Month => QueryBounds {
            start_ms: Some(now_ms.saturating_sub(30 * MS_PER_DAY)),
            end_ms: None,
        },
        StatsRange::Quarter => QueryBounds {
            start_ms: Some(now_ms.saturating_sub(90 * MS_PER_DAY)),
            end_ms: None,
        },
        StatsRange::CalendarMonth { year, month } => {
            let start_ms = Date::new(year, month, 1)
                .ok()
                .and_then(|d| date_midnight_ms(d, tz));
            let next_month = if month == 12 {
                Date::new(year.saturating_add(1), 1, 1).ok()
            } else {
                Date::new(year, month + 1, 1).ok()
            };
            let end_ms = next_month.and_then(|d| date_midnight_ms(d, tz));
            QueryBounds { start_ms, end_ms }
        }
        StatsRange::CalendarYear { year } => {
            let start_ms = Date::new(year, 1, 1)
                .ok()
                .and_then(|d| date_midnight_ms(d, tz));
            let end_ms = Date::new(year.saturating_add(1), 1, 1)
                .ok()
                .and_then(|d| date_midnight_ms(d, tz));
            QueryBounds { start_ms, end_ms }
        }
        StatsRange::Custom { start, end } => {
            let start_ms = date_midnight_ms(start, tz);
            let end_ms = end.tomorrow().ok().and_then(|d| date_midnight_ms(d, tz));
            QueryBounds { start_ms, end_ms }
        }
        StatsRange::All => QueryBounds {
            start_ms: None,
            end_ms: None,
        },
    }
}

fn date_midnight_ms(date: Date, tz: &TimeZone) -> Option<i64> {
    date.at(0, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .ok()
        .map(|z| z.timestamp().as_millisecond())
}

fn heatmap_anchor_epoch(range: StatsRange, today: Date) -> Option<i64> {
    let today_epoch = date_to_epoch_day(today)?;
    let range_end = match range {
        StatsRange::CalendarMonth { year, month } => {
            let first = Date::new(year, month, 1).ok()?;
            Date::new(year, month, first.days_in_month()).ok()
        }
        StatsRange::CalendarYear { year } => Date::new(year, 12, 31).ok(),
        StatsRange::Custom { end, .. } => Some(end),
        StatsRange::Day
        | StatsRange::Week
        | StatsRange::Month
        | StatsRange::Quarter
        | StatsRange::All => None,
    };

    Some(match range_end.and_then(date_to_epoch_day) {
        Some(end_epoch) => today_epoch.min(end_epoch),
        None => today_epoch,
    })
}

fn date_to_epoch_day(date: Date) -> Option<i64> {
    Some(i64::from(date.since(EPOCH_DATE).ok()?.get_days()))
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

fn compute_share_pct(
    part_tokens: u64,
    total_tokens: u64,
    part_turns: u64,
    total_turns: u64,
) -> f64 {
    if total_tokens > 0 {
        (u64_to_f64(part_tokens) / u64_to_f64(total_tokens)) * 100.0
    } else if total_turns > 0 {
        (u64_to_f64(part_turns) / u64_to_f64(total_turns)) * 100.0
    } else {
        0.0
    }
}

#[cfg(test)]
pub(super) fn parse_ymd(ymd: &str) -> Option<i64> {
    let parsed: Date = ymd.parse().ok()?;
    date_to_epoch_day(parsed)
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
    bounds: QueryBounds,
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
            WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        "},
        params![bounds.start_ms, bounds.end_ms],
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
                active_duration_ms: total_duration_ms,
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
            query_model_summaries(conn, bounds, summary.total_tokens(), summary.turns)?;
    }

    Ok(summary)
}

fn query_model_summaries(
    conn: &Connection,
    bounds: QueryBounds,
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
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        GROUP BY model
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            model ASC
    "})?;
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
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
        let share_pct = compute_share_pct(model_tokens, total_tokens, turns, total_turns);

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

fn query_provider_summaries(
    conn: &Connection,
    bounds: QueryBounds,
    total_tokens: u64,
    total_turns: u64,
) -> Result<Vec<ProviderUsageSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            provider,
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
            AVG(duration_ms) AS avg_duration_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        GROUP BY provider
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            provider ASC
    "})?;
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        let provider: String = row.get(0)?;
        let turns = non_neg_u64(row.get(1)?);
        let error_turns = non_neg_u64(row.get(2)?);
        let input_tokens = non_neg_u64(row.get(3)?);
        let output_tokens = non_neg_u64(row.get(4)?);
        let cache_read_tokens = non_neg_u64(row.get(5)?);
        let cache_write_tokens = non_neg_u64(row.get(6)?);
        let cost_micros: Option<i64> = row.get(7)?;
        let priced_turns = non_neg_u64(row.get(8)?);
        let timed_output_tokens = non_neg_u64(row.get(9)?);
        let provider_duration_ms = non_neg_u64(row.get(10)?);
        let avg_duration_ms: Option<f64> = row.get(11)?;

        let provider_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let share_pct = compute_share_pct(provider_tokens, total_tokens, turns, total_turns);

        Ok(ProviderUsageSummary {
            provider,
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
            output_tps: compute_output_tps(timed_output_tokens, provider_duration_ms),
            avg_duration_ms,
            cost_micros,
            priced_turns,
        })
    })?;

    let mut providers = Vec::new();
    for row in rows {
        providers.push(row?);
    }
    Ok(providers)
}

fn query_project_summaries(
    conn: &Connection,
    schema_version: u32,
    bounds: QueryBounds,
    usage: &UsageSummary,
) -> Result<Vec<ProjectUsageSummary>, rusqlite::Error> {
    if schema_version < 2 {
        return Ok(vec![ProjectUsageSummary {
            project_root: None,
            sessions: usage.sessions,
            turns: usage.turns,
            error_turns: usage.error_turns,
            share_pct: 100.0,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_hit_pct: usage.cache_hit_pct,
            active_duration_ms: usage.active_duration_ms,
            cost_micros: usage.cost_micros,
            priced_turns: usage.priced_turns,
        }]);
    }

    let total_tokens = usage.total_tokens();
    let total_turns = usage.turns;
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            NULLIF(project_root, '') AS normalized_project_root,
            COUNT(DISTINCT session_id) AS sessions,
            COUNT(*) AS turns,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS active_duration_ms,
            SUM(cost_micros) AS cost_micros,
            COUNT(cost_micros) AS priced_turns
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        GROUP BY normalized_project_root
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            normalized_project_root IS NULL ASC,
            normalized_project_root ASC
    "})?;
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        let project_root: Option<String> = row.get(0)?;
        let sessions = non_neg_u64(row.get(1)?);
        let turns = non_neg_u64(row.get(2)?);
        let error_turns = non_neg_u64(row.get(3)?);
        let input_tokens = non_neg_u64(row.get(4)?);
        let output_tokens = non_neg_u64(row.get(5)?);
        let cache_read_tokens = non_neg_u64(row.get(6)?);
        let cache_write_tokens = non_neg_u64(row.get(7)?);
        let active_duration_ms = non_neg_u64(row.get(8)?);
        let cost_micros: Option<i64> = row.get(9)?;
        let priced_turns = non_neg_u64(row.get(10)?);

        let project_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let share_pct = compute_share_pct(project_tokens, total_tokens, turns, total_turns);

        Ok(ProjectUsageSummary {
            project_root,
            sessions,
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
            active_duration_ms,
            cost_micros,
            priced_turns,
        })
    })?;

    let mut projects = Vec::new();
    for row in rows {
        projects.push(row?);
    }
    Ok(projects)
}

fn query_subagent_summary(
    conn: &Connection,
    schema_version: u32,
    bounds: QueryBounds,
    usage: &UsageSummary,
) -> Result<SubagentSummary, rusqlite::Error> {
    if schema_version < 2 {
        return Ok(SubagentSummary {
            main: SubagentBucket {
                turns: usage.turns,
                error_turns: usage.error_turns,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                active_duration_ms: usage.active_duration_ms,
                cost_micros: usage.cost_micros,
                priced_turns: usage.priced_turns,
            },
            subagent: SubagentBucket::default(),
            by_profile: Vec::new(),
        });
    }

    let mut summary = SubagentSummary::default();
    let mut bucket_stmt = conn.prepare(indoc! {"
        SELECT
            CASE WHEN is_subagent != 0 THEN 1 ELSE 0 END AS bucket,
            COUNT(*) AS turns,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS active_duration_ms,
            SUM(cost_micros) AS cost_micros,
            COUNT(cost_micros) AS priced_turns
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        GROUP BY bucket
    "})?;
    let bucket_rows = bucket_stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        let is_subagent: i64 = row.get(0)?;
        let bucket = SubagentBucket {
            turns: non_neg_u64(row.get(1)?),
            error_turns: non_neg_u64(row.get(2)?),
            input_tokens: non_neg_u64(row.get(3)?),
            output_tokens: non_neg_u64(row.get(4)?),
            cache_read_tokens: non_neg_u64(row.get(5)?),
            cache_write_tokens: non_neg_u64(row.get(6)?),
            active_duration_ms: non_neg_u64(row.get(7)?),
            cost_micros: row.get(8)?,
            priced_turns: non_neg_u64(row.get(9)?),
        };
        Ok((is_subagent != 0, bucket))
    })?;

    for row in bucket_rows {
        let (is_subagent, bucket) = row?;
        if is_subagent {
            summary.subagent = bucket;
        } else {
            summary.main = bucket;
        }
    }

    if summary.subagent.turns == 0 {
        return Ok(summary);
    }

    summary.by_profile = query_subagent_profiles(
        conn,
        bounds,
        summary.subagent.total_tokens(),
        summary.subagent.turns,
    )?;

    Ok(summary)
}

fn query_subagent_profiles(
    conn: &Connection,
    bounds: QueryBounds,
    subagent_tokens: u64,
    subagent_turns: u64,
) -> Result<Vec<AgentProfileUsageSummary>, rusqlite::Error> {
    let mut profile_stmt = conn.prepare(indoc! {"
        SELECT
            NULLIF(agent_profile, '') AS normalized_profile,
            COUNT(*) AS turns,
            COALESCE(SUM(CASE WHEN is_error != 0 THEN 1 ELSE 0 END), 0) AS error_turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END), 0) AS active_duration_ms,
            SUM(cost_micros) AS cost_micros,
            COUNT(cost_micros) AS priced_turns
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2) AND is_subagent != 0
        GROUP BY normalized_profile
        ORDER BY
            (COALESCE(SUM(input_tokens), 0)
             + COALESCE(SUM(output_tokens), 0)
             + COALESCE(SUM(cache_read_tokens), 0)
             + COALESCE(SUM(cache_write_tokens), 0)) DESC,
            turns DESC,
            normalized_profile IS NULL ASC,
            normalized_profile ASC
    "})?;
    let profile_rows = profile_stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        let agent_profile: Option<String> = row.get(0)?;
        let turns = non_neg_u64(row.get(1)?);
        let error_turns = non_neg_u64(row.get(2)?);
        let input_tokens = non_neg_u64(row.get(3)?);
        let output_tokens = non_neg_u64(row.get(4)?);
        let cache_read_tokens = non_neg_u64(row.get(5)?);
        let cache_write_tokens = non_neg_u64(row.get(6)?);
        let active_duration_ms = non_neg_u64(row.get(7)?);
        let cost_micros: Option<i64> = row.get(8)?;
        let priced_turns = non_neg_u64(row.get(9)?);

        let profile_tokens = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let share_pct = compute_share_pct(profile_tokens, subagent_tokens, turns, subagent_turns);

        Ok(AgentProfileUsageSummary {
            agent_profile,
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
            active_duration_ms,
            cost_micros,
            priced_turns,
        })
    })?;

    let mut profiles = Vec::new();
    for row in profile_rows {
        profiles.push(row?);
    }
    Ok(profiles)
}

fn query_activity_rhythm(
    conn: &Connection,
    bounds: QueryBounds,
    tz: &TimeZone,
) -> Result<ActivityRhythm, rusqlite::Error> {
    let mut by_hour: Vec<HourlyActivity> = (0u8..24)
        .map(|hour| HourlyActivity {
            hour,
            turns: 0,
            tokens: 0,
        })
        .collect();
    let mut by_weekday: Vec<WeekdayActivity> = (0u8..7)
        .map(|weekday| WeekdayActivity {
            weekday,
            turns: 0,
            tokens: 0,
        })
        .collect();

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            ts_ms,
            input_tokens + output_tokens + cache_read_tokens + cache_write_tokens AS tokens
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
    "})?;
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        let ts_ms: i64 = row.get(0)?;
        let tokens = non_neg_u64(row.get(1)?);
        Ok((ts_ms, tokens))
    })?;

    for row in rows {
        let (ts_ms, tokens) = row?;
        let Ok(ts) = Timestamp::from_millisecond(ts_ms) else {
            continue;
        };
        let local = ts.to_zoned_datetime(tz.clone());
        let hour = usize::try_from(local.hour()).unwrap_or(0);
        let weekday = usize::try_from(local.weekday().to_monday_zero_offset()).unwrap_or(0);
        if let Some(bucket) = by_hour.get_mut(hour) {
            bucket.turns = bucket.turns.saturating_add(1);
            bucket.tokens = bucket.tokens.saturating_add(tokens);
        }
        if let Some(bucket) = by_weekday.get_mut(weekday) {
            bucket.turns = bucket.turns.saturating_add(1);
            bucket.tokens = bucket.tokens.saturating_add(tokens);
        }
    }

    let peak_hour = by_hour
        .iter()
        .filter(|entry| entry.turns > 0)
        .fold(None::<&HourlyActivity>, |best, entry| match best {
            None => Some(entry),
            Some(prev) if (entry.tokens, entry.turns) > (prev.tokens, prev.turns) => Some(entry),
            Some(prev) => Some(prev),
        })
        .map(|entry| entry.hour);

    let peak_weekday = by_weekday
        .iter()
        .filter(|entry| entry.turns > 0)
        .fold(None::<&WeekdayActivity>, |best, entry| match best {
            None => Some(entry),
            Some(prev) if (entry.tokens, entry.turns) > (prev.tokens, prev.turns) => Some(entry),
            Some(prev) => Some(prev),
        })
        .map(|entry| entry.weekday);

    Ok(ActivityRhythm {
        by_hour,
        by_weekday,
        peak_hour,
        peak_weekday,
    })
}

fn query_daily_activity(
    conn: &Connection,
    bounds: QueryBounds,
    range: StatsRange,
    now: &ZonedDateTime,
) -> Result<DailyActivityQuery, rusqlite::Error> {
    let tz = now.time_zone();
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            ts_ms,
            input_tokens + output_tokens + cache_read_tokens + cache_write_tokens AS tokens
        FROM usage_events
    "})?;

    let mut tokens_by_day: HashMap<i64, u64> = HashMap::new();
    let mut range_by_day: BTreeMap<i64, (u64, u64)> = BTreeMap::new();
    let rows = stmt.query_map([], |row| {
        let ts_ms: i64 = row.get(0)?;
        let tokens = non_neg_u64(row.get(1)?);
        Ok((ts_ms, tokens))
    })?;

    for row in rows {
        let (ts_ms, tokens) = row?;
        let Ok(ts) = Timestamp::from_millisecond(ts_ms) else {
            continue;
        };
        let local_date = ts.to_zoned_datetime(tz.clone()).date();
        let Some(epoch_day) = date_to_epoch_day(local_date) else {
            continue;
        };
        let entry = tokens_by_day.entry(epoch_day).or_insert(0);
        *entry = entry.saturating_add(tokens);

        if bounds.contains(ts_ms) {
            let (range_tokens, range_events) = range_by_day.entry(epoch_day).or_insert((0, 0));
            *range_tokens = range_tokens.saturating_add(tokens);
            *range_events = range_events.saturating_add(1);
        }
    }

    let mut peak_day: Option<(String, u64)> = None;
    for (epoch_day, (range_tokens, range_events)) in range_by_day {
        if range_events > 0
            && peak_day
                .as_ref()
                .is_none_or(|(_, best)| range_tokens >= *best)
        {
            peak_day = Some((format_days_to_ymd(epoch_day), range_tokens));
        }
    }

    let mut active_days: Vec<i64> = tokens_by_day
        .iter()
        .filter_map(|(&day, &tokens)| (tokens > 0).then_some(day))
        .collect();
    active_days.sort_unstable();

    let Some(today_epoch) = date_to_epoch_day(now.date()) else {
        return Ok((Vec::new(), 0, 0, peak_day));
    };
    let (current_streak, longest_streak) = compute_streaks(&active_days, today_epoch);
    let anchor_epoch = heatmap_anchor_epoch(range, now.date()).unwrap_or(today_epoch);
    let heatmap = build_heatmap(&tokens_by_day, anchor_epoch);

    Ok((heatmap, current_streak, longest_streak, peak_day))
}

#[derive(Default)]
struct DailyTrendAcc {
    turns: u64,
    error_turns: u64,
    sessions: HashSet<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    cost_micros: Option<i64>,
    duration_sum: i128,
    duration_count: u64,
}

impl DailyTrendAcc {
    fn into_point(self, local_date: Date) -> DailyTrendPoint {
        let avg_duration_ms = if self.duration_count > 0 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "display-only mean turn duration tolerates f64 precision"
            )]
            let sum_f64 = self.duration_sum as f64;
            Some(sum_f64 / u64_to_f64(self.duration_count))
        } else {
            None
        };
        DailyTrendPoint {
            date: local_date.to_string(),
            turns: self.turns,
            error_turns: self.error_turns,
            sessions: u64::try_from(self.sessions.len()).unwrap_or(u64::MAX),
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cost_micros: self.cost_micros,
            cache_hit_pct: compute_cache_hit_pct(
                self.input_tokens,
                self.cache_read_tokens,
                self.cache_write_tokens,
            ),
            avg_duration_ms,
        }
    }
}

fn query_daily_trends(
    conn: &Connection,
    bounds: QueryBounds,
    tz: &TimeZone,
) -> Result<Vec<DailyTrendPoint>, rusqlite::Error> {
    let mut stmt = conn.prepare(indoc! {"
        SELECT
            ts_ms,
            session_id,
            is_error,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cost_micros,
            duration_ms
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
    "})?;

    let mut by_day: BTreeMap<Date, DailyTrendAcc> = BTreeMap::new();
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)? != 0,
            non_neg_u64(row.get(3)?),
            non_neg_u64(row.get(4)?),
            non_neg_u64(row.get(5)?),
            non_neg_u64(row.get(6)?),
            non_neg_u64(row.get(7)?),
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, Option<i64>>(9)?,
        ))
    })?;

    for row in rows {
        let (
            ts_ms,
            session_id,
            is_error,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cost_micros,
            duration_ms,
        ) = row?;
        let Ok(ts) = Timestamp::from_millisecond(ts_ms) else {
            continue;
        };
        let local_date = ts.to_zoned_datetime(tz.clone()).date();
        let acc = by_day.entry(local_date).or_default();
        acc.turns = acc.turns.saturating_add(1);
        if is_error {
            acc.error_turns = acc.error_turns.saturating_add(1);
        }
        if let Some(session_id) = session_id {
            _ = acc.sessions.insert(session_id);
        }
        acc.input_tokens = acc.input_tokens.saturating_add(input_tokens);
        acc.output_tokens = acc.output_tokens.saturating_add(output_tokens);
        acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(cache_read_tokens);
        acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(cache_write_tokens);
        acc.reasoning_tokens = acc.reasoning_tokens.saturating_add(reasoning_tokens);
        if let Some(cost) = cost_micros {
            acc.cost_micros = Some(acc.cost_micros.unwrap_or(0).saturating_add(cost));
        }
        if let Some(duration) = duration_ms {
            acc.duration_sum += i128::from(duration);
            acc.duration_count = acc.duration_count.saturating_add(1);
        }
    }

    Ok(by_day
        .into_iter()
        .map(|(local_date, acc)| acc.into_point(local_date))
        .collect())
}

fn query_tool_summary(
    conn: &Connection,
    bounds: QueryBounds,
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
        WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
        GROUP BY tool_name
        ORDER BY calls DESC, tool_name ASC
    "})?;

    let mut raw_rows = Vec::new();
    let mut total_calls: u64 = 0;
    let rows = stmt.query_map(params![bounds.start_ms, bounds.end_ms], |row| {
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

fn build_heatmap(tokens_by_day: &HashMap<i64, u64>, end_epoch: i64) -> Vec<DailyActivity> {
    let span = i64::try_from(HEATMAP_DAYS).expect("HEATMAP_DAYS fits in i64");
    let start_epoch = end_epoch - (span - 1);

    let raw_days: Vec<(i64, u64)> = (start_epoch..=end_epoch)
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
