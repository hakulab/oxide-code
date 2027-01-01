//! Shared test harness, mock wires, stub tools, and helpers for `ox-acp` stdio integration tests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::stream;
use indoc::indoc;
use ox_acp::{AcpSession, AcpSessionRequest, SessionFactory, SessionHost, SessionHostConfig};
use ox_core::agent::Agent;
use ox_core::catalog::ModelCatalog;
use ox_core::client::{ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire};
use ox_core::config::{AttachmentsConfig, ModelConfig, ProviderConfig, ProviderWire};
use ox_core::doctor::{DoctorReport, DoctorRunner};
use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent, HookRunner};
use ox_core::message::{ContentBlock, Message};
use ox_core::plugin::{PluginCommand, PluginCommandArg, PluginManager, PluginManifest};
use ox_core::session::SessionStore;
use ox_core::skills::{SKILL_FILENAME, SkillRegistry};
use ox_core::subagent::{ConfigModelResolver, ResolvedModelTarget};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedPlugin, ScriptedReply, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT,
    events_turn, text_turn,
};
use ox_core::tools::{ToolContext, ToolRegistry};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWriteExt as _, BufReader, DuplexStream, ReadBuf, duplex};
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub(super) fn compaction_wire() -> Arc<dyn Wire> {
    Arc::new(ScriptedWire::from_turns([
        text_turn("history reply"),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 900,
                output_tokens: 100,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::ToolCall {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "note.txt" }),
                thought_signature: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        events_turn([
            ResponseEvent::Usage(Usage {
                input_tokens: 950,
                output_tokens: 50,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }),
            ResponseEvent::TextDelta("turn2".to_owned()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]),
    ]))
}

pub(super) fn assert_session_id(value: &str) {
    let parts: Vec<&str> = value.split('-').collect();
    assert_eq!(
        parts.len(),
        3,
        "expected generate_session_id() 3-segment format, got `{value}`"
    );
    assert!(
        parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_hexdigit())),
        "expected non-empty hex segments in session id, got `{value}`"
    );
}

pub(super) struct NotifyingBlockingWire(pub(super) Arc<tokio::sync::Notify>);

#[async_trait]
impl Wire for NotifyingBlockingWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        self.0.notify_one();
        let pending = stream::pending();
        Ok(Box::pin(pending))
    }
}

pub(super) fn permission_option_ids(perm_req: &Value) -> Vec<&str> {
    perm_req["params"]["options"]
        .as_array()
        .expect("options array")
        .iter()
        .filter_map(|opt| opt["optionId"].as_str())
        .collect()
}

pub(super) fn redact_session_id(mut value: Value, session_id: &str) -> Value {
    if let Some(sid) = value.pointer_mut("/params/sessionId")
        && sid.as_str() == Some(session_id)
    {
        *sid = Value::String("<session-id>".to_owned());
    }
    value
}

pub(super) fn redact_workdir(mut value: Value, workdir: &str) -> Value {
    if let Some(locations) = value
        .pointer_mut("/params/update/locations")
        .and_then(Value::as_array_mut)
    {
        for loc in locations {
            if let Some(path) = loc.get_mut("path")
                && let Some(raw) = path.as_str()
                && let Some(rest) = raw.strip_prefix(workdir)
            {
                *path = Value::String(format!("<workdir>{rest}"));
            }
        }
    }
    value
}

pub(super) struct StubBashTool;

#[async_trait]
impl ox_core::tools::Tool for StubBashTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "bash".into(),
            description: "Runs a stub shell command.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("command".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let cmd = args["command"].as_str().unwrap_or_default();
        Ok(ox_core::tools::ToolOutput::ok(format!("ran:{cmd}")))
    }
}

pub(super) struct StubDiffTool {
    pub(super) name: &'static str,
    pub(super) start_line: Option<usize>,
    pub(super) old_text: Option<&'static str>,
    pub(super) new_text: &'static str,
    pub(super) diff: &'static str,
}

#[async_trait]
impl ox_core::tools::Tool for StubDiffTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: self.name.into(),
            description: "Emits a structured diff display payload.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let path = args["path"].as_str().unwrap_or("file.txt");
        let mut block = json!({
            "type": "diff",
            "path": path,
            "new_text": self.new_text,
            "content": self.diff,
        });
        if let Some(start_line) = self.start_line {
            block["start_line"] = json!(start_line);
        }
        if let Some(old_text) = self.old_text {
            block["old_text"] = json!(old_text);
        }
        Ok(
            ox_core::tools::ToolOutput::ok(format!("updated {path}")).with_display(json!({
                "blocks": [block]
            })),
        )
    }
}

pub(super) fn collect_message_text(messages: &[Message]) -> String {
    messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) struct StubDoctorRunner {
    pub(super) report: DoctorReport,
}

#[async_trait]
impl DoctorRunner for StubDoctorRunner {
    async fn run(&self) -> std::result::Result<DoctorReport, String> {
        Ok(self.report.clone())
    }
}

pub(super) fn make_test_skills(
    root: &std::path::Path,
    include_hidden: bool,
) -> Result<Arc<SkillRegistry>> {
    let skills_root = root.join("skills");
    let visible_dir = skills_root.join("review");
    std::fs::create_dir_all(&visible_dir)?;
    std::fs::write(
        visible_dir.join(SKILL_FILENAME),
        indoc! {"
            ---
            name: review
            description: Review code changes
            user-invocable: true
            ---
            Check correctness and edge cases.
        "},
    )?;
    if include_hidden {
        let hidden_dir = skills_root.join("internal");
        std::fs::create_dir_all(&hidden_dir)?;
        std::fs::write(
            hidden_dir.join(SKILL_FILENAME),
            indoc! {"
                ---
                name: internal
                description: Internal helper
                user-invocable: false
                ---
                Internal only.
            "},
        )?;
    }
    Ok(Arc::new(SkillRegistry::discover(&[skills_root])))
}

pub(super) async fn connect_restartable_helper_plugin() -> Arc<ox_core::plugin::PluginClient> {
    let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let list_calls_cb = Arc::clone(&list_calls);
    let mut manifest = PluginManifest::new("helper", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "ping".into(),
        description: "Ping helper".into(),
        default_keybinding: None,
        arguments: vec![],
    });
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/list", move |_| {
                let n = list_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut cmds = vec![json!({
                    "name": "ping",
                    "description": "Ping helper",
                    "arguments": []
                })];
                if n >= 4 {
                    cmds.push(json!({
                        "name": "pong",
                        "description": "Added after restart",
                        "arguments": [{ "name": "target", "required": true }]
                    }));
                }
                ScriptedReply::Result(json!({ "commands": cmds }))
            })
            .connect()
            .await
            .expect("connect helper plugin"),
    )
}

pub(super) fn command_names(commands: &Value) -> Vec<&str> {
    commands
        .as_array()
        .expect("commands array")
        .iter()
        .map(|c| c["name"].as_str().expect("name"))
        .collect()
}

pub(super) async fn assert_restarted_pong_updates(
    harness: &mut TestHarness,
    expected_sessions: [&str; 2],
) -> Result<()> {
    let mut refreshed = Vec::new();
    for _ in 0..2 {
        let frame = harness.read().await?;
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        let cmds = &frame["params"]["update"]["availableCommands"];
        assert!(command_names(cmds).contains(&"helper:pong"));
        let pong = cmds
            .as_array()
            .expect("commands")
            .iter()
            .find(|c| c["name"] == "helper:pong")
            .expect("helper:pong");
        assert_eq!(pong["input"]["hint"], "<target>");
        refreshed.push(
            frame["params"]["sessionId"]
                .as_str()
                .expect("sid")
                .to_owned(),
        );
    }
    for sid in expected_sessions {
        assert!(refreshed.iter().any(|seen| seen == sid));
    }
    Ok(())
}

pub(super) async fn send_prompt_and_read_reply(
    harness: &mut TestHarness,
    id: u64,
    session_id: &str,
    command: &str,
    expected_prefix_updates: &[&str],
) -> Result<String> {
    harness.send_prompt(id, session_id, json!(command)).await?;
    for &expected_update in expected_prefix_updates {
        let frame = harness.read().await?;
        assert_eq!(frame["params"]["update"]["sessionUpdate"], expected_update);
    }
    let chunk = harness.read().await?;
    assert_eq!(
        chunk["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    let text = chunk["params"]["update"]["content"]["text"]
        .as_str()
        .expect("chunk text")
        .to_owned();
    let done = harness.read().await?;
    assert_eq!(
        (&done["id"], &done["result"]["stopReason"]),
        (&json!(id), &json!("end_turn"))
    );
    Ok(text)
}

pub(super) async fn connect_dash_display_plugin() -> Arc<PluginManager> {
    let mut manifest = PluginManifest::new("dash", "0.1.0");
    manifest.commands.push(PluginCommand {
        name: "status".into(),
        description: "Show status".into(),
        default_keybinding: None,
        arguments: vec![],
    });
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("command/invoke", |_| {
                ScriptedReply::Result(json!({
                    "content": "Dashboard: healthy",
                    "mode": "markdown"
                }))
            })
            .connect()
            .await
            .expect("connect dash plugin"),
    );
    Arc::new(PluginManager::from_clients(vec![plugin]))
}

pub(super) async fn connect_compact_and_prompt_plugins() -> Arc<PluginManager> {
    let mut compact_manifest = PluginManifest::new("compactor", "0.1.0");
    compact_manifest.compaction = true;
    let compactor = Arc::new(
        ScriptedPlugin::new(compact_manifest)
            .on_request("compaction/compact", |_| {
                ScriptedReply::Result(json!({ "summary": "Manual summary of history" }))
            })
            .connect()
            .await
            .expect("connect compactor"),
    );

    let mut helper_manifest = PluginManifest::new("helper", "0.1.0");
    helper_manifest.commands.push(PluginCommand {
        name: "draft".into(),
        description: "Draft a response".into(),
        default_keybinding: None,
        arguments: vec![PluginCommandArg {
            name: "topic".into(),
            description: None,
            required: false,
        }],
    });
    let helper = Arc::new(
        ScriptedPlugin::new(helper_manifest)
            .on_request("command/invoke", |params| {
                let args = params["args"].as_str().unwrap_or("");
                ScriptedReply::Result(json!({
                    "content": format!("Drafted prompt for {args}"),
                    "mode": "prompt"
                }))
            })
            .connect()
            .await
            .expect("connect helper"),
    );
    Arc::new(PluginManager::from_clients(vec![compactor, helper]))
}

pub(super) fn make_two_provider_model_resolver(wire: Arc<dyn Wire>) -> Arc<ConfigModelResolver> {
    let mut providers = BTreeMap::new();
    for name in ["test-provider", "alt-provider"] {
        providers.insert(
            name.to_owned(),
            ProviderConfig {
                wire: ProviderWire::OpenAi,
                base_url: Some("https://example.com/v1".to_owned()),
                api_key: Some("test-key".to_owned()),
                api_key_file: None,
                auth_plugin: None,
                auth_account: None,
                auth_command: None,
                extra_headers: BTreeMap::new(),
                wire_hints: ox_core::config::ProviderWireHints::default(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
        );
    }
    let mut models = BTreeMap::new();
    models.insert(
        "primary".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    models.insert(
        "secondary".to_owned(),
        ModelConfig {
            provider: "alt-provider".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        display_name: Some(TEST_MODEL.to_owned()),
        provider: Some("test-provider".to_owned()),
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        pricing: None,
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    Arc::new(ConfigModelResolver::new(
        wire,
        Some("test-provider".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        ModelCatalog::default(),
    ))
}

pub(super) struct GatedTool {
    pub(super) started: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    pub(super) release: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
}

#[async_trait]
impl ox_core::tools::Tool for GatedTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "gate_tool".into(),
            description: "Waits until released by test.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        if let Some(tx) = self.started.lock().expect("lock started").take() {
            _ = tx.send(());
        }
        let rx = self.release.lock().expect("lock release").take();
        if let Some(rx) = rx {
            _ = rx.await;
        }
        Ok(ox_core::tools::ToolOutput::ok("released"))
    }
}

pub(super) fn session_end_marker_hooks(marker: &std::path::Path) -> HookRunner {
    HookRunner::new(vec![HookConfig {
        event: HookEvent::SessionEnd,
        matchers: Vec::new(),
        command: vec![
            "sh".to_owned(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/session_end.sh").to_owned(),
            marker.display().to_string(),
        ],
        timeout_ms: Some(5_000),
        on_error: HookErrorPolicy::default(),
    }])
}

pub(super) struct FnSessionFactory<F>(Mutex<F>);

impl<F> FnSessionFactory<F>
where
    F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
{
    pub(super) fn new(factory: F) -> Self {
        Self(Mutex::new(factory))
    }
}

#[async_trait]
impl<F> SessionFactory for FnSessionFactory<F>
where
    F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
{
    async fn create_session(&self, req: AcpSessionRequest) -> Result<AcpSession> {
        self.0.lock().expect("lock session factory")(req)
    }
}

pub(super) struct TestHarness {
    client_tx: Option<DuplexStream>,
    client_rx: BufReader<DuplexStream>,
    server_task: JoinHandle<Result<()>>,
}

impl TestHarness {
    pub(super) fn spawn_with_factory<F>(factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        Self::spawn_with_limit(AttachmentsConfig::default().max_bytes, factory)
    }

    pub(super) fn spawn_with_limit<F>(attachment_max_bytes: usize, factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        Self::spawn_with_config(SessionHostConfig::stdio(attachment_max_bytes), factory)
    }

    pub(super) fn spawn_with_config<F>(config: SessionHostConfig, factory: F) -> Self
    where
        F: FnMut(AcpSessionRequest) -> Result<AcpSession> + Send + 'static,
    {
        let (client_tx, server_rx) = duplex(16 * 1024);
        let (server_tx, client_rx) = duplex(16 * 1024);
        let host = SessionHost::new(config, Arc::new(FnSessionFactory::new(factory)));
        let server_task =
            tokio::spawn(async move { host.serve_connection(server_rx, server_tx, None).await });
        Self {
            client_tx: Some(client_tx),
            client_rx: BufReader::new(client_rx),
            server_task,
        }
    }

    pub(super) fn spawn_with_store(
        store: Arc<Mutex<SessionStore>>,
        wire: Arc<dyn Wire>,
        default_cwd: PathBuf,
    ) -> Self {
        let mut config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
        config.session_store = Some(store);
        Self::spawn_with_config(config, move |req| {
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        })
    }

    pub(super) fn spawn_with_wire(wire: Arc<dyn Wire>, default_cwd: PathBuf) -> Self {
        Self::spawn_with_factory(move |req| {
            Ok(AcpSession::new(make_agent(
                Arc::clone(&wire),
                req.cwd.unwrap_or_else(|| default_cwd.clone()),
            )))
        })
    }

    pub(super) fn spawn_with_wire_and_counter(
        wire: Arc<dyn Wire>,
        default_cwd: PathBuf,
    ) -> (Self, watch::Receiver<usize>) {
        let (client_tx, server_rx) = duplex(16 * 1024);
        let (server_tx, client_rx) = duplex(16 * 1024);
        let (bytes_tx, bytes_rx) = watch::channel(0usize);
        let counting_rx = CountingReader {
            inner: server_rx,
            bytes_read: bytes_tx,
            total: 0,
        };
        let config = SessionHostConfig::stdio(AttachmentsConfig::default().max_bytes);
        let host = SessionHost::new(
            config,
            Arc::new(FnSessionFactory::new(move |req| {
                Ok(AcpSession::new(make_agent(
                    Arc::clone(&wire),
                    req.cwd.unwrap_or_else(|| default_cwd.clone()),
                )))
            })),
        );
        let server_task =
            tokio::spawn(async move { host.serve_connection(counting_rx, server_tx, None).await });
        (
            Self {
                client_tx: Some(client_tx),
                client_rx: BufReader::new(client_rx),
                server_task,
            },
            bytes_rx,
        )
    }

    pub(super) async fn send(&mut self, value: &Value) -> Result<()> {
        let tx = self
            .client_tx
            .as_mut()
            .ok_or_else(|| anyhow!("client_tx already closed"))?;
        ox_jsonrpc::write_message(tx, value).await?;
        Ok(())
    }

    pub(super) async fn send_rpc(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<()> {
        let mut req = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            req["params"] = params;
        }
        self.send(&req).await
    }

    pub(super) async fn new_session(&mut self, id: u64) -> Result<String> {
        self.send_rpc(id, "session/new", None).await?;
        let resp = self.read().await?;
        assert_eq!(resp["id"], id);
        let session_id = resp["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        _ = self.expect_available_commands_update(&session_id).await?;
        Ok(session_id)
    }

    pub(super) async fn expect_available_commands_update(
        &mut self,
        session_id: &str,
    ) -> Result<Value> {
        let frame = self.read().await?;
        assert_eq!(frame["method"], "session/update");
        assert_eq!(frame["params"]["sessionId"], session_id);
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        Ok(frame["params"]["update"]["availableCommands"].clone())
    }

    pub(super) async fn send_set_config_option(
        &mut self,
        id: u64,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<()> {
        self.send_rpc(
            id,
            "session/set_config_option",
            Some(json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            })),
        )
        .await
    }

    pub(super) async fn send_prompt(
        &mut self,
        id: u64,
        session_id: &str,
        prompt: Value,
    ) -> Result<()> {
        self.send_rpc(
            id,
            "session/prompt",
            Some(json!({ "sessionId": session_id, "prompt": prompt })),
        )
        .await
    }

    pub(super) async fn send_cancel(&mut self, id: u64, session_id: &str) -> Result<()> {
        self.send_rpc(
            id,
            "session/cancel",
            Some(json!({ "sessionId": session_id })),
        )
        .await
    }

    pub(super) async fn send_permission_outcome(
        &mut self,
        id: &str,
        option_id: &str,
    ) -> Result<()> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": { "outcome": "selected", "optionId": option_id }
            }
        }))
        .await
    }

    pub(super) async fn send_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let tx = self
            .client_tx
            .as_mut()
            .ok_or_else(|| anyhow!("client_tx already closed"))?;
        tx.write_all(bytes).await?;
        tx.flush().await?;
        Ok(())
    }

    pub(super) async fn read(&mut self) -> Result<Value> {
        let line = ox_jsonrpc::read_line(&mut self.client_rx)
            .await?
            .ok_or_else(|| anyhow!("unexpected EOF from server"))?;
        Ok(serde_json::from_str(&line)?)
    }

    pub(super) fn close(&mut self) {
        self.client_tx.take();
    }

    pub(super) async fn shutdown(mut self, id: u64) -> Result<()> {
        self.send_rpc(id, "shutdown", None).await?;
        loop {
            let frame = self.read().await?;
            if frame.get("id") == Some(&json!(id)) {
                assert_eq!(frame["result"], json!({}));
                break;
            }
        }
        self.finish().await
    }

    pub(super) async fn finish(mut self) -> Result<()> {
        self.close();
        self.server_task.await?
    }
}

struct CountingReader {
    inner: DuplexStream,
    bytes_read: watch::Sender<usize>,
    total: usize,
}

impl AsyncRead for CountingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let delta = buf.filled().len().saturating_sub(before);
            if delta > 0 {
                self.total += delta;
                self.bytes_read.send_replace(self.total);
            }
        }
        poll
    }
}

pub(super) fn make_agent(wire: Arc<dyn Wire>, cwd: PathBuf) -> Agent {
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubReadTool));
    AgentTestBuilder::new(cwd).wire(wire).tools(tools).build()
}

pub(super) fn make_test_model_resolver(wire: Arc<dyn Wire>) -> Arc<ConfigModelResolver> {
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "test-model"
        name = "Primary Test"
        provider_wire = "openai"
        context_window = 128000
        max_output_tokens = 16384
        supports_reasoning = true
        supported_efforts = ["low", "medium", "high"]

        [[models]]
        id = "test-model-alt"
        name = "Plain Alt"
        provider_wire = "openai"
        context_window = 64000
        max_output_tokens = 8192
        supports_reasoning = false
    "#})
    .expect("parse catalog");

    let mut providers = BTreeMap::new();
    providers.insert(
        "test-provider".to_owned(),
        ProviderConfig {
            wire: ProviderWire::OpenAi,
            base_url: Some("https://example.com/v1".to_owned()),
            api_key: Some("test-key".to_owned()),
            api_key_file: None,
            auth_plugin: None,
            auth_account: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            wire_hints: ox_core::config::ProviderWireHints::default(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        },
    );

    let mut models = BTreeMap::new();
    models.insert(
        "primary".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );
    models.insert(
        "plain".to_owned(),
        ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
        },
    );

    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: Some("Primary Test".to_owned()),
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };

    Arc::new(ConfigModelResolver::new(
        wire,
        Some("test-provider".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        catalog,
    ))
}

pub(super) struct StubWriteTool;

#[async_trait]
impl ox_core::tools::Tool for StubWriteTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "write_stub".into(),
            description: "Mutating stub tool for mode tests.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        Ok(ox_core::tools::ToolOutput::ok("written"))
    }
}

pub(super) struct StubReadTool;

#[async_trait]
impl ox_core::tools::Tool for StubReadTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "read".into(),
            description: "Reads a file relative to cwd.".into(),
            input_schema: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
            deferred: false,
            read_only: true,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        let path = args["path"]
            .as_str()
            .ok_or_else(|| ox_core::tools::ToolError::InvalidArgs("missing path".into()))?;
        let content = std::fs::read_to_string(ctx.resolve_path(path))?;
        Ok(ox_core::tools::ToolOutput::ok(content))
    }
}

pub(super) struct ChannelWire {
    pub(super) rx: Mutex<Option<tokio::sync::mpsc::Receiver<ResponseEvent>>>,
}

#[async_trait]
impl Wire for ChannelWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        let rx = self
            .rx
            .lock()
            .expect("lock rx")
            .take()
            .expect("single turn");
        let stream = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|ev| (Ok(ev), rx))
        });
        Ok(Box::pin(stream))
    }
}

pub(super) struct TwoPhaseWire {
    pub(super) first_reply: Mutex<Option<String>>,
    pub(super) second_rx: Mutex<Option<tokio::sync::mpsc::Receiver<ResponseEvent>>>,
    pub(super) third_reply: Mutex<Option<String>>,
}

#[async_trait]
impl Wire for TwoPhaseWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        if let Some(reply) = self.first_reply.lock().expect("lock first").take() {
            return Ok(Box::pin(stream::iter(vec![
                Ok(ResponseEvent::TextDelta(reply)),
                Ok(ResponseEvent::Done(StopReason::EndTurn)),
            ])));
        }
        if let Some(rx) = self.second_rx.lock().expect("lock second").take() {
            let stream = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|ev| (Ok(ev), rx))
            });
            return Ok(Box::pin(stream));
        }
        let reply = self
            .third_reply
            .lock()
            .expect("lock third")
            .take()
            .expect("third turn");
        Ok(Box::pin(stream::iter(vec![
            Ok(ResponseEvent::TextDelta(reply)),
            Ok(ResponseEvent::Done(StopReason::EndTurn)),
        ])))
    }
}

pub(super) struct BlockingWire;

#[async_trait]
impl Wire for BlockingWire {
    async fn stream(&self, _req: Request) -> std::result::Result<EventStream, ClientError> {
        let pending = stream::pending();
        Ok(Box::pin(pending))
    }
}

pub(super) struct BlockingTool {
    pub(super) started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    pub(super) dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[async_trait]
impl ox_core::tools::Tool for BlockingTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: "block_forever".into(),
            description: "Blocks until cancelled.".into(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
    ) -> std::result::Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        if let Some(tx) = self.started.lock().expect("lock started").take() {
            _ = tx.send(());
        }
        let _guard = DropNotifier(self.dropped.lock().expect("lock dropped").take());
        std::future::pending::<()>().await;
        Ok(ox_core::tools::ToolOutput::ok("unreachable"))
    }
}

struct DropNotifier(Option<tokio::sync::oneshot::Sender<()>>);

impl Drop for DropNotifier {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            _ = tx.send(());
        }
    }
}
