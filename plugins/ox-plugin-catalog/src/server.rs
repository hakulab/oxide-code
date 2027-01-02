//! NDJSON-RPC 2.0 server loop, `/models` dispatch, and `SessionStart` background refresh.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};
use jiff::Timestamp;
use ox_jsonrpc::{
    DispatchAction, Response, RpcError, parse_optional_params, parse_params, serve_ndjson,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HookErrorPolicy, HookEvent, HookInput,
    InitializeParams, PluginCapabilities, PluginHint, PluginHookSubscription, PluginManifest,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

use crate::cache::{build_http_client, is_cache_stale, sync_catalog};
use crate::commands::{handle_models_command, models_command};
use crate::config::CatalogPluginConfig;

const PLUGIN_NAME: &str = "ox-plugin-catalog";

struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Serves NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut config = CatalogPluginConfig::default();
    let sync_in_flight = Arc::new(AtomicBool::new(false));
    let shutdown_token = CancellationToken::new();

    serve_ndjson(reader, writer, async move |_writer, req| {
        let id = req.id.expect("serve_ndjson filters notifications");
        let params = req.params.unwrap_or(Value::Null);

        match req.method.as_str() {
            "initialize" => match handle_initialize(params, &mut config) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => {
                let result = CommandListResult {
                    commands: vec![models_command()],
                };
                DispatchAction::Reply(Response::ok_serialize(id, &result))
            }

            "command/invoke" => match handle_command_invoke(params, &config).await {
                Ok(output) => DispatchAction::Reply(Response::ok_serialize(id, &output)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "hook/invoke" => {
                match handle_hook_invoke(params, &config, &sync_in_flight, &shutdown_token) {
                    Ok(value) => DispatchAction::Reply(Response::ok(id, value)),
                    Err(err) => DispatchAction::Reply(Response::err(id, err)),
                }
            }

            "shutdown" => {
                shutdown_token.cancel();
                DispatchAction::Shutdown(Response::ok(id, json!({})))
            }

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve NDJSON-RPC loop")
}

fn handle_initialize(
    params: Value,
    config: &mut CatalogPluginConfig,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<Option<CatalogPluginConfig>> =
        parse_optional_params("initialize", params)?;
    *config = parsed.config.unwrap_or_default();
    Ok(plugin_manifest())
}

fn plugin_manifest() -> PluginManifest {
    PluginManifest {
        capabilities: PluginCapabilities::default(),
        commands: vec![models_command()],
        hooks: vec![PluginHookSubscription {
            event: HookEvent::SessionStart,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        }],
        hints: vec![PluginHint {
            id: "catalog_models_command".to_owned(),
            text: "Run /models [list [filter] | sync [--force] | info <id>] to browse or sync the model catalog."
                .to_owned(),
            priority: 0,
        }],
        ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
    }
}

async fn handle_command_invoke(
    params: Value,
    config: &CatalogPluginConfig,
) -> std::result::Result<ox_protocol::plugin::PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;
    if invoke.name != "models" {
        return Err(RpcError::invalid_params(format!(
            "unknown command: {}",
            invoke.name
        )));
    }
    handle_models_command(&invoke, config).await
}

fn handle_hook_invoke(
    params: Value,
    config: &CatalogPluginConfig,
    sync_in_flight: &Arc<AtomicBool>,
    shutdown_token: &CancellationToken,
) -> std::result::Result<Value, RpcError> {
    let input: HookInput = parse_params("hook/invoke", params)?;
    if input.event == HookEvent::SessionStart && config.auto_sync {
        maybe_spawn_background_sync(config, sync_in_flight, shutdown_token);
    }
    Ok(json!({}))
}

fn maybe_spawn_background_sync(
    config: &CatalogPluginConfig,
    sync_in_flight: &Arc<AtomicBool>,
    shutdown_token: &CancellationToken,
) {
    let Some(cache_dir) = config.resolve_cache_dir() else {
        return;
    };
    if !is_cache_stale(&cache_dir, config, Timestamp::now()) {
        return;
    }
    if sync_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let guard = InFlightGuard(Arc::clone(sync_in_flight));
    let cfg = config.clone();
    let cancel = shutdown_token.child_token();

    tokio::spawn(async move {
        let _guard = guard;
        let client = match build_http_client(&cfg) {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(error = %format_args!("{err:#}"), "failed to build catalog HTTP client");
                return;
            }
        };
        tokio::select! {
            () = cancel.cancelled() => {}
            outcome = sync_catalog(&cfg, &client, false) => {
                if let Err(err) = outcome {
                    tracing::warn!(error = %format_args!("{err:#}"), "background catalog sync failed");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::cache::models_cache_path;

    async fn send_rpc(
        writer: &mut tokio::io::DuplexStream,
        reader: &mut BufReader<tokio::io::DuplexStream>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&payload).unwrap();
        line.push('\n');
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        serde_json::from_str(&resp).unwrap()
    }

    async fn mount_mock_models_dev(mock_server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", r#""abc""#)
                    .set_body_json(json!({
                        "anthropic": {
                            "npm": "@ai-sdk/anthropic",
                            "models": {
                                "acme-pro-1": {
                                    "id": "acme-pro-1",
                                    "name": "Acme Pro 1",
                                    "reasoning": true,
                                    "limit": { "context": 200_000, "output": 32_768 },
                                    "cost": { "input": 3.0, "output": 15.0 }
                                }
                            }
                        }
                    })),
            )
            .mount(mock_server)
            .await;
    }

    #[tokio::test]
    async fn server_handles_initialize_sync_list_info_and_session_start() {
        let mock_server = MockServer::start().await;
        mount_mock_models_dev(&mock_server).await;

        let dir = tempfile::TempDir::new().unwrap();
        let (mut writer, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(serve(server_in, server_out));
        let mut reader = BufReader::new(client_out);

        let init = send_rpc(
            &mut writer,
            &mut reader,
            1,
            "initialize",
            json!({
                "protocol_version": 1,
                "config": {
                    "auto_sync": true,
                    "ttl_hours": 24,
                    "cache_dir": dir.path(),
                    "sources": {
                        "models_dev": {
                            "enabled": true,
                            "url": format!("{}/api.json", mock_server.uri())
                        }
                    }
                }
            }),
        )
        .await;
        assert_eq!(init["result"]["name"], PLUGIN_NAME);

        let hook_resp = send_rpc(
            &mut writer,
            &mut reader,
            2,
            "hook/invoke",
            json!({ "event": "SessionStart", "cwd": dir.path() }),
        )
        .await;
        assert!(hook_resp["error"].is_null());

        let cache_file = models_cache_path(dir.path());
        for _ in 0..50 {
            if cache_file.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cache_file.is_file());

        let list_resp = send_rpc(
            &mut writer,
            &mut reader,
            3,
            "command/invoke",
            json!({ "name": "models", "args": "list acme", "context": {} }),
        )
        .await;
        assert!(
            list_resp["result"]["content"]
                .as_str()
                .unwrap()
                .contains("acme-pro-1")
        );

        let info_resp = send_rpc(
            &mut writer,
            &mut reader,
            4,
            "command/invoke",
            json!({ "name": "models", "args": "info vendor/acme-pro-1", "context": {} }),
        )
        .await;
        let info_content = info_resp["result"]["content"].as_str().unwrap();
        assert!(info_content.contains("Acme Pro 1"));
        assert!(info_content.contains("200000"));

        let shutdown_resp = send_rpc(&mut writer, &mut reader, 5, "shutdown", json!({})).await;
        assert!(shutdown_resp["error"].is_null());
        server_task.await.unwrap().unwrap();
    }
}
