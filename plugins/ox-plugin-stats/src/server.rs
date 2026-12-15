//! NDJSON-RPC 2.0 server loop and request dispatch for `/stats`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use ox_jsonrpc::{DispatchAction, Response, RpcError, parse_optional_params, serve_ndjson};
use ox_protocol::plugin::{
    CommandListResult, HookErrorPolicy, HookEvent, HookInput, PROTOCOL_VERSION, PluginCapabilities,
    PluginCommand, PluginCommandArg, PluginCommandOutput, PluginCommandOutputMode, PluginHint,
    PluginHookSubscription, PluginManifest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::db::{
    StatsRange, StatsStore, ToolEvent, UsageEvent, now_millis, query_stats_report, resolve_db_path,
};
use crate::report::format_usage_markdown;
use crate::view::{RenderContext, SessionContextSnapshot, build_stats_view};

const PLUGIN_NAME: &str = "ox-plugin-stats";

#[derive(Debug, Default, Deserialize)]
struct PluginConfig {
    db_path: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    config: Option<PluginConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct CommandContext {
    session_context: Option<SessionContextSnapshot>,
    render: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct CommandInvokeParams {
    name: String,
    #[serde(default)]
    args: String,
    #[serde(default)]
    context: CommandContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedStatsArgs {
    range: StatsRange,
    plain: bool,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut config_db_path: Option<PathBuf> = None;
    let mut store: Option<StatsStore> = None;

    serve_ndjson(reader, writer, async move |_lines, _writer, req| {
        let id = req.id.expect("serve_ndjson filters notifications");
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
                Ok(parsed) => {
                    config_db_path = parsed.config.and_then(|cfg| cfg.db_path);
                    store = None;
                    match serialize_rpc_value(&plugin_manifest(), "plugin manifest") {
                        Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                        Err(err) => DispatchAction::Reply(Response::err(id, err)),
                    }
                }
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => {
                let result = CommandListResult {
                    commands: vec![stats_command()],
                };
                match serialize_rpc_value(&result, "command list") {
                    Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            "command/invoke" => match handle_command_invoke(params, config_db_path.as_deref()) {
                Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "hook/invoke" => {
                match handle_hook_invoke(params, config_db_path.as_deref(), &mut store) {
                    Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: Some(PROTOCOL_VERSION),
        supported_protocol_versions: Vec::new(),
        capabilities: PluginCapabilities::default(),
        tools: Vec::new(),
        commands: vec![stats_command()],
        hooks: vec![
            PluginHookSubscription {
                event: HookEvent::TurnEnd,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
            },
            PluginHookSubscription {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
            },
        ],
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: vec![PluginHint {
            id: "stats_command".to_owned(),
            text: "Run /stats [7d|30d|all] [--plain] to inspect usage, models, tools, and session context."
                .to_owned(),
            priority: 0,
        }],
        compaction: false,
        services: Vec::new(),
    }
}

fn stats_command() -> PluginCommand {
    PluginCommand {
        name: "stats".to_owned(),
        description: "Show usage analytics, model and tool breakdowns, and session context"
            .to_owned(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "range".to_owned(),
            description: Some(
                "Time window: 7d, 30d, or all (default: 30d, supports --plain)".to_owned(),
            ),
            required: false,
        }],
    }
}

fn serialize_rpc_value<T: serde::Serialize>(
    value: &T,
    label: &str,
) -> std::result::Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize {label}: {err}")))
}

fn handle_command_invoke(
    params: Value,
    config_db_path: Option<&Path>,
) -> std::result::Result<Value, RpcError> {
    let invoke: CommandInvokeParams = serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid command/invoke params: {err}")))?;

    if invoke.name != "stats" {
        return Err(RpcError::invalid_params(format!(
            "unknown command: {}",
            invoke.name
        )));
    }

    let parsed = parse_command_args(&invoke.args).map_err(RpcError::invalid_params)?;
    let db_path = resolve_db_path(config_db_path)
        .ok_or_else(|| RpcError::internal_error("could not resolve stats database path"))?;

    let report = query_stats_report(&db_path, parsed.range, now_millis()).map_err(|err| {
        RpcError::internal_error(format!(
            "failed to query stats database {}: {err}",
            db_path.display()
        ))
    })?;

    let content = format_usage_markdown(parsed.range, &report.usage);
    let description = format!("Usage summary ({})", parsed.range.label());
    let view = if parsed.plain {
        None
    } else {
        let render_ctx = RenderContext::from_value(invoke.context.render.as_ref());
        let stats_view = build_stats_view(
            parsed.range,
            &report,
            invoke.context.session_context.as_ref(),
            &render_ctx,
        );
        Some(serialize_rpc_value(&stats_view, "stats view")?)
    };

    serialize_rpc_value(
        &PluginCommandOutput {
            content,
            description: Some(description),
            mode: PluginCommandOutputMode::Markdown,
            view,
        },
        "command output",
    )
}

fn parse_command_args(raw: &str) -> std::result::Result<ParsedStatsArgs, String> {
    let mut range: Option<StatsRange> = None;
    let mut plain = false;

    for token in raw.split_whitespace() {
        if token.eq_ignore_ascii_case("--plain") {
            plain = true;
            continue;
        }
        if range.is_some() {
            return Err(format!(
                "unexpected extra argument {token:?}: expected at most one range and optional --plain"
            ));
        }
        range = Some(StatsRange::parse(token)?);
    }

    Ok(ParsedStatsArgs {
        range: range.unwrap_or(StatsRange::Month),
        plain,
    })
}

fn handle_hook_invoke(
    params: Value,
    config_db_path: Option<&Path>,
    store: &mut Option<StatsStore>,
) -> std::result::Result<Value, RpcError> {
    let input: HookInput = serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid hook/invoke params: {err}")))?;

    match input.event {
        HookEvent::TurnEnd => {
            let db = get_or_open_store(config_db_path, store)?;
            let usage = input.usage.unwrap_or_default();
            let event = UsageEvent {
                ts_ms: now_millis(),
                session_id: input.session_id,
                provider: input.provider.unwrap_or_else(|| "unknown".to_owned()),
                model: input.model.unwrap_or_else(|| "unknown".to_owned()),
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                cost_micros: usage.cost_usd.and_then(usd_to_micros),
                duration_ms: input
                    .duration_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                ttft_ms: input
                    .ttft_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                is_error: input.is_error.unwrap_or(false),
            };
            db.record_usage(&event).map_err(|err| {
                RpcError::internal_error(format!("failed to record usage event: {err}"))
            })?;
        }

        HookEvent::PostToolUse => {
            let db = get_or_open_store(config_db_path, store)?;
            let event = ToolEvent {
                ts_ms: now_millis(),
                session_id: input.session_id,
                tool_name: input.tool_name.unwrap_or_else(|| "unknown".to_owned()),
                is_error: input.tool_is_error.unwrap_or(false),
                duration_ms: input
                    .duration_ms
                    .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
                output_bytes: input
                    .tool_output
                    .as_deref()
                    .map(|out| i64::try_from(out.len()).unwrap_or(i64::MAX)),
            };
            db.record_tool_event(&event).map_err(|err| {
                RpcError::internal_error(format!("failed to record tool event: {err}"))
            })?;
        }

        _ => {}
    }

    Ok(json!({}))
}

fn get_or_open_store<'a>(
    config_db_path: Option<&Path>,
    store: &'a mut Option<StatsStore>,
) -> std::result::Result<&'a StatsStore, RpcError> {
    if store.is_none() {
        let db_path = resolve_db_path(config_db_path)
            .ok_or_else(|| RpcError::internal_error("could not resolve stats database path"))?;
        let opened = StatsStore::open(&db_path).map_err(|err| {
            RpcError::internal_error(format!(
                "failed to open stats database {}: {err}",
                db_path.display()
            ))
        })?;
        *store = Some(opened);
    }
    Ok(store.as_ref().expect("store was just initialized"))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "converting non-negative finite USD f64 to microdollars saturates at i64::MAX"
)]
fn usd_to_micros(usd: f64) -> Option<i64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let rounded = (usd * 1_000_000.0).round();
    if rounded >= i64::MAX as f64 {
        Some(i64::MAX)
    } else {
        Some(rounded as i64)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use anyhow::Result;
    use ox_jsonrpc::{Request, Response, read_line, write_message};
    use ox_protocol::plugin::{
        HookEvent, HookInput, HookUsage, PluginCommandOutput, PluginCommandOutputMode,
        PluginManifest, SessionContextSnapshot,
    };
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, duplex};

    use super::{ParsedStatsArgs, parse_command_args, serve};
    use crate::db::{MS_PER_DAY, StatsRange, StatsStore, ToolEvent, UsageEvent, now_millis};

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

        async fn shutdown(mut self, id: i64) {
            let resp = self.rpc(id, "shutdown", json!({})).await;
            assert!(resp.error.is_none());
            self.server
                .await
                .expect("server task should join")
                .expect("server should exit cleanly");
        }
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

    #[test]
    fn parse_command_args_handles_ranges_plain_flag_and_errors() {
        let valid_cases = [
            ("", StatsRange::Month, false),
            ("--plain", StatsRange::Month, true),
            ("7d --plain", StatsRange::Week, true),
            ("--plain all", StatsRange::All, true),
        ];

        for (raw, range, plain) in valid_cases {
            assert_eq!(
                parse_command_args(raw),
                Ok(ParsedStatsArgs { range, plain }),
                "raw `{raw}`"
            );
        }

        for raw in ["7d 30d", "century"] {
            assert!(parse_command_args(raw).is_err(), "raw `{raw}` should fail");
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

        client.shutdown(2).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_day_filters_to_recent_usage_and_includes_view() {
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

        let view = day_out.view.expect("non-plain stats should include view");
        assert_eq!(view["title"], "Stats");
        assert_eq!(view["active_filter"], "24h");
        assert_eq!(view["tabs"].as_array().map(Vec::len), Some(4));

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_all_aggregates_models_tools_and_session_context() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();

        let init_resp = client.initialize(&db_path).await;
        assert!(init_resp.error.is_none());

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
                2,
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

        let view = all_out.view.expect("view should be populated");
        assert_eq!(view["active_filter"], "all");
        let tabs = view["tabs"].as_array().expect("tabs array");
        assert_eq!(tabs.len(), 4);
        assert!(
            tabs[2]["lines"]
                .as_array()
                .is_some_and(|lines| !lines.is_empty())
        );
        assert!(
            tabs[3]["lines"]
                .as_array()
                .is_some_and(|lines| !lines.is_empty())
        );

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_plain_omits_view_and_preserves_markdown() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();

        let init_resp = client.initialize(&db_path).await;
        assert!(init_resp.error.is_none());

        let plain_resp = client
            .rpc(
                2,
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

        client.shutdown(3).await;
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
                "unknown_method",
                5,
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
}
