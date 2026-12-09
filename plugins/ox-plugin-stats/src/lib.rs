//! Out-of-process `/stats` plugin for `oxide-code`.
//!
//! Queries the host's SQLite state database over NDJSON-RPC 2.0 and renders usage statistics for
//! `day`, `week`, `month`, or `all` as a Markdown table.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use indoc::indoc;
use ox_jsonrpc::{DispatchAction, Response, RpcError, parse_optional_params, serve_ndjson};
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

const PLUGIN_NAME: &str = "ox-plugin-stats";
const OX_STATE_DB_ENV: &str = "OX_STATE_DB";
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
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            "" | "all" => Ok(Self::All),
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

/// Aggregated usage statistics for a single model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageSummary {
    /// Wire model identifier.
    pub model: String,
    /// Number of recorded turns.
    pub turns: u64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total estimated cost in microdollars.
    pub cost_micros: i64,
}

/// Aggregated usage statistics across all models for a time window.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UsageSummary {
    /// Total number of recorded turns.
    pub turns: u64,
    /// Total input tokens consumed.
    pub input_tokens: u64,
    /// Total output tokens generated.
    pub output_tokens: u64,
    /// Total cache-read tokens.
    pub cache_read_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total estimated cost in microdollars.
    pub cost_micros: i64,
    /// Per-model breakdown ordered by turn count descending, then model name ascending.
    pub by_model: Vec<ModelUsageSummary>,
}

#[derive(Debug, Default, Deserialize)]
struct InitializeParams {
    state_db_path: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct CommandContext {
    state_db_path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct CommandInvokeParams {
    name: String,
    #[serde(default)]
    args: String,
    #[serde(default)]
    context: CommandContext,
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut init_db_path: Option<PathBuf> = None;

    serve_ndjson(reader, writer, async move |_lines, _writer, req| {
        let id = req.id.expect("serve_ndjson filters notifications");
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => match parse_optional_params::<InitializeParams>("initialize", params) {
                Ok(parsed) => {
                    init_db_path = parsed.state_db_path;
                    DispatchAction::Reply(Response::ok(id, plugin_manifest_json()))
                }
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => DispatchAction::Reply(Response::ok(
                id,
                json!({ "commands": [stats_command_json()] }),
            )),

            "command/invoke" => match handle_command_invoke(params, init_db_path.as_deref()) {
                Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn plugin_manifest_json() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "tools": [],
        "commands": [stats_command_json()],
        "hints": [
            {
                "id": "stats_command",
                "text": "Run /stats [day|week|month|all] to inspect token usage and estimated cost.",
                "priority": 0
            }
        ]
    })
}

fn stats_command_json() -> Value {
    json!({
        "name": "stats",
        "description": "Show token usage and cost summary from the state database",
        "arguments": [
            {
                "name": "range",
                "description": "Time window: day, week, month, or all (default: all)",
                "required": false
            }
        ]
    })
}

fn handle_command_invoke(
    params: Value,
    init_db_path: Option<&Path>,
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
    let db_path = resolve_db_path(invoke.context.state_db_path.as_deref(), init_db_path)
        .ok_or_else(|| RpcError::internal_error("could not resolve state database path"))?;

    let summary = query_usage_since(&db_path, range.since_ms(now_millis())).map_err(|err| {
        RpcError::internal_error(format!(
            "failed to query state database {}: {err}",
            db_path.display()
        ))
    })?;

    Ok(json!({
        "content": format_usage_markdown(range, &summary),
        "description": format!("Usage summary ({})", range.label()),
        "mode": "markdown"
    }))
}

fn resolve_db_path(context_path: Option<&Path>, init_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = context_path {
        return Some(path.to_path_buf());
    }
    if let Some(path) = init_path {
        return Some(path.to_path_buf());
    }
    if let Some(env_path) = std::env::var_os(OX_STATE_DB_ENV)
        && !env_path.is_empty()
    {
        return Some(PathBuf::from(env_path));
    }
    default_state_db_path()
}

fn default_state_db_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("ox").join("state.db"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("ox")
            .join("state.db"),
    )
}

fn query_usage_since(
    db_path: &Path,
    since_ms: Option<i64>,
) -> Result<UsageSummary, rusqlite::Error> {
    if !db_path.exists() {
        return Ok(UsageSummary::default());
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut stmt = conn.prepare(indoc! {"
        SELECT
            model,
            COUNT(*) AS turns,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_write_tokens), 0) AS cache_write_tokens,
            COALESCE(SUM(cost_micros), 0) AS cost_micros
        FROM usage_events
        WHERE (?1 IS NULL OR ts_ms >= ?1)
        GROUP BY model
        ORDER BY turns DESC, model ASC
    "})?;

    let rows = stmt.query_map(params![since_ms], |row| {
        let turns: i64 = row.get(1)?;
        let input_tokens: i64 = row.get(2)?;
        let output_tokens: i64 = row.get(3)?;
        let cache_read_tokens: i64 = row.get(4)?;
        let cache_write_tokens: i64 = row.get(5)?;
        let cost_micros: i64 = row.get(6)?;
        Ok(ModelUsageSummary {
            model: row.get(0)?,
            turns: u64::try_from(turns).unwrap_or(0),
            input_tokens: u64::try_from(input_tokens).unwrap_or(0),
            output_tokens: u64::try_from(output_tokens).unwrap_or(0),
            cache_read_tokens: u64::try_from(cache_read_tokens).unwrap_or(0),
            cache_write_tokens: u64::try_from(cache_write_tokens).unwrap_or(0),
            cost_micros,
        })
    })?;

    let mut summary = UsageSummary::default();
    for row in rows {
        let model_summary = row?;
        summary.turns = summary.turns.saturating_add(model_summary.turns);
        summary.input_tokens = summary
            .input_tokens
            .saturating_add(model_summary.input_tokens);
        summary.output_tokens = summary
            .output_tokens
            .saturating_add(model_summary.output_tokens);
        summary.cache_read_tokens = summary
            .cache_read_tokens
            .saturating_add(model_summary.cache_read_tokens);
        summary.cache_write_tokens = summary
            .cache_write_tokens
            .saturating_add(model_summary.cache_write_tokens);
        summary.cost_micros = summary
            .cost_micros
            .saturating_add(model_summary.cost_micros);
        summary.by_model.push(model_summary);
    }

    Ok(summary)
}

fn now_millis() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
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

fn format_cost_usd(cost_micros: i64) -> String {
    let sign = if cost_micros < 0 { "-" } else { "" };
    let abs = cost_micros.unsigned_abs();
    let dollars = abs / 1_000_000;
    let frac = (abs % 1_000_000) / 100;
    format!("{sign}${dollars}.{frac:04}")
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use anyhow::Result;
    use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginManifest};
    use ox_core::state::{StateStore, UsageEvent, now_millis};
    use ox_jsonrpc::{Request, Response, read_line, write_message};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, duplex};

    use super::{
        MS_PER_DAY, StatsRange, UsageSummary, format_usage_markdown, query_usage_since, serve,
    };

    struct StatsTestClient {
        tx: WriteHalf<DuplexStream>,
        rx: BufReader<ReadHalf<DuplexStream>>,
        server: tokio::task::JoinHandle<Result<()>>,
    }

    impl StatsTestClient {
        fn spawn() -> Self {
            let (client_io, server_io) = duplex(16 * 1024);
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
                    "state_db_path": db_path,
                    "config": {}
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
                model: "gpt-6.2-sol".to_owned(),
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

    #[tokio::test]
    async fn serve_initialize_returns_manifest_and_command_list() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();

        let init_resp = client.initialize(&db_path).await;
        let manifest: PluginManifest =
            serde_json::from_value(init_resp.result.expect("initialize should succeed"))
                .expect("manifest should deserialize");
        assert_eq!(manifest.name, "ox-plugin-stats");
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(manifest.commands[0].name, "stats");
        assert_eq!(manifest.hints.len(), 1);
        assert_eq!(manifest.hints[0].id, "stats_command");

        let list_resp = client.rpc(2, "command/list", json!({})).await;
        let list_val = list_resp.result.expect("command/list should succeed");
        assert_eq!(list_val["commands"][0]["name"], Value::from("stats"));

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_day_filters_to_recent_usage() {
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
        assert!(day_out.content.contains("claude-sonnet"));
        assert!(!day_out.content.contains("gpt-6.2-sol"));
        assert!(day_out.content.contains("$0.0125"));

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_all_aggregates_all_models() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();

        let init_resp = client.initialize(&db_path).await;
        assert!(init_resp.error.is_none());

        let all_resp = client
            .rpc(
                2,
                "command/invoke",
                json!({ "name": "stats", "args": "all", "context": {} }),
            )
            .await;
        let all_out: PluginCommandOutput =
            serde_json::from_value(all_resp.result.expect("all stats should succeed"))
                .expect("output should deserialize");
        assert!(all_out.content.contains("claude-sonnet"));
        assert!(all_out.content.contains("gpt-6.2-sol"));
        assert!(all_out.content.contains("$0.0625"));

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn serve_command_invoke_rejects_invalid_range() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();

        let init_resp = client.initialize(&db_path).await;
        assert!(init_resp.error.is_none());

        let bad_resp = client
            .rpc(
                2,
                "command/invoke",
                json!({ "name": "stats", "args": "century", "context": {} }),
            )
            .await;
        assert_eq!(
            bad_resp.error.expect("invalid range should error").code,
            ox_jsonrpc::INVALID_PARAMS
        );

        client.shutdown(3).await;
    }

    #[tokio::test]
    async fn initialize_rejects_malformed_non_null_params() {
        let mut client = StatsTestClient::spawn();

        let err_resp = client
            .rpc(1, "initialize", json!({ "state_db_path": 123 }))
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
    async fn serve_rejects_unknown_method_invalid_invoke_params_and_unknown_command() {
        let (_dir, db_path) = seed_state_store();
        let mut client = StatsTestClient::spawn();
        let init_resp = client.initialize(&db_path).await;
        assert!(init_resp.error.is_none());

        let unknown_method = client.rpc(2, "unknown/method", json!({})).await;
        assert_eq!(
            unknown_method
                .error
                .expect("unknown method should error")
                .code,
            ox_jsonrpc::METHOD_NOT_FOUND
        );

        let invalid_params = client
            .rpc(3, "command/invoke", json!({ "wrong": true }))
            .await;
        assert_eq!(
            invalid_params
                .error
                .expect("invalid invoke params should error")
                .code,
            ox_jsonrpc::INVALID_PARAMS
        );

        let unknown_cmd = client
            .rpc(
                4,
                "command/invoke",
                json!({ "name": "other", "args": "", "context": {} }),
            )
            .await;
        let unknown_cmd_err = unknown_cmd.error.expect("unknown command should error");
        assert_eq!(unknown_cmd_err.code, ox_jsonrpc::INVALID_PARAMS);
        assert!(unknown_cmd_err.message.contains("unknown command"));

        client.shutdown(5).await;
    }

    #[test]
    fn query_usage_since_returns_default_when_db_missing() {
        let dir = TempDir::new().expect("tempdir should be created");
        let missing = dir.path().join("does-not-exist.db");

        let summary = query_usage_since(&missing, None).expect("missing DB should return default");
        assert_eq!(summary, UsageSummary::default());
    }
}
