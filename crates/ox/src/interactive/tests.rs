use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indoc::{formatdoc, indoc};
use ox_core::catalog::ModelCatalog;
use ox_core::client::{ReasoningEffort, ResponseEvent, StopReason, Wire};
use ox_core::config::{ProviderConfig, ProviderWire};
use ox_core::hooks::{HookRunner, PermissionDecision};
use ox_core::message::Message;
use ox_core::permissions::{AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE, SessionMode as PermMode};
use ox_core::plugin::{
    HOST_METHOD_COMPLETE, HOST_METHOD_INVOKE_TOOL, HostCallback as _, HostCompleteResult,
    HostInvokeToolResult,
};
use ox_core::session::SessionStore;
use ox_core::subagent::{INVOKE_SUBAGENT_TOOL_NAME, ModelResolver as _};
use ox_core::test_support::{
    AgentTestBuilder, ScriptedWire, TEST_MODEL, TEST_MODEL_ALT, events_turn, text_turn,
};
use ox_core::trust::TrustDecision;
use ox_tui::{
    App, DoctorCheckStatus, DoctorRunner as _, PreparedPlugins, SinglePluginReloadOutcome, Theme,
};
use tempfile::{NamedTempFile, TempDir};

use super::{
    AcpSessionFactory, ChatBuildOptions, WorkspaceDoctorRunner, attach_chat_session,
    build_chat_agent, resolve_theme, resolve_themes_dir, resolve_tui_preset,
};
use crate::doctor::DoctorArgs;
use crate::runtime::{
    ModelRuntime, RawTuiConfig, ResolvedRuntime, SubagentRuntimeConfig, WorkspaceExtensions,
};
use crate::test_support::{DISABLE_OFFICIAL_PLUGINS_TOML, mock_plugin_script};
use crate::workspace::{
    WorkspaceHostCallback, WorkspacePlugins, WorkspaceRuntime, shutdown_plugins,
};
use crate::{ChatArgs, ChatSessionArgs, ProviderArgs, WorkspaceArgs};

#[tokio::test]
async fn acp_session_factory_gates_project_overrides_on_cwd_trust() {
    let default_dir = TempDir::new().expect("default dir");
    let session_dir = TempDir::new().expect("session dir");
    let pkg_dir = TempDir::new().expect("package dir");
    let prompts_dir = session_dir.path().join(".ox").join("prompts");
    std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
    std::fs::write(
        prompts_dir.join("instructions.md"),
        indoc! {"
            {{default}}

            TRUSTED_ACP_OVERRIDE
        "},
    )
    .expect("write prompt override");
    std::fs::write(session_dir.path().join("AGENTS.md"), "PROJECT_ACP_AGENTS")
        .expect("write project AGENTS.md");
    std::fs::write(pkg_dir.path().join("AGENTS.md"), "PKG_ACP_AGENTS")
        .expect("write package AGENTS.md");

    for (trust_flag, expect_project) in [(false, false), (true, true)] {
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("ok")]));
        let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
        let mut runtime = test_resolved_runtime();
        runtime
            .extensions
            .instruction_files
            .push(pkg_dir.path().join("AGENTS.md"));
        let factory = AcpSessionFactory {
            ws: WorkspaceRuntime {
                workdir: default_dir.path().to_path_buf(),
                trust: TrustDecision::Untrusted,
                runtime,
                wire: Arc::clone(&wire_dyn),
            },
            plugins: WorkspacePlugins {
                host_callback: Arc::new(WorkspaceHostCallback::new(
                    default_dir.path().to_path_buf(),
                    wire_dyn,
                    TEST_MODEL.to_owned(),
                    None,
                    None,
                )),
                hook_runner: HookRunner::new(Vec::new()),
                clients: Vec::new(),
            },
            session_store: None,
            session_db: None,
            explicit_config: None,
            explicit_system: Some("BASE_ACP_PROMPT".to_owned()),
            cli_reasoning_effort: None,
            cli_mode: None,
            max_turns: None,
            trust_flag,
        };

        let mut client = AcpTestClient::spawn(factory);
        let session_id = client.new_session(1, session_dir.path()).await;
        client.prompt(2, &session_id, "hi").await;
        client.finish().await;

        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 1);
        let system = requests[0].system.as_deref().expect("system prompt");
        assert!(
            system.contains("PKG_ACP_AGENTS"),
            "package AGENTS.md should load regardless of workspace trust"
        );
        assert!(
            system.contains("BASE_ACP_PROMPT"),
            "explicit system prompt should be preserved"
        );
        assert_eq!(
            system.contains("PROJECT_ACP_AGENTS"),
            expect_project,
            "project AGENTS.md trust_flag={trust_flag}"
        );
        assert_eq!(
            system.contains("TRUSTED_ACP_OVERRIDE"),
            expect_project,
            "project prompt override trust_flag={trust_flag}"
        );
    }
}

#[tokio::test]
async fn acp_session_factory_wires_team_handle_and_mailbox_for_background_subagents() {
    let dir = TempDir::new().expect("temp dir");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([
        events_turn([
            ResponseEvent::ToolCall {
                id: "bg-bash-1".to_owned(),
                name: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "true" }),
                thought_signature: None,
                wire: None,
            },
            ResponseEvent::Done(StopReason::ToolUse),
        ]),
        text_turn("background complete"),
    ]));
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            runtime: test_resolved_runtime_with_worker(),
            wire,
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::clone(&host_callback),
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: None,
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: false,
    };

    let root_handler = RecordingPermissionHandler::new();
    let subagent_handler = RecordingPermissionHandler::new();

    let _session = factory
        .create_session(ox_acp::AcpSessionRequest {
            session_id: "test-session".to_owned(),
            cwd: None,
            permission_handler: Arc::clone(&root_handler)
                as Arc<dyn ox_core::agent::PermissionHandler>,
            subagent_permission_handler: Arc::clone(&subagent_handler)
                as Arc<dyn ox_core::agent::PermissionHandler>,
            tool_overrides: Vec::new(),
            elicitation_handler: None,
            mcp_servers: Vec::new(),
            capability_router: Arc::new(ox_acp::CapabilityRouter::new(
                "test-session".to_owned(),
                true,
            )),
            read_only: false,
            untrusted: false,
        })
        .await
        .expect("create_session should succeed");

    let val = host_callback
        .handle_request(
            HOST_METHOD_INVOKE_TOOL,
            serde_json::json!({
                "name": INVOKE_SUBAGENT_TOOL_NAME,
                "arguments": {
                    "prompt": "run in background",
                    "background": true,
                    "name": "bg-worker",
                },
                "session_id": "test-session",
            }),
        )
        .await
        .expect("host/invoke_tool should spawn background subagent");
    let res: HostInvokeToolResult =
        serde_json::from_value(val).expect("deserialize invoke_tool result");
    assert!(!res.is_error, "unexpected tool error: {}", res.content);
    assert!(
        res.content.contains("bg-worker"),
        "expected spawned agent name in output: {}",
        res.content
    );

    subagent_handler.wait_for("bash").await;

    let root_tools = root_handler.seen.lock().expect("lock root seen").clone();
    let subagent_tools = subagent_handler
        .seen
        .lock()
        .expect("lock subagent seen")
        .clone();
    assert_eq!(root_tools, vec![INVOKE_SUBAGENT_TOOL_NAME.to_owned()]);
    assert_eq!(subagent_tools, vec!["bash".to_owned()]);
}

#[tokio::test]
async fn acp_session_factory_syncs_host_callback_across_alternating_sessions() {
    let dir_a = TempDir::new().expect("dir a");
    let dir_b = TempDir::new().expect("dir b");

    let cwd_plugin = connect_echo_cwd_plugin().await;

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("a1"),
        text_turn("b1"),
        text_turn("a2"),
    ]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir_a.path().to_path_buf(),
        Arc::clone(&wire_dyn),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let allow_echo_cwd = HookRunner::new(vec![ox_core::hooks::HookConfig {
        event: ox_core::hooks::HookEvent::PermissionRequest,
        matchers: vec!["echo_cwd".to_owned()],
        command: vec![
            "printf".into(),
            r"%s\n".into(),
            r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#.into(),
        ],
        timeout_ms: Some(5_000),
        on_error: ox_core::hooks::HookErrorPolicy::default(),
    }]);
    host_callback.set_hooks(allow_echo_cwd.clone());
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir_a.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime: test_resolved_runtime(),
            wire: wire_dyn,
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::clone(&host_callback),
            hook_runner: allow_echo_cwd,
            clients: vec![Arc::clone(&cwd_plugin)],
        },
        session_store: None,
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: true,
    };

    let mut client = AcpTestClient::spawn(factory);
    let session_a = client.new_session(1, dir_a.path()).await;
    let session_b = client.new_session(2, dir_b.path()).await;
    let expected_a = dir_a.path().to_string_lossy().into_owned();
    let expected_b = dir_b.path().to_string_lossy().into_owned();

    for (id, sid, expected_cwd) in [
        (3, session_a.as_str(), expected_a.as_str()),
        (4, session_b.as_str(), expected_b.as_str()),
        (5, session_a.as_str(), expected_a.as_str()),
    ] {
        client.prompt(id, sid, "hi").await;
        let val = host_callback
            .handle_request(
                HOST_METHOD_INVOKE_TOOL,
                serde_json::json!({
                    "name": "echo_cwd",
                    "arguments": {},
                    "session_id": sid,
                }),
            )
            .await
            .expect("host/invoke_tool should succeed");
        let tool_res: HostInvokeToolResult =
            serde_json::from_value(val).expect("deserialize invoke_tool result");
        assert!(
            !tool_res.is_error,
            "turn {id} ({sid}): {}",
            tool_res.content
        );
        assert_eq!(tool_res.content, expected_cwd, "turn {id} ({sid})");
    }

    client.finish().await;
    _ = cwd_plugin.shutdown().await;
}

async fn connect_echo_cwd_plugin() -> Arc<ox_core::plugin::PluginClient> {
    Arc::new(
        ox_core::test_support::ScriptedPlugin::new(ox_core::plugin::PluginManifest {
            tools: vec![ox_protocol::plugin::ToolDefinition {
                name: "echo_cwd".to_owned(),
                description: "Return the tool call cwd".to_owned(),
                input_schema: serde_json::json!({ "type": "object" }),
                deferred: false,
                read_only: true,
                parallel_safe: true,
                backgroundable: false,
                subagent_only: false,
                display_arg: None,
            }],
            ..ox_core::plugin::PluginManifest::new("cwd-probe", "0.1.0")
        })
        .on_request("tool/call", |params| {
            let cwd = params
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            ox_core::test_support::ScriptedReply::Result(serde_json::json!({
                "content": cwd,
                "is_error": false,
            }))
        })
        .connect()
        .await
        .expect("connect cwd plugin"),
    )
}

#[tokio::test]
async fn acp_session_factory_persists_sessions_loadable_by_chat_resume() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let wire = Arc::new(ScriptedWire::from_turns([text_turn("hello from acp")]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire_dyn),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            runtime: test_resolved_runtime(),
            wire: wire_dyn,
        },
        plugins: WorkspacePlugins {
            host_callback,
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: Some(Arc::clone(&store)),
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: false,
    };

    let mut client = AcpTestClient::spawn(factory);
    let session_id = client.new_session(1, dir.path()).await;
    client.prompt(2, &session_id, "hi from acp").await;
    client.finish().await;

    let resume_mode = ChatSessionArgs {
        session: Some(session_id.clone()),
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid resume mode");
    let (app, agent, _) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(store),
        resume_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("chat should resume ACP-created session");

    assert_eq!(app.session_id(), Some(session_id.as_str()));
    assert_eq!(agent.session().map(|(_, id)| id), Some(session_id.as_str()));
    assert_eq!(
        app.messages(),
        &[
            Message::user("hi from acp"),
            Message::assistant("hello from acp")
        ]
    );
}

#[tokio::test]
async fn acp_session_factory_isolates_session_mode_across_sessions_and_prompts() {
    let dir_a = TempDir::new().expect("dir a");
    let dir_b = TempDir::new().expect("dir b");
    let db_dir = TempDir::new().expect("db dir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(db_dir.path().join("sessions.db")).expect("open store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("loaded-session", "Loaded", TEST_MODEL, "/tmp")
        .expect("create persisted session");

    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("reply-a"),
        text_turn("reply-b"),
        text_turn("reply-loaded"),
    ]));
    let wire_dyn = Arc::clone(&wire) as Arc<dyn Wire>;
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir_a.path().to_path_buf(),
        Arc::clone(&wire_dyn),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir_a.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime: test_resolved_runtime(),
            wire: wire_dyn,
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::clone(&host_callback),
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: Some(store),
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: Some(PermMode::Yolo),
        max_turns: None,
        trust_flag: true,
    };

    let read_mode = |cb: &WorkspaceHostCallback, sid: &str| {
        *cb.session_mode_handle_for(sid)
            .expect("registered session")
            .read()
            .unwrap()
    };
    let mut client = AcpTestClient::spawn(factory);
    let session_a = client.new_session(1, dir_a.path()).await;
    let mode_a_handle = host_callback
        .session_mode_handle_for(&session_a)
        .expect("session A registered");
    *mode_a_handle.write().unwrap() = PermMode::Plan;

    let session_b = client.new_session(2, dir_b.path()).await;
    assert_eq!(
        *mode_a_handle.read().unwrap(),
        PermMode::Plan,
        "creating session B must not wipe session A's Plan mode"
    );
    assert_eq!(
        read_mode(&host_callback, &session_b),
        PermMode::Yolo,
        "session B should start in the requested YOLO mode"
    );

    client.load_session(3, "loaded-session", dir_b.path()).await;
    assert_eq!(
        *mode_a_handle.read().unwrap(),
        PermMode::Plan,
        "loading another session must not wipe session A's Plan mode"
    );

    client.prompt(4, &session_a, "from A").await;
    assert_eq!(
        read_mode(&host_callback, &session_a),
        PermMode::Plan,
        "prompting session A must keep session A's Plan mode on host_callback"
    );

    client.prompt(5, &session_b, "from B").await;
    assert_eq!(
        read_mode(&host_callback, &session_b),
        PermMode::Yolo,
        "prompting session B must use session B's YOLO mode without leaking Plan mode"
    );

    client.prompt(6, "loaded-session", "from loaded").await;
    assert_eq!(
        read_mode(&host_callback, "loaded-session"),
        PermMode::Yolo,
        "loaded session should maintain its own independent mode"
    );
    assert_eq!(
        *mode_a_handle.read().unwrap(),
        PermMode::Plan,
        "session A's mode must remain Plan throughout"
    );

    client.finish().await;
}

#[tokio::test]
async fn acp_set_config_option_updates_host_callback_live_model_and_mode_handles() {
    let dir_a = tempfile::TempDir::new().expect("dir_a");
    let dir_b = tempfile::TempDir::new().expect("dir_b");
    let wire = Arc::new(ScriptedWire::from_turns([
        text_turn("host complete reply"),
        text_turn("reply from A"),
        text_turn("reply from B"),
    ]));
    let wire_dyn: Arc<dyn Wire> = wire.clone();
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir_a.path().to_path_buf(),
        Arc::clone(&wire_dyn),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let runtime = test_multi_model_runtime();

    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir_a.path().to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime,
            wire: wire_dyn,
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::clone(&host_callback),
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: None,
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: true,
    };

    let mut client = AcpTestClient::spawn(factory);
    let session_a = client.new_session(1, dir_a.path()).await;
    let manual = ox_core::permissions::SessionMode::Manual;
    let plan = ox_core::permissions::SessionMode::Plan;
    assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL, manual);

    client
        .set_config_option(2, &session_a, "model", "alt")
        .await;
    client
        .set_config_option(3, &session_a, "mode", "plan")
        .await;
    assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);

    let complete_res = ox_core::plugin::HostCallback::handle_request(
        host_callback.as_ref(),
        "host/complete",
        serde_json::json!({
            "prompt": "check switched model",
            "reasoning_effort": "low",
            "session_id": session_a,
        }),
    )
    .await
    .expect("host/complete after model switch");
    assert_eq!(complete_res["content"], "host complete reply");

    let session_b = client.new_session(4, dir_b.path()).await;
    assert_acp_session_callback_state(&host_callback, &session_b, TEST_MODEL, manual);
    assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);

    client.prompt(5, &session_a, "from A").await;
    client.prompt(6, &session_b, "from B").await;
    assert_acp_session_callback_state(&host_callback, &session_a, TEST_MODEL_ALT, plan);
    assert_acp_session_callback_state(&host_callback, &session_b, TEST_MODEL, manual);

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].model, TEST_MODEL_ALT);
    assert_eq!(recorded[1].model, TEST_MODEL_ALT);
    assert_eq!(recorded[2].model, TEST_MODEL);

    client.finish().await;
    assert!(host_callback.session_model(&session_a).is_none());
    assert!(host_callback.session_model(&session_b).is_none());
}

fn assert_acp_session_callback_state(
    host_callback: &WorkspaceHostCallback,
    sid: &str,
    model: &str,
    mode: ox_core::permissions::SessionMode,
) {
    assert_eq!(host_callback.session_model(sid).as_deref(), Some(model));
    let current_mode = *host_callback
        .session_mode_handle_for(sid)
        .expect("registered session")
        .read()
        .unwrap();
    assert_eq!(current_mode, mode);
}

struct AllowAllPermissionHandler;

#[async_trait::async_trait]
impl ox_core::agent::PermissionHandler for AllowAllPermissionHandler {
    async fn check(
        &self,
        _request: &ox_core::agent::PermissionRequest<'_>,
    ) -> ox_core::hooks::PermissionDecision {
        ox_core::hooks::PermissionDecision::Allow
    }
}

#[async_trait]
impl ox_acp::SessionFactory for AcpSessionFactory {
    async fn create_session(
        &self,
        req: ox_acp::AcpSessionRequest,
    ) -> anyhow::Result<ox_acp::AcpSession> {
        Self::create_session(self, req).await
    }
}

struct AcpTestClient {
    tx: tokio::io::DuplexStream,
    rx: tokio::io::BufReader<tokio::io::DuplexStream>,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl AcpTestClient {
    fn spawn(factory: AcpSessionFactory) -> Self {
        let (tx, server_rx) = tokio::io::duplex(16 * 1024);
        let (server_tx, client_rx) = tokio::io::duplex(16 * 1024);
        let mut config = ox_acp::SessionHostConfig::stdio(1024);
        if let Some(store) = &factory.session_store {
            config.session_store = Some(Arc::clone(store));
        }
        let host = ox_acp::SessionHost::new(config, Arc::new(factory));
        let server =
            tokio::spawn(async move { host.serve_connection(server_rx, server_tx, None).await });
        Self {
            tx,
            rx: tokio::io::BufReader::new(client_rx),
            server,
        }
    }

    async fn new_session(&mut self, id: u64, cwd: &Path) -> String {
        ox_jsonrpc::write_message(
            &mut self.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/new",
                "params": { "cwd": cwd },
            }),
        )
        .await
        .expect("send session/new");
        let line = ox_jsonrpc::read_line(&mut self.rx)
            .await
            .expect("read")
            .expect("response");
        let session_id = serde_json::from_str::<serde_json::Value>(&line).expect("json")["result"]
            ["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        let update_line = ox_jsonrpc::read_line(&mut self.rx)
            .await
            .expect("read")
            .expect("available_commands_update");
        let update: serde_json::Value = serde_json::from_str(&update_line).expect("json");
        assert_eq!(
            update["params"]["update"]["sessionUpdate"],
            "available_commands_update"
        );
        session_id
    }

    async fn prompt(&mut self, id: u64, session_id: &str, text: &str) {
        ox_jsonrpc::write_message(
            &mut self.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": text },
            }),
        )
        .await
        .expect("send prompt");
        while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg.get("id") == Some(&serde_json::json!(id)) {
                break;
            }
        }
    }

    async fn set_config_option(&mut self, id: u64, session_id: &str, config_id: &str, value: &str) {
        ox_jsonrpc::write_message(
            &mut self.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                },
            }),
        )
        .await
        .expect("send session/set_config_option");
        while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg.get("id") == Some(&serde_json::json!(id)) {
                assert!(
                    msg.get("error").is_none(),
                    "session/set_config_option failed: {msg}"
                );
                break;
            }
        }
    }

    async fn load_session(&mut self, id: u64, session_id: &str, cwd: &Path) {
        ox_jsonrpc::write_message(
            &mut self.tx,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/load",
                "params": { "sessionId": session_id, "cwd": cwd },
            }),
        )
        .await
        .expect("send session/load");
        while let Some(line) = ox_jsonrpc::read_line(&mut self.rx).await.expect("read") {
            let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
            if msg.get("id") == Some(&serde_json::json!(id)) {
                assert!(msg.get("error").is_none(), "session/load failed: {msg}");
                break;
            }
        }
    }

    async fn finish(self) {
        drop(self.tx);
        self.server.await.expect("join server").expect("server ok");
    }
}

#[tokio::test]
async fn build_chat_agent_resolves_builtin_and_configured_models() {
    let builtin_model = ModelCatalog::builtin()
        .models()
        .next()
        .expect("builtin catalog should not be empty")
        .id
        .clone();
    let (_agent, app, plugins) = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    model: Some(builtin_model.clone()),
                    system: Some("be concise".into()),
                    api_key: Some("test-key".into()),
                    reasoning_effort: Some(ReasoningEffort::Low),
                    ..ProviderArgs::default()
                },
                ..WorkspaceArgs::default()
            },
            session: ephemeral_session_args(),
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .expect("build_chat_agent should succeed");
    assert_eq!(app.model(), builtin_model);
    assert_eq!(app.theme(), &Theme::default());
    assert!(app.context_window().is_some());
    assert!(plugins.lock().expect("lock plugins").is_empty());

    let cfg_file = NamedTempFile::new().expect("create temp config");
    let cfg_toml = formatdoc! {r#"
        default_model = "fast"
        theme = "catppuccin-mocha"

        [providers.google]
        wire = "google"
        api_key = "test-key"

        [models.fast]
        provider = "google"
        model = "{TEST_MODEL}"
    "#};
    tokio::fs::write(cfg_file.path(), cfg_toml)
        .await
        .expect("write config");
    let project_dir = tempfile::tempdir().expect("create temp project dir");
    let ox_dir = project_dir.path().join(".ox");
    tokio::fs::create_dir_all(&ox_dir)
        .await
        .expect("create .ox dir");
    tokio::fs::write(
        ox_dir.join("models.toml"),
        formatdoc! {r#"
            [[models]]
            id = "{TEST_MODEL}"
            provider_wire = "google"
            context_window = 128000
            max_output_tokens = 16384
            supports_reasoning = true
            pricing = {{ input = 2.5, output = 10.0, cache_read = 0.25, cache_write = 3.0 }}
        "#},
    )
    .await
    .expect("write project models.toml");
    let (_agent, app, plugins) = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..ProviderArgs::default()
                },
                cwd: Some(project_dir.path().to_path_buf()),
                max_turns: None,
                trust: true,
                mode: None,
            },
            session: ephemeral_session_args(),
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .expect("build_chat_agent with config should succeed");
    assert_eq!(app.model(), TEST_MODEL);
    assert_eq!(
        app.theme(),
        &Theme::by_name("catppuccin-mocha").expect("builtin theme")
    );
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::High));
    assert_eq!(
        app.model_pricing(),
        Some(ox_core::catalog::ModelPricing {
            input: 2.5,
            output: 10.0,
            cache_read: 0.25,
            cache_write: 3.0,
        })
    );
    assert!(plugins.lock().expect("lock plugins").is_empty());
}

#[tokio::test]
async fn build_chat_agent_rejects_invalid_tui_sections() {
    let base = formatdoc! {r#"
        default_model = "fast"

        [providers.google]
        wire = "google"
        api_key = "test-key"

        [models.fast]
        provider = "google"
        model = "{TEST_MODEL}"
    "#};

    for (expected_msg, section) in [
        (
            "`preset` must be a string",
            indoc! {"
                [tui]
                preset = 123
            "},
        ),
        (
            "invalid `[tui]` configuration",
            indoc! {"
                [tui]
                unknown_field = true
            "},
        ),
        (
            "invalid `[statusline]` configuration",
            indoc! {r#"
                [statusline]
                enabled = "yes"
            "#},
        ),
        (
            "invalid `[keybindings]` configuration",
            indoc! {"
                [keybindings]
                quit = 123
            "},
        ),
    ] {
        let cfg_file = NamedTempFile::new().expect("create temp config");
        tokio::fs::write(cfg_file.path(), format!("{base}\n{section}"))
            .await
            .expect("write config");
        let err = build_chat_agent(
            ChatArgs {
                workspace: WorkspaceArgs {
                    provider: ProviderArgs {
                        config: Some(cfg_file.path().to_path_buf()),
                        ..ProviderArgs::default()
                    },
                    cwd: None,
                    max_turns: None,
                    trust: false,
                    mode: None,
                },
                session: ephemeral_session_args(),
                ..ChatArgs::default()
            },
            None,
            ChatBuildOptions::isolated_for_test(),
        )
        .await
        .err()
        .expect(expected_msg);
        assert!(
            err.to_string().contains(expected_msg),
            "expected `{expected_msg}`, got `{err:#}`"
        );
    }
}

#[tokio::test]
async fn build_chat_agent_rejects_missing_model() {
    let err = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs::default(),
                cwd: None,
                ..WorkspaceArgs::default()
            },
            session: ephemeral_session_args(),
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .err()
    .expect("missing model should fail");
    assert!(err.to_string().contains("pass --model"));
}

#[tokio::test]
async fn build_chat_agent_resolves_cli_and_config_session_mode_precedence() {
    let dir = TempDir::new().expect("temp dir");
    let cfg_path = dir.path().join("config.toml");

    let base_toml = formatdoc! {r#"
        default_model = "fast"

        [providers.google]
        wire = "google"
        api_key = "test-key"

        [models.fast]
        provider = "google"
        model = "{TEST_MODEL}"

        {DISABLE_OFFICIAL_PLUGINS_TOML}
    "#};
    let args = |mode| ChatArgs {
        workspace: WorkspaceArgs {
            provider: ProviderArgs {
                config: Some(cfg_path.clone()),
                ..ProviderArgs::default()
            },
            cwd: Some(dir.path().to_path_buf()),
            mode,
            ..WorkspaceArgs::default()
        },
        session: ephemeral_session_args(),
        ..ChatArgs::default()
    };
    std::fs::write(&cfg_path, &base_toml).expect("write config");
    let Err(err) = build_chat_agent(
        args(Some(PermMode::Auto)),
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    else {
        panic!("--mode auto must fail without a classifier");
    };
    assert!(
        err.to_string()
            .contains(AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE)
    );

    for (config, cli, expected) in [
        ("plan", None, PermMode::Plan),
        ("plan", Some(PermMode::Manual), PermMode::Manual),
        ("auto", None, PermMode::Manual),
    ] {
        let toml = formatdoc! {r#"
            session_mode = "{config}"
            {base_toml}
        "#};
        std::fs::write(&cfg_path, toml).expect("write config");
        let (agent, app, _) =
            build_chat_agent(args(cli), None, ChatBuildOptions::isolated_for_test())
                .await
                .expect("build chat");
        assert_eq!(agent.session_mode(), expected);
        assert_eq!(app.session_mode(), expected);
        assert_eq!(app.user_selected_session_mode(), config != "auto");
        assert_eq!(
            app.notices().iter().any(|notice| notice
                .message
                .contains(AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE)),
            config == "auto"
        );
    }
}

#[tokio::test]
async fn build_chat_agent_defers_plugin_startup_until_reloader_prepare_and_apply() {
    let dir = TempDir::new().expect("create temp dir");
    let prompt_marker = dir.path().join("prompt-queried");
    let shutdown_marker = dir.path().join("plugin-shutdown");
    let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;

    let (mut agent, mut app, plugins) = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    ..ProviderArgs::default()
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: None,
                trust: false,
                mode: None,
            },
            session: ephemeral_session_args(),
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .expect("build_chat_agent with plugins should succeed");

    assert!(
        plugins.lock().expect("lock plugins").is_empty(),
        "build_chat_agent must not block spawning plugins before entering TUI"
    );
    assert!(
        !prompt_marker.exists(),
        "plugins must not be spawned until background prepare() runs"
    );
    assert!(app.needs_startup_plugin_load());

    let reloader = app
        .take_plugin_reloader()
        .expect("chat app should attach WorkspacePluginReloader");
    let prepared = reloader.prepare(false).await.expect("prepare plugins");
    assert!(
        prompt_marker.exists(),
        "prepare() should spawn plugins and query prompt/sections"
    );
    let outcome = reloader.apply(&mut agent, prepared);
    assert!(outcome.failed.is_empty(), "failures: {:?}", outcome.failed);

    let clients = plugins.lock().expect("lock plugins").clone();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].manifest().name, "chat-plugin");

    shutdown_plugins(&clients).await;
    assert!(
        shutdown_marker.exists(),
        "shutdown_plugins should cleanly shut down chat plugins"
    );
}

#[tokio::test]
async fn build_chat_agent_skips_plugin_spawn_when_session_attach_fails() {
    let dir = TempDir::new().expect("create temp dir");
    let prompt_marker = dir.path().join("prompt-queried");
    let shutdown_marker = dir.path().join("plugin-shutdown");
    let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;
    let db_path = dir.path().join("sessions.db");

    let err = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    ..ProviderArgs::default()
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: None,
                trust: false,
                mode: None,
            },
            session: ChatSessionArgs {
                session: Some("missing-session".to_owned()),
                storage: crate::SessionStorageArgs {
                    session_db: Some(db_path),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .err()
    .expect("resuming missing session should fail");

    assert!(
        err.to_string()
            .contains("session not found: missing-session")
    );
    assert!(
        !prompt_marker.exists(),
        "plugins must not be spawned when attach_chat_session fails"
    );
}

#[test]
fn resolve_theme_loads_builtin_file_and_rejects_invalid() {
    assert_eq!(
        resolve_theme(None).expect("default theme"),
        Theme::default()
    );
    assert_eq!(
        resolve_theme(Some("catppuccin-mocha")).expect("builtin theme"),
        Theme::by_name("catppuccin-mocha").expect("builtin catppuccin-mocha")
    );

    let file = NamedTempFile::new().expect("create temp theme file");
    std::fs::write(
        file.path(),
        indoc! {r#"
            inherits = "catppuccin-latte"

            [chrome.border]
            fg = "cyan"
        "#},
    )
    .expect("write theme file");
    let loaded = resolve_theme(Some(file.path().to_str().expect("utf8 path"))).expect("file theme");
    assert_ne!(loaded, Theme::default());

    let err = resolve_theme(Some("/nonexistent/ox-theme.toml"))
        .expect_err("missing theme file must fail");
    assert!(err.to_string().contains("failed to load theme"));
}

#[test]
fn resolve_tui_preset_loads_builtin_file_and_rejects_invalid() {
    assert_eq!(resolve_tui_preset(None).expect("none preset"), None);

    for name in ["default", "ascii", "nerd"] {
        let table = resolve_tui_preset(Some(name))
            .expect("built-in preset")
            .expect("built-in preset table");
        assert!(!table.is_empty(), "built-in preset `{name}`");
    }

    let file = NamedTempFile::new().expect("create temp preset file");
    std::fs::write(
        file.path(),
        indoc! {r#"
            inherits = "ascii"

            [input]
            prompt = "$ "
        "#},
    )
    .expect("write preset file");
    let file_preset = resolve_tui_preset(Some(file.path().to_str().expect("utf8 path")))
        .expect("file preset")
        .expect("file preset table");
    assert_eq!(
        file_preset
            .get("input")
            .and_then(|v| v.get("prompt"))
            .and_then(toml::Value::as_str),
        Some("$ ")
    );

    for invalid in ["nonexistent-preset", "/nonexistent/ox-tui.toml"] {
        let err = resolve_tui_preset(Some(invalid)).expect_err("invalid preset must fail");
        assert!(
            err.to_string().contains("failed to load TUI preset"),
            "invalid `{invalid}`: {err:#}"
        );
    }
}

#[tokio::test]
async fn attach_chat_session_loads_prior_history_into_app_and_agent() {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("sessions.db");
    let store = SessionStore::open(&db_path).expect("open session store");
    store
        .create_session("session-42", "Chat resume", TEST_MODEL, "/tmp")
        .expect("create session");
    store
        .append_message("session-42", &Message::user("prior prompt"))
        .expect("append user message");
    store
        .append_message("session-42", &Message::assistant("prior reply"))
        .expect("append assistant message");
    drop(store);

    let expected = vec![
        Message::user("prior prompt"),
        Message::assistant("prior reply"),
    ];
    let reopened = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("reopen session store"),
    ));
    let resume_mode = ChatSessionArgs {
        session: Some("session-42".to_owned()),
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid resume mode");
    let (app, agent, title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(reopened),
        resume_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("attach_chat_session should resume existing session");

    assert_eq!(app.session_id(), Some("session-42"));
    assert_eq!(title.as_deref(), Some("Chat resume"));
    assert_eq!(app.messages(), expected.as_slice());
    assert_eq!(agent.session().map(|(_, id)| id), Some("session-42"));

    let (ephemeral_app, ephemeral_agent, ephemeral_title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        None,
        ephemeral_session_args()
            .to_mode()
            .expect("valid ephemeral mode")
            .as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("ephemeral attach_chat_session should succeed");
    assert_eq!(ephemeral_app.session_id(), None);
    assert_eq!(ephemeral_title, None);
    assert_eq!(ephemeral_app.messages(), []);
    assert!(ephemeral_agent.session().is_none());
}

#[tokio::test]
async fn attach_chat_session_defers_new_session_creation_until_first_turn() {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let new_mode = ChatSessionArgs {
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid new mode");

    let (app, agent, title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(Arc::clone(&store)),
        new_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("attach_chat_session for new session should succeed");

    assert_eq!(app.session_id(), None);
    assert!(app.session_store().is_some());
    assert!(agent.session().is_none());
    assert_eq!(title, None);
    let rows = store
        .lock()
        .expect("lock store")
        .list_sessions(ox_core::session::SessionArchiveFilter::All)
        .expect("list sessions");
    assert!(
        rows.is_empty(),
        "new interactive session must not insert a SQLite row before the first turn"
    );
}

#[tokio::test]
async fn attach_chat_session_pick_opens_resume_picker_without_creating_row() {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("sessions.db");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("open session store"),
    ));
    let pick_mode = ChatSessionArgs {
        resume: Some(None),
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid pick mode");

    let (app, agent, title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(Arc::clone(&store)),
        pick_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("attach_chat_session for pick mode should succeed");

    assert!(app.is_resume_picker_open());
    assert_eq!(app.session_id(), None);
    assert!(app.session_store().is_some());
    assert!(agent.session().is_none());
    assert_eq!(title, None);
    let rows = store
        .lock()
        .expect("lock store")
        .list_sessions(ox_core::session::SessionArchiveFilter::All)
        .expect("list sessions");
    assert!(
        rows.is_empty(),
        "--resume picker must not insert a SQLite row before a session is selected or started"
    );
}

#[tokio::test]
async fn attach_chat_session_resumes_by_flag_and_continues_latest() {
    let dir = TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("sessions.db");
    let store = SessionStore::open(&db_path).expect("open session store");
    store
        .create_session("session-a", "First", TEST_MODEL, "/tmp")
        .expect("create older session");
    store
        .append_message("session-a", &Message::user("first prompt"))
        .expect("append first prompt");
    store
        .create_session("session-b", "Latest", TEST_MODEL, "/tmp")
        .expect("create latest session");
    store
        .append_message("session-b", &Message::user("latest prompt"))
        .expect("append latest prompt");
    store
        .set_updated_at("session-a", 1_000)
        .expect("pin older timestamp");
    store
        .add_session_cost_micros("session-a", 12_500)
        .expect("seed older session cost");
    store
        .set_updated_at("session-b", 2_000)
        .expect("pin newer timestamp");
    store
        .add_session_cost_micros("session-b", 34_000)
        .expect("seed latest session cost");
    drop(store);

    let shared_store = Arc::new(std::sync::Mutex::new(
        SessionStore::open(&db_path).expect("reopen store"),
    ));

    let resume_mode = ChatSessionArgs {
        resume: Some(Some("session-a".to_owned())),
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path.clone()),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid resume mode");
    let (resumed_app, resumed_agent, resumed_title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(Arc::clone(&shared_store)),
        resume_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("attach_chat_session should resume via --resume <id>");
    assert!(!resumed_app.is_resume_picker_open());
    assert_eq!(resumed_app.session_id(), Some("session-a"));
    assert_eq!(resumed_app.session_cost_micros(), Some(12_500));
    assert_eq!(resumed_title.as_deref(), Some("First"));
    assert_eq!(resumed_app.messages(), &[Message::user("first prompt")]);
    assert_eq!(resumed_agent.session().map(|(_, id)| id), Some("session-a"));

    let continue_mode = ChatSessionArgs {
        continue_session: true,
        storage: crate::SessionStorageArgs {
            session_db: Some(db_path),
            ..Default::default()
        },
        ..Default::default()
    }
    .to_mode()
    .expect("valid continue mode");
    let (continued_app, continued_agent, continued_title) = attach_chat_session(
        App::new(TEST_MODEL),
        AgentTestBuilder::new(dir.path()).build(),
        Some(shared_store),
        continue_mode.as_ref(),
        TEST_MODEL,
        dir.path(),
    )
    .await
    .expect("attach_chat_session should continue latest via -c");
    assert!(!continued_app.is_resume_picker_open());
    assert_eq!(continued_app.session_id(), Some("session-b"));
    assert_eq!(continued_app.session_cost_micros(), Some(34_000));
    assert_eq!(continued_title.as_deref(), Some("Latest"));
    assert_eq!(continued_app.messages(), &[Message::user("latest prompt")]);
    assert_eq!(
        continued_agent.session().map(|(_, id)| id),
        Some("session-b")
    );
}

#[tokio::test]
async fn workspace_plugin_reloader_preserves_session_sandbox() {
    let dir = TempDir::new().unwrap();
    let ws = WorkspaceRuntime {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Allowed,
        runtime: test_resolved_runtime(),
        wire: Arc::new(ScriptedWire::from_turns([])),
    };
    let path = dir.path().join("config.toml");
    let config = indoc! {r#"
        [sandbox]
        enabled = false

        [[plugins]]
        name = "tools"
        command = ["true"]
    "#};
    tokio::fs::write(&path, config).await.unwrap();

    let extensions = ws.reload_extensions(Some(&path), None).await.unwrap();
    let tools = extensions
        .plugins
        .iter()
        .find(|p| p.name == "tools")
        .unwrap();
    assert_eq!(
        tools.config["sandbox"],
        serde_json::to_value(ws.runtime.extensions.sandbox.resolve(dir.path())).unwrap()
    );
}

#[tokio::test]
async fn workspace_plugin_reloader_restarts_plugins_and_updates_active_list() {
    let dir = TempDir::new().expect("create temp dir");
    let prompt_marker = dir.path().join("prompt-queried");
    let shutdown_marker = dir.path().join("plugin-shutdown");
    let cfg_file = write_mock_plugin_config(&prompt_marker, &shutdown_marker).await;

    let (mut agent, mut app, active_plugins) = build_chat_agent(
        ChatArgs {
            workspace: WorkspaceArgs {
                provider: ProviderArgs {
                    config: Some(cfg_file.path().to_path_buf()),
                    ..ProviderArgs::default()
                },
                cwd: Some(dir.path().to_path_buf()),
                max_turns: None,
                trust: false,
                mode: None,
            },
            session: ephemeral_session_args(),
            ..ChatArgs::default()
        },
        None,
        ChatBuildOptions::isolated_for_test(),
    )
    .await
    .expect("build_chat_agent with plugins should succeed");

    let reloader = app
        .take_plugin_reloader()
        .expect("chat app should attach WorkspacePluginReloader");
    assert!(!shutdown_marker.exists());

    let initial_prepared = reloader
        .prepare(false)
        .await
        .expect("prepare initial plugins");
    let initial = reloader.apply(&mut agent, initial_prepared);
    assert!(initial.failed.is_empty(), "failures: {:?}", initial.failed);
    assert_eq!(initial.plugins.len(), 1);
    assert!(!shutdown_marker.exists());

    assert!(!agent.hooks().has_permission_classifier());
    _ = write_two_plugin_chat_config(dir.path(), cfg_file.path()).await;
    update_plugin_config_for_reload(cfg_file.path()).await;

    let reload_prepared = reloader
        .prepare(true)
        .await
        .expect("prepare reloaded plugins");
    let outcome = reloader.apply(&mut agent, reload_prepared);
    assert!(outcome.failed.is_empty(), "failures: {:?}", outcome.failed);
    assert_eq!(outcome.plugins.len(), 2);
    reloader.apply_service_restart(&mut agent, "plugin-a", None);
    assert!(agent.hooks().has_permission_classifier());

    tokio::fs::write(cfg_file.path(), "[invalid").await.unwrap();
    assert!(reloader.prepare(true).await.is_err());
    assert!(reloader.prepare_one("plugin-a").await.is_err());
    assert!(agent.hooks().has_permission_classifier());

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while !shutdown_marker.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        shutdown_marker.exists(),
        "reload should shut down the previous plugin instance in the background"
    );

    let latest = active_plugins.lock().expect("lock active plugins").clone();
    assert_eq!(latest.len(), 2);
    for (live, reloaded) in latest.iter().zip(&outcome.plugins) {
        assert!(Arc::ptr_eq(live, reloaded));
    }
    shutdown_plugins(&latest).await;
}

async fn write_two_plugin_chat_config(
    dir: &std::path::Path,
    cfg_path: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf, ChatArgs) {
    let prompt_a = dir.join("prompt-a");
    let shutdown_a = dir.join("shutdown-a");
    let prompt_b = dir.join("prompt-b");
    let shutdown_b = dir.join("shutdown-b");
    let script_path = mock_plugin_script();
    let script_display = script_path.display();
    let cfg_toml = formatdoc! {r#"
        default_model = "fast"

        [providers.google]
        wire = "google"
        api_key = "test-key"

        [models.fast]
        provider = "google"
        model = "{TEST_MODEL}"

        [[plugins]]
        name = "plugin-a"
        command = ["sh", "{script_display}", "chat_prompt_shutdown", "{pa}", "{sa}", "--plugin-name", "plugin-a"]
        timeout_ms = 5000

        [[plugins]]
        name = "plugin-b"
        command = ["sh", "{script_display}", "chat_prompt_shutdown", "{pb}", "{sb}", "--plugin-name", "plugin-b"]
        timeout_ms = 5000

        {DISABLE_OFFICIAL_PLUGINS_TOML}"#,
        pa = prompt_a.display(),
        sa = shutdown_a.display(),
        pb = prompt_b.display(),
        sb = shutdown_b.display(),
    };
    tokio::fs::write(cfg_path, cfg_toml)
        .await
        .expect("write config");
    let chat = ChatArgs {
        workspace: WorkspaceArgs {
            cwd: Some(dir.to_path_buf()),
            trust: true,
            max_turns: None,
            mode: None,
            provider: ProviderArgs {
                config: Some(cfg_path.to_path_buf()),
                ..Default::default()
            },
        },
        session: ephemeral_session_args(),
        ..ChatArgs::default()
    };
    (shutdown_a, shutdown_b, chat)
}

async fn update_plugin_config_for_reload(path: &Path) {
    let mut config = tokio::fs::read_to_string(path)
        .await
        .unwrap()
        .replace("/prompt-a\"", "/updated-a\"")
        .replace("/prompt-b\"", "/updated-b\"");
    config.push_str(indoc! {r#"

        [[hooks]]
        event = "PermissionRequest"
        command = ["true"]
    "#});
    tokio::fs::write(path, config).await.unwrap();
}

#[tokio::test]
async fn workspace_plugin_reloader_prepare_one_and_apply_one_replaces_only_target_plugin() {
    let dir = TempDir::new().expect("temp dir");
    let cfg_file = NamedTempFile::new().expect("create temp config");
    let (shutdown_a, shutdown_b, chat) =
        write_two_plugin_chat_config(dir.path(), cfg_file.path()).await;
    let (mut agent, mut app, active_plugins) =
        build_chat_agent(chat, None, ChatBuildOptions::isolated_for_test())
            .await
            .expect("build_chat_agent");
    let reloader = app.take_plugin_reloader().expect("plugin reloader");

    let prepared_all = reloader.prepare(false).await.expect("prepare all");
    let initial = reloader.apply(&mut agent, prepared_all);
    assert_eq!(initial.plugins.len(), 2);
    assert_eq!(initial.failed, Vec::<(String, String)>::new());

    update_plugin_config_for_reload(cfg_file.path()).await;
    let prepared_one = reloader.prepare_one("plugin-a").await.expect("prepare_one");
    let single = reloader.apply_one(&mut agent, "plugin-a", prepared_one);
    assert!(matches!(
        single,
        SinglePluginReloadOutcome::Single {
            client: Some(_),
            error: None,
        }
    ));

    assert!(dir.path().join("updated-a").exists());
    assert!(!dir.path().join("updated-b").exists());
    assert!(!agent.hooks().has_permission_classifier());

    for _ in 0..40 {
        if shutdown_a.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        shutdown_a.exists(),
        "reloading plugin-a must shut down the replaced plugin-a instance"
    );
    assert!(
        !shutdown_b.exists(),
        "reloading plugin-a must not shut down plugin-b"
    );

    reloader.apply_service_restart(&mut agent, "plugin-a", None);
    let system = agent.config().system.as_deref().unwrap_or("");
    assert!(
        system.contains("Chat plugin prompt (plugin-a)"),
        "service restart must preserve plugin-a cached dynamic prompt sections: {system}"
    );
    assert!(
        system.contains("Chat plugin prompt (plugin-b)"),
        "service restart must preserve plugin-b cached dynamic prompt sections: {system}"
    );

    reloader.apply_service_restart(
        &mut agent,
        "plugin-a",
        Some(vec![ox_core::prompt::PromptSection {
            name: "plugin-a-dynamic".to_owned(),
            content: "Refreshed dynamic prompt after service restart".to_owned(),
        }]),
    );
    let refreshed_system = agent.config().system.as_deref().unwrap_or("");
    assert!(
        refreshed_system.contains("Refreshed dynamic prompt after service restart"),
        "service restart with refreshed dynamic sections must update system prompt: {refreshed_system}"
    );
    assert!(
        !refreshed_system.contains("Chat plugin prompt (plugin-a)"),
        "stale plugin-a dynamic prompt section must be replaced: {refreshed_system}"
    );
    assert!(
        refreshed_system.contains("Chat plugin prompt (plugin-b)"),
        "service restart for plugin-a must preserve plugin-b prompt sections: {refreshed_system}"
    );
    assert!(reloader.prepare_one("nonexistent-plugin").await.is_err());

    let bad_payload = reloader.apply_one(&mut agent, "plugin-a", PreparedPlugins::new(()));
    assert!(matches!(
        bad_payload,
        SinglePluginReloadOutcome::Single {
            client: None,
            error: Some(_),
        }
    ));

    let latest = active_plugins.lock().expect("lock active plugins").clone();
    assert_eq!(latest.len(), 2);
    shutdown_plugins(&latest).await;
    assert!(shutdown_a.exists());
    assert!(shutdown_b.exists());
}

#[tokio::test]
async fn rebuild_agent_plugins_preserves_live_wire_and_catalog_model_after_model_switch() {
    let dir = TempDir::new().expect("tempdir");
    let wire_a = Arc::new(ScriptedWire::from_turns([]));
    let wire_b = Arc::new(ScriptedWire::from_turns([
        text_turn("subagent-on-wire-b"),
        text_turn("complete-on-wire-b"),
    ]));

    let model_a = test_catalog_model(TEST_MODEL, ProviderWire::OpenAi, false);
    let model_b = test_catalog_model(TEST_MODEL_ALT, ProviderWire::Anthropic, true);

    let mut runtime = test_resolved_runtime_with_worker();
    runtime.model.catalog_model = Some(model_a.clone());
    let ws = WorkspaceRuntime {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Allowed,
        runtime,
        wire: Arc::clone(&wire_a) as Arc<dyn Wire>,
    };

    let resolver_a = Arc::new(ox_core::attachments::AttachmentResolver::new(
        ox_core::config::AttachmentsConfig::default(),
        model_a,
    ));
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire_a) as Arc<dyn Wire>)
        .build()
        .with_attachment_resolver(resolver_a);

    let target_b = ox_core::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
        model: TEST_MODEL_ALT.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: Some(model_b),
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&target_b);

    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire_a) as Arc<dyn Wire>,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    ws.rebuild_agent_plugins(
        &mut agent,
        &[],
        Vec::new(),
        empty_plugin_apply_inputs(&host_callback),
    );

    assert_eq!(
        agent
            .attachment_resolver()
            .map(|resolver| resolver.model().id.as_str()),
        Some(TEST_MODEL_ALT),
        "plugin rebuild must keep the live catalog model rather than startup model"
    );

    let invoke_tool = agent
        .tools()
        .get(INVOKE_SUBAGENT_TOOL_NAME)
        .expect("invoke_subagent tool must be registered");
    let output = invoke_tool
        .execute(
            &ox_core::tools::ToolContext::new(dir.path().to_path_buf()),
            serde_json::json!({ "prompt": "check wire" }),
        )
        .await
        .expect("subagent tool execution should return output");
    assert!(!output.is_error, "subagent failed: {}", output.content);
    assert_eq!(output.content, "subagent-on-wire-b");
    assert_eq!(wire_a.recorded_requests().len(), 0);
    let requests_b = wire_b.recorded_requests();
    assert_eq!(requests_b.len(), 1);
    assert_eq!(requests_b[0].model, TEST_MODEL_ALT);

    let complete_val = host_callback
        .handle_request(HOST_METHOD_COMPLETE, serde_json::json!({ "prompt": "hi" }))
        .await
        .expect("host/complete after rebuild");
    let complete_res: HostCompleteResult = serde_json::from_value(complete_val).unwrap();
    assert_eq!(complete_res.content, "complete-on-wire-b");
    assert_eq!(wire_b.recorded_requests()[1].model, TEST_MODEL_ALT);

    let custom_target = ox_core::subagent::ResolvedModelTarget {
        model: "custom-uncataloged".to_owned(),
        catalog_model: None,
        ..target_b
    };
    agent.apply_model_target(&custom_target);
    ws.rebuild_agent_plugins(
        &mut agent,
        &[],
        Vec::new(),
        empty_plugin_apply_inputs(&host_callback),
    );
    assert!(
        agent.attachment_resolver().is_none(),
        "plugin rebuild on a non-catalog model must not restore the startup catalog model"
    );
}

#[test]
fn rebuild_agent_plugins_preserves_active_profile_system_prompt() {
    let dir = TempDir::new().expect("tempdir");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

    let mut runtime = test_resolved_runtime();
    runtime.active_profile = Some(crate::runtime::ActiveProfile {
        name: "auditor".to_owned(),
        profile: ox_core::config::AgentProfile {
            system_prompt: Some("You are a strict auditor.".to_owned()),
            ..ox_core::config::AgentProfile::default()
        },
    });
    let ws = WorkspaceRuntime {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Allowed,
        runtime,
        wire: Arc::clone(&wire),
    };
    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire))
        .build();
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        wire,
        TEST_MODEL.to_owned(),
        None,
        None,
    ));

    let mut inputs = empty_plugin_apply_inputs(&host_callback);
    inputs.active_profile = ws.runtime.active_profile();
    ws.rebuild_agent_plugins(&mut agent, &[], Vec::new(), inputs);
    let rebuilt = agent.config().system.as_deref().unwrap_or_default();
    assert!(
        rebuilt.contains("You are a strict auditor."),
        "rebuild without explicit_system must preserve active_profile.system_prompt, got: {rebuilt}"
    );

    let mut explicit_inputs = empty_plugin_apply_inputs(&host_callback);
    explicit_inputs.active_profile = ws.runtime.active_profile();
    explicit_inputs.explicit_system = Some("Explicit CLI prompt.");
    ws.rebuild_agent_plugins(&mut agent, &[], Vec::new(), explicit_inputs);
    let overridden = agent.config().system.as_deref().unwrap_or_default();
    assert!(
        overridden.contains("Explicit CLI prompt."),
        "explicit_system should override active_profile.system_prompt, got: {overridden}"
    );
    assert!(
        !overridden.contains("You are a strict auditor."),
        "active_profile.system_prompt must not leak when explicit_system is set: {overridden}"
    );
}

#[tokio::test]
async fn rebuild_agent_plugins_does_not_route_startup_provider_to_switched_wire() {
    let dir = TempDir::new().expect("tempdir");
    let wire_a: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let wire_b: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));

    let mut runtime = test_resolved_runtime();
    runtime.subagent.active_provider = Some("openai".to_owned());
    let openai_provider = ProviderConfig {
        wire: ProviderWire::OpenAi,
        base_url: Some("http://127.0.0.1:9".to_owned()),
        api_key: Some("openai-key".to_owned()),
        ..runtime.model.provider.clone()
    };
    runtime
        .subagent
        .providers
        .insert("openai".to_owned(), openai_provider);
    runtime.subagent.models.insert(
        "fast".to_owned(),
        ox_core::config::ModelConfig {
            provider: "openai".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
        },
    );

    let mut agent = AgentTestBuilder::new(dir.path())
        .wire(Arc::clone(&wire_a))
        .build();
    let before_switch = runtime.build_model_resolver_for_agent(&agent, &wire_a, None);
    let startup_target = before_switch
        .resolve(None, Some("fast"), None)
        .expect("resolve startup provider before switch");
    assert!(
        Arc::ptr_eq(&startup_target.wire, &wire_a),
        "before switching providers, startup provider should reuse startup wire"
    );

    let target_b = ox_core::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire_b),
        model: TEST_MODEL_ALT.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    agent.apply_model_target(&target_b);

    let after_switch = runtime.build_model_resolver_for_agent(&agent, &wire_a, None);
    let inherited = after_switch
        .resolve(None, None, None)
        .expect("resolve inherited target after switch");
    assert!(
        Arc::ptr_eq(&inherited.wire, &wire_b),
        "inherited subagent target should use live switched wire"
    );
    assert_eq!(inherited.model, TEST_MODEL_ALT);

    let back_to_startup = after_switch
        .resolve(None, Some("fast"), None)
        .expect("resolve original startup provider model after switch");
    assert_eq!(back_to_startup.model, TEST_MODEL);
    assert!(
        !Arc::ptr_eq(&back_to_startup.wire, &wire_b),
        "subagent targeting original startup provider must not reuse provider B's live wire"
    );
}

fn test_catalog_model(
    id: &str,
    wire: ProviderWire,
    vision: bool,
) -> ox_core::catalog::CatalogModel {
    let mut input_modalities = vec![ox_core::catalog::InputModality::Text];
    if vision {
        input_modalities.push(ox_core::catalog::InputModality::Image);
    }
    ox_core::catalog::CatalogModel {
        id: id.to_owned(),
        name: None,
        wire,
        context_window: 128_000,
        max_output_tokens: 16_384,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities,
        max_attachment_bytes: None,
        pricing: None,
    }
}

fn empty_plugin_apply_inputs(
    host_callback: &Arc<WorkspaceHostCallback>,
) -> crate::workspace::PluginApplyInputs<'_> {
    crate::workspace::PluginApplyInputs {
        host_callback,
        model_resolver: None,
        permission_handler: None,
        mailbox: None,
        session_store: None,
        team: None,
        explicit_system: None,
        active_profile: None,
    }
}

fn ephemeral_session_args() -> ChatSessionArgs {
    ChatSessionArgs {
        storage: crate::SessionStorageArgs {
            no_session: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn test_multi_model_runtime() -> ResolvedRuntime {
    let mut runtime = test_resolved_runtime();
    runtime.model.config_key = Some("primary".to_owned());
    runtime.subagent.active_provider = Some("test-provider".to_owned());
    runtime
        .subagent
        .providers
        .insert("test-provider".to_owned(), runtime.model.provider.clone());
    runtime.subagent.models.insert(
        "primary".to_owned(),
        ox_core::config::ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
        },
    );
    runtime.subagent.models.insert(
        "alt".to_owned(),
        ox_core::config::ModelConfig {
            provider: "test-provider".to_owned(),
            model: TEST_MODEL_ALT.to_owned(),
            extends: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
        },
    );
    runtime
}

fn test_resolved_runtime_with_worker() -> ResolvedRuntime {
    let mut runtime = test_resolved_runtime();
    runtime.subagent.base_profiles.insert(
        "worker".to_owned(),
        ox_core::config::AgentProfile::default(),
    );
    runtime.subagent.profiles.insert(
        "worker".to_owned(),
        ox_core::config::AgentProfile::default(),
    );
    runtime
}

fn test_resolved_runtime() -> ResolvedRuntime {
    ResolvedRuntime {
        model: ModelRuntime {
            config_key: None,
            provider: ProviderConfig {
                wire: ProviderWire::OpenAi,
                base_url: None,
                api_key: Some("test-key".to_owned()),
                api_key_file: None,
                auth_plugin: None,
                auth_account: None,
                auth_command: None,
                extra_headers: std::collections::BTreeMap::new(),
                wire_hints: ox_core::config::ProviderWireHints::default(),
                server_tools: Vec::new(),
                extra_body: std::collections::BTreeMap::new(),
                extra_ca_certs: Vec::new(),
                no_proxy: false,
                proxy_url: None,
                proxy_url_file: None,
                timeout_ms: None,
                max_retries: None,
                retry_base_delay_ms: None,
            },
            wire_model: TEST_MODEL.to_owned(),
            display_name: None,
            pricing: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: std::collections::BTreeMap::new(),
            catalog_model: None,
        },
        active_profile: None,
        extensions: WorkspaceExtensions::default(),
        tui: RawTuiConfig::default(),
        acp: toml::Table::new(),
        subagent: SubagentRuntimeConfig::default(),
        auth_registry: ox_core::client::AuthPluginRegistry::new(),
    }
}

async fn write_mock_plugin_config(prompt_marker: &Path, shutdown_marker: &Path) -> NamedTempFile {
    let script_path = mock_plugin_script();
    let cfg_file = NamedTempFile::new().expect("create temp config");
    let script_path_display = script_path.display();
    let prompt_path = prompt_marker.display();
    let shutdown_path = shutdown_marker.display();
    let cfg_toml = formatdoc! {r#"
        default_model = "fast"

        [providers.google]
        wire = "google"
        api_key = "test-key"

        [models.fast]
        provider = "google"
        model = "{TEST_MODEL}"

        [[plugins]]
        name = "chat-plugin"
        command = ["sh", "{script_path_display}", "chat_prompt_shutdown", "{prompt_path}", "{shutdown_path}"]
        timeout_ms = 5000

        {DISABLE_OFFICIAL_PLUGINS_TOML}
    "#};
    tokio::fs::write(cfg_file.path(), cfg_toml)
        .await
        .expect("write config");
    cfg_file
}

#[tokio::test]
async fn build_chat_agent_attaches_model_resolver_and_keeps_config_toml_read_only() {
    let dir = TempDir::new().expect("create tempdir");
    let cfg_path = dir.path().join("config.toml");
    let original_toml = formatdoc! {r#"
        default_model = "fast"

        [providers.openai]
        wire = "openai"
        base_url = "http://127.0.0.1:9"
        api_key = "openai-key"

        [providers.anthropic]
        wire = "anthropic"
        base_url = "http://127.0.0.1:9"
        api_key = "anthropic-key"

        [models.fast]
        provider = "openai"
        model = "{TEST_MODEL}"

        [models.smart]
        provider = "anthropic"
        model = "{TEST_MODEL_ALT}"
        reasoning_effort = "high"

        {DISABLE_OFFICIAL_PLUGINS_TOML}
    "#};
    tokio::fs::write(&cfg_path, &original_toml)
        .await
        .expect("write config.toml");

    let chat = ChatArgs {
        workspace: WorkspaceArgs {
            provider: ProviderArgs {
                config: Some(cfg_path.clone()),
                ..ProviderArgs::default()
            },
            cwd: Some(dir.path().to_path_buf()),
            max_turns: None,
            trust: false,
            mode: None,
        },
        session: ephemeral_session_args(),
        ..ChatArgs::default()
    };

    let (mut agent, mut app, _plugins) =
        build_chat_agent(chat, None, ChatBuildOptions::isolated_for_test())
            .await
            .expect("build_chat_agent should succeed");

    assert_eq!(app.active_model_key(), Some("fast"));
    let resolver = app
        .model_resolver()
        .expect("build_chat_agent must attach ConfigModelResolver to App");
    assert!(resolver.models().contains_key("fast"));
    assert!(resolver.models().contains_key("smart"));

    let switched = resolver
        .resolve(None, Some("smart"), None)
        .expect("cross-provider model switch should resolve");
    agent.apply_model_target(&switched);
    app.apply_model_switch(&switched, Some("smart".to_owned()));
    agent.set_reasoning_effort(Some(ReasoningEffort::Low));
    app.set_reasoning_effort(Some(ReasoningEffort::Low));

    assert_eq!(agent.config().model, TEST_MODEL_ALT);
    assert_eq!(agent.config().provider.as_deref(), Some("anthropic"));
    assert_eq!(app.model(), TEST_MODEL_ALT);
    assert_eq!(app.active_model_key(), Some("smart"));
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Low));

    let after_toml = tokio::fs::read_to_string(&cfg_path)
        .await
        .expect("read config.toml after switch");
    assert_eq!(after_toml, original_toml);
}

#[tokio::test]
async fn workspace_doctor_runner_collects_checks_from_shared_doctor_module() {
    let dir = TempDir::new().expect("tempdir");
    let cfg_path = dir.path().join("config.toml");
    tokio::fs::write(
        &cfg_path,
        formatdoc! {r#"
            default_model = "fast"

            [providers.openai]
            wire = "openai"
            base_url = "http://127.0.0.1:9"
            api_key = "openai-key"

            [models.fast]
            provider = "openai"
            model = "{TEST_MODEL}"

            {DISABLE_OFFICIAL_PLUGINS_TOML}
        "#},
    )
    .await
    .expect("write config.toml");

    let runner = WorkspaceDoctorRunner::new(DoctorArgs {
        config: Some(cfg_path),
        cwd: Some(dir.path().to_path_buf()),
        trust: false,
        session_db: Some(dir.path().join("sessions.db")),
        stats_db: Some(dir.path().join("stats.db")),
        json: false,
    });

    let report = runner
        .run()
        .await
        .expect("WorkspaceDoctorRunner should collect report");
    assert!(
        report.checks.iter().any(|c| c.name == "environment"),
        "expected environment check"
    );
    let config_check = report
        .checks
        .iter()
        .find(|c| c.name == "config")
        .expect("expected config check");
    assert_eq!(config_check.status, DoctorCheckStatus::Pass);

    let hooks_check = report
        .checks
        .iter()
        .find(|c| c.name == "hooks")
        .expect("expected hooks check");
    assert_eq!(hooks_check.status, DoctorCheckStatus::Pass);
    assert!(
        hooks_check
            .details
            .iter()
            .any(|d| d.starts_with("Auto permission classifier:")),
        "{:?}",
        hooks_check.details
    );
}

#[test]
fn resolve_themes_dir_probes_directory_and_file_sources() {
    let dir = TempDir::new().expect("tempdir");
    let config_dir = dir.path().join("ox");
    let themes_dir = config_dir.join("themes");
    std::fs::create_dir_all(&themes_dir).expect("create themes dir");
    let config_file = config_dir.join("config.toml");
    std::fs::write(&config_file, "").expect("write config.toml");

    assert_eq!(
        resolve_themes_dir(Some(&config_dir)),
        (Some(themes_dir.clone()), true),
        "directory source_path must probe <dir>/themes rather than <dir>/../themes"
    );
    assert_eq!(
        resolve_themes_dir(Some(&config_file)),
        (Some(themes_dir), true),
        "file source_path must probe <parent>/themes"
    );

    let empty_dir = dir.path().join("empty-ox");
    std::fs::create_dir_all(&empty_dir).expect("create empty config dir");
    let (fallback, is_local) = resolve_themes_dir(Some(&empty_dir));
    assert_eq!(fallback, ox_tui::default_themes_dir());
    assert!(!is_local);
}

#[tokio::test]
async fn acp_session_factory_doctor_ignores_directory_source_path() {
    let dir = TempDir::new().expect("workdir");
    let config_dir = TempDir::new().expect("config dir");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let mut runtime = test_resolved_runtime();
    runtime.tui.source_path = Some(config_dir.path().to_path_buf());
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            runtime,
            wire: Arc::clone(&wire),
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::new(WorkspaceHostCallback::new(
                dir.path().to_path_buf(),
                wire,
                TEST_MODEL.to_owned(),
                None,
                None,
            )),
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: None,
        session_db: Some(dir.path().join("sessions.db")),
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: false,
    };

    let mut client = AcpTestClient::spawn(factory);
    let session_id = client.new_session(1, dir.path()).await;
    ox_jsonrpc::write_message(
        &mut client.tx,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "/doctor" }],
            },
        }),
    )
    .await
    .expect("send /doctor prompt");

    let mut reply_text = String::new();
    loop {
        let line = ox_jsonrpc::read_line(&mut client.rx)
            .await
            .expect("read")
            .expect("frame");
        let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
        if msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && let Some(text) = msg["params"]["update"]["content"]["text"].as_str()
        {
            reply_text.push_str(text);
        }
        if msg.get("id") == Some(&serde_json::json!(2)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    client.finish().await;

    assert!(
        reply_text.contains("environment"),
        "ACP /doctor should return a report instead of a directory-read error: {reply_text}"
    );
    assert!(
        !reply_text.contains("Is a directory"),
        "ACP /doctor must not pass ConfigSource::Dir as explicit config file: {reply_text}"
    );
}

#[tokio::test]
async fn shared_model_resolver_propagates_model_switch_to_host_complete_and_reloader() {
    let dir = TempDir::new().expect("tempdir");
    let wire_a = Arc::new(ScriptedWire::from_turns([]));
    let wire_b = Arc::new(ScriptedWire::from_turns([
        text_turn("complete-after-switch"),
        text_turn("complete-after-reload"),
    ]));
    let ws = WorkspaceRuntime {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Allowed,
        runtime: test_multi_model_runtime(),
        wire: Arc::clone(&wire_a) as Arc<dyn Wire>,
    };
    let config_resolver = ws
        .runtime
        .build_config_model_resolver(Arc::clone(&ws.wire), ws.runtime.model.reasoning_effort);
    let shared_resolver: Arc<dyn ox_core::subagent::ModelResolver> = config_resolver.clone();
    let agent_cfg = ws.runtime.agent_config(None, None);
    let mut assembled = ws.assemble_agent_without_plugins(
        crate::workspace::AssembleAgentInputs {
            agent_cfg,
            explicit_system: None,
            channels: crate::workspace::PluginChannels::default(),
            model_resolver: Some(Arc::clone(&shared_resolver)),
            permission_handler: None,
            mailbox: None,
            session_store: None,
            team_event_tx: None,
        },
        PermMode::Manual,
    );

    let switched_target = ox_core::subagent::ResolvedModelTarget {
        wire: Arc::clone(&wire_b) as Arc<dyn Wire>,
        model: TEST_MODEL_ALT.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    config_resolver.set_default_target_with_key(switched_target, Some("alt".to_owned()));

    let res = assembled
        .host_callback
        .handle_request(
            HOST_METHOD_COMPLETE,
            serde_json::json!({
                "prompt": "ping",
            }),
        )
        .await
        .expect("host/complete after model switch should succeed");
    let complete: HostCompleteResult =
        serde_json::from_value(res).expect("deserialize host/complete result");
    assert_eq!(complete.content, "complete-after-switch");

    ws.rebuild_agent_plugins(
        &mut assembled.agent,
        &[],
        Vec::new(),
        crate::workspace::PluginApplyInputs {
            host_callback: &assembled.host_callback,
            explicit_system: None,
            active_profile: None,
            model_resolver: Some(Arc::clone(&shared_resolver)),
            permission_handler: None,
            mailbox: None,
            session_store: None,
            team: None,
        },
    );
    let res_after_reload = assembled
        .host_callback
        .handle_request(
            HOST_METHOD_COMPLETE,
            serde_json::json!({
                "prompt": "ping again",
            }),
        )
        .await
        .expect("host/complete after plugin reload should keep shared resolver");
    let complete_after_reload: HostCompleteResult =
        serde_json::from_value(res_after_reload).expect("deserialize host/complete result");
    assert_eq!(complete_after_reload.content, "complete-after-reload");

    let recorded = wire_b.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].model, TEST_MODEL_ALT);
    assert_eq!(recorded[1].model, TEST_MODEL_ALT);
    assert_eq!(wire_a.recorded_requests().len(), 0);
}

#[tokio::test]
async fn acp_concurrent_sessions_preserve_distinct_session_ids() {
    let dir = TempDir::new().expect("tempdir");
    let hook_log = dir.path().join("permission-hook.json");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        dir.path().to_path_buf(),
        Arc::clone(&wire),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let hook_runner = HookRunner::new(vec![ox_core::hooks::HookConfig {
        event: ox_core::hooks::HookEvent::PermissionRequest,
        matchers: vec!["bash".to_owned()],
        command: vec!["tee".into(), hook_log.display().to_string()],
        timeout_ms: Some(5_000),
        on_error: ox_core::hooks::HookErrorPolicy::default(),
    }]);
    host_callback.set_hooks(hook_runner.clone());
    let factory = AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: dir.path().to_path_buf(),
            trust: TrustDecision::Untrusted,
            runtime: test_resolved_runtime(),
            wire,
        },
        plugins: WorkspacePlugins {
            host_callback: Arc::clone(&host_callback),
            hook_runner,
            clients: Vec::new(),
        },
        session_store: None,
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: false,
    };

    let make_req = |session_id: &str| ox_acp::AcpSessionRequest {
        session_id: session_id.to_owned(),
        cwd: None,
        permission_handler: Arc::new(AllowAllPermissionHandler),
        subagent_permission_handler: Arc::new(AllowAllPermissionHandler),
        tool_overrides: Vec::new(),
        elicitation_handler: None,
        mcp_servers: Vec::new(),
        capability_router: Arc::new(ox_acp::CapabilityRouter::new(session_id.to_owned(), true)),
        read_only: false,
        untrusted: false,
    };
    let _session_a = factory
        .create_session(make_req("session-a"))
        .await
        .expect("create session-a");
    let _session_b = factory
        .create_session(make_req("session-b"))
        .await
        .expect("create session-b");

    for (requested, expected) in [
        (Some("session-a"), Some("session-a")),
        (Some("session-b"), Some("session-b")),
        (None, None),
    ] {
        let mut params = serde_json::json!({
            "tool_name": "bash",
            "arguments": { "command": "echo ok" },
        });
        if let Some(sid) = requested {
            params["session_id"] = serde_json::json!(sid);
        }
        _ = host_callback
            .handle_request(ox_core::plugin::HOST_METHOD_ASK_PERMISSION, params)
            .await
            .expect("host/ask_permission should succeed");

        let recorded: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hook_log).expect("read hook log"))
                .expect("parse hook payload json");
        assert_eq!(
            recorded
                .get("session_id")
                .and_then(serde_json::Value::as_str),
            expected,
            "host/ask_permission with requested={requested:?}"
        );
    }
}

fn text_only_startup_catalog_model() -> ox_core::catalog::CatalogModel {
    ox_core::catalog::CatalogModel {
        id: TEST_MODEL.to_owned(),
        name: None,
        wire: ox_core::config::ProviderWire::OpenAi,
        context_window: 64_000,
        max_output_tokens: 4_096,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: vec![ox_core::catalog::InputModality::Text],
        max_attachment_bytes: None,
        pricing: Some(ox_core::catalog::ModelPricing {
            input: 1.0,
            output: 2.0,
            cache_read: 0.1,
            cache_write: 0.5,
        }),
    }
}

fn build_startup_catalog_factory(startup_dir: &Path, wire: Arc<dyn Wire>) -> AcpSessionFactory {
    let host_callback = Arc::new(WorkspaceHostCallback::new(
        startup_dir.to_path_buf(),
        Arc::clone(&wire),
        TEST_MODEL.to_owned(),
        None,
        None,
    ));
    let startup_model = text_only_startup_catalog_model();
    let mut runtime = test_resolved_runtime();
    runtime.model.context_window = Some(64_000);
    runtime.model.max_output_tokens = Some(4_096);
    runtime.model.pricing = startup_model.pricing;
    runtime.model.catalog_model = Some(startup_model);
    AcpSessionFactory {
        ws: WorkspaceRuntime {
            workdir: startup_dir.to_path_buf(),
            trust: TrustDecision::Allowed,
            runtime,
            wire,
        },
        plugins: WorkspacePlugins {
            host_callback,
            hook_runner: HookRunner::new(Vec::new()),
            clients: Vec::new(),
        },
        session_store: None,
        session_db: None,
        explicit_config: None,
        explicit_system: None,
        cli_reasoning_effort: None,
        cli_mode: None,
        max_turns: None,
        trust_flag: true,
    }
}

#[tokio::test]
async fn acp_trusted_session_in_other_project_uses_project_catalog_metadata() {
    let startup_dir = TempDir::new().expect("startup tempdir");
    let project_dir = TempDir::new().expect("project tempdir");
    let project_ox = project_dir.path().join(".ox");
    std::fs::create_dir_all(&project_ox).expect("create project .ox");
    std::fs::write(
        project_ox.join("models.toml"),
        formatdoc! {r#"
            [[models]]
            id = "{TEST_MODEL}"
            provider_wire = "openai"
            context_window = 256000
            max_output_tokens = 16384
            input_modalities = ["text", "image", "pdf"]
            max_attachment_bytes = 2097152
            pricing = {{ input = 4.0, output = 12.0, cache_read = 0.4, cache_write = 5.0 }}
        "#},
    )
    .expect("write project models.toml");

    let wire = Arc::new(ScriptedWire::from_turns([
        ox_core::test_support::text_turn_with_usage("ok", 1_000, 0),
    ]));
    let factory =
        build_startup_catalog_factory(startup_dir.path(), Arc::clone(&wire) as Arc<dyn Wire>);

    let mut client = AcpTestClient::spawn(factory);
    let session_id = client.new_session(1, project_dir.path()).await;
    ox_jsonrpc::write_message(
        &mut client.tx,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [
                    { "type": "text", "text": "describe image" },
                    { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                ],
            },
        }),
    )
    .await
    .expect("send prompt with image");

    let mut usage_update = None;
    while let Some(line) = ox_jsonrpc::read_line(&mut client.rx).await.expect("read") {
        let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
        if msg["params"]["update"]["sessionUpdate"] == "usage_update" {
            usage_update = Some(msg["params"]["update"].clone());
        }
        if msg.get("id") == Some(&serde_json::json!(2)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }

    let usage = usage_update.expect("usage_update notification");
    assert_eq!(usage["size"], serde_json::json!(256_000));
    assert_eq!(usage["cost"]["amount"], serde_json::json!(0.004));

    let recorded = wire.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].max_output_tokens, Some(16_384));
    let has_image = recorded[0].messages.iter().any(|msg| {
        msg.content.iter().any(|block| {
            matches!(
                block,
                ox_core::message::ContentBlock::Attachment { media_type, .. }
                    if media_type == "image/png"
            )
        })
    });
    assert!(
        has_image,
        "project catalog image modality should pass through"
    );

    client.finish().await;
}

#[tokio::test]
async fn acp_session_without_catalog_model_still_enforces_error_attachment_policy() {
    let startup_dir = TempDir::new().expect("startup tempdir");
    let project_dir = TempDir::new().expect("project tempdir");
    let wire = Arc::new(ScriptedWire::from_turns([]));
    let mut factory =
        build_startup_catalog_factory(startup_dir.path(), Arc::clone(&wire) as Arc<dyn Wire>);
    factory.ws.runtime.extensions.attachments.policy = ox_core::config::AttachmentPolicy::Error;

    let mut client = AcpTestClient::spawn(factory);
    let session_id = client.new_session(1, project_dir.path()).await;
    ox_jsonrpc::write_message(
        &mut client.tx,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [
                    { "type": "text", "text": "describe image" },
                    { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
                ],
            },
        }),
    )
    .await
    .expect("send prompt with image");

    let mut prompt_resp = None;
    while let Some(line) = ox_jsonrpc::read_line(&mut client.rx).await.expect("read") {
        let msg: serde_json::Value = serde_json::from_str(&line).expect("json");
        if msg.get("id") == Some(&serde_json::json!(2)) {
            prompt_resp = Some(msg);
            break;
        }
    }

    let resp = prompt_resp.expect("prompt error response");
    let err_msg = resp["error"]["message"]
        .as_str()
        .expect("error message should be present");
    assert!(
        err_msg.contains("rejected by attachment policy"),
        "expected attachment policy error, got: {err_msg}"
    );
    assert_eq!(wire.recorded_requests().len(), 0);

    client.finish().await;
}

struct RecordingPermissionHandler {
    seen: Arc<Mutex<Vec<String>>>,
    notified: Arc<tokio::sync::Notify>,
}

impl RecordingPermissionHandler {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Arc::new(Mutex::new(Vec::new())),
            notified: Arc::new(tokio::sync::Notify::new()),
        })
    }

    async fn wait_for(&self, tool_name: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notified = self.notified.notified();
                if self
                    .seen
                    .lock()
                    .expect("lock seen")
                    .iter()
                    .any(|name| name == tool_name)
                {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for recorded permission check");
    }
}

#[async_trait]
impl ox_core::agent::PermissionHandler for RecordingPermissionHandler {
    fn handles_unspecified(&self) -> bool {
        true
    }

    async fn check(&self, request: &ox_core::agent::PermissionRequest<'_>) -> PermissionDecision {
        self.seen
            .lock()
            .expect("lock seen")
            .push(request.tool_name.to_owned());
        self.notified.notify_waiters();
        PermissionDecision::Allow
    }
}
