mod commands;
mod lifecycle;
mod reconnect;
mod transport;

use std::collections::BTreeMap;
use std::path::Path;

use tokio::sync::Mutex;

use super::{McpBridge, OAuthUrlHook};
use crate::auth::token_store::TokenStore;
use crate::config::{HttpServerConfig, McpConfig, McpServerConfig};
use crate::protocol::{RpcRequest, RpcResponse};

struct TestBridge(Mutex<McpBridge>);

impl TestBridge {
    fn new(config: McpConfig) -> Self {
        Self(Mutex::new(McpBridge::new(config)))
    }

    fn with_token_store(config: McpConfig, store: TokenStore) -> Self {
        Self(Mutex::new(McpBridge::new(config).with_token_store(store)))
    }

    fn with_oauth_harness(config: McpConfig, store: TokenStore, hook: OAuthUrlHook) -> Self {
        Self(Mutex::new(
            McpBridge::new(config)
                .with_token_store(store)
                .with_oauth_url_hook(hook),
        ))
    }

    async fn handle_request(&self, req: RpcRequest) -> (Option<RpcResponse>, bool) {
        let result = McpBridge::dispatch_request(&self.0, req).await;
        (result.response, result.shutdown)
    }

    async fn shutdown(&self) {
        McpBridge::shutdown_shared(&self.0).await;
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, McpBridge> {
        self.0.lock().await
    }
}

fn http_server_config(url: String) -> McpServerConfig {
    McpServerConfig::Http(HttpServerConfig {
        url,
        headers: BTreeMap::new(),
        header_files: BTreeMap::new(),
        bearer_token_file: None,
        auth_command: None,
        auth_command_ttl_secs: None,
        oauth: None,
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: Some(5_000),
        startup_timeout_ms: Some(2_000),
        max_list_pages: None,
        defer_tools: None,
        subagent_only: false,
    })
}

fn mock_mcp_command(mode: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_mcp.sh");
    vec![
        "sh".to_owned(),
        path.to_string_lossy().into_owned(),
        mode.to_owned(),
    ]
}

#[test]
fn resolve_client_reports_reconnecting_for_configured_server_without_active_client() {
    let mut servers = BTreeMap::new();
    servers.insert(
        "docs".to_owned(),
        http_server_config("http://127.0.0.1:9999/mcp".to_owned()),
    );
    let bridge = McpBridge::new(McpConfig {
        servers,
        ..McpConfig::default()
    });

    let reconnecting = bridge
        .resolve_client("docs")
        .err()
        .expect("configured server without active client should report reconnecting");
    assert_eq!(reconnecting.code, ox_jsonrpc::INTERNAL_ERROR);
    assert_eq!(reconnecting.message, "MCP server `docs` is reconnecting");

    let unknown = bridge
        .resolve_client("missing")
        .err()
        .expect("unknown server should report invalid params");
    assert_eq!(unknown.code, ox_jsonrpc::INVALID_PARAMS);
    assert_eq!(unknown.message, "unknown MCP server `missing`");
}
