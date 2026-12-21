//! NDJSON-RPC 2.0 server loop and request dispatch for `/stats`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use ox_jsonrpc::{
    DispatchAction, Response, RpcError, parse_optional_params, parse_params, serve_ndjson,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HookErrorPolicy, HookEvent, HookInput,
    InitializeParams, PluginCommand, PluginCommandArg, PluginCommandOutput,
    PluginCommandOutputMode, PluginHint, PluginHookSubscription, PluginManifest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::db::{
    StatsRange, StatsStore, ToolEvent, UsageEvent, now_millis, query_stats_report, resolve_db_path,
};
use crate::report::format_usage_markdown;
use crate::view::{RenderContext, build_stats_view};

#[cfg(test)]
mod tests;

const PLUGIN_NAME: &str = "ox-plugin-stats";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginConfig {
    db_path: Option<PathBuf>,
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
            "initialize" => match handle_initialize(params, &mut config_db_path, &mut store) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => {
                let result = CommandListResult {
                    commands: vec![stats_command()],
                };
                DispatchAction::Reply(Response::ok_serialize(id, &result))
            }

            "command/invoke" => match handle_command_invoke(params, config_db_path.as_deref()) {
                Ok(output) => DispatchAction::Reply(Response::ok_serialize(id, &output)),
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

fn handle_initialize(
    params: Value,
    config_db_path: &mut Option<PathBuf>,
    store: &mut Option<StatsStore>,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<Option<PluginConfig>> =
        parse_optional_params("initialize", params)?;
    *config_db_path = parsed.config.and_then(|cfg| cfg.db_path);
    *store = None;
    Ok(plugin_manifest())
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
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
        hints: vec![PluginHint {
            id: "stats_command".to_owned(),
            text: "Run /stats [24h|7d|30d|all] [--plain] to inspect usage, models, tools, and session context."
                .to_owned(),
            priority: 0,
        }],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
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
                "Time window: 24h, 7d, 30d, or all (default: 30d, supports --plain)".to_owned(),
            ),
            required: false,
        }],
    }
}

fn handle_command_invoke(
    params: Value,
    config_db_path: Option<&Path>,
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;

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
        Some(serde_json::to_value(&stats_view).map_err(|err| {
            RpcError::internal_error(format!("failed to serialize stats view: {err}"))
        })?)
    };

    Ok(PluginCommandOutput {
        content,
        description: Some(description),
        mode: PluginCommandOutputMode::Markdown,
        view,
    })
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
    let input: HookInput = parse_params("hook/invoke", params)?;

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
