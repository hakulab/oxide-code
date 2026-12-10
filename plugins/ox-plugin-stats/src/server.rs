//! NDJSON-RPC 2.0 server loop and request dispatch for `/stats`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use ox_jsonrpc::{DispatchAction, Response, RpcError, parse_optional_params, serve_ndjson};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::db::{StatsRange, now_millis, query_usage_since, resolve_db_path};
use crate::report::format_usage_markdown;

const PLUGIN_NAME: &str = "ox-plugin-stats";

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

    use super::serve;
    use crate::db::MS_PER_DAY;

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
                reasoning_tokens: 0,
                cost_micros: Some(12_500),
                duration_ms: Some(900),
                ttft_ms: None,
                is_error: false,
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
                reasoning_tokens: 0,
                cost_micros: Some(50_000),
                duration_ms: Some(1_200),
                ttft_ms: None,
                is_error: false,
            })
            .expect("older usage event should record");

        (dir, db_path)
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
}
