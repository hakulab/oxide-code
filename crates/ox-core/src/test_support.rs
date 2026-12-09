//! Shared test helpers for `ox-core` and workspace tests.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf};

use crate::client::{ClientError, EventStream, Request, ResponseEvent, Wire};
#[cfg(test)]
use crate::config::{ProviderConfig, ProviderWire};
use crate::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginError, PluginManifest, RpcError,
};

const DUPLEX_BUF_SIZE: usize = 64 * 1024;
const DEFAULT_SCRIPTED_TIMEOUT: Duration = Duration::from_secs(5);

/// Scripted outcome for a single [`Wire::stream`] turn in [`ScriptedWire`].
pub type ScriptedTurn = Result<Vec<Result<ResponseEvent, ClientError>>, ClientError>;

/// Returns a [`ProviderConfig`] for `wire` with all optional fields cleared and `no_proxy` off.
#[cfg(test)]
pub(crate) fn test_provider_config(wire: ProviderWire) -> ProviderConfig {
    ProviderConfig {
        wire,
        base_url: None,
        api_key: None,
        api_key_file: None,
        auth_command: None,
        extra_headers: BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    }
}

/// Returns a minimal [`PluginManifest`] named `name` at version `"0.1.0"` with empty capabilities.
#[cfg(test)]
pub(crate) fn test_manifest(name: &str) -> PluginManifest {
    PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
    }
}

/// Deterministic in-memory [`Wire`] that replays scripted turns and records requests.
pub struct ScriptedWire {
    turns: Mutex<VecDeque<ScriptedTurn>>,
    requests: Mutex<Vec<Request>>,
}

impl ScriptedWire {
    /// Creates a wire that yields each turn in `turns` on successive [`Wire::stream`] calls.
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Returns a snapshot of every [`Request`] received so far.
    pub fn recorded_requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests lock").clone()
    }
}

#[async_trait]
impl Wire for ScriptedWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        self.requests.lock().expect("requests lock").push(req);
        let turn = self
            .turns
            .lock()
            .expect("turns lock")
            .pop_front()
            .expect("scripted wire ran out of turns");
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}

/// Plugin-side handle to an in-memory NDJSON JSON-RPC stream paired with a [`PluginClient`].
pub struct PluginPeer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl PluginPeer {
    fn new(reader: ReadHalf<DuplexStream>, writer: WriteHalf<DuplexStream>) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    /// Reads the next non-empty NDJSON message from the host, returning `None` on EOF.
    pub async fn read_message(&mut self) -> Option<Value> {
        let line = ox_jsonrpc::read_line(&mut self.reader)
            .await
            .expect("read from duplex peer")?;
        Some(serde_json::from_str(&line).expect("parse JSON-RPC message"))
    }

    /// Writes `payload` as a single NDJSON line and flushes the stream.
    pub async fn write_json(&mut self, payload: &Value) {
        _ = ox_jsonrpc::write_message(&mut self.writer, payload).await;
    }

    /// Writes a raw line terminated by `\n` and flushes the stream.
    pub async fn write_raw(&mut self, line: &str) {
        _ = self.writer.write_all(line.as_bytes()).await;
        _ = self.writer.write_all(b"\n").await;
        _ = self.writer.flush().await;
    }

    /// Sends a JSON-RPC success response for `id`.
    pub async fn respond_ok(&mut self, id: &Value, result: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await;
    }

    /// Sends a JSON-RPC error response for `id`.
    pub async fn respond_err(&mut self, id: &Value, error: &RpcError) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        }))
        .await;
    }

    /// Sends a plugin-initiated JSON-RPC request to the host and returns its reply message.
    pub async fn call_host(&mut self, id: impl Into<Value>, method: &str, params: Value) -> Value {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id.into(),
            "method": method,
            "params": params,
        }))
        .await;
        self.read_message()
            .await
            .expect("host closed stream before replying to callback")
    }

    /// Sends a plugin-initiated JSON-RPC notification (no `id`) to the host.
    pub async fn notify_host(&mut self, method: &str, params: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }
}

/// Scripted response action returned by a [`ScriptedPlugin`] request handler.
#[derive(Debug, Clone)]
pub enum ScriptedReply {
    /// Reply with a JSON-RPC `result` payload.
    Result(Value),
    /// Reply with a JSON-RPC `error` object.
    Error(RpcError),
    /// Write a raw NDJSON line instead of a structured JSON-RPC response.
    Raw(String),
    /// Close the peer stream immediately without replying.
    Close,
    /// Leave the request unanswered so the client hits its timeout.
    Hang,
}

type RequestHandler = Box<dyn Fn(Value) -> ScriptedReply + Send + Sync>;

/// In-memory scripted plugin server backed by [`tokio::io::duplex`] for deterministic tests.
pub struct ScriptedPlugin {
    manifest: PluginManifest,
    timeout: Option<Duration>,
    config: Value,
    callback: Arc<dyn HostCallback>,
    handlers: BTreeMap<String, RequestHandler>,
}

impl ScriptedPlugin {
    /// Creates a scripted plugin that answers `initialize` with `manifest`.
    pub fn new(manifest: PluginManifest) -> Self {
        Self {
            manifest,
            timeout: Some(DEFAULT_SCRIPTED_TIMEOUT),
            config: Value::Null,
            callback: Arc::new(NoopHostCallback),
            handlers: BTreeMap::new(),
        }
    }

    /// Overrides the per-request RPC timeout used by the connected [`PluginClient`].
    #[must_use]
    pub fn with_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.timeout = timeout.into();
        self
    }

    /// Sets the opaque plugin configuration forwarded in `initialize`.
    #[must_use]
    pub fn with_config(mut self, config: Value) -> Self {
        self.config = config;
        self
    }

    /// Sets the [`HostCallback`] used by the connected [`PluginClient`].
    #[must_use]
    pub fn with_callback(mut self, callback: Arc<dyn HostCallback>) -> Self {
        self.callback = callback;
        self
    }

    /// Registers a handler for incoming JSON-RPC requests matching `method`.
    #[must_use]
    pub fn on_request<F>(mut self, method: impl Into<String>, handler: F) -> Self
    where
        F: Fn(Value) -> ScriptedReply + Send + Sync + 'static,
    {
        self.handlers.insert(method.into(), Box::new(handler));
        self
    }

    /// Spawns the in-memory peer task and connects a [`PluginClient`] over a duplex stream.
    pub async fn connect(self) -> Result<PluginClient, PluginError> {
        let Self {
            manifest,
            timeout,
            config,
            callback,
            handlers,
        } = self;

        Self::from_peer(config, timeout, callback, move |mut peer| async move {
            while let Some(msg) = peer.read_message().await {
                let Some(method) = msg.get("method").and_then(Value::as_str) else {
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);

                let reply = if let Some(handler) = handlers.get(method) {
                    handler(params)
                } else if method == "initialize" {
                    ScriptedReply::Result(
                        serde_json::to_value(&manifest).expect("serialize plugin manifest"),
                    )
                } else if method == "shutdown" {
                    peer.respond_ok(&id, json!({})).await;
                    break;
                } else {
                    ScriptedReply::Error(RpcError::method_not_found(method))
                };

                match reply {
                    ScriptedReply::Result(value) => peer.respond_ok(&id, value).await,

                    ScriptedReply::Error(err) => peer.respond_err(&id, &err).await,

                    ScriptedReply::Raw(line) => peer.write_raw(&line).await,

                    ScriptedReply::Close => break,

                    ScriptedReply::Hang => while peer.read_message().await.is_some() {},
                }
            }
        })
        .await
    }

    /// Connects a [`PluginClient`] to a custom async peer driver over an in-memory duplex stream.
    pub async fn from_peer<F, Fut>(
        config: Value,
        timeout: impl Into<Option<Duration>>,
        callback: Arc<dyn HostCallback>,
        driver: F,
    ) -> Result<PluginClient, PluginError>
    where
        F: FnOnce(PluginPeer) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (client_io, peer_io) = tokio::io::duplex(DUPLEX_BUF_SIZE);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (peer_read, peer_write) = tokio::io::split(peer_io);

        tokio::spawn(driver(PluginPeer::new(peer_read, peer_write)));

        PluginClient::from_io(client_read, client_write, config, timeout, callback).await
    }
}
