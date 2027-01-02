mod commands;
mod lifecycle;
mod reconnect;
mod transport;

use std::collections::BTreeMap;
use std::path::Path;

use ox_jsonrpc::IncomingRequest;
use ox_jsonrpc::testing::DuplexRpcClient;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{McpBridge, OAuthUrlHook, serve};
use crate::auth::token_store::TokenStore;
use crate::config::{HttpServerConfig, McpConfig, McpServerConfig};
use crate::protocol::{HostLogParams, RpcRequest, RpcResponse};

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

    async fn handle_request(&self, req: RpcRequest) -> RpcResponse {
        self.handle_request_with_cancel(req, CancellationToken::new())
            .await
            .0
    }

    async fn handle_request_with_cancel(
        &self,
        req: RpcRequest,
        cancel: CancellationToken,
    ) -> (RpcResponse, Vec<HostLogParams>) {
        let incoming = IncomingRequest {
            id: req.id.expect("test request should have id"),
            method: req.method,
            params: req.params.unwrap_or(Value::Null),
        };
        let result = McpBridge::dispatch_request(&self.0, incoming, cancel).await;
        (result.response, result.logs)
    }

    async fn shutdown(&self) {
        McpBridge::shutdown_shared(&self.0).await;
    }

    async fn lock(&self) -> tokio::sync::MutexGuard<'_, McpBridge> {
        self.0.lock().await
    }
}

struct TestStdioClient {
    rpc: DuplexRpcClient,
    server_task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestStdioClient {
    fn spawn(config: McpConfig) -> Self {
        let (rpc, server_read, server_write) = DuplexRpcClient::pair();
        let server_task =
            tokio::spawn(async move { serve(server_read, server_write, config, None).await });
        Self { rpc, server_task }
    }

    async fn send_line(&mut self, line: &str) {
        self.rpc
            .write_raw(format!("{line}\n").as_bytes())
            .await
            .expect("write stdio line");
    }

    async fn send_json(&mut self, frame: &Value) {
        self.rpc.write_frame(frame).await.expect("write stdio json");
    }

    async fn read_json(&mut self) -> Value {
        self.rpc
            .read_frame()
            .await
            .expect("read stdio JSON-RPC frame")
    }

    async fn shutdown_and_join(mut self, id: u64) -> Value {
        self.rpc
            .send_request_with_id(json!(id), "shutdown", json!({}))
            .await
            .expect("write shutdown");
        let resp = self.read_json().await;
        drop(self.rpc);
        self.server_task
            .await
            .expect("join serve task")
            .expect("serve succeeds");
        resp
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
