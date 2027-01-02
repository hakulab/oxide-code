//! Shared test helpers for `ox-core` and workspace tests.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use ox_sys::sync::lock_unpoisoned;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader, DuplexStream};

use crate::agent::{Agent, AgentConfig};
use crate::catalog::{CatalogModel, InputModality};
use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire};
use crate::config::ProviderWire;
#[cfg(test)]
use crate::config::{ProviderConfig, ProviderWireHints};
#[cfg(test)]
use crate::hooks::{HookConfig, HookErrorPolicy, HookEvent};
use crate::message::{ContentBlock, Message, ToolSpec};
use crate::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginConfig, PluginError, PluginManifest,
    RpcError,
};
use crate::session::{SessionRecord, SessionStore};
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

pub use ox_sys::process::{assert_process_exits, grandchild_script, wait_for_pid_file};

/// Synthetic model identifier for model-agnostic tests.
pub const TEST_MODEL: &str = "test-model";

/// Alternate synthetic model identifier for tests verifying model overrides or switching.
pub const TEST_MODEL_ALT: &str = "test-model-alt";

/// Synthetic provider identifier for provider-agnostic tests.
pub const TEST_PROVIDER: &str = "test-provider";

const DUPLEX_BUF_SIZE: usize = 64 * 1024;
const DEFAULT_SCRIPTED_TIMEOUT: Duration = Duration::from_secs(5);

/// Scripted outcome for a single [`Wire::stream`] turn in [`ScriptedWire`] or [`RoutingWire`].
pub type ScriptedTurn = Result<Vec<Result<ResponseEvent, ClientError>>, ClientError>;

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

    /// Creates a wire with no scripted turns.
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    /// Creates a wire from any iterable of [`ScriptedTurn`] values.
    pub fn from_turns(turns: impl IntoIterator<Item = ScriptedTurn>) -> Self {
        Self::new(turns.into_iter().collect())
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

/// Deterministic in-memory [`Wire`] that routes scripted turns and records requests by
/// [`Request::system`].
pub struct RoutingWire {
    queues: Mutex<BTreeMap<String, VecDeque<ScriptedTurn>>>,
    recorded: Mutex<BTreeMap<String, Vec<Request>>>,
}

impl RoutingWire {
    /// Creates a wire that pops scripted turns from the queue matching each [`Request::system`].
    pub fn new(queues: BTreeMap<String, Vec<ScriptedTurn>>) -> Self {
        let queues = queues
            .into_iter()
            .map(|(key, turns)| (key, VecDeque::from(turns)))
            .collect();
        Self {
            queues: Mutex::new(queues),
            recorded: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns a snapshot of every [`Request`] recorded for `key`.
    pub fn recorded_for(&self, key: &str) -> Vec<Request> {
        lock_unpoisoned(&self.recorded)
            .get(key)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Wire for RoutingWire {
    async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
        let key = req
            .system
            .clone()
            .expect("RoutingWire expects system prompt to identify peer");
        lock_unpoisoned(&self.recorded)
            .entry(key.clone())
            .or_default()
            .push(req);

        let turn = lock_unpoisoned(&self.queues)
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("no scripted turn remaining for peer `{key}`"));
        turn.map(|events| Box::pin(stream::iter(events)) as EventStream)
    }
}

/// Returns the `(content, is_error)` pair of the first [`ContentBlock::ToolResult`] in `req`
/// matching `target_id`.
pub fn find_tool_result<'a>(req: &'a Request, target_id: &str) -> Option<(&'a str, bool)> {
    req.messages.iter().find_map(|msg| {
        msg.content.iter().find_map(|block| match block {
            ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
            } if call_id == target_id => Some((content.as_str(), *is_error)),
            _ => None,
        })
    })
}

/// Builds a [`ScriptedTurn`] that emits a single text delta followed by `EndTurn`.
pub fn text_turn(text: impl Into<String>) -> ScriptedTurn {
    events_turn([
        ResponseEvent::TextDelta(text.into()),
        ResponseEvent::Done(StopReason::EndTurn),
    ])
}

/// Builds a [`ScriptedTurn`] that emits a text delta, token usage, and `EndTurn`.
pub fn text_turn_with_usage(
    text: impl Into<String>,
    input_tokens: u64,
    output_tokens: u64,
) -> ScriptedTurn {
    events_turn([
        ResponseEvent::TextDelta(text.into()),
        ResponseEvent::Usage(Usage {
            input_tokens,
            output_tokens,
            ..Usage::default()
        }),
        ResponseEvent::Done(StopReason::EndTurn),
    ])
}

/// Builds a [`ScriptedTurn`] that emits a single tool call followed by `ToolUse`.
pub fn tool_call_turn(
    id: impl Into<String>,
    name: impl Into<String>,
    arguments: Value,
) -> ScriptedTurn {
    events_turn([
        ResponseEvent::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            thought_signature: None,
            wire: None,
        },
        ResponseEvent::Done(StopReason::ToolUse),
    ])
}

/// Builds a [`ScriptedTurn`] from an explicit sequence of successful [`ResponseEvent`] items.
pub fn events_turn(events: impl IntoIterator<Item = ResponseEvent>) -> ScriptedTurn {
    Ok(events.into_iter().map(Ok).collect())
}

/// Builds a [`ScriptedTurn`] from a stream of [`Result<ResponseEvent, ClientError>`] items,
/// allowing mid-stream error injection.
pub fn stream_events_turn(
    events: impl IntoIterator<Item = Result<ResponseEvent, ClientError>>,
) -> ScriptedTurn {
    Ok(events.into_iter().collect())
}

/// Builds a [`ScriptedTurn`] that fails immediately when [`Wire::stream`] is called.
pub fn error_turn(err: ClientError) -> ScriptedTurn {
    Err(err)
}

/// Builder for constructing a test [`Agent`] with sensible defaults (`TEST_MODEL`, empty tools,
/// empty [`ScriptedWire`]).
pub struct AgentTestBuilder {
    cwd: PathBuf,
    wire: Option<Arc<dyn Wire>>,
    tools: Option<Arc<ToolRegistry>>,
    config: AgentConfig,
}

impl AgentTestBuilder {
    /// Creates a builder rooted at `cwd` with [`TEST_MODEL`] and no tools or scripted turns.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            wire: None,
            tools: None,
            config: AgentConfig::new(TEST_MODEL),
        }
    }

    /// Sets the [`Wire`] implementation used by the agent.
    #[must_use]
    pub fn wire(mut self, wire: Arc<dyn Wire>) -> Self {
        self.wire = Some(wire);
        self
    }

    /// Configures a [`ScriptedWire`] populated with `turns`.
    #[must_use]
    pub fn turns(self, turns: impl IntoIterator<Item = ScriptedTurn>) -> Self {
        self.wire(Arc::new(ScriptedWire::from_turns(turns)))
    }

    /// Sets the [`ToolRegistry`] used by the agent.
    #[must_use]
    pub fn tools(self, tools: ToolRegistry) -> Self {
        self.tools_arc(Arc::new(tools))
    }

    /// Sets a shared [`ToolRegistry`] used by the agent.
    #[must_use]
    pub fn tools_arc(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Replaces the entire [`AgentConfig`].
    #[must_use]
    pub fn config(mut self, config: AgentConfig) -> Self {
        self.config = config;
        self
    }

    /// Overrides the configured model identifier.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.config.model = model.into();
        self
    }

    /// Overrides the maximum number of turns per run.
    #[must_use]
    pub fn max_turns(mut self, max_turns: usize) -> Self {
        self.config.max_turns = Some(max_turns);
        self
    }

    /// Sets the system prompt on the agent configuration.
    #[must_use]
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.config.system = Some(system.into());
        self
    }

    /// Overrides the [`SessionMode`](crate::permissions::SessionMode) on the agent configuration.
    #[must_use]
    pub fn session_mode(mut self, mode: crate::permissions::SessionMode) -> Self {
        self.config.session_mode = mode;
        self
    }

    /// Builds the configured [`Agent`].
    pub fn build(self) -> Agent {
        Agent::new(
            self.wire
                .unwrap_or_else(|| Arc::new(ScriptedWire::empty()) as Arc<dyn Wire>),
            self.tools.unwrap_or_else(|| Arc::new(ToolRegistry::new())),
            ToolContext::new(self.cwd),
            self.config,
        )
    }
}

/// Builder for seeding a test session inside an in-memory or existing [`SessionStore`].
#[derive(Debug, Clone)]
pub struct SessionSeed {
    id: String,
    title: String,
    model: String,
    working_dir: String,
    messages: Vec<Message>,
    compactions: Vec<(i64, String, String)>,
}

impl SessionSeed {
    /// Creates a seed for a session named `id` with [`TEST_MODEL`] and `"/work"` as defaults.
    pub fn new(id: impl Into<String>) -> Self {
        let id = id.into();
        Self {
            title: id.clone(),
            id,
            model: TEST_MODEL.into(),
            working_dir: "/work".into(),
            messages: Vec::new(),
            compactions: Vec::new(),
        }
    }

    /// Sets the session title.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Sets the session model identifier.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Sets the session working directory.
    #[must_use]
    pub fn working_dir(mut self, working_dir: impl Into<String>) -> Self {
        self.working_dir = working_dir.into();
        self
    }

    /// Appends a single message to the seeded session.
    #[must_use]
    pub fn message(mut self, message: Message) -> Self {
        self.messages.push(message);
        self
    }

    /// Appends `messages` in order to the seeded session.
    #[must_use]
    pub fn messages(mut self, messages: impl IntoIterator<Item = Message>) -> Self {
        self.messages.extend(messages);
        self
    }

    /// Records a compaction boundary at `up_to_seq` with `summary` and `trigger`.
    #[must_use]
    pub fn compaction(
        mut self,
        up_to_seq: i64,
        summary: impl Into<String>,
        trigger: impl Into<String>,
    ) -> Self {
        self.compactions
            .push((up_to_seq, summary.into(), trigger.into()));
        self
    }

    /// Inserts this session, its messages, and any compaction records into `store`.
    pub fn seed_into(self, store: &SessionStore) -> SessionRecord {
        let record = store
            .create_session(&self.id, &self.title, &self.model, &self.working_dir)
            .expect("create seeded session");
        for message in &self.messages {
            store
                .append_message(&self.id, message)
                .expect("append seeded message");
        }
        for (up_to_seq, summary, trigger) in &self.compactions {
            store
                .record_compaction(&self.id, *up_to_seq, summary, trigger)
                .expect("record seeded compaction");
        }
        record
    }

    /// Opens an in-memory [`SessionStore`], seeds this session into it, and returns the store.
    pub fn into_store(self) -> SessionStore {
        let store = SessionStore::open_in_memory().expect("open in-memory session store");
        _ = self.seed_into(&store);
        store
    }

    /// Opens an in-memory [`SessionStore`] wrapped in `Arc<Mutex<_>>` and seeds this session.
    pub fn into_shared_store(self) -> Arc<Mutex<SessionStore>> {
        Arc::new(Mutex::new(self.into_store()))
    }
}

/// Plugin-side handle to an in-memory NDJSON JSON-RPC stream paired with a [`PluginClient`].
pub struct PluginPeer {
    reader: BufReader<DuplexStream>,
    writer: DuplexStream,
}

impl PluginPeer {
    fn new(reader: DuplexStream, writer: DuplexStream) -> Self {
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    /// Consumes the peer and returns its independent reader and writer streams.
    pub fn into_parts(self) -> (BufReader<DuplexStream>, DuplexStream) {
        (self.reader, self.writer)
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
        let (client_read, peer_write) = tokio::io::duplex(DUPLEX_BUF_SIZE);
        let (peer_read, client_write) = tokio::io::duplex(DUPLEX_BUF_SIZE);

        tokio::spawn(driver(PluginPeer::new(peer_read, peer_write)));

        PluginClient::from_io(client_read, client_write, config, timeout, callback).await
    }
}

/// How the grandchild handles SIGTERM.
#[derive(Clone, Copy)]
pub enum GrandchildMode {
    Normal,
    Trapped,
}

/// Builds a shell command that records a grandchild's PID.
pub fn grandchild_command(pid_file: &Path, mode: GrandchildMode) -> String {
    let quote = |path: &Path| path.to_string_lossy().replace('\'', r"'\''");
    let fixture = quote(&grandchild_script());
    let pid_file = quote(pid_file);
    match mode {
        GrandchildMode::Normal => format!("sh '{fixture}' '{pid_file}'"),
        GrandchildMode::Trapped => format!("sh '{fixture}' --trapped '{pid_file}'"),
    }
}

/// Builder for a [`PluginConfig`] backed by `tests/fixtures/restart_plugin.sh`.
pub struct RestartPluginFixture {
    name: String,
    command: Vec<String>,
}

impl RestartPluginFixture {
    /// Creates a fixture config for `name` recording spawn counts in `count_file`.
    pub fn new(name: impl Into<String>, count_file: impl Into<PathBuf>) -> Self {
        let name = name.into();
        let command = vec![
            "sh".to_owned(),
            fixture_script("restart_plugin.sh")
                .to_string_lossy()
                .into_owned(),
            name.clone(),
            count_file.into().to_string_lossy().into_owned(),
        ];
        Self { name, command }
    }

    /// Exits with status 1 immediately on spawns within `min..=max`.
    #[must_use]
    pub fn fail_spawns(mut self, min: u32, max: u32) -> Self {
        self.command.push("--fail-spawns".to_owned());
        self.command.push(format!("{min}-{max}"));
        self
    }

    /// Exits with status 1 on the first spawn's `tool/call` request.
    #[must_use]
    pub fn crash_first_tool(mut self) -> Self {
        self.command.push("--crash-first-tool".to_owned());
        self
    }

    /// Exits immediately after replying to `initialize` on the first spawn.
    #[must_use]
    pub fn exit_after_first_init(mut self) -> Self {
        self.command.push("--exit-after-first-init".to_owned());
        self
    }

    /// Writes `marker_file` and hangs before replying to `initialize` on spawns after the first.
    #[must_use]
    pub fn hang_init_after_first(mut self, marker_file: impl Into<PathBuf>) -> Self {
        self.command.push("--hang-init-after-first".to_owned());
        self.command
            .push(marker_file.into().to_string_lossy().into_owned());
        self
    }

    /// Records the number of `tool/call` requests received across spawns in `call_count_file`.
    #[must_use]
    pub fn call_count_file(mut self, call_count_file: impl Into<PathBuf>) -> Self {
        self.command.push("--call-count-file".to_owned());
        self.command
            .push(call_count_file.into().to_string_lossy().into_owned());
        self
    }

    /// Sets the prefix returned in `tool/call` results (`"{prefix}-{spawn_count}"`).
    #[must_use]
    pub fn content_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.command.push("--content-prefix".to_owned());
        self.command.push(prefix.into());
        self
    }

    /// Advertises a read-only `ping` tool in the plugin's `initialize` manifest.
    #[must_use]
    pub fn with_ping_tool(mut self) -> Self {
        self.command.push("--with-ping-tool".to_owned());
        self
    }

    /// Advertises a mutating (`read_only: false`) `write` tool in the plugin's manifest.
    #[must_use]
    pub fn with_write_tool(mut self) -> Self {
        self.command.push("--with-write-tool".to_owned());
        self
    }

    /// Advertises `ping` as `read_only: false` on spawns after the first.
    #[must_use]
    pub fn downgrade_ping_after_first(mut self) -> Self {
        self.command.push("--downgrade-ping-after-first".to_owned());
        self
    }

    /// Omits `ping` from the plugin's manifest on spawns after the first.
    #[must_use]
    pub fn remove_ping_after_first(mut self) -> Self {
        self.command.push("--remove-ping-after-first".to_owned());
        self
    }

    /// Advertises additional capabilities after the first launch.
    #[must_use]
    pub fn change_capabilities(mut self) -> Self {
        self.command.push("--change-capabilities".to_owned());
        self
    }

    /// Builds the [`PluginConfig`] for spawning the fixture script.
    pub fn build(self) -> PluginConfig {
        PluginConfig {
            name: self.name,
            command: self.command,
            enabled: None,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }
}

/// Returns the path to a shared test fixture script under `crates/ox-core/tests/fixtures/`.
pub fn fixture_script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[cfg(test)]
pub(crate) fn command_hook(
    event: HookEvent,
    matcher: Option<&str>,
    command: Vec<String>,
) -> HookConfig {
    HookConfig {
        event,
        matchers: matcher.map(str::to_owned).into_iter().collect(),
        command,
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
}

#[cfg(test)]
pub(crate) fn hook_response(response: &str) -> Vec<String> {
    vec!["printf".into(), "%s".into(), response.into()]
}

#[cfg(test)]
pub(crate) fn mock_hook_command(args: &[&str]) -> Vec<String> {
    let mut command = vec![
        "sh".into(),
        fixture_script("mock_hook.sh").display().to_string(),
    ];
    command.extend(args.iter().map(|arg| (*arg).to_owned()));
    command
}

/// Returns a minimal [`CatalogModel`] using [`TEST_MODEL`] and [`ProviderWire::OpenAi`].
pub fn test_catalog_model(
    modalities: Vec<InputModality>,
    max_attachment_bytes: Option<u64>,
) -> CatalogModel {
    CatalogModel {
        id: TEST_MODEL.into(),
        name: None,
        wire: ProviderWire::OpenAi,
        context_window: 128_000,
        max_output_tokens: 4_096,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: modalities,
        max_attachment_bytes,
        pricing: None,
    }
}

type StubExecuteFuture = Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send>>;
type StubExecuteHandler = Box<dyn Fn(Value) -> StubExecuteFuture + Send + Sync>;

/// Minimal [`Tool`] stub returning configurable output and counting executions for tests.
pub struct StubTool {
    spec: ToolSpec,
    output: String,
    available: AtomicBool,
    calls: AtomicUsize,
    execute: Option<StubExecuteHandler>,
}

impl StubTool {
    /// Creates an eager stub tool named `name` that returns `"ok"`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            spec: ToolSpec {
                name: name.into(),
                description: "stub tool".into(),
                input_schema: json!({ "type": "object" }),
                deferred: false,
                read_only: false,
                parallel_safe: false,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            },
            output: "ok".to_owned(),
            available: AtomicBool::new(true),
            calls: AtomicUsize::new(0),
            execute: None,
        }
    }

    /// Overrides the tool description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.spec.description = description.into();
        self
    }

    /// Overrides the text returned by [`Tool::execute`].
    #[must_use]
    pub fn with_output(mut self, output: impl Into<String>) -> Self {
        self.output = output.into();
        self
    }

    /// Registers a custom async handler for [`Tool::execute`].
    ///
    /// Execution counts are still incremented before invoking `handler`.
    #[must_use]
    pub fn on_execute<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ToolOutput, ToolError>> + Send + 'static,
    {
        self.execute = Some(Box::new(move |args| Box::pin(handler(args))));
        self
    }

    /// Marks the stub tool as deferred so its schema is loaded on demand.
    #[must_use]
    pub fn deferred(mut self) -> Self {
        self.spec.deferred = true;
        self
    }

    /// Marks the stub tool as read-only so it passes `read_only` tool filtering.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.spec.read_only = true;
        self
    }

    /// Marks the stub tool as safe to execute concurrently with other parallel-safe tool calls.
    #[must_use]
    pub fn parallel_safe(mut self) -> Self {
        self.spec.parallel_safe = true;
        self
    }

    /// Marks the stub tool as subagent-only so it is hidden from the root agent.
    #[must_use]
    pub fn subagent_only(mut self) -> Self {
        self.spec.subagent_only = true;
        self
    }

    /// Sets whether the tool is currently available to the agent.
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::Relaxed);
    }

    /// Returns the number of times [`Tool::execute`] has been called on this stub.
    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn is_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }

    async fn execute(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(handler) = &self.execute {
            handler(args).await
        } else {
            Ok(ToolOutput::ok(self.output.clone()))
        }
    }
}

/// Returns a [`ProviderConfig`] for `wire` with all optional fields cleared and `no_proxy` off.
#[cfg(test)]
pub(crate) fn test_provider_config(wire: ProviderWire) -> ProviderConfig {
    ProviderConfig {
        wire,
        base_url: None,
        api_key: None,
        api_key_file: None,
        auth_plugin: None,
        auth_account: None,
        auth_command: None,
        extra_headers: BTreeMap::new(),
        wire_hints: ProviderWireHints::default(),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        proxy_url: None,
        proxy_url_file: None,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    }
}

/// Returns a minimal [`PluginManifest`] named `name` at version `"0.1.0"` with empty capabilities.
#[cfg(test)]
pub(crate) fn test_manifest(name: &str) -> PluginManifest {
    PluginManifest::new(name, "0.1.0")
}

/// Installs a process-wide no-op `tracing` subscriber that reports all callsites enabled.
///
/// Without a global subscriber, attaching a single scoped subscriber sets `EXISTS = true` while
/// leaving `tracing-core`'s `has_just_one` cache shortcut active, allowing a parallel test's
/// `&NONE` dispatcher to cache `INTEREST_NEVER` globally and silence scoped subscribers.
pub fn ensure_global_tracing_enabled() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        _ = tracing::subscriber::set_global_default(RecordingSubscriber(None));
    });
}

/// Scoped `tracing` subscriber that records formatted event `message` fields.
pub struct RecordingSubscriber(Option<Arc<Mutex<Vec<String>>>>);

impl RecordingSubscriber {
    /// Creates a recording subscriber and its shared message buffer, installing a global no-op
    /// subscriber first so parallel tests cannot poison callsite interest caches.
    #[must_use]
    pub fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        ensure_global_tracing_enabled();
        let events = Arc::new(Mutex::new(Vec::new()));
        (Self(Some(Arc::clone(&events))), events)
    }
}

impl tracing::Subscriber for RecordingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(String);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let Some(events) = &self.0 else {
            return;
        };
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        if !visitor.0.is_empty() {
            events.lock().expect("lock events").push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}
