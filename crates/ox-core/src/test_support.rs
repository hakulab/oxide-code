//! Shared test helpers for `ox-core` and workspace tests.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream;
use indoc::indoc;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf};

use crate::agent::{Agent, AgentConfig};
use crate::catalog::{CatalogModel, InputModality};
use crate::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire};
#[cfg(test)]
use crate::config::ProviderConfig;
use crate::config::ProviderWire;
use crate::message::{Message, ToolSpec};
use crate::plugin::{
    HostCallback, NoopHostCallback, PluginClient, PluginConfig, PluginError, PluginManifest,
    RpcError,
};
use crate::session::{SessionRecord, SessionStore};
use crate::state::{StateStore, ToolEvent, UsageEvent};
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};

/// Synthetic model identifier for model-agnostic tests.
pub const TEST_MODEL: &str = "test-model";

/// Alternate synthetic model identifier for tests verifying model overrides or switching.
pub const TEST_MODEL_ALT: &str = "test-model-alt";

/// Synthetic provider identifier for provider-agnostic tests.
pub const TEST_PROVIDER: &str = "test-provider";

const DUPLEX_BUF_SIZE: usize = 64 * 1024;
const DEFAULT_SCRIPTED_TIMEOUT: Duration = Duration::from_secs(5);

/// Scripted outcome for a single [`Wire::stream`] turn in [`ScriptedWire`].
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
        self.config.max_turns = max_turns;
        self
    }

    /// Sets the system prompt on the agent configuration.
    #[must_use]
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.config.system = Some(system.into());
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

/// Returns the path to a shared test fixture script under `crates/ox-core/tests/fixtures/`.
pub fn fixture_script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Builder for a [`PluginConfig`] backed by `tests/fixtures/restart_plugin.sh`.
pub struct RestartPluginFixture {
    name: String,
    count_file: PathBuf,
    fail_spawns: Option<(u32, u32)>,
    crash_first_tool: bool,
    content_prefix: Option<String>,
    with_ping_tool: bool,
}

impl RestartPluginFixture {
    /// Creates a fixture config for `name` recording spawn counts in `count_file`.
    pub fn new(name: impl Into<String>, count_file: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            count_file: count_file.into(),
            fail_spawns: None,
            crash_first_tool: false,
            content_prefix: None,
            with_ping_tool: false,
        }
    }

    /// Exits with status 1 immediately on spawns within `min..=max`.
    #[must_use]
    pub fn fail_spawns(mut self, min: u32, max: u32) -> Self {
        self.fail_spawns = Some((min, max));
        self
    }

    /// Exits with status 1 on the first spawn's `tool/call` request.
    #[must_use]
    pub fn crash_first_tool(mut self) -> Self {
        self.crash_first_tool = true;
        self
    }

    /// Sets the prefix returned in `tool/call` results (`"{prefix}-{spawn_count}"`).
    #[must_use]
    pub fn content_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.content_prefix = Some(prefix.into());
        self
    }

    /// Advertises a `ping` tool in the plugin's `initialize` manifest.
    #[must_use]
    pub fn with_ping_tool(mut self) -> Self {
        self.with_ping_tool = true;
        self
    }

    /// Builds the [`PluginConfig`] for spawning the fixture script.
    pub fn build(self) -> PluginConfig {
        let mut command = vec![
            "sh".to_owned(),
            fixture_script("restart_plugin.sh")
                .to_string_lossy()
                .into_owned(),
            self.name.clone(),
            self.count_file.to_string_lossy().into_owned(),
        ];
        if let Some((min, max)) = self.fail_spawns {
            command.push("--fail-spawns".to_owned());
            command.push(format!("{min}-{max}"));
        }
        if self.crash_first_tool {
            command.push("--crash-first-tool".to_owned());
        }
        if let Some(prefix) = self.content_prefix {
            command.push("--content-prefix".to_owned());
            command.push(prefix);
        }
        if self.with_ping_tool {
            command.push("--with-ping-tool".to_owned());
        }
        PluginConfig {
            name: self.name,
            command,
            enabled: None,
            timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: Value::Null,
        }
    }
}

/// Polls `path` until it contains a newline-terminated non-zero Unix PID, failing after 5 seconds.
pub async fn wait_for_pid_file(path: &Path) -> Pid {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && raw.ends_with('\n')
            && let Ok(pid) = raw.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(pid)
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Polls until process `pid` no longer exists (`Errno::SRCH`), panicking with `context` if it
/// stays alive beyond 400 ms.
pub async fn assert_process_exits(pid: Pid, context: &str) {
    for _ in 0..40 {
        if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{context}: process {} still alive", pid.as_raw_nonzero());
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

/// Minimal [`Tool`] stub returning `ToolOutput::ok("ok")` for tests.
pub struct StubTool {
    name: String,
    description: String,
    deferred: bool,
    read_only: bool,
}

impl StubTool {
    /// Creates an eager stub tool named `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: "stub tool".into(),
            deferred: false,
            read_only: false,
        }
    }

    /// Overrides the tool description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Marks the stub tool as deferred so its schema is loaded on demand.
    #[must_use]
    pub fn deferred(mut self) -> Self {
        self.deferred = true;
        self
    }

    /// Marks the stub tool as read-only so it passes `read_only` tool filtering.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

#[async_trait]
impl Tool for StubTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: json!({ "type": "object" }),
            deferred: self.deferred,
            read_only: self.read_only,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok("ok"))
    }
}

/// Reads all recorded [`UsageEvent`] rows from `store` in insertion order.
pub fn read_usage_events(store: &StateStore) -> Vec<UsageEvent> {
    let mut stmt = store
        .conn()
        .prepare(indoc! {"
            SELECT
                ts_ms, session_id, provider, model,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, cost_micros, duration_ms, ttft_ms, is_error
            FROM usage_events
            ORDER BY id ASC
        "})
        .expect("prepare usage_events query");
    stmt.query_map([], |row| {
        let input_tokens: i64 = row.get(4)?;
        let output_tokens: i64 = row.get(5)?;
        let cache_read_tokens: i64 = row.get(6)?;
        let cache_write_tokens: i64 = row.get(7)?;
        let reasoning_tokens: i64 = row.get(8)?;
        let is_error: i64 = row.get(12)?;
        Ok(UsageEvent {
            ts_ms: row.get(0)?,
            session_id: row.get(1)?,
            provider: row.get(2)?,
            model: row.get(3)?,
            input_tokens: u64::try_from(input_tokens).unwrap_or(0),
            output_tokens: u64::try_from(output_tokens).unwrap_or(0),
            cache_read_tokens: u64::try_from(cache_read_tokens).unwrap_or(0),
            cache_write_tokens: u64::try_from(cache_write_tokens).unwrap_or(0),
            reasoning_tokens: u64::try_from(reasoning_tokens).unwrap_or(0),
            cost_micros: row.get(9)?,
            duration_ms: row.get(10)?,
            ttft_ms: row.get(11)?,
            is_error: is_error != 0,
        })
    })
    .expect("query usage_events")
    .collect::<Result<Vec<_>, _>>()
    .expect("collect usage_events")
}

/// Reads all recorded [`ToolEvent`] rows from `store` in insertion order.
pub fn read_tool_events(store: &StateStore) -> Vec<ToolEvent> {
    let mut stmt = store
        .conn()
        .prepare(indoc! {"
            SELECT ts_ms, session_id, tool_name, is_error, duration_ms, output_bytes
            FROM tool_events
            ORDER BY id ASC
        "})
        .expect("prepare tool_events query");
    stmt.query_map([], |row| {
        let is_error: i64 = row.get(3)?;
        Ok(ToolEvent {
            ts_ms: row.get(0)?,
            session_id: row.get(1)?,
            tool_name: row.get(2)?,
            is_error: is_error != 0,
            duration_ms: row.get(4)?,
            output_bytes: row.get(5)?,
        })
    })
    .expect("query tool_events")
    .collect::<Result<Vec<_>, _>>()
    .expect("collect tool_events")
}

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
        protocol_version: None,
        supported_protocol_versions: Vec::new(),
        capabilities: crate::plugin::PluginCapabilities::default(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
        services: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;
    use tempfile::tempdir;

    use super::*;
    use crate::agent::AgentEvent;

    #[tokio::test]
    async fn scripted_wire_turn_builders_and_agent_builder_roundtrip() {
        let dir = tempdir().expect("create tempdir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn_with_usage(
            "hello", 7, 3,
        )]));
        let agent = AgentTestBuilder::new(dir.path())
            .wire(Arc::clone(&wire) as Arc<dyn Wire>)
            .model(TEST_MODEL_ALT)
            .max_turns(3)
            .system("stay concise")
            .build();

        let events: Vec<AgentEvent> = agent
            .run(
                vec![Message::user("hi")],
                crate::agent::RunOptions::default(),
            )
            .collect()
            .await;
        assert!(matches!(&events[0], AgentEvent::TextDelta(t) if t == "hello"));
        assert!(matches!(
            &events[1],
            AgentEvent::TurnUsage(u) if u.input_tokens == 7 && u.output_tokens == 3
        ));

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, TEST_MODEL_ALT);
        assert_eq!(requests[0].system.as_deref(), Some("stay concise"));
    }

    #[test]
    fn session_seed_populates_metadata_messages_and_compactions() {
        let store = SessionSeed::new("s-1")
            .title("Seeded")
            .model(TEST_MODEL_ALT)
            .working_dir("/tmp/proj")
            .message(Message::user("first"))
            .messages([Message::assistant("second")])
            .compaction(0, "summary", "manual")
            .into_store();

        let record = store
            .get_session("s-1")
            .expect("get session")
            .expect("session exists");
        assert_eq!(record.title, "Seeded");
        assert_eq!(record.model, TEST_MODEL_ALT);
        assert_eq!(record.working_dir, "/tmp/proj");

        let messages = store.load_messages("s-1").expect("load messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].message, Message::user("first"));
        assert_eq!(messages[1].message, Message::assistant("second"));

        let latest = store
            .latest_compaction("s-1")
            .expect("latest compaction")
            .expect("compaction exists");
        assert_eq!(latest.up_to_seq, 0);
        assert_eq!(latest.summary, "summary");
        assert_eq!(latest.trigger, "manual");
    }
}
