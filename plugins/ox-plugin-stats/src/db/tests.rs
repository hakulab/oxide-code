use std::path::Path;

use indoc::indoc;
use ox_protocol::plugin::{StatsSummaryParams, StatsWindow};
use tempfile::TempDir;

use super::queries::{compute_streaks, format_days_to_ymd, parse_ymd, quantize_intensity};
use super::{
    CURRENT_SCHEMA_VERSION, CostCoverage, HEATMAP_DAYS, MS_PER_DAY, StatsDbError, StatsRange,
    StatsReport, StatsStore, ToolEvent, UsageEvent, query_stats_report, query_stats_report_in_tz,
    query_stats_summary, resolve_db_path,
};
use crate::test_support::{AttributionRow, read_attribution_rows};

#[test]
fn parse_range_accepts_supported_tokens_and_rejects_unknown() {
    let valid_cases = [
        ("", StatsRange::Month),
        ("30d", StatsRange::Month),
        ("month", StatsRange::Month),
        ("7d", StatsRange::Week),
        (" week ", StatsRange::Week),
        ("90d", StatsRange::Quarter),
        ("quarter", StatsRange::Quarter),
        ("all", StatsRange::All),
        ("DAY", StatsRange::Day),
        ("today", StatsRange::Day),
        ("1d", StatsRange::Day),
        ("24h", StatsRange::Day),
        ("2026", StatsRange::CalendarYear { year: 2026 }),
        ("1970", StatsRange::CalendarYear { year: 1970 }),
        (
            "2026-03",
            StatsRange::CalendarMonth {
                year: 2026,
                month: 3,
            },
        ),
        (
            "2025-12",
            StatsRange::CalendarMonth {
                year: 2025,
                month: 12,
            },
        ),
        (
            "2024-02-29..2024-03-01",
            StatsRange::Custom {
                start: jiff::civil::date(2024, 2, 29),
                end: jiff::civil::date(2024, 3, 1),
            },
        ),
        (
            "2026-01-15..2026-01-15",
            StatsRange::Custom {
                start: jiff::civil::date(2026, 1, 15),
                end: jiff::civil::date(2026, 1, 15),
            },
        ),
    ];

    for (raw, expected) in valid_cases {
        assert_eq!(StatsRange::parse(raw), Ok(expected), "raw `{raw}`");
    }

    for invalid in [
        "year",
        "1969",
        "1969-12",
        "9999",
        "9999-12",
        "9999-12-31..9999-12-31",
        "2026-00",
        "2026-13",
        "2026-3",
        "2026-02-30",
        "2025-02-29",
        "2026-03-10..2026-03-01",
        "1969-12-31..1970-01-01",
        "2026-01-01..bad",
        "2026-01-01..",
    ] {
        let err = StatsRange::parse(invalid)
            .expect_err(&format!("invalid range `{invalid}` must be rejected"));
        assert!(
            !err.is_empty(),
            "error message for `{invalid}` must be descriptive"
        );
    }

    let custom = StatsRange::Custom {
        start: jiff::civil::date(2026, 1, 1),
        end: jiff::civil::date(2026, 1, 31),
    };
    assert_eq!(custom.filter_id(), "2026-01-01..2026-01-31");
    assert_eq!(custom.filename_slug(), "2026-01-01_to_2026-01-31");
    assert!(custom.is_calendar_period());
    assert!(
        StatsRange::CalendarMonth {
            year: 2026,
            month: 3
        }
        .is_calendar_period()
    );
    assert!(StatsRange::CalendarYear { year: 2026 }.is_calendar_period());
    assert!(!StatsRange::Quarter.is_calendar_period());
    assert_eq!(StatsRange::Quarter.filter_id(), "90d");
    assert_eq!(StatsRange::Quarter.label(), "Last 90 Days");
}

#[test]
fn resolve_db_path_prefers_config_path_and_ignores_empty() {
    let config = Path::new("/tmp/config-stats.db");

    assert_eq!(resolve_db_path(Some(config)).as_deref(), Some(config));
    assert_eq!(resolve_db_path(Some(Path::new(""))), resolve_db_path(None));
}

#[test]
fn stats_store_fresh_open_initializes_v2_schema() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("fresh-v2.db");

    let store = StatsStore::open(&db_path).expect("open fresh v2 store");
    drop(store);

    let conn = rusqlite::Connection::open(&db_path).expect("inspect fresh sqlite");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read user_version");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    let has_index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_usage_events_project_root_ts_ms'",
            [],
            |row| row.get(0),
        )
        .expect("check project_root index");
    assert_eq!(has_index, 1);
}

#[test]
fn stats_store_upgrades_legacy_v1_schema_in_place_without_losing_rows() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("legacy-v1.db");
    let now_ms = 1_750_000_000_000_i64;
    seed_legacy_v1_db(&db_path, now_ms);

    let pre_upgrade_report = query_stats_report(&db_path, StatsRange::All, now_ms)
        .expect("read-only query_stats_report on un-migrated v1 db");
    assert_eq!(pre_upgrade_report.usage.turns, 1);
    assert_eq!(pre_upgrade_report.usage.input_tokens, 300);
    assert_eq!(pre_upgrade_report.usage.output_tokens, 150);
    assert_eq!(pre_upgrade_report.by_project.len(), 1);
    assert_eq!(pre_upgrade_report.by_project[0].project_root, None);
    assert_eq!(pre_upgrade_report.by_project[0].turns, 1);
    assert_eq!(pre_upgrade_report.subagents.main.turns, 1);
    assert_eq!(pre_upgrade_report.subagents.subagent.turns, 0);
    assert_eq!(pre_upgrade_report.subagents.by_profile, []);
    let pre_conn = rusqlite::Connection::open(&db_path).expect("inspect un-migrated v1 sqlite");
    let pre_version: u32 = pre_conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read un-migrated user_version");
    assert_eq!(pre_version, 1);
    drop(pre_conn);

    let store = StatsStore::open(&db_path).expect("upgrade legacy v1 store");
    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - 1_000,
            session_id: Some("new-session".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 700,
            output_tokens: 350,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: Some(5_000),
            duration_ms: Some(1_000),
            ttft_ms: Some(100),
            is_error: false,
            project_root: Some("/workspace/app".to_owned()),
            is_subagent: true,
            agent_profile: Some("reviewer".to_owned()),
        })
        .expect("record usage after upgrade");
    drop(store);
    _ = StatsStore::open(&db_path).expect("reopen upgraded v2 store");

    assert_eq!(
        read_attribution_rows(&db_path),
        vec![
            AttributionRow {
                session_id: Some("legacy-session".to_owned()),
                project_root: None,
                is_subagent: 0,
                agent_profile: None,
            },
            AttributionRow {
                session_id: Some("new-session".to_owned()),
                project_root: Some("/workspace/app".to_owned()),
                is_subagent: 1,
                agent_profile: Some("reviewer".to_owned()),
            },
        ]
    );
    let conn = rusqlite::Connection::open(&db_path).expect("inspect upgraded sqlite");
    let upgraded_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read upgraded user_version");
    assert_eq!(upgraded_version, CURRENT_SCHEMA_VERSION);
    let has_index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_usage_events_project_root_ts_ms'",
            [],
            |row| row.get(0),
        )
        .expect("check project_root index");
    assert_eq!(has_index, 1);

    let report = query_stats_report(&db_path, StatsRange::All, now_ms)
        .expect("read-only query_stats_report after upgrade");
    assert_eq!(report.usage.turns, 2);
    assert_eq!(report.usage.sessions, 2);
    assert_eq!(report.usage.input_tokens, 1_000);
    assert_eq!(report.usage.output_tokens, 500);
}

#[test]
fn stats_store_upgrades_partial_alpha_v1_schema_idempotently() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("partial-alpha-v1.db");
    let now_ms = 1_750_000_000_000_i64;
    seed_legacy_v1_db(&db_path, now_ms);

    let conn = rusqlite::Connection::open(&db_path).expect("open partial alpha sqlite");
    conn.execute_batch(indoc! {"
        ALTER TABLE usage_events ADD COLUMN project_root TEXT;
        UPDATE usage_events SET project_root = '/workspace/alpha' WHERE session_id = 'legacy-session';
    "})
    .expect("simulate alpha v1 partial column");
    drop(conn);

    let store = StatsStore::open(&db_path).expect("upgrade partial alpha v1 store");
    drop(store);

    let conn = rusqlite::Connection::open(&db_path).expect("inspect upgraded partial alpha sqlite");
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("read upgraded user_version");
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert_eq!(
        read_attribution_rows(&db_path),
        vec![AttributionRow {
            session_id: Some("legacy-session".to_owned()),
            project_root: Some("/workspace/alpha".to_owned()),
            is_subagent: 0,
            agent_profile: None,
        }]
    );
}

#[test]
fn stats_store_rejects_future_schema_version() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("future.db");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    conn.pragma_update(None, "user_version", 99)
        .expect("set future user_version");
    drop(conn);

    let err = StatsStore::open(&db_path).expect_err("future schema version should fail");
    assert!(matches!(
        err,
        StatsDbError::UnsupportedSchemaVersion { version: 99, .. }
    ));

    let query_err = query_stats_report(&db_path, StatsRange::All, 0)
        .expect_err("query_stats_report should reject future schema version");
    assert!(matches!(
        query_err,
        StatsDbError::UnsupportedSchemaVersion { version: 99, .. }
    ));

    let uninit_path = dir.path().join("uninitialized.db");
    let conn = rusqlite::Connection::open(&uninit_path).expect("open empty sqlite");
    drop(conn);
    let empty = query_stats_report(&uninit_path, StatsRange::All, 0)
        .expect("uninitialized db should return default report");
    assert_eq!(empty, StatsReport::default());
}

#[test]
fn query_stats_report_aggregates_usage_and_tool_events() {
    let now_ms = 1_750_000_000_000;
    let (_dir, db_path) = seed_state_store(now_ms);

    let report = query_stats_report(&db_path, StatsRange::Week, now_ms)
        .expect("report query should succeed");

    assert_eq!(report.usage.sessions, 2);
    assert_eq!(report.usage.turns, 2);
    assert_eq!(report.usage.error_turns, 1);
    assert_eq!(report.usage.input_tokens, 1_500);
    assert_eq!(report.usage.output_tokens, 1_000);
    assert_eq!(report.usage.cache_read_tokens, 3_000);
    assert_eq!(report.usage.cost_micros, Some(15_000));
    assert_eq!(report.usage.priced_turns, 1);
    assert_eq!(
        report.usage.cost_coverage(),
        CostCoverage::Partial {
            cost_micros: 15_000,
            priced_turns: 1,
            total_turns: 2,
        }
    );
    assert_eq!(report.usage.avg_duration_ms, Some(2_500.0));
    assert_eq!(report.usage.avg_ttft_ms, Some(300.0));
    assert!((report.usage.output_tps.expect("tps should be present") - 200.0).abs() < 1e-6);
    assert!(
        (report
            .usage
            .cache_hit_pct
            .expect("cache hit pct should be present")
            - (3_000.0 / 4_500.0) * 100.0)
            .abs()
            < 1e-6
    );

    assert_eq!(report.usage.by_model.len(), 2);
    assert_eq!(report.usage.by_model[0].model, "test-model");
    assert_eq!(report.usage.by_model[0].priced_turns, 1);
    assert_eq!(
        report.usage.by_model[0].cost_coverage(),
        CostCoverage::Complete(15_000)
    );
    assert_eq!(report.usage.by_model[0].error_turns, 0);
    assert_eq!(report.usage.by_model[0].avg_duration_ms, Some(2_000.0));
    assert_eq!(report.usage.by_model[0].avg_ttft_ms, Some(200.0));
    assert_eq!(report.usage.by_model[1].model, "test-model-alt");
    assert_eq!(report.usage.by_model[1].priced_turns, 0);
    assert_eq!(report.usage.by_model[1].cost_coverage(), CostCoverage::None);
    assert_eq!(report.usage.by_model[1].error_turns, 1);
    assert_eq!(report.usage.by_model[1].avg_duration_ms, Some(3_000.0));
    assert_eq!(report.usage.by_model[1].avg_ttft_ms, Some(400.0));
    assert_eq!(
        report.favorite_model.as_ref().map(|(m, _)| m.as_str()),
        Some("test-model")
    );

    assert_eq!(report.heatmap.len(), HEATMAP_DAYS);
    assert_eq!(report.daily_trends.len(), 2);
    assert!(report.daily_trends[0].date < report.daily_trends[1].date);
    assert_eq!(report.daily_trends[0].turns, 1);
    assert_eq!(report.daily_trends[0].error_turns, 1);
    assert_eq!(report.daily_trends[0].cost_micros, None);
    assert_eq!(report.daily_trends[1].turns, 1);
    assert_eq!(report.daily_trends[1].error_turns, 0);
    assert_eq!(report.daily_trends[1].reasoning_tokens, 100);
    assert_eq!(report.daily_trends[1].cost_micros, Some(15_000));
    assert!(report.current_streak_days >= 2);
    assert!(report.longest_streak_days >= 2);
    assert!(report.peak_day.is_some());

    assert_eq!(report.tools.len(), 2);
    assert_eq!(report.tools[0].tool_name, "read");
    assert_eq!(report.tools[0].calls, 2);
    assert_eq!(report.tools[0].error_count, 0);
    assert_eq!(report.tools[0].avg_duration_ms, Some(30.0));
    assert_eq!(report.tools[0].max_duration_ms, Some(40));
    assert_eq!(report.tools[0].avg_output_bytes, Some(1_536.0));
    assert_eq!(report.tools[1].tool_name, "bash");
    assert_eq!(report.tools[1].calls, 1);
    assert_eq!(report.tools[1].error_count, 1);
    assert_eq!(report.tools[1].max_duration_ms, Some(100));
    assert!((report.tools[1].error_pct - 100.0).abs() < 1e-6);
}

#[test]
fn query_stats_report_excludes_rows_without_duration_from_output_tps() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("mixed-timing.db");
    let store = StatsStore::open(&db_path).expect("stats store should open");
    let now_ms = 1_750_000_000_000;

    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - 2_000,
            session_id: Some("s1".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 100,
            output_tokens: 200,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: Some(2_000),
            ttft_ms: None,
            is_error: false,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("timed usage event should record");

    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - 1_000,
            session_id: Some("s1".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 100,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: None,
            ttft_ms: None,
            is_error: false,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("usage event without duration should record");

    let report = query_stats_report(&db_path, StatsRange::All, now_ms)
        .expect("mixed-timing report should succeed");

    assert_eq!(report.usage.output_tokens, 10_200);
    assert!((report.usage.output_tps.expect("overall tps") - 100.0).abs() < 1e-6);
    assert!((report.usage.by_model[0].output_tps.expect("model tps") - 100.0).abs() < 1e-6);
}

#[test]
fn query_stats_report_distinguishes_mixed_zero_and_all_priced_zero_turns() {
    let dir = TempDir::new().expect("tempdir should be created");
    let now_ms = 1_750_000_000_000;

    let mixed_path = dir.path().join("mixed-zero.db");
    let mixed_store = StatsStore::open(&mixed_path).expect("mixed store should open");
    for (offset, model, cost_micros) in [
        (2_000, "local-model", Some(0)),
        (1_000, "gateway-model", None),
    ] {
        mixed_store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - offset,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: model.to_owned(),
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros,
                duration_ms: Some(1_000),
                ttft_ms: None,
                is_error: false,
                project_root: None,
                is_subagent: false,
                agent_profile: None,
            })
            .expect("mixed usage event should record");
    }

    let mixed = query_stats_report(&mixed_path, StatsRange::All, now_ms)
        .expect("mixed-zero report should succeed");

    assert_eq!(mixed.usage.turns, 2);
    assert_eq!(mixed.usage.priced_turns, 1);
    assert_eq!(
        mixed.usage.cost_coverage(),
        CostCoverage::Partial {
            cost_micros: 0,
            priced_turns: 1,
            total_turns: 2,
        }
    );

    let all_zero_path = dir.path().join("all-zero.db");
    let all_zero_store = StatsStore::open(&all_zero_path).expect("all-zero store should open");
    for offset in [2_000, 1_000] {
        all_zero_store
            .record_usage(&UsageEvent {
                ts_ms: now_ms - offset,
                session_id: Some("s1".to_owned()),
                provider: "test-provider".to_owned(),
                model: "local-model".to_owned(),
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: Some(0),
                duration_ms: Some(1_000),
                ttft_ms: None,
                is_error: false,
                project_root: None,
                is_subagent: false,
                agent_profile: None,
            })
            .expect("zero-cost usage event should record");
    }

    let all_zero = query_stats_report(&all_zero_path, StatsRange::All, now_ms)
        .expect("all-zero report should succeed");

    assert_eq!(all_zero.usage.turns, 2);
    assert_eq!(all_zero.usage.priced_turns, 2);
    assert_eq!(all_zero.usage.cost_coverage(), CostCoverage::Complete(0));
    assert_eq!(
        all_zero.usage.by_model[0].cost_coverage(),
        CostCoverage::Complete(0)
    );
}

#[test]
fn query_stats_report_returns_default_when_db_missing() {
    let dir = TempDir::new().expect("tempdir should be created");
    let missing = dir.path().join("does-not-exist.db");

    let report = query_stats_report(&missing, StatsRange::Month, 1_700_000_000_000)
        .expect("missing DB should return default");
    assert_eq!(report, StatsReport::default());
}

#[test]
fn quantize_intensity_handles_sparse_and_quartile_distributions() {
    let cases: &[(&str, u64, &[u64], u8)] = &[
        ("zero", 0, &[10, 20, 30, 40], 0),
        ("q1", 10, &[10, 20, 30, 40], 1),
        ("q2", 20, &[10, 20, 30, 40], 2),
        ("q3", 30, &[10, 20, 30, 40], 3),
        ("q4", 40, &[10, 20, 30, 40], 4),
        ("sparse_low", 25, &[25, 100], 1),
        ("sparse_high", 100, &[25, 100], 4),
    ];

    for &(name, value, dist, expected) in cases {
        assert_eq!(quantize_intensity(value, dist), expected, "case `{name}`");
    }
}

#[test]
fn streaks_count_consecutive_days_and_allow_yesterday_anchor() {
    let today = parse_ymd("2026-06-10").expect("date should parse");
    let yesterday_anchored = [
        today - 10,
        today - 9,
        today - 8,
        today - 7,
        today - 2,
        today - 1,
    ];
    let broken = [today - 5, today - 4];

    let cases: &[(&str, &[i64], (u64, u64))] = &[
        ("yesterday_anchored", &yesterday_anchored, (2, 4)),
        ("broken", &broken, (0, 2)),
        ("empty", &[], (0, 0)),
    ];

    for &(name, days, expected) in cases {
        assert_eq!(compute_streaks(days, today), expected, "case `{name}`");
    }
}

#[test]
fn zero_token_days_are_excluded_from_streaks() {
    let now_ms = 1_767_225_600_000_i64;
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("stats.db");
    let store = StatsStore::open(&db_path).expect("open store");

    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - 1_000,
            session_id: Some("s1".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: Some(100),
            ttft_ms: None,
            is_error: true,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("record zero-token event");

    let report = query_stats_report(&db_path, StatsRange::Month, now_ms).expect("query report");
    assert_eq!(report.current_streak_days, 0);
    assert_eq!(report.longest_streak_days, 0);
    assert!(report.heatmap.iter().all(|d| d.value == 0));
}

#[test]
fn civil_date_roundtrip_handles_leap_years_and_boundaries() {
    for date in [
        "1970-01-01",
        "2024-02-29",
        "2024-03-01",
        "2025-12-31",
        "2026-01-01",
    ] {
        let days = parse_ymd(date).expect("valid date should parse");
        assert_eq!(format_days_to_ymd(days), date);
    }
    for invalid in [
        "not-a-date",
        "2026-02-31",
        "2025-02-29",
        "2026-04-31",
        "2026-13-01",
    ] {
        assert!(
            parse_ymd(invalid).is_none(),
            "impossible date `{invalid}` must be rejected"
        );
    }
}

#[test]
fn query_stats_summary_handles_missing_uninitialized_and_zero_turns_without_creating_db() {
    let dir = TempDir::new().expect("tempdir should be created");
    let missing_path = dir.path().join("missing.db");
    let tz = jiff::tz::TimeZone::UTC;
    let now = jiff::civil::date(2026, 4, 12)
        .at(15, 30, 0, 0)
        .to_zoned_datetime(tz.clone())
        .expect("zoned now");
    let expected_next_ms = jiff::civil::date(2026, 4, 13)
        .at(0, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("next midnight")
        .timestamp()
        .as_millisecond();

    let today_params = StatsSummaryParams::default();
    let missing = query_stats_summary(&missing_path, &today_params, &now).expect("query missing");
    assert_eq!(missing.window, StatsWindow::Today);
    assert_eq!(missing.date.as_deref(), Some("2026-04-12"));
    assert_eq!(missing.turns, 0);
    assert_eq!(missing.cost_usd, Some(0.0));
    assert_eq!(missing.input_tokens, 0);
    assert_eq!(missing.output_tokens, 0);
    assert_eq!(missing.resets_at_ms, Some(expected_next_ms));
    assert!(
        !missing_path.exists(),
        "query_stats_summary must not create missing stats.db"
    );

    let week_params = StatsSummaryParams {
        window: StatsWindow::Days7,
        ..StatsSummaryParams::default()
    };
    let missing_week =
        query_stats_summary(&missing_path, &week_params, &now).expect("query missing 7d");
    assert_eq!(missing_week.window, StatsWindow::Days7);
    assert_eq!(missing_week.date, None);
    assert_eq!(missing_week.turns, 0);
    assert_eq!(missing_week.cost_usd, Some(0.0));
    assert_eq!(missing_week.resets_at_ms, None);

    let uninit_path = dir.path().join("uninit.db");
    let _conn = rusqlite::Connection::open(&uninit_path).expect("create empty sqlite");
    let uninit = query_stats_summary(&uninit_path, &today_params, &now).expect("query uninit db");
    assert_eq!(uninit.date.as_deref(), Some("2026-04-12"));
    assert_eq!(uninit.turns, 0);
    assert_eq!(uninit.cost_usd, Some(0.0));
    assert_eq!(uninit.resets_at_ms, Some(expected_next_ms));

    let empty_path = dir.path().join("empty.db");
    let _store = StatsStore::open(&empty_path).expect("open empty store");
    let empty = query_stats_summary(&empty_path, &today_params, &now).expect("query empty store");
    assert_eq!(empty.date.as_deref(), Some("2026-04-12"));
    assert_eq!(empty.turns, 0);
    assert_eq!(empty.cost_usd, Some(0.0));
    assert_eq!(empty.resets_at_ms, Some(expected_next_ms));
}

#[test]
fn query_stats_summary_sums_only_local_day_and_handles_unpriced_and_dst_bounds() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("today.db");
    let store = StatsStore::open(&db_path).expect("open store");

    // America/New_York spring-forward day (2026-03-08 is a 23-hour local day).
    let tz = jiff::tz::TimeZone::get("America/New_York").expect("load America/New_York tz");
    let start_of_day = jiff::civil::date(2026, 3, 8)
        .at(0, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .expect("day start");
    let now = jiff::civil::date(2026, 3, 8)
        .at(14, 0, 0, 0)
        .to_zoned_datetime(tz.clone())
        .expect("midday");
    let next_day = jiff::civil::date(2026, 3, 9)
        .at(0, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("next midnight");

    let start_ms = start_of_day.timestamp().as_millisecond();
    let next_day_ms = next_day.timestamp().as_millisecond();
    assert_eq!(next_day_ms - start_ms, 23 * 3_600_000);

    let make_event = |ts_ms: i64, cost_micros: Option<i64>| UsageEvent {
        ts_ms,
        session_id: Some("s1".to_owned()),
        provider: "test-provider".to_owned(),
        model: "test-model".to_owned(),
        input_tokens: 100,
        output_tokens: 50,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        cost_micros,
        duration_ms: Some(500),
        ttft_ms: Some(100),
        is_error: false,
        project_root: None,
        is_subagent: false,
        agent_profile: None,
    };

    // Yesterday (1ms before midnight) and tomorrow (exactly midnight) must be excluded.
    _ = store
        .record_usage(&make_event(start_ms - 1, Some(9_000_000)))
        .expect("record yesterday");
    _ = store
        .record_usage(&make_event(next_day_ms, Some(7_000_000)))
        .expect("record tomorrow");

    // Unpriced turn today → cost_usd must be None when turns > 0 and SUM(cost_micros) is NULL.
    _ = store
        .record_usage(&make_event(start_ms, None))
        .expect("record unpriced today");
    let today_params = StatsSummaryParams::default();
    let unpriced =
        query_stats_summary(&db_path, &today_params, &now).expect("query unpriced today");
    assert_eq!(unpriced.window, StatsWindow::Today);
    assert_eq!(unpriced.date.as_deref(), Some("2026-03-08"));
    assert_eq!(unpriced.turns, 1);
    assert_eq!(unpriced.cost_usd, None);
    assert_eq!(unpriced.input_tokens, 100);
    assert_eq!(unpriced.output_tokens, 50);
    assert_eq!(unpriced.resets_at_ms, Some(next_day_ms));

    // Adding priced turns today sums turns, tokens, and cost accurately.
    _ = store
        .record_usage(&make_event(start_ms + 3_600_000, Some(1_250_000)))
        .expect("record priced 1");
    _ = store
        .record_usage(&make_event(next_day_ms - 1, Some(750_000)))
        .expect("record priced 2");
    let priced = query_stats_summary(&db_path, &today_params, &now).expect("query priced today");
    assert_eq!(priced.window, StatsWindow::Today);
    assert_eq!(priced.date.as_deref(), Some("2026-03-08"));
    assert_eq!(priced.turns, 3);
    assert_eq!(priced.cost_usd, Some(2.0));
    assert_eq!(priced.input_tokens, 300);
    assert_eq!(priced.output_tokens, 150);
    assert_eq!(priced.resets_at_ms, Some(next_day_ms));
}

#[test]
fn query_stats_summary_supports_trailing_and_all_windows() {
    let tz = jiff::tz::TimeZone::UTC;
    let now = jiff::civil::date(2026, 4, 20)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("zoned now");
    let (_dir, db_path) = seed_windowed_summary_store(now.timestamp().as_millisecond());

    let days7 = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::Days7,
            ..StatsSummaryParams::default()
        },
        &now,
    )
    .expect("query 7d");
    assert_eq!(days7.window, StatsWindow::Days7);
    assert_eq!(days7.date, None);
    assert_eq!(days7.resets_at_ms, None);
    assert_eq!(days7.turns, 2);
    assert_eq!(days7.input_tokens, 300);
    assert_eq!(days7.output_tokens, 120);
    assert_eq!(days7.cost_usd, Some(0.35));

    let days30 = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::Days30,
            ..StatsSummaryParams::default()
        },
        &now,
    )
    .expect("query 30d");
    assert_eq!(days30.window, StatsWindow::Days30);
    assert_eq!(days30.date, None);
    assert_eq!(days30.resets_at_ms, None);
    assert_eq!(days30.turns, 3);
    assert_eq!(days30.input_tokens, 700);
    assert_eq!(days30.output_tokens, 280);
    assert_eq!(days30.cost_usd, Some(0.85));

    let all = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            ..StatsSummaryParams::default()
        },
        &now,
    )
    .expect("query all");
    assert_eq!(all.window, StatsWindow::All);
    assert_eq!(all.date, None);
    assert_eq!(all.resets_at_ms, None);
    assert_eq!(all.turns, 4);
    assert_eq!(all.input_tokens, 1_500);
    assert_eq!(all.output_tokens, 600);
    assert_eq!(all.cost_usd, Some(1.85));
}

#[test]
fn query_stats_summary_filters_by_session_and_project_root() {
    let tz = jiff::tz::TimeZone::UTC;
    let now = jiff::civil::date(2026, 4, 20)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("zoned now");
    let (_dir, db_path) = seed_windowed_summary_store(now.timestamp().as_millisecond());

    let by_session = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            session_id: Some("s1".to_owned()),
            project_root: None,
        },
        &now,
    )
    .expect("query by session");
    assert_eq!(by_session.turns, 2);
    assert_eq!(by_session.input_tokens, 500);
    assert_eq!(by_session.output_tokens, 200);
    assert_eq!(by_session.cost_usd, Some(0.6));

    let by_project = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            session_id: None,
            project_root: Some("/repo-a".to_owned()),
        },
        &now,
    )
    .expect("query by project");
    assert_eq!(by_project.turns, 2);
    assert_eq!(by_project.input_tokens, 300);
    assert_eq!(by_project.output_tokens, 120);
    assert_eq!(by_project.cost_usd, Some(0.35));

    let by_both = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            session_id: Some("s1".to_owned()),
            project_root: Some("/repo-b".to_owned()),
        },
        &now,
    )
    .expect("query by session and project");
    assert_eq!(by_both.turns, 1);
    assert_eq!(by_both.input_tokens, 400);
    assert_eq!(by_both.output_tokens, 160);
    assert_eq!(by_both.cost_usd, Some(0.5));

    let by_project_30d = query_stats_summary(
        &db_path,
        &StatsSummaryParams {
            window: StatsWindow::Days30,
            session_id: None,
            project_root: Some("/repo-b".to_owned()),
        },
        &now,
    )
    .expect("query 30d by project");
    assert_eq!(by_project_30d.turns, 1);
    assert_eq!(by_project_30d.input_tokens, 400);
    assert_eq!(by_project_30d.output_tokens, 160);
    assert_eq!(by_project_30d.cost_usd, Some(0.5));
}

#[test]
fn query_stats_summary_handles_legacy_v1_schema() {
    let dir = TempDir::new().expect("tempdir should be created");
    let tz = jiff::tz::TimeZone::UTC;
    let now = jiff::civil::date(2026, 4, 20)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("zoned now");
    let legacy_path = dir.path().join("legacy-v1.db");
    seed_legacy_v1_db(&legacy_path, now.timestamp().as_millisecond());

    let legacy_all = query_stats_summary(
        &legacy_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            ..StatsSummaryParams::default()
        },
        &now,
    )
    .expect("query legacy v1 all");
    assert_eq!(legacy_all.turns, 1);
    assert_eq!(legacy_all.input_tokens, 300);
    assert_eq!(legacy_all.output_tokens, 150);
    assert_eq!(legacy_all.cost_usd, None);

    let legacy_project = query_stats_summary(
        &legacy_path,
        &StatsSummaryParams {
            window: StatsWindow::All,
            session_id: None,
            project_root: Some("/repo-a".to_owned()),
        },
        &now,
    )
    .expect("query legacy v1 by project");
    assert_eq!(legacy_project.turns, 0);
    assert_eq!(legacy_project.cost_usd, Some(0.0));
}

#[test]
fn query_stats_report_in_tz_enforces_exact_calendar_bounds_and_heatmap_anchor() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("calendar.db");
    let tz = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    seed_calendar_store(&db_path, &tz);

    let now = jiff::civil::date(2026, 3, 15)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("now");

    let dec_report = query_stats_report_in_tz(
        &db_path,
        StatsRange::CalendarMonth {
            year: 2025,
            month: 12,
        },
        &now,
    )
    .expect("query 2025-12");
    assert_eq!(dec_report.usage.turns, 2);
    assert_eq!(dec_report.usage.input_tokens, 350);
    assert_eq!(dec_report.usage.active_duration_ms, 4_000);
    assert_eq!(dec_report.peak_day, Some(("2025-12-31".to_owned(), 250)));
    assert_eq!(
        dec_report.heatmap.last().map(|d| d.date.as_str()),
        Some("2025-12-31")
    );
    assert_eq!(dec_report.current_streak_days, 2);
    assert!(dec_report.longest_streak_days >= 2);
    assert_eq!(dec_report.tools.len(), 1);
    assert_eq!(dec_report.tools[0].tool_name, "read");
    assert_eq!(dec_report.tools[0].calls, 1);

    let empty_report = query_stats_report_in_tz(
        &db_path,
        StatsRange::CalendarMonth {
            year: 2024,
            month: 2,
        },
        &now,
    )
    .expect("query empty 2024-02");
    assert_eq!(empty_report.usage.turns, 0);
    assert_eq!(empty_report.by_provider, []);
    assert_eq!(empty_report.by_project, []);
    assert_eq!(empty_report.activity_rhythm.by_hour.len(), 24);
    assert_eq!(empty_report.activity_rhythm.by_weekday.len(), 7);
    assert_eq!(empty_report.activity_rhythm.peak_hour, None);
    assert_eq!(empty_report.activity_rhythm.peak_weekday, None);
    assert_eq!(
        empty_report.heatmap.last().map(|d| d.date.as_str()),
        Some("2024-02-29")
    );
}

#[test]
fn query_stats_report_in_tz_handles_year_custom_quarter_and_invalid_bounds() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("calendar-extra.db");
    let tz = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    seed_calendar_store(&db_path, &tz);

    let now = jiff::civil::date(2026, 3, 15)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("now");

    let year_2025 =
        query_stats_report_in_tz(&db_path, StatsRange::CalendarYear { year: 2025 }, &now)
            .expect("query 2025");
    assert_eq!(year_2025.usage.turns, 3);
    assert_eq!(year_2025.usage.input_tokens, 10_349);
    assert_eq!(
        year_2025.heatmap.last().map(|d| d.date.as_str()),
        Some("2025-12-31")
    );

    let current_month = query_stats_report_in_tz(
        &db_path,
        StatsRange::CalendarMonth {
            year: 2026,
            month: 3,
        },
        &now,
    )
    .expect("query current month 2026-03");
    assert_eq!(current_month.usage.turns, 2);
    assert_eq!(
        current_month.heatmap.last().map(|d| d.date.as_str()),
        Some("2026-03-15")
    );

    let custom = query_stats_report_in_tz(
        &db_path,
        StatsRange::Custom {
            start: jiff::civil::date(2025, 12, 1),
            end: jiff::civil::date(2025, 12, 31),
        },
        &now,
    )
    .expect("query custom dec");
    assert_eq!(custom.usage.turns, 2);
    assert_eq!(custom.usage.input_tokens, 350);

    let quarter = query_stats_report_in_tz(&db_path, StatsRange::Quarter, &now).expect("query 90d");
    assert_eq!(quarter.usage.turns, 4);

    for invalid_range in [
        StatsRange::CalendarMonth {
            year: 9999,
            month: 12,
        },
        StatsRange::CalendarMonth {
            year: 2026,
            month: 13,
        },
        StatsRange::CalendarYear { year: 9999 },
        StatsRange::Custom {
            start: jiff::civil::date(2026, 3, 15),
            end: jiff::civil::date(2026, 3, 1),
        },
    ] {
        let empty = query_stats_report_in_tz(&db_path, invalid_range, &now)
            .expect("unrepresentable range returns empty");
        assert_eq!(
            empty.usage.turns, 0,
            "range {invalid_range:?} must be empty"
        );
    }
}

#[test]
fn query_stats_report_in_tz_aggregates_providers_projects_subagents_and_rhythm() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("breakdowns.db");
    let tz = jiff::tz::TimeZone::UTC;
    seed_breakdown_store(&db_path, &tz);

    let now = jiff::civil::date(2026, 3, 10)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz)
        .expect("now");
    let report = query_stats_report_in_tz(&db_path, StatsRange::All, &now).expect("query all");

    assert_eq!(report.usage.active_duration_ms, 5_500);
    assert_eq!(report.by_provider.len(), 2);
    assert_eq!(report.by_provider[0].provider, "provider-a");
    assert_eq!(report.by_provider[0].total_tokens(), 3_500);
    assert_eq!(report.by_provider[1].provider, "provider-b");
    assert_eq!(report.by_provider[1].total_tokens(), 1_000);

    assert_eq!(report.by_project.len(), 2);
    assert_eq!(
        report.by_project[0].project_root.as_deref(),
        Some("/workspace/repo-a")
    );
    assert_eq!(report.by_project[0].turns, 2);
    assert_eq!(report.by_project[0].sessions, 1);
    assert_eq!(report.by_project[0].active_duration_ms, 4_500);
    assert_eq!(report.by_project[1].project_root, None);
    assert_eq!(report.by_project[1].turns, 1);
    assert_eq!(report.by_project[1].total_tokens(), 400);

    let sub = &report.subagents;
    assert_eq!(sub.main.turns + sub.subagent.turns, report.usage.turns);
    assert_eq!(
        sub.main.total_tokens() + sub.subagent.total_tokens(),
        report.usage.total_tokens()
    );
    assert_eq!(
        sub.main.active_duration_ms + sub.subagent.active_duration_ms,
        report.usage.active_duration_ms
    );
    assert_eq!(sub.by_profile.len(), 2);
    assert_eq!(sub.by_profile[0].agent_profile.as_deref(), Some("reviewer"));
    assert_eq!(sub.by_profile[1].agent_profile, None);
    let profile_turns: u64 = sub.by_profile.iter().map(|p| p.turns).sum();
    let profile_tokens: u64 = sub
        .by_profile
        .iter()
        .map(super::AgentProfileUsageSummary::total_tokens)
        .sum();
    assert_eq!(profile_turns, sub.subagent.turns);
    assert_eq!(profile_tokens, sub.subagent.total_tokens());

    assert_eq!(report.activity_rhythm.by_hour.len(), 24);
    assert_eq!(report.activity_rhythm.by_weekday.len(), 7);
    assert_eq!(report.activity_rhythm.peak_hour, Some(14));
    assert_eq!(report.activity_rhythm.peak_weekday, Some(2));
    assert_eq!(report.activity_rhythm.by_hour[14].turns, 2);
    assert_eq!(report.activity_rhythm.by_hour[14].tokens, 4_100);
    assert_eq!(report.activity_rhythm.by_hour[9].turns, 1);
    assert_eq!(report.activity_rhythm.by_weekday[2].turns, 2);
    assert_eq!(report.activity_rhythm.by_weekday[3].turns, 1);
}

#[test]
fn query_stats_report_in_tz_buckets_non_utc_normalizes_empty_strings_and_breaks_rhythm_ties() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("tz-ties.db");
    let store = StatsStore::open(&db_path).expect("open store");
    let tz_plus8 = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));

    // 2026-03-04T17:30:00Z is 2026-03-05 01:30 +08:00 (Thursday, weekday index 3).
    let utc_event = jiff::civil::date(2026, 3, 4)
        .at(17, 30, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .expect("utc dt")
        .timestamp()
        .as_millisecond();
    // 2026-03-05 02:00 +08:00 (same tokens across 2 turns -> higher turns wins over 01:00).
    let tie_winner = jiff::civil::date(2026, 3, 5)
        .at(2, 0, 0, 0)
        .to_zoned_datetime(tz_plus8.clone())
        .expect("local 02:00")
        .timestamp()
        .as_millisecond();
    // 2026-03-05 03:00 +08:00 (same tokens and 2 turns -> earlier hour 02:00 wins).
    let tie_later = jiff::civil::date(2026, 3, 5)
        .at(3, 0, 0, 0)
        .to_zoned_datetime(tz_plus8.clone())
        .expect("local 03:00")
        .timestamp()
        .as_millisecond();

    let make = |ts_ms: i64, tokens: u64, root: Option<&str>, profile: Option<&str>| UsageEvent {
        ts_ms,
        session_id: Some("s1".to_owned()),
        provider: "test-provider".to_owned(),
        model: "test-model".to_owned(),
        input_tokens: tokens,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        cost_micros: None,
        duration_ms: Some(100),
        ttft_ms: None,
        is_error: false,
        project_root: root.map(str::to_owned),
        is_subagent: true,
        agent_profile: profile.map(str::to_owned),
    };

    for ev in [
        make(utc_event, 200, Some(""), Some("")),
        make(tie_winner, 100, None, None),
        make(tie_winner + 1_000, 100, Some(""), Some("")),
        make(tie_later, 100, None, None),
        make(tie_later + 1_000, 100, None, None),
    ] {
        _ = store.record_usage(&ev).expect("record");
    }

    let now = jiff::civil::date(2026, 3, 10)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(tz_plus8)
        .expect("now");
    let report = query_stats_report_in_tz(&db_path, StatsRange::All, &now).expect("query");

    assert_eq!(report.daily_trends.len(), 1);
    assert_eq!(report.daily_trends[0].date, "2026-03-05");
    assert_eq!(report.activity_rhythm.by_hour[1].tokens, 200);
    assert_eq!(report.activity_rhythm.by_hour[1].turns, 1);
    assert_eq!(report.activity_rhythm.peak_hour, Some(2));
    assert_eq!(report.activity_rhythm.peak_weekday, Some(3));

    assert_eq!(report.by_project.len(), 1);
    assert_eq!(report.by_project[0].project_root, None);
    assert_eq!(report.by_project[0].turns, 5);
    assert_eq!(report.subagents.by_profile.len(), 1);
    assert_eq!(report.subagents.by_profile[0].agent_profile, None);
    assert_eq!(report.subagents.by_profile[0].turns, 5);
}

fn seed_legacy_v1_db(db_path: &Path, now_ms: i64) {
    let conn = rusqlite::Connection::open(db_path).expect("open legacy sqlite");
    conn.execute_batch(indoc! {"
        CREATE TABLE usage_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            session_id TEXT,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0,
            reasoning_tokens INTEGER NOT NULL DEFAULT 0,
            cost_micros INTEGER,
            duration_ms INTEGER,
            ttft_ms INTEGER,
            is_error INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE tool_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms INTEGER NOT NULL,
            session_id TEXT,
            tool_name TEXT NOT NULL,
            is_error INTEGER NOT NULL DEFAULT 0,
            duration_ms INTEGER,
            output_bytes INTEGER
        );
        PRAGMA user_version = 1;
    "})
        .expect("seed legacy schema");
    conn.execute(
        indoc! {"
            INSERT INTO usage_events (
                ts_ms, session_id, provider, model, input_tokens, output_tokens, is_error
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)
        "},
        rusqlite::params![
            now_ms - 2_000,
            "legacy-session",
            "test-provider",
            "test-model",
            300,
            150
        ],
    )
    .expect("insert legacy row");
}

fn seed_state_store(now_ms: i64) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("stats.db");
    let store = StatsStore::open(&db_path).expect("stats store should open");

    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - 1_000,
            session_id: Some("s1".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 3_000,
            cache_write_tokens: 0,
            reasoning_tokens: 100,
            cost_micros: Some(15_000),
            duration_ms: Some(2_000),
            ttft_ms: Some(200),
            is_error: false,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("usage event 1 should record");

    store
        .record_usage(&UsageEvent {
            ts_ms: now_ms - MS_PER_DAY,
            session_id: Some("s2".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model-alt".to_owned(),
            input_tokens: 500,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: Some(3_000),
            ttft_ms: Some(400),
            is_error: true,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("usage event 2 should record");

    for (offset, name, is_error, duration_ms, output_bytes) in [
        (500, "read", false, 20, 1_024),
        (400, "bash", true, 100, 256),
        (300, "read", false, 40, 2_048),
    ] {
        store
            .record_tool_event(&ToolEvent {
                ts_ms: now_ms - offset,
                session_id: Some("s1".to_owned()),
                tool_name: name.to_owned(),
                is_error,
                duration_ms: Some(duration_ms),
                output_bytes: Some(output_bytes),
            })
            .expect("tool event should record");
    }

    (dir, db_path)
}

fn seed_windowed_summary_store(now_ms: i64) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("windows.db");
    let store = StatsStore::open(&db_path).expect("open store");

    for (ts_ms, session_id, project_root, input_tokens, output_tokens, cost_micros) in [
        (now_ms - 1_000, "s1", "/repo-a", 100, 40, 100_000),
        (now_ms - 3 * MS_PER_DAY, "s2", "/repo-a", 200, 80, 250_000),
        (now_ms - 15 * MS_PER_DAY, "s1", "/repo-b", 400, 160, 500_000),
        (
            now_ms - 45 * MS_PER_DAY,
            "s3",
            "/repo-b",
            800,
            320,
            1_000_000,
        ),
    ] {
        _ = store
            .record_usage(&UsageEvent {
                ts_ms,
                session_id: Some(session_id.to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens,
                output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: Some(cost_micros),
                duration_ms: Some(500),
                ttft_ms: Some(100),
                is_error: false,
                project_root: Some(project_root.to_owned()),
                is_subagent: false,
                agent_profile: None,
            })
            .expect("record windowed event");
    }

    (dir, db_path)
}

fn seed_calendar_store(db_path: &Path, tz: &jiff::tz::TimeZone) {
    let store = StatsStore::open(db_path).expect("open store");
    let ms = |y: i16, m: i8, d: i8, h: i8, min: i8, s: i8| {
        jiff::civil::date(y, m, d)
            .at(h, min, s, 0)
            .to_zoned_datetime(tz.clone())
            .expect("zoned dt")
            .timestamp()
            .as_millisecond()
    };

    let dec_start = ms(2025, 12, 1, 0, 0, 0);
    let jan_start = ms(2026, 1, 1, 0, 0, 0);
    let make = |ts_ms: i64, input_tokens: u64| UsageEvent {
        ts_ms,
        session_id: Some("s1".to_owned()),
        provider: "test-provider".to_owned(),
        model: "test-model".to_owned(),
        input_tokens,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        cost_micros: Some(1_000),
        duration_ms: Some(2_000),
        ttft_ms: Some(100),
        is_error: false,
        project_root: Some("/workspace/app".to_owned()),
        is_subagent: false,
        agent_profile: None,
    };

    for ev in [
        make(dec_start - 1, 9_999),
        make(dec_start, 100),
        make(jan_start - 1, 250),
        make(jan_start, 8_888),
        make(ms(2026, 3, 14, 10, 0, 0), 500),
        make(ms(2026, 3, 15, 10, 0, 0), 600),
    ] {
        _ = store.record_usage(&ev).expect("record usage");
    }

    for (ts_ms, tool_name) in [(dec_start, "read"), (jan_start, "bash")] {
        _ = store
            .record_tool_event(&ToolEvent {
                ts_ms,
                session_id: Some("s1".to_owned()),
                tool_name: tool_name.to_owned(),
                is_error: false,
                duration_ms: Some(20),
                output_bytes: Some(512),
            })
            .expect("record tool");
    }
}

fn seed_breakdown_store(db_path: &Path, tz: &jiff::tz::TimeZone) {
    let store = StatsStore::open(db_path).expect("open store");
    // 2026-03-04 is a Wednesday (weekday index 2).
    let wed_14 = jiff::civil::date(2026, 3, 4)
        .at(14, 30, 0, 0)
        .to_zoned_datetime(tz.clone())
        .expect("wed 14:30");
    // 2026-03-05 is a Thursday (weekday index 3).
    let thu_09 = jiff::civil::date(2026, 3, 5)
        .at(9, 15, 0, 0)
        .to_zoned_datetime(tz.clone())
        .expect("thu 09:15");

    for ev in [
        UsageEvent {
            ts_ms: wed_14.timestamp().as_millisecond(),
            session_id: Some("s1".to_owned()),
            provider: "provider-a".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 2_000,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: Some(10_000),
            duration_ms: Some(3_000),
            ttft_ms: Some(200),
            is_error: false,
            project_root: Some("/workspace/repo-a".to_owned()),
            is_subagent: false,
            agent_profile: None,
        },
        UsageEvent {
            ts_ms: wed_14.timestamp().as_millisecond() + 1_000,
            session_id: Some("s1".to_owned()),
            provider: "provider-b".to_owned(),
            model: "test-model-alt".to_owned(),
            input_tokens: 400,
            output_tokens: 200,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: Some(4_000),
            duration_ms: Some(1_500),
            ttft_ms: None,
            is_error: false,
            project_root: Some("/workspace/repo-a".to_owned()),
            is_subagent: true,
            agent_profile: Some("reviewer".to_owned()),
        },
        UsageEvent {
            ts_ms: thu_09.timestamp().as_millisecond(),
            session_id: Some("s2".to_owned()),
            provider: "provider-b".to_owned(),
            model: "test-model-alt".to_owned(),
            input_tokens: 300,
            output_tokens: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: None,
            duration_ms: Some(1_000),
            ttft_ms: None,
            is_error: true,
            project_root: None,
            is_subagent: true,
            agent_profile: None,
        },
    ] {
        _ = store.record_usage(&ev).expect("record usage");
    }
}
