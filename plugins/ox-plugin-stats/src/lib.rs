//! Reference `/stats` plugin for `oxide-code`.
//!
//! Queries the host's SQLite [`StateStore`] over NDJSON-RPC 2.0 and renders usage
//! statistics for `day`, `week`, `month`, or `all` as a Markdown table.

use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

use ox_core::plugin::{
    OX_STATE_DB_ENV, PluginCommand, PluginCommandArg, PluginCommandContext, PluginCommandOutput,
    PluginCommandOutputMode, PluginHint, PluginManifest,
};
use ox_core::state::{StateStore, UsageSummary, default_state_db_path, now_millis};
use ox_jsonrpc::{Response, RpcError, parse_request, read_line, write_message};

const PLUGIN_NAME: &str = "ox-plugin-stats";
const MS_PER_DAY: i64 = 86_400_000;

/// Supported time windows for `/stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsRange {
    /// Last 24 hours.
    Day,
    /// Last 7 days.
    Week,
    /// Last 30 days.
    Month,
    /// All recorded usage events.
    All,
}

impl StatsRange {
    /// Parses a `/stats` argument string into a [`StatsRange`].
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Ok(Self::All),
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            other => Err(format!(
                "invalid range {other:?}: expected one of day, week, month, all"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Day => "Last 24 Hours",
            Self::Week => "Last 7 Days",
            Self::Month => "Last 30 Days",
            Self::All => "All Time",
        }
    }

    fn since_ms(self, now_ms: i64) -> Option<i64> {
        match self {
            Self::Day => Some(now_ms.saturating_sub(MS_PER_DAY)),
            Self::Week => Some(now_ms.saturating_sub(7 * MS_PER_DAY)),
            Self::Month => Some(now_ms.saturating_sub(30 * MS_PER_DAY)),
            Self::All => None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    state_db_path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct CommandInvokeParams {
    name: String,
    #[serde(default)]
    args: String,
    #[serde(default)]
    context: PluginCommandContext,
}

fn stats_command() -> PluginCommand {
    PluginCommand {
        name: "stats".to_owned(),
        description: "Show token usage and cost summary from the state database".to_owned(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "range".to_owned(),
            description: Some("Time window: day, week, month, or all (default: all)".to_owned()),
            required: false,
        }],
    }
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        name: PLUGIN_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        tools: Vec::new(),
        commands: vec![stats_command()],
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: vec![PluginHint {
            id: "stats_command".to_owned(),
            text: "Run /stats [day|week|month|all] to inspect token usage and estimated cost."
                .to_owned(),
            priority: 0,
        }],
        compaction: false,
    }
}

fn resolve_db_path(context_path: Option<&PathBuf>, init_path: Option<&PathBuf>) -> Option<PathBuf> {
    if let Some(path) = context_path {
        return Some(path.clone());
    }
    if let Some(path) = init_path {
        return Some(path.clone());
    }
    if let Some(env_path) = std::env::var_os(OX_STATE_DB_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_state_db_path()
}

fn format_cost_usd(cost_micros: i64) -> String {
    let sign = if cost_micros < 0 { "-" } else { "" };
    let abs = cost_micros.unsigned_abs();
    let dollars = abs / 1_000_000;
    let frac = (abs % 1_000_000) / 100;
    format!("{sign}${dollars}.{frac:04}")
}

/// Renders a [`UsageSummary`] for `range` as a Markdown report.
pub fn format_usage_markdown(range: StatsRange, summary: &UsageSummary) -> String {
    let heading = range.label();
    let mut out = String::new();
    _ = writeln!(out, "## Usage Summary ({heading})\n");

    if summary.turns == 0 {
        out.push_str("No usage events recorded for this period.\n");
        return out;
    }

    let total_cost = format_cost_usd(summary.cost_micros);
    _ = writeln!(
        out,
        "| Model | Turns | Input | Output | Cache Read | Cache Write | Est. Cost |"
    );
    _ = writeln!(out, "| --- | ---: | ---: | ---: | ---: | ---: | ---: |");

    for row in &summary.by_model {
        let model = &row.model;
        let turns = row.turns;
        let input = row.input_tokens;
        let output = row.output_tokens;
        let cache_read = row.cache_read_tokens;
        let cache_write = row.cache_write_tokens;
        let cost = format_cost_usd(row.cost_micros);
        _ = writeln!(
            out,
            "| `{model}` | {turns} | {input} | {output} | {cache_read} | {cache_write} | {cost} |"
        );
    }

    let turns = summary.turns;
    let input = summary.input_tokens;
    let output = summary.output_tokens;
    let cache_read = summary.cache_read_tokens;
    let cache_write = summary.cache_write_tokens;
    _ = writeln!(
        out,
        "| **Total** | **{turns}** | **{input}** | **{output}** | **{cache_read}** | **{cache_write}** | **{total_cost}** |"
    );

    out
}

fn handle_command_invoke(
    params: Value,
    init_db_path: Option<&PathBuf>,
) -> std::result::Result<Value, RpcError> {
    let invoke: CommandInvokeParams = serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid command/invoke params: {err}")))?;

    if invoke.name != "stats" {
        return Err(RpcError::invalid_params(format!(
            "unknown command: {}",
            invoke.name
        )));
    }

    let range = StatsRange::parse(&invoke.args).map_err(RpcError::invalid_params)?;
    let db_path = resolve_db_path(invoke.context.state_db_path.as_ref(), init_db_path)
        .ok_or_else(|| RpcError::internal_error("could not resolve state database path"))?;

    let store = StateStore::open(&db_path).map_err(|err| {
        RpcError::internal_error(format!(
            "failed to open state database {}: {err}",
            db_path.display()
        ))
    })?;
    let summary = store
        .query_usage_since(range.since_ms(now_millis()))
        .map_err(|err| RpcError::internal_error(format!("failed to query usage summary: {err}")))?;

    let output = PluginCommandOutput {
        content: format_usage_markdown(range, &summary),
        description: Some(format!("Usage summary ({})", range.label())),
        mode: PluginCommandOutputMode::Markdown,
    };

    serde_json::to_value(output)
        .map_err(|err| RpcError::internal_error(format!("failed to serialize output: {err}")))
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, mut writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader);
    let mut init_db_path: Option<PathBuf> = None;

    while let Some(line) = read_line(&mut lines)
        .await
        .context("failed to read JSON-RPC line")?
    {
        let req = match parse_request(&line) {
            Ok(req) => req,
            Err(err_resp) => {
                write_message(&mut writer, &err_resp)
                    .await
                    .context("failed to write JSON-RPC error response")?;
                continue;
            }
        };

        let Some(id) = req.id else {
            continue;
        };

        let params = req.params.unwrap_or(Value::Null);
        let response = match req.method.as_str() {
            "initialize" => {
                let parsed: InitializeParams = serde_json::from_value(params).unwrap_or_default();
                init_db_path = parsed.state_db_path;
                match serde_json::to_value(plugin_manifest()) {
                    Ok(value) => Response::ok(id, value),
                    Err(err) => Response::err(
                        id,
                        RpcError::internal_error(format!("failed to serialize manifest: {err}")),
                    ),
                }
            }

            "command/list" => Response::ok(id, json!({ "commands": [stats_command()] })),

            "command/invoke" => match handle_command_invoke(params, init_db_path.as_ref()) {
                Ok(value) => Response::ok(id, value),
                Err(err) => Response::err(id, err),
            },

            "shutdown" => {
                write_message(&mut writer, &Response::ok(id, json!({})))
                    .await
                    .context("failed to write shutdown response")?;
                break;
            }

            other => Response::err(id, RpcError::method_not_found(other)),
        };

        write_message(&mut writer, &response)
            .await
            .context("failed to write JSON-RPC response")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{BufReader, duplex};

    use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginManifest};
    use ox_core::state::{StateStore, UsageEvent, UsageSummary, now_millis};
    use ox_jsonrpc::{Request, Response, read_line, write_message};

    use super::{MS_PER_DAY, StatsRange, format_usage_markdown, serve};

    async fn rpc_roundtrip(
        client_tx: &mut (impl tokio::io::AsyncWrite + Unpin),
        client_rx: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
        req: &Request,
    ) -> Response {
        write_message(client_tx, req)
            .await
            .expect("write request should succeed");
        let line = read_line(client_rx)
            .await
            .expect("read response line should succeed")
            .expect("response line should be present");
        serde_json::from_str(&line).expect("response should be valid JSON-RPC")
    }

    #[test]
    fn parse_range_accepts_known_values_and_rejects_unknown() {
        assert_eq!(StatsRange::parse(""), Ok(StatsRange::All));
        assert_eq!(StatsRange::parse("all"), Ok(StatsRange::All));
        assert_eq!(StatsRange::parse("DAY"), Ok(StatsRange::Day));
        assert_eq!(StatsRange::parse(" week "), Ok(StatsRange::Week));
        assert_eq!(StatsRange::parse("month"), Ok(StatsRange::Month));
        assert!(StatsRange::parse("year").is_err());
    }

    #[test]
    fn format_usage_markdown_handles_empty_summary() {
        let rendered = format_usage_markdown(StatsRange::Day, &UsageSummary::default());
        assert!(rendered.contains("Last 24 Hours"));
        assert!(rendered.contains("No usage events recorded"));
    }

    fn seed_state_store() -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().expect("tempdir should be created");
        let db_path = dir.path().join("state.db");
        let store = StateStore::open(&db_path).expect("state store should open");
        let now = now_millis();

        store
            .record_usage(&UsageEvent {
                ts_ms: now - 1_000,
                session_id: Some("s1".to_owned()),
                provider: "anthropic".to_owned(),
                model: "claude-sonnet".to_owned(),
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_tokens: 200,
                cache_write_tokens: 100,
                cost_micros: Some(12_500),
                duration_ms: Some(900),
            })
            .expect("recent usage event should record");

        store
            .record_usage(&UsageEvent {
                ts_ms: now - 10 * MS_PER_DAY,
                session_id: Some("s0".to_owned()),
                provider: "openai".to_owned(),
                model: "gpt-4o".to_owned(),
                input_tokens: 3_000,
                output_tokens: 1_000,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_micros: Some(50_000),
                duration_ms: Some(1_200),
            })
            .expect("older usage event should record");

        (dir, db_path)
    }

    #[tokio::test]
    async fn serve_end_to_end_queries_seeded_state_store() {
        let (_dir, db_path) = seed_state_store();

        let (client_io, server_io) = duplex(16 * 1024);
        let (server_rx, server_tx) = tokio::io::split(server_io);
        let (client_rx, mut client_tx) = tokio::io::split(client_io);
        let mut client_rx = BufReader::new(client_rx);

        let server = tokio::spawn(async move { serve(server_rx, server_tx).await });

        // Initialize with state_db_path.
        let init_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(
                1,
                "initialize",
                json!({
                    "protocol_version": 1,
                    "state_db_path": db_path,
                    "config": {}
                }),
            ),
        )
        .await;
        let manifest: PluginManifest =
            serde_json::from_value(init_resp.result.expect("initialize should succeed"))
                .expect("manifest should deserialize");
        assert_eq!(manifest.name, "ox-plugin-stats");
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(manifest.commands[0].name, "stats");
        assert_eq!(manifest.hints.len(), 1);
        assert_eq!(manifest.hints[0].id, "stats_command");

        // command/list returns the stats command.
        let list_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(2, "command/list", json!({})),
        )
        .await;
        let list_val = list_resp.result.expect("command/list should succeed");
        assert_eq!(list_val["commands"][0]["name"], Value::from("stats"));

        // command/invoke for `day` only includes recent claude-sonnet event.
        let day_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(
                3,
                "command/invoke",
                json!({ "name": "stats", "args": "day", "context": {} }),
            ),
        )
        .await;
        let day_out: PluginCommandOutput =
            serde_json::from_value(day_resp.result.expect("day stats should succeed"))
                .expect("output should deserialize");
        assert_eq!(day_out.mode, PluginCommandOutputMode::Markdown);
        assert!(day_out.content.contains("claude-sonnet"));
        assert!(!day_out.content.contains("gpt-4o"));
        assert!(day_out.content.contains("$0.0125"));

        // command/invoke for `all` includes both models.
        let all_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(
                4,
                "command/invoke",
                json!({ "name": "stats", "args": "all", "context": {} }),
            ),
        )
        .await;
        let all_out: PluginCommandOutput =
            serde_json::from_value(all_resp.result.expect("all stats should succeed"))
                .expect("output should deserialize");
        assert!(all_out.content.contains("claude-sonnet"));
        assert!(all_out.content.contains("gpt-4o"));
        assert!(all_out.content.contains("$0.0625"));

        // Invalid range returns -32602.
        let bad_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(
                5,
                "command/invoke",
                json!({ "name": "stats", "args": "century", "context": {} }),
            ),
        )
        .await;
        assert_eq!(
            bad_resp.error.expect("invalid range should error").code,
            -32602
        );

        // Shutdown cleanly.
        let shutdown_resp = rpc_roundtrip(
            &mut client_tx,
            &mut client_rx,
            &Request::new(6, "shutdown", json!({})),
        )
        .await;
        assert!(shutdown_resp.error.is_none());

        server
            .await
            .expect("server task should join")
            .expect("server should exit cleanly");
    }
}
