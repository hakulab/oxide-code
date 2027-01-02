use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use ox_jsonrpc::{Request, Response, read_line, write_message};
use ox_protocol::plugin::{
    HookEvent, HookInput, HookUsage, METHOD_STATS_SUMMARY, PluginCommandOutput,
    PluginCommandOutputMode, PluginManifest, SessionContextSnapshot, StatsSummaryResult,
    StatsWindow,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, duplex};

use super::{
    ParsedStatsCommand, ServerClock, derive_project_root, parse_command_args, serve,
    serve_with_launcher, serve_with_launcher_and_clock,
};
use crate::db::{MS_PER_DAY, StatsRange, StatsStore, ToolEvent, UsageEvent, now_millis};
use crate::export::ReportFormat;
use crate::open::{OsReportLauncher, ReportLauncher, file_uri_from_path};
use crate::test_support::{AttributionRow, read_attribution_rows};
use crate::view::StatsSort;

#[test]
fn parse_command_args_handles_view_report_flags_and_errors() {
    let valid_cases = [
        (
            "",
            ParsedStatsCommand::View {
                range: StatsRange::Month,
                plain: false,
                sort: None,
            },
        ),
        (
            "--plain",
            ParsedStatsCommand::View {
                range: StatsRange::Month,
                plain: true,
                sort: None,
            },
        ),
        (
            "7d --plain",
            ParsedStatsCommand::View {
                range: StatsRange::Week,
                plain: true,
                sort: None,
            },
        ),
        (
            "--plain all",
            ParsedStatsCommand::View {
                range: StatsRange::All,
                plain: true,
                sort: None,
            },
        ),
        (
            "report",
            ParsedStatsCommand::Report {
                range: StatsRange::Month,
                format: ReportFormat::Html,
                open: false,
            },
        ),
        (
            "REPORT 7d",
            ParsedStatsCommand::Report {
                range: StatsRange::Week,
                format: ReportFormat::Html,
                open: false,
            },
        ),
        (
            "report --open",
            ParsedStatsCommand::Report {
                range: StatsRange::Month,
                format: ReportFormat::Html,
                open: true,
            },
        ),
        (
            "report 24h --open",
            ParsedStatsCommand::Report {
                range: StatsRange::Day,
                format: ReportFormat::Html,
                open: true,
            },
        ),
        (
            "report --open all",
            ParsedStatsCommand::Report {
                range: StatsRange::All,
                format: ReportFormat::Html,
                open: true,
            },
        ),
    ];

    for (raw, expected) in valid_cases {
        assert_eq!(parse_command_args(raw), Ok(expected), "raw `{raw}`");
    }

    for (raw, expected_substr) in [
        ("7d 30d", "unexpected extra argument"),
        ("century", "invalid range"),
        ("--open", "--open is only supported with /stats report"),
        ("7d --open", "--open is only supported with /stats report"),
        ("7d report", "report must be the first argument"),
        (
            "report --plain",
            "--plain is not supported with /stats report",
        ),
        ("report 7d 30d", "unexpected extra argument"),
        ("report century", "invalid range"),
    ] {
        let err = parse_command_args(raw).expect_err(&format!("raw `{raw}` should fail"));
        assert!(
            err.contains(expected_substr),
            "raw `{raw}` expected `{expected_substr}` in `{err}`"
        );
    }
}

#[test]
fn parse_command_args_handles_sort_flag_and_errors() {
    for (raw, expected) in [
        (
            "30d --sort cost",
            ParsedStatsCommand::View {
                range: StatsRange::Month,
                plain: false,
                sort: Some(StatsSort::Cost),
            },
        ),
        (
            "--sort=errors 7d",
            ParsedStatsCommand::View {
                range: StatsRange::Week,
                plain: false,
                sort: Some(StatsSort::Errors),
            },
        ),
    ] {
        assert_eq!(parse_command_args(raw), Ok(expected), "raw `{raw}`");
    }

    for (raw, expected_substr) in [
        (
            "report --sort cost",
            "--sort is not supported with /stats report",
        ),
        ("--sort", "--sort requires a column key"),
        ("--sort bogus", "invalid --sort value"),
        (
            "--sort cost --sort turns",
            "--sort may only be specified once",
        ),
    ] {
        let err = parse_command_args(raw).expect_err(&format!("raw `{raw}` should fail"));
        assert!(
            err.contains(expected_substr),
            "raw `{raw}` expected `{expected_substr}` in `{err}`"
        );
    }
}

#[test]
fn parse_command_args_handles_report_format_flags_and_errors() {
    let valid_cases = [
        (
            "report 2026-04 --format json",
            ParsedStatsCommand::Report {
                range: StatsRange::CalendarMonth {
                    year: 2026,
                    month: 4,
                },
                format: ReportFormat::Json,
                open: false,
            },
        ),
        (
            "report 2026 --format=md",
            ParsedStatsCommand::Report {
                range: StatsRange::CalendarYear { year: 2026 },
                format: ReportFormat::Markdown,
                open: false,
            },
        ),
        (
            "report --format MARKDOWN 7d",
            ParsedStatsCommand::Report {
                range: StatsRange::Week,
                format: ReportFormat::Markdown,
                open: false,
            },
        ),
        (
            "report --FORMAT=HTML --open 30d",
            ParsedStatsCommand::Report {
                range: StatsRange::Month,
                format: ReportFormat::Html,
                open: true,
            },
        ),
    ];

    for (raw, expected) in valid_cases {
        assert_eq!(parse_command_args(raw), Ok(expected), "raw `{raw}`");
    }

    for (raw, expected_substr) in [
        (
            "--format json",
            "--format is only supported with /stats report",
        ),
        (
            "7d --format=md",
            "--format is only supported with /stats report",
        ),
        (
            "report --format json --open",
            "--open is only supported with HTML reports",
        ),
        (
            "report --format=md --open",
            "--open is only supported with HTML reports",
        ),
        ("report --format", "--format requires a value"),
        ("report --format csv", "invalid report format"),
        (
            "report --format html --format json",
            "--format may only be specified once",
        ),
    ] {
        let err = parse_command_args(raw).expect_err(&format!("raw `{raw}` should fail"));
        assert!(
            err.contains(expected_substr),
            "raw `{raw}` expected `{expected_substr}` in `{err}`"
        );
    }
}

#[test]
fn parse_command_args_handles_quarter_and_calendar_ranges() {
    let valid_cases = [
        (
            "90d",
            ParsedStatsCommand::View {
                range: StatsRange::Quarter,
                plain: false,
                sort: None,
            },
        ),
        (
            "quarter --plain",
            ParsedStatsCommand::View {
                range: StatsRange::Quarter,
                plain: true,
                sort: None,
            },
        ),
        (
            "2026-03",
            ParsedStatsCommand::View {
                range: StatsRange::CalendarMonth {
                    year: 2026,
                    month: 3,
                },
                plain: false,
                sort: None,
            },
        ),
        (
            "2026",
            ParsedStatsCommand::View {
                range: StatsRange::CalendarYear { year: 2026 },
                plain: false,
                sort: None,
            },
        ),
        (
            "report 2026-01-01..2026-01-31 --open",
            ParsedStatsCommand::Report {
                range: StatsRange::Custom {
                    start: jiff::civil::date(2026, 1, 1),
                    end: jiff::civil::date(2026, 1, 31),
                },
                format: ReportFormat::Html,
                open: true,
            },
        ),
    ];

    for (raw, expected) in valid_cases {
        assert_eq!(parse_command_args(raw), Ok(expected), "raw `{raw}`");
    }

    for (raw, expected_substr) in [
        ("2026-02-30", "invalid"),
        ("2026-03-10..2026-03-01", "must be on or before"),
    ] {
        let err = parse_command_args(raw).expect_err(&format!("raw `{raw}` should fail"));
        assert!(
            err.contains(expected_substr),
            "raw `{raw}` expected `{expected_substr}` in `{err}`"
        );
    }
}

#[tokio::test]
async fn serve_initialize_returns_manifest_and_command_list() {
    let (_dir, db_path) = seed_state_store();
    let mut client = StatsTestClient::spawn();

    let init_resp = client.initialize(&db_path).await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("initialize should succeed"))
            .expect("manifest should deserialize");
    assert_eq!(manifest.name, "ox-plugin-stats");
    assert_eq!(
        manifest.protocol_version,
        Some(ox_protocol::plugin::PROTOCOL_VERSION)
    );
    assert_eq!(manifest.commands.len(), 1);
    assert_eq!(manifest.commands[0].name, "stats");
    assert_eq!(manifest.hooks.len(), 2);
    assert_eq!(manifest.hooks[0].event, HookEvent::TurnEnd);
    assert_eq!(manifest.hooks[1].event, HookEvent::PostToolUse);
    assert_eq!(manifest.hints.len(), 1);
    assert_eq!(manifest.hints[0].id, "stats_command");
    assert!(manifest.hints[0].text.chars().count() <= 120);

    let list_resp = client.rpc(2, "command/list", json!({})).await;
    let list_val = list_resp.result.expect("command/list should succeed");
    assert_eq!(list_val["commands"][0]["name"], Value::from("stats"));

    client.shutdown(3).await;
}

#[tokio::test]
async fn serve_initialize_accepts_null_params() {
    let mut client = StatsTestClient::spawn();

    let resp = client.rpc(1, "initialize", Value::Null).await;
    let manifest: PluginManifest =
        serde_json::from_value(resp.result.expect("null initialize should succeed"))
            .expect("manifest should deserialize");
    assert_eq!(manifest.name, "ox-plugin-stats");

    client.shutdown(2).await;
}

#[tokio::test]
async fn initialize_rejects_malformed_non_null_params() {
    let mut client = StatsTestClient::spawn();

    let err_resp = client
        .rpc(1, "initialize", json!({ "config": { "db_path": 123 } }))
        .await;
    assert_eq!(
        err_resp
            .error
            .expect("malformed initialize should error")
            .code,
        ox_jsonrpc::INVALID_PARAMS
    );

    let unknown_resp = client
        .rpc(
            2,
            "initialize",
            json!({ "config": { "unknown_option": true } }),
        )
        .await;
    assert_eq!(
        unknown_resp
            .error
            .expect("unknown config field should error")
            .code,
        ox_jsonrpc::INVALID_PARAMS
    );

    client.shutdown(3).await;
}

#[tokio::test]
async fn serve_command_invoke_renders_day_all_and_plain_outputs() {
    let (_dir, db_path) = seed_state_store();
    let mut client = StatsTestClient::spawn();

    let init_resp = client.initialize(&db_path).await;
    assert!(init_resp.error.is_none());

    let day_resp = client
        .rpc(
            2,
            "command/invoke",
            json!({ "name": "stats", "args": "day", "context": {} }),
        )
        .await;
    let day_out: PluginCommandOutput =
        serde_json::from_value(day_resp.result.expect("day stats should succeed"))
            .expect("output should deserialize");
    assert_eq!(day_out.mode, PluginCommandOutputMode::Markdown);
    assert!(day_out.content.contains("test-model"));
    assert!(!day_out.content.contains("test-model-alt"));
    assert!(day_out.content.contains("$0.0125"));

    let day_view = day_out.view.expect("non-plain stats should include view");
    assert_eq!(day_view["title"], "Stats");
    assert_eq!(day_view["active_filter"], "24h");
    assert_eq!(day_view["tabs"].as_array().map(Vec::len), Some(7));

    let snapshot = SessionContextSnapshot {
        model: "test-model".to_owned(),
        provider: Some("test-provider".to_owned()),
        session_id: Some("s1".to_owned()),
        context_window: Some(200_000),
        latest_context_tokens: 42_000,
        auto_compact_threshold_pct: Some(85),
        system_tokens: 1_200,
        tool_schema_tokens: 2_400,
        compaction_summary_tokens: 0,
        user_tokens: 800,
        assistant_tokens: 1_500,
        tool_output_tokens: 3_000,
        reasoning_tokens: 500,
        attachment_tokens: 0,
        user_turns: 3,
        assistant_messages: 4,
        tool_count: 10,
        deferred_tools_loaded: 2,
        tool_result_count: 5,
        largest_tool_output: Some(("read".to_owned(), 1_400)),
        ..SessionContextSnapshot::default()
    };

    let all_resp = client
        .rpc(
            3,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "all",
                "context": { "session_context": snapshot }
            }),
        )
        .await;
    let all_out: PluginCommandOutput =
        serde_json::from_value(all_resp.result.expect("all stats should succeed"))
            .expect("output should deserialize");
    assert!(all_out.content.contains("test-model"));
    assert!(all_out.content.contains("test-model-alt"));
    assert!(all_out.content.contains("$0.0625"));

    let all_view = all_out.view.expect("view should be populated");
    assert_eq!(all_view["active_filter"], "all");
    let tabs = all_view["tabs"].as_array().expect("tabs array");
    assert_eq!(tabs.len(), 7);
    assert!(
        tabs[5]["lines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty())
    );
    assert!(
        tabs[6]["lines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty())
    );

    let plain_resp = client
        .rpc(
            4,
            "command/invoke",
            json!({ "name": "stats", "args": "7d --plain", "context": {} }),
        )
        .await;
    let plain_out: PluginCommandOutput =
        serde_json::from_value(plain_resp.result.expect("plain stats should succeed"))
            .expect("output should deserialize");
    assert_eq!(plain_out.mode, PluginCommandOutputMode::Markdown);
    assert!(plain_out.view.is_none());
    assert!(plain_out.content.contains("Last 7 Days"));
    assert!(plain_out.content.contains("test-model"));

    client.shutdown(5).await;
}

#[tokio::test]
async fn serve_command_invoke_handles_calendar_view_and_custom_report_slug() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("stats.db");
    let report_dir = dir.path().join("reports");
    let launcher = RecordingLauncher::ok();
    let mut client = StatsTestClient::spawn_with_launcher(Arc::clone(&launcher));

    let init = client
        .initialize_with_report_dir(&db_path, &report_dir)
        .await;
    assert!(init.error.is_none());

    let view_resp = client
        .rpc(
            2,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "2026-03",
                "context": {}
            }),
        )
        .await;
    assert!(view_resp.error.is_none(), "error: {:?}", view_resp.error);
    let view_out: PluginCommandOutput =
        serde_json::from_value(view_resp.result.expect("view result")).expect("parse view output");
    assert_eq!(
        view_out.description.as_deref(),
        Some("Usage summary (March 2026)")
    );
    let view = view_out.view.expect("view payload");
    assert_eq!(view["active_filter"], "2026-03");
    assert_eq!(view["filters"].as_array().expect("filters").len(), 6);
    assert_eq!(view["tabs"].as_array().expect("tabs").len(), 7);

    let report_resp = client
        .rpc(
            3,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "report 2026-01-01..2026-01-31",
                "context": {}
            }),
        )
        .await;
    assert!(
        report_resp.error.is_none(),
        "error: {:?}",
        report_resp.error
    );
    let report_out: PluginCommandOutput =
        serde_json::from_value(report_resp.result.expect("report result"))
            .expect("parse report output");
    let file_uri_line = report_out
        .content
        .lines()
        .find(|line| line.starts_with("file://"))
        .expect("report output should contain file:// URI");
    assert!(
        file_uri_line.contains("stats-report-2026-01-01_to_2026-01-31-"),
        "expected custom slug in report URI: {file_uri_line}"
    );
    assert!(
        !file_uri_line.contains(".."),
        "custom report filename must not contain `..`: {file_uri_line}"
    );

    client.shutdown(4).await;
}

#[tokio::test]
async fn serve_rejects_invalid_rpc_requests() {
    let (_dir, db_path) = seed_state_store();
    let mut client = StatsTestClient::spawn();
    let init_resp = client.initialize(&db_path).await;
    assert!(init_resp.error.is_none());

    let cases = [
        (
            "invalid_range",
            2,
            "command/invoke",
            json!({ "name": "stats", "args": "century", "context": {} }),
            ox_jsonrpc::INVALID_PARAMS,
            None,
        ),
        (
            "invalid_invoke_params",
            3,
            "command/invoke",
            json!({ "wrong": true }),
            ox_jsonrpc::INVALID_PARAMS,
            None,
        ),
        (
            "unknown_command",
            4,
            "command/invoke",
            json!({ "name": "other", "args": "", "context": {} }),
            ox_jsonrpc::INVALID_PARAMS,
            Some("unknown command"),
        ),
        (
            "invalid_stats_summary_window",
            5,
            METHOD_STATS_SUMMARY,
            json!({ "window": "90d" }),
            ox_jsonrpc::INVALID_PARAMS,
            None,
        ),
        (
            "unknown_method",
            6,
            "unknown/method",
            json!({}),
            ox_jsonrpc::METHOD_NOT_FOUND,
            None,
        ),
    ];

    for (name, id, method, params, expected_code, expected_msg) in cases {
        let resp = client.rpc(id, method, params).await;
        let err = resp
            .error
            .unwrap_or_else(|| panic!("case `{name}` should error"));
        assert_eq!(err.code, expected_code, "case `{name}`");
        if let Some(needle) = expected_msg {
            assert!(
                err.message.contains(needle),
                "case `{name}` expected `{needle}` in `{}`",
                err.message
            );
        }
    }

    client.shutdown(6).await;
}

#[tokio::test]
async fn serve_records_turn_end_and_post_tool_use_hooks_into_stats_report() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("hook-stats.db");
    let mut client = StatsTestClient::spawn();

    let init_resp = client.initialize(&db_path).await;
    assert!(init_resp.error.is_none());
    assert!(!db_path.exists(), "initialize should not eagerly create DB");

    let turn_ok = HookInput::turn_end("/tmp/workspace", 1)
        .with_session_id(Some("s-hook".to_owned()))
        .with_model("test-model")
        .with_provider(Some("test-provider".to_owned()))
        .with_usage(Some(HookUsage {
            input_tokens: 1_200,
            output_tokens: 400,
            cache_read_tokens: 300,
            cache_write_tokens: 100,
            reasoning_tokens: 50,
            cost_usd: Some(0.025),
        }))
        .with_duration_ms(1_500)
        .with_ttft_ms(Some(180))
        .with_is_error(false);
    let resp = client
        .rpc(
            2,
            "hook/invoke",
            serde_json::to_value(&turn_ok).expect("serialize TurnEnd"),
        )
        .await;
    assert!(resp.error.is_none(), "TurnEnd hook should succeed");

    let turn_err = HookInput::turn_end("/tmp/workspace", 2)
        .with_session_id(Some("s-hook".to_owned()))
        .with_model("test-model")
        .with_provider(Some("test-provider".to_owned()))
        .with_duration_ms(500)
        .with_is_error(true);
    let resp = client
        .rpc(
            3,
            "hook/invoke",
            serde_json::to_value(&turn_err).expect("serialize failed TurnEnd"),
        )
        .await;
    assert!(resp.error.is_none(), "failed TurnEnd hook should succeed");

    let tool_ok = HookInput::post_tool_use(
        "/tmp/workspace",
        "read",
        json!({ "path": "README.md" }),
        "hello world",
        false,
    )
    .with_session_id(Some("s-hook".to_owned()))
    .with_duration_ms(42);
    let resp = client
        .rpc(
            4,
            "hook/invoke",
            serde_json::to_value(&tool_ok).expect("serialize PostToolUse"),
        )
        .await;
    assert!(resp.error.is_none(), "PostToolUse hook should succeed");

    assert!(db_path.exists(), "hook writes should lazily create DB");

    let stats_resp = client
        .rpc(
            5,
            "command/invoke",
            json!({ "name": "stats", "args": "all --plain", "context": {} }),
        )
        .await;
    let stats_out: PluginCommandOutput =
        serde_json::from_value(stats_resp.result.expect("stats invoke should succeed"))
            .expect("output should deserialize");
    assert!(stats_out.content.contains("test-model"));
    assert!(stats_out.content.contains("$0.0250"));

    let report = crate::db::query_stats_report(&db_path, StatsRange::All, now_millis())
        .expect("query stats report");
    assert_eq!(report.usage.turns, 2);
    assert_eq!(report.usage.error_turns, 1);
    assert_eq!(report.usage.input_tokens, 1_200);
    assert_eq!(report.usage.output_tokens, 400);
    assert_eq!(report.usage.cost_micros, Some(25_000));
    assert_eq!(report.tools.len(), 1);
    assert_eq!(report.tools[0].tool_name, "read");
    assert_eq!(report.tools[0].calls, 1);
    assert_eq!(report.tools[0].avg_duration_ms, Some(42.0));
    assert_eq!(report.tools[0].avg_output_bytes, Some(11.0));

    client.shutdown(6).await;
}

#[tokio::test]
async fn serve_report_command_writes_html_and_honors_open_flag() {
    let (dir, db_path) = seed_state_store();
    let report_dir = dir.path().join("reports");
    let launcher = RecordingLauncher::ok();
    let mut client = StatsTestClient::spawn_with_launcher(Arc::clone(&launcher));

    let init_resp = client
        .initialize_with_report_dir(&db_path, &report_dir)
        .await;
    assert!(init_resp.error.is_none());

    let no_open_resp = client
        .rpc(
            2,
            "command/invoke",
            json!({ "name": "stats", "args": "report 7d", "context": {} }),
        )
        .await;
    let no_open_out: PluginCommandOutput =
        serde_json::from_value(no_open_resp.result.expect("report 7d should succeed"))
            .expect("output should deserialize");
    assert_eq!(no_open_out.mode, PluginCommandOutputMode::Markdown);
    assert!(no_open_out.view.is_none());
    assert_eq!(
        no_open_out.description.as_deref(),
        Some("HTML analytics report (Last 7 Days)")
    );
    assert!(no_open_out.content.contains("file://"));
    assert!(!no_open_out.content.contains('\x1b'));
    assert_eq!(launcher.opened_paths(), Vec::<PathBuf>::new());

    let open_resp = client
        .rpc(
            3,
            "command/invoke",
            json!({ "name": "stats", "args": "report all --open", "context": {} }),
        )
        .await;
    let open_out: PluginCommandOutput =
        serde_json::from_value(open_resp.result.expect("report all --open should succeed"))
            .expect("output should deserialize");
    assert_eq!(
        open_out.description.as_deref(),
        Some("HTML analytics report (All Time)")
    );
    assert!(open_out.content.contains("Opened in default browser."));

    let opened = launcher.opened_paths();
    assert_eq!(opened.len(), 1);
    assert!(opened[0].is_absolute());
    let html = fs::read_to_string(&opened[0]).expect("generated report should be readable");
    assert!(html.contains("<!DOCTYPE html>"));
    assert!(html.contains("test-model"));
    assert!(html.contains("test-model-alt"));

    client.shutdown(4).await;
}

#[tokio::test]
async fn serve_report_command_exports_json_md_and_html() {
    let (dir, db_path) = seed_april_2026_store();
    let report_dir = dir.path().join("reports");
    let launcher = RecordingLauncher::ok();
    let mut client = StatsTestClient::spawn_with_launcher(Arc::clone(&launcher));

    let init = client
        .initialize_with_report_dir(&db_path, &report_dir)
        .await;
    assert!(init.error.is_none());

    let json_resp = client
        .rpc(
            2,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "report 2026-04 --format json",
                "context": {}
            }),
        )
        .await;
    let json_out: PluginCommandOutput =
        serde_json::from_value(json_resp.result.expect("json export should succeed"))
            .expect("parse json export output");
    assert_eq!(
        json_out.description.as_deref(),
        Some("JSON analytics report (April 2026)")
    );
    let json_uri = extract_file_uri(&json_out.content);
    let json_path = find_report_with_ext(&report_dir, "json");
    assert_eq!(json_uri, file_uri_from_path(&json_path));
    assert!(json_uri.contains("stats-report-2026-04-"));
    let parsed_json: Value =
        serde_json::from_str(&fs::read_to_string(&json_path).expect("read json report"))
            .expect("valid json file");
    assert_eq!(parsed_json["schema_version"], 1);
    assert_eq!(parsed_json["range"]["id"], "2026-04");
    assert_eq!(parsed_json["range"]["kind"], "calendar_month");
    assert_eq!(parsed_json["summary"]["turns"], 2);
    assert_eq!(parsed_json["summary"]["cost_usd"], 0.05);
    assert_eq!(parsed_json["by_model"][0]["model"], "test-model");

    let md_resp = client
        .rpc(
            3,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "report 2026 --format md",
                "context": {}
            }),
        )
        .await;
    let md_out: PluginCommandOutput =
        serde_json::from_value(md_resp.result.expect("md export should succeed"))
            .expect("parse md export output");
    assert_eq!(
        md_out.description.as_deref(),
        Some("Markdown analytics report (2026)")
    );
    let md_uri = extract_file_uri(&md_out.content);
    let md_path = find_report_with_ext(&report_dir, "md");
    assert_eq!(md_uri, file_uri_from_path(&md_path));
    assert!(md_uri.contains("stats-report-2026-"));
    let md_body = fs::read_to_string(&md_path).expect("read md report");
    assert!(md_body.starts_with("# oxide-code 2026 Wrapped\n"));
    assert!(md_body.contains("`test-model`"));
    assert!(md_body.contains("- **Turns**: 2"));
    assert!(md_body.contains("$0.0500"));

    let html_resp = client
        .rpc(
            4,
            "command/invoke",
            json!({
                "name": "stats",
                "args": "report 2026-04 --format html --open",
                "context": {}
            }),
        )
        .await;
    let html_out: PluginCommandOutput =
        serde_json::from_value(html_resp.result.expect("html export should succeed"))
            .expect("parse html export output");
    assert_eq!(
        html_out.description.as_deref(),
        Some("HTML analytics report (April 2026)")
    );
    assert!(html_out.content.contains("Opened in default browser."));
    let html_uri = extract_file_uri(&html_out.content);
    let html_path = find_report_with_ext(&report_dir, "html");
    assert_eq!(html_uri, file_uri_from_path(&html_path));
    assert_eq!(launcher.opened_paths(), vec![html_path.clone()]);
    let html_body = fs::read_to_string(&html_path).expect("read html report");
    assert!(html_body.contains("oxide-code April 2026 Summary"));
    assert!(html_body.contains(">test-model</th>"));
    assert!(html_body.contains("2 turns recorded"));
    assert!(html_body.contains("$0.0500"));

    client.shutdown(5).await;
}

#[tokio::test]
async fn serve_report_command_rejects_invalid_flag_combinations() {
    let (dir, db_path) = seed_state_store();
    let report_dir = dir.path().join("reports");
    let launcher = RecordingLauncher::ok();
    let mut client = StatsTestClient::spawn_with_launcher(launcher);

    let init = client
        .initialize_with_report_dir(&db_path, &report_dir)
        .await;
    assert!(init.error.is_none());

    for (id, args) in [
        (2, "report --format json --open"),
        (3, "--format json"),
        (4, "report --plain"),
    ] {
        let err_resp = client
            .rpc(
                id,
                "command/invoke",
                json!({ "name": "stats", "args": args, "context": {} }),
            )
            .await;
        assert_eq!(
            err_resp
                .error
                .unwrap_or_else(|| panic!("args `{args}` should fail"))
                .code,
            ox_jsonrpc::INVALID_PARAMS,
            "args `{args}`"
        );
    }

    client.shutdown(5).await;
}

#[tokio::test]
async fn serve_report_command_treats_launcher_failure_as_non_fatal() {
    let (dir, db_path) = seed_state_store();
    let report_dir = dir.path().join("reports");
    let launcher = RecordingLauncher::failing("xdg-open exited with status 1");
    let mut client = StatsTestClient::spawn_with_launcher(Arc::clone(&launcher));

    let init_resp = client
        .initialize_with_report_dir(&db_path, &report_dir)
        .await;
    assert!(init_resp.error.is_none());

    let resp = client
        .rpc(
            2,
            "command/invoke",
            json!({ "name": "stats", "args": "report --open", "context": {} }),
        )
        .await;
    let out: PluginCommandOutput =
        serde_json::from_value(resp.result.expect("report --open should remain non-fatal"))
            .expect("output should deserialize");
    assert!(out.view.is_none());
    assert!(out.content.contains("file://"));
    assert!(!out.content.contains('\x1b'));
    assert!(
        out.content
            .contains("Warning: failed to open report automatically")
    );
    assert!(out.content.contains("xdg-open exited with status 1"));
    assert_eq!(launcher.opened_paths().len(), 1);

    client.shutdown(3).await;
}

#[test]
fn derive_project_root_handles_git_repo_worktree_plain_dir_missing_and_empty() {
    let dir = TempDir::new().expect("tempdir should be created");

    let repo = dir.path().join("repo");
    let repo_sub = repo.join("crates").join("ox");
    fs::create_dir_all(repo.join(".git")).expect("create .git dir");
    fs::create_dir_all(&repo_sub).expect("create repo subdir");
    let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
    assert_eq!(
        derive_project_root(&repo_sub).as_deref(),
        Some(canonical_repo.to_string_lossy().as_ref())
    );

    let worktree = dir.path().join("worktree");
    let worktree_sub = worktree.join("src").join("nested");
    fs::create_dir_all(&worktree_sub).expect("create worktree subdir");
    fs::write(
        worktree.join(".git"),
        "gitdir: /tmp/main/.git/worktrees/wt\n",
    )
    .expect("write .git worktree file");
    let canonical_wt = fs::canonicalize(&worktree).expect("canonical worktree");
    assert_eq!(
        derive_project_root(&worktree_sub).as_deref(),
        Some(canonical_wt.to_string_lossy().as_ref())
    );

    let plain = dir.path().join("plain").join("child");
    fs::create_dir_all(&plain).expect("create plain dir");
    let canonical_plain = fs::canonicalize(&plain).expect("canonical plain");
    assert_eq!(
        derive_project_root(&plain).as_deref(),
        Some(canonical_plain.to_string_lossy().as_ref())
    );

    let missing = Path::new("/nonexistent/synthetic/project/subdir");
    assert_eq!(
        derive_project_root(missing).as_deref(),
        Some("/nonexistent/synthetic/project/subdir")
    );

    assert_eq!(derive_project_root(Path::new("")), None);
}

#[tokio::test]
async fn serve_records_turn_end_attribution_and_legacy_defaults() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("attribution.db");
    let repo = dir.path().join("repo");
    let repo_sub = repo.join("packages").join("app");
    fs::create_dir_all(repo.join(".git")).expect("create .git dir");
    fs::create_dir_all(&repo_sub).expect("create repo subdir");
    let canonical_repo = fs::canonicalize(&repo)
        .expect("canonical repo")
        .to_string_lossy()
        .into_owned();

    let mut client = StatsTestClient::spawn();
    assert!(client.initialize(&db_path).await.error.is_none());

    let legacy_resp = client
        .rpc(
            2,
            "hook/invoke",
            json!({
                "event": "TurnEnd",
                "cwd": "/synthetic/legacy/dir",
                "session_id": "s-legacy",
                "model": "test-model",
                "provider": "test-provider",
                "turn": 1,
            }),
        )
        .await;
    assert!(legacy_resp.error.is_none(), "legacy TurnEnd should succeed");

    let attributed = HookInput::turn_end(&repo_sub, 2)
        .with_session_id(Some("s-subagent".to_owned()))
        .with_model("test-model")
        .with_provider(Some("test-provider".to_owned()))
        .with_is_subagent(true)
        .with_agent_profile(Some(" reviewer ".to_owned()));
    let attr_resp = client
        .rpc(
            3,
            "hook/invoke",
            serde_json::to_value(&attributed).expect("serialize attributed TurnEnd"),
        )
        .await;
    assert!(
        attr_resp.error.is_none(),
        "attributed TurnEnd should succeed"
    );

    let blank_profile = HookInput::turn_end("", 3)
        .with_session_id(Some("s-blank".to_owned()))
        .with_model("test-model")
        .with_provider(Some("test-provider".to_owned()))
        .with_is_subagent(false)
        .with_agent_profile(Some("   ".to_owned()));
    let blank_resp = client
        .rpc(
            4,
            "hook/invoke",
            serde_json::to_value(&blank_profile).expect("serialize blank-profile TurnEnd"),
        )
        .await;
    assert!(
        blank_resp.error.is_none(),
        "blank-profile TurnEnd should succeed"
    );

    client.shutdown(5).await;

    assert_eq!(
        read_attribution_rows(&db_path),
        vec![
            AttributionRow {
                session_id: Some("s-legacy".to_owned()),
                project_root: Some("/synthetic/legacy/dir".to_owned()),
                is_subagent: 0,
                agent_profile: None,
            },
            AttributionRow {
                session_id: Some("s-subagent".to_owned()),
                project_root: Some(canonical_repo),
                is_subagent: 1,
                agent_profile: Some("reviewer".to_owned()),
            },
            AttributionRow {
                session_id: Some("s-blank".to_owned()),
                project_root: None,
                is_subagent: 0,
                agent_profile: None,
            },
        ]
    );
}

#[tokio::test]
async fn serve_advertises_stats_summary_and_returns_filtered_summaries() {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("summary-rpc.db");
    let project_a = dir.path().join("repo-a");
    let project_b = dir.path().join("repo-b");
    fs::create_dir_all(project_a.join(".git")).expect("create project_a .git");
    fs::create_dir_all(project_b.join(".git")).expect("create project_b .git");
    let fixed_now: jiff::ZonedDateTime = "2026-06-15T12:00:00+00:00[UTC]"
        .parse()
        .expect("fixed timestamp should parse");
    let mut client = StatsTestClient::spawn_with_clock(fixed_now);

    let init_resp = client.initialize(&db_path).await;
    let manifest: PluginManifest =
        serde_json::from_value(init_resp.result.expect("initialize should succeed"))
            .expect("manifest should deserialize");
    assert!(manifest.capabilities.stats_summary);

    // Before any turns, stats/summary returns zeroed counts and $0.00 without creating stats.db.
    let initial = client.stats_summary(2, json!({})).await;
    assert_eq!(initial.window, StatsWindow::Today);
    assert_eq!(initial.date.as_deref(), Some("2026-06-15"));
    assert_eq!(initial.turns, 0);
    assert_eq!(initial.cost_usd, Some(0.0));
    assert_eq!(initial.input_tokens, 0);
    assert_eq!(initial.output_tokens, 0);
    assert!(initial.resets_at_ms.is_some());
    assert!(!db_path.exists());

    // Record two priced TurnEnd events across different sessions and project roots.
    for (id, cwd, session_id, input_tokens, output_tokens, cost_usd) in [
        (3, &project_a, "session-1", 1_000, 200, 0.45),
        (4, &project_b, "session-2", 500, 100, 0.25),
    ] {
        let hook_resp = client
            .rpc(
                id,
                "hook/invoke",
                json!({
                    "event": "TurnEnd",
                    "cwd": cwd,
                    "session_id": session_id,
                    "provider": "test-provider",
                    "model": "test-model",
                    "usage": {
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "cost_usd": cost_usd
                    }
                }),
            )
            .await;
        assert!(hook_resp.error.is_none());
    }

    let after = client.stats_summary(5, json!(null)).await;
    assert_eq!(after.window, StatsWindow::Today);
    assert_eq!(after.date, initial.date);
    assert_eq!(after.turns, 2);
    assert_eq!(after.input_tokens, 1_500);
    assert_eq!(after.output_tokens, 300);
    assert!((after.cost_usd.expect("cost_usd") - 0.70).abs() < 1e-6);

    let session_summary = client
        .stats_summary(6, json!({ "window": "all", "session_id": "session-1" }))
        .await;
    assert_eq!(session_summary.window, StatsWindow::All);
    assert_eq!(session_summary.date, None);
    assert_eq!(session_summary.resets_at_ms, None);
    assert_eq!(session_summary.turns, 1);
    assert_eq!(session_summary.input_tokens, 1_000);
    assert_eq!(session_summary.output_tokens, 200);
    assert!((session_summary.cost_usd.expect("cost_usd") - 0.45).abs() < 1e-6);

    let canonical_b = fs::canonicalize(&project_b)
        .unwrap_or(project_b)
        .to_string_lossy()
        .into_owned();
    let project_summary = client
        .stats_summary(7, json!({ "window": "30d", "project_root": canonical_b }))
        .await;
    assert_eq!(project_summary.window, StatsWindow::Days30);
    assert_eq!(project_summary.turns, 1);
    assert_eq!(project_summary.input_tokens, 500);
    assert_eq!(project_summary.output_tokens, 100);
    assert!((project_summary.cost_usd.expect("cost_usd") - 0.25).abs() < 1e-6);

    client.shutdown(8).await;
}

fn seed_state_store() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("stats.db");
    let store = StatsStore::open(&db_path).expect("stats store should open");
    let now = now_millis();

    store
        .record_usage(&UsageEvent {
            ts_ms: now - 1_000,
            session_id: Some("s1".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model".to_owned(),
            input_tokens: 1_000,
            output_tokens: 500,
            cache_read_tokens: 200,
            cache_write_tokens: 100,
            reasoning_tokens: 50,
            cost_micros: Some(12_500),
            duration_ms: Some(900),
            ttft_ms: Some(150),
            is_error: false,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("recent usage event should record");

    store
        .record_usage(&UsageEvent {
            ts_ms: now - 10 * MS_PER_DAY,
            session_id: Some("s0".to_owned()),
            provider: "test-provider".to_owned(),
            model: "test-model-alt".to_owned(),
            input_tokens: 3_000,
            output_tokens: 1_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: Some(50_000),
            duration_ms: Some(1_200),
            ttft_ms: Some(250),
            is_error: false,
            project_root: None,
            is_subagent: false,
            agent_profile: None,
        })
        .expect("older usage event should record");

    store
        .record_tool_event(&ToolEvent {
            ts_ms: now - 500,
            session_id: Some("s1".to_owned()),
            tool_name: "read".to_owned(),
            is_error: false,
            duration_ms: Some(15),
            output_bytes: Some(2_048),
        })
        .expect("recent tool event should record");

    (dir, db_path)
}

struct StatsTestClient {
    tx: WriteHalf<DuplexStream>,
    rx: BufReader<ReadHalf<DuplexStream>>,
    server: tokio::task::JoinHandle<Result<()>>,
}

impl StatsTestClient {
    fn spawn() -> Self {
        let (client_io, server_io) = duplex(64 * 1024);
        let (server_rx, server_tx) = tokio::io::split(server_io);
        let (client_rx, client_tx) = tokio::io::split(client_io);
        let server = tokio::spawn(async move { serve(server_rx, server_tx).await });
        Self {
            tx: client_tx,
            rx: BufReader::new(client_rx),
            server,
        }
    }

    fn spawn_with_launcher<L: ReportLauncher + 'static>(launcher: Arc<L>) -> Self {
        let (client_io, server_io) = duplex(64 * 1024);
        let (server_rx, server_tx) = tokio::io::split(server_io);
        let (client_rx, client_tx) = tokio::io::split(client_io);
        let server =
            tokio::spawn(async move { serve_with_launcher(server_rx, server_tx, launcher).await });
        Self {
            tx: client_tx,
            rx: BufReader::new(client_rx),
            server,
        }
    }

    fn spawn_with_clock(now: jiff::ZonedDateTime) -> Self {
        let (client_io, server_io) = duplex(64 * 1024);
        let (server_rx, server_tx) = tokio::io::split(server_io);
        let (client_rx, client_tx) = tokio::io::split(client_io);
        let server = tokio::spawn(async move {
            serve_with_launcher_and_clock(
                server_rx,
                server_tx,
                Arc::new(OsReportLauncher),
                ServerClock::Fixed(now),
            )
            .await
        });
        Self {
            tx: client_tx,
            rx: BufReader::new(client_rx),
            server,
        }
    }

    async fn rpc(&mut self, id: i64, method: &str, params: Value) -> Response {
        let req = Request::new(id, method, params);
        write_message(&mut self.tx, &req)
            .await
            .expect("write request should succeed");
        let line = read_line(&mut self.rx)
            .await
            .expect("read response line should succeed")
            .expect("response line should be present");
        serde_json::from_str(&line).expect("response should be valid JSON-RPC")
    }

    async fn initialize(&mut self, db_path: &Path) -> Response {
        self.rpc(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": { "db_path": db_path }
            }),
        )
        .await
    }

    async fn initialize_with_report_dir(&mut self, db_path: &Path, report_dir: &Path) -> Response {
        self.rpc(
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": { "db_path": db_path, "report_dir": report_dir }
            }),
        )
        .await
    }

    async fn stats_summary(&mut self, id: i64, params: Value) -> StatsSummaryResult {
        let resp = self.rpc(id, METHOD_STATS_SUMMARY, params).await;
        serde_json::from_value(resp.result.expect("stats/summary should succeed"))
            .expect("StatsSummaryResult should deserialize")
    }

    async fn shutdown(mut self, id: i64) {
        let resp = self.rpc(id, "shutdown", json!({})).await;
        assert!(resp.error.is_none());
        self.server
            .await
            .expect("server task should join")
            .expect("server should exit cleanly");
    }
}

struct RecordingLauncher {
    opened: Mutex<Vec<PathBuf>>,
    fail_message: Option<String>,
}

impl RecordingLauncher {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            opened: Mutex::new(Vec::new()),
            fail_message: None,
        })
    }

    fn failing(message: &str) -> Arc<Self> {
        Arc::new(Self {
            opened: Mutex::new(Vec::new()),
            fail_message: Some(message.to_owned()),
        })
    }

    fn opened_paths(&self) -> Vec<PathBuf> {
        self.opened.lock().expect("lock opened").clone()
    }
}

impl ReportLauncher for RecordingLauncher {
    fn open<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        self.opened
            .lock()
            .expect("lock opened")
            .push(path.to_path_buf());
        let result = match &self.fail_message {
            Some(msg) => Err(io::Error::other(msg.clone())),
            None => Ok(()),
        };
        Box::pin(async move { result })
    }
}

fn seed_april_2026_store() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("tempdir should be created");
    let db_path = dir.path().join("april-2026-stats.db");
    let store = StatsStore::open(&db_path).expect("stats db should open");
    // 2026-04-15T12:00:00Z falls inside 2026-04 in every UTC offset (-12..+14).
    let ts_ms = jiff::Timestamp::new(1_776_254_400, 0)
        .expect("valid timestamp")
        .as_millisecond();

    for idx in 0..2 {
        store
            .record_usage(&UsageEvent {
                ts_ms: ts_ms + idx * 60_000,
                session_id: Some("s-apr".to_owned()),
                provider: "test-provider".to_owned(),
                model: "test-model".to_owned(),
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_tokens: 2_000,
                cache_write_tokens: 100,
                reasoning_tokens: 0,
                cost_micros: Some(25_000),
                duration_ms: Some(1_200),
                ttft_ms: Some(180),
                is_error: false,
                project_root: Some("/workspace/app".to_owned()),
                is_subagent: false,
                agent_profile: None,
            })
            .expect("record april usage");
    }

    (dir, db_path)
}

fn extract_file_uri(content: &str) -> &str {
    content
        .lines()
        .find(|line| line.starts_with("file://"))
        .expect("report output should include file:// URI")
}

fn find_report_with_ext(report_dir: &Path, expected_ext: &str) -> PathBuf {
    let mut matches: Vec<PathBuf> = fs::read_dir(report_dir)
        .expect("read report_dir")
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(expected_ext))
                .then_some(path)
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one `.{expected_ext}` report in {}",
        report_dir.display()
    );
    let path = matches.pop().expect("single report path");
    fs::canonicalize(&path).unwrap_or(path)
}
