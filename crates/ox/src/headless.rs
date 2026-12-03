//! Headless agent execution, single-turn completion, and stream rendering.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use futures_util::StreamExt as _;

use ox_core::agent::{Agent, AgentConfig, AgentEvent, AgentStopReason};
use ox_core::attachments::load_attachment_from_path;
use ox_core::catalog::CatalogModel;
use ox_core::client::{ReasoningEffort, Request, ResponseEvent, Wire};
use ox_core::config::AttachmentsConfig;
use ox_core::hooks::HookConfig;
use ox_core::memory::MemoryConfig;
use ox_core::message::{ContentBlock, Message, Role};
use ox_core::plugin::{PluginConfig, PluginManager};
use ox_core::session::SessionStore;
use ox_core::skills::SkillRegistry;
use ox_core::tools::ToolContext;
use ox_core::trust::TrustDecision;

use crate::RunArgs;
use crate::runtime::{build_wire, resolve_provider, resolve_workdir};
use crate::sessions::{
    SessionMode, persist_new_messages, prepare_session, resolve_session_db_path,
};
use crate::workspace::{
    build_attachment_resolver, build_system_prompt, build_tools_and_plugins,
    collect_plugin_prompt_sections, discover_skills, make_system_refresher,
    resolve_workspace_trust, shutdown_plugins,
};

pub(crate) async fn run_headless(args: RunArgs) -> Result<()> {
    let workdir = resolve_workdir(args.cwd)?;
    let session_mode = args.session.to_mode();
    let store = open_session_store(&session_mode, args.session.session_db)?
        .map(|s| Arc::new(Mutex::new(s)));
    let trust_decision = resolve_workspace_trust(&workdir, args.trust, false);
    let project_root = (trust_decision == TrustDecision::Allowed).then_some(workdir.as_path());
    let runtime = resolve_provider(args.common.provider.to_lookup(project_root)).await?;
    let attachments = args
        .attach
        .iter()
        .map(|path| load_attachment_from_path(path, runtime.attachments.max_bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let wire = build_wire(runtime.provider)?;
    let skills = discover_skills(&workdir, trust_decision);
    let agent_cfg = AgentConfig {
        model: runtime.wire_model,
        system: args.common.provider.system,
        max_output_tokens: runtime.max_output_tokens,
        reasoning_effort: runtime.reasoning_effort,
        max_turns: args.max_turns,
        context_window: runtime.context_window,
        compaction: runtime.compaction,
    };
    run_agent(AgentRunParams {
        wire,
        workdir,
        agent_cfg,
        prompt: args.common.prompt,
        attachments,
        attachments_cfg: runtime.attachments,
        catalog_model: runtime.catalog_model,
        store,
        session_mode: &session_mode,
        hooks: runtime.hooks,
        plugins: runtime.plugins,
        skills,
        memory_cfg: runtime.memory,
        trust: trust_decision,
    })
    .await
}

pub(crate) async fn run_complete(
    wire: &dyn Wire,
    model: String,
    system: Option<String>,
    prompt: String,
    max_output_tokens: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
) -> Result<()> {
    let req = Request {
        model,
        system,
        messages: vec![Message::user(prompt)],
        tools: Vec::new(),
        max_output_tokens,
        reasoning_effort,
    };

    let mut stream = wire.stream(req).await?;
    while let Some(event) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = event? {
            let mut stdout = std::io::stdout().lock();
            write!(stdout, "{text}")?;
            stdout.flush()?;
        }
    }
    writeln!(std::io::stdout().lock())?;
    Ok(())
}

struct AgentRunParams<'a> {
    wire: Arc<dyn Wire>,
    workdir: PathBuf,
    agent_cfg: AgentConfig,
    prompt: String,
    attachments: Vec<ContentBlock>,
    attachments_cfg: AttachmentsConfig,
    catalog_model: Option<CatalogModel>,
    store: Option<Arc<Mutex<SessionStore>>>,
    session_mode: &'a SessionMode,
    hooks: Vec<HookConfig>,
    plugins: Vec<PluginConfig>,
    skills: Arc<SkillRegistry>,
    memory_cfg: MemoryConfig,
    trust: TrustDecision,
}

async fn run_agent(params: AgentRunParams<'_>) -> Result<()> {
    run_agent_with_io(params, std::io::stdout(), std::io::stderr()).await
}

async fn run_agent_with_io(
    params: AgentRunParams<'_>,
    stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<()> {
    let AgentRunParams {
        wire,
        workdir,
        mut agent_cfg,
        prompt,
        attachments,
        attachments_cfg,
        catalog_model,
        store,
        session_mode,
        hooks,
        plugins,
        skills,
        memory_cfg,
        trust,
    } = params;

    let (mut messages, prior_count, session_id) = prepare_headless_session(
        store.as_ref(),
        session_mode,
        &agent_cfg.model,
        &workdir,
        &prompt,
        &mut stderr,
    )?;
    let mut user_content = Vec::with_capacity(1 + attachments.len());
    user_content.push(ContentBlock::Text { text: prompt });
    user_content.extend(attachments);
    messages.push(Message {
        role: Role::User,
        content: user_content,
    });

    let state_db_path = ox_core::state::default_state_db_path();
    let (tools, hook_runner, plugin_clients) = build_tools_and_plugins(
        &workdir,
        &plugins,
        &skills,
        &wire,
        &agent_cfg.model,
        agent_cfg.max_turns,
        hooks,
        state_db_path.as_deref(),
    )
    .await?;
    let plugin_sections = collect_plugin_prompt_sections(&plugin_clients, &workdir).await;
    let explicit_system = agent_cfg.system.clone();
    agent_cfg.system = match build_system_prompt(
        explicit_system.as_deref(),
        &workdir,
        &memory_cfg,
        &skills,
        &plugin_sections,
        trust,
    ) {
        Ok(system) => system,

        Err(err) => {
            shutdown_plugins(&plugin_clients).await;
            return Err(err);
        }
    };
    let system_refresher = make_system_refresher(
        explicit_system,
        workdir.clone(),
        memory_cfg,
        Arc::clone(&skills),
        plugin_sections,
        trust,
    );
    let tool_ctx = ToolContext::new(workdir);
    let mut agent = Agent::new(wire, tools, tool_ctx, agent_cfg)
        .with_hooks(hook_runner)
        .with_skills(skills)
        .with_system_refresher(system_refresher);
    if !plugin_clients.is_empty() {
        agent = agent.with_plugins(Arc::new(PluginManager::from_clients(
            plugin_clients.clone(),
        )));
    }
    if let (Some(store), Some(id)) = (&store, &session_id) {
        agent = agent.with_session(Arc::clone(store), id.clone());
    }
    if let Some(resolver) =
        build_attachment_resolver(attachments_cfg, catalog_model, &plugin_clients)
    {
        agent = agent.with_attachment_resolver(resolver);
    }
    let stream = agent.run(messages);
    let run_result = render_agent_stream(stream, stdout, stderr).await;
    shutdown_plugins(&plugin_clients).await;
    let (final_messages, compacted) = run_result?;

    if let (Some(store), Some(id)) = (&store, session_id) {
        persist_run_messages(store, &id, &final_messages, prior_count, compacted)?;
    }

    Ok(())
}

fn prepare_headless_session(
    store: Option<&Arc<Mutex<SessionStore>>>,
    session_mode: &SessionMode,
    model: &str,
    workdir: &std::path::Path,
    prompt: &str,
    stderr: &mut impl std::io::Write,
) -> Result<(Vec<Message>, usize, Option<String>)> {
    let Some(store) = store.filter(|_| *session_mode != SessionMode::Ephemeral) else {
        return Ok((Vec::new(), 0, None));
    };
    let guard = store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session = prepare_session(&guard, session_mode, model, workdir, prompt, stderr)?;
    let count = session.prior_messages.len();
    Ok((session.prior_messages, count, Some(session.id)))
}

fn persist_run_messages(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    final_messages: &[Message],
    prior_count: usize,
    compacted: bool,
) -> Result<()> {
    let guard = store
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let skip = if compacted {
        guard
            .load_active_messages(session_id)
            .with_context(|| format!("failed to load active messages for session {session_id}"))?
            .len()
    } else {
        prior_count
    };
    if let Some(new_messages) = final_messages.get(skip..) {
        persist_new_messages(&guard, session_id, new_messages)?;
    }
    Ok(())
}

async fn render_agent_stream(
    mut stream: ox_core::agent::AgentEventStream,
    mut stdout: impl std::io::Write,
    mut stderr: impl std::io::Write,
) -> Result<(Vec<Message>, bool)> {
    let mut wrote_text = false;
    let mut ends_with_newline = false;
    let mut final_messages = None;
    let mut compacted = false;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    write!(stdout, "{text}")?;
                    stdout.flush()?;
                    wrote_text = true;
                    ends_with_newline = text.ends_with('\n');
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                    ends_with_newline = true;
                }
                writeln!(stderr, "[tool] {name}")?;
            }

            AgentEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    writeln!(stderr, "[tool:error] {name}: {content}")?;
                }
            }

            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
            } => {
                compacted = true;
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                    ends_with_newline = true;
                }
                let trigger_label = trigger.as_str();
                writeln!(
                    stderr,
                    "[compacted] ({trigger_label}) {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
                )?;
            }

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                final_messages = Some(messages);
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    writeln!(stderr, "warning: max turns ({turns}) reached")?;
                }
            }

            AgentEvent::Error(err) => {
                if wrote_text && !ends_with_newline {
                    writeln!(stdout)?;
                }
                return Err(anyhow!("{err}"));
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::TurnUsage(_)
            | AgentEvent::SteeringInjected { .. } => {}
        }
    }

    let messages = final_messages.context("agent stream ended unexpectedly without completing")?;
    Ok((messages, compacted))
}

fn open_session_store(
    session_mode: &SessionMode,
    session_db: Option<PathBuf>,
) -> Result<Option<SessionStore>> {
    if *session_mode == SessionMode::Ephemeral {
        return Ok(None);
    }

    let db_path = resolve_session_db_path(session_db)?;
    let store = SessionStore::open(&db_path)
        .with_context(|| format!("failed to open session database {}", db_path.display()))?;
    Ok(Some(store))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures_util::stream;
    use indoc::{formatdoc, indoc};
    use tempfile::TempDir;

    use ox_core::agent::{AgentConfig, AgentEvent, AgentStopReason};
    use ox_core::client::{
        ClientError, EventStream, Request, ResponseEvent, StopReason, Usage, Wire,
    };
    use ox_core::config::AttachmentsConfig;
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
    use ox_core::memory::MemoryConfig;
    use ox_core::plugin::PluginConfig;
    use ox_core::session::SessionStore;
    use ox_core::skills::SkillRegistry;
    use ox_core::trust::TrustDecision;

    use crate::SessionArgs;
    use crate::sessions::SessionMode;

    use super::{AgentRunParams, open_session_store, render_agent_stream, run_agent_with_io};

    struct ScriptedWire {
        requests: Mutex<Vec<Request>>,
        responses: Mutex<VecDeque<Vec<ResponseEvent>>>,
    }

    impl ScriptedWire {
        fn new(responses: Vec<Vec<ResponseEvent>>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn recorded_requests(&self) -> Vec<Request> {
            self.requests.lock().expect("lock requests").clone()
        }
    }

    #[async_trait]
    impl Wire for ScriptedWire {
        async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
            self.requests.lock().expect("lock requests").push(req);
            let events = self
                .responses
                .lock()
                .expect("lock responses")
                .pop_front()
                .expect("scripted response available");
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
        }
    }

    #[test]
    fn open_session_store_handles_ephemeral_and_persistent_modes() {
        let dir = TempDir::new().expect("create temp dir");
        let db_path = dir.path().join("sessions.db");

        assert!(
            open_session_store(&SessionMode::Ephemeral, Some(db_path.clone()))
                .expect("ephemeral mode should succeed")
                .is_none()
        );
        assert!(!db_path.exists());

        let store = open_session_store(&SessionMode::New, Some(db_path.clone()))
            .expect("persistent mode should open store");
        assert!(store.is_some());
        assert!(db_path.exists());
    }

    #[test]
    fn resolve_session_mode_selects_expected_variant() {
        assert_eq!(
            SessionArgs {
                no_session: true,
                ..Default::default()
            }
            .to_mode(),
            SessionMode::Ephemeral
        );
        assert_eq!(
            SessionArgs {
                continue_session: true,
                ..Default::default()
            }
            .to_mode(),
            SessionMode::Continue
        );
        assert_eq!(
            SessionArgs {
                session: Some("s1".into()),
                ..Default::default()
            }
            .to_mode(),
            SessionMode::Resume("s1".into())
        );
        assert_eq!(
            SessionArgs {
                fork: true,
                ..Default::default()
            }
            .to_mode(),
            SessionMode::ForkLatest
        );
        assert_eq!(
            SessionArgs {
                session: Some("s1".into()),
                fork: true,
                ..Default::default()
            }
            .to_mode(),
            SessionMode::Fork("s1".into())
        );
        assert_eq!(SessionArgs::default().to_mode(), SessionMode::New);
    }

    fn test_run_params<'a>(
        wire: &Arc<ScriptedWire>,
        workdir: &std::path::Path,
        agent_cfg: AgentConfig,
        prompt: &str,
        store: Option<Arc<Mutex<SessionStore>>>,
        session_mode: &'a SessionMode,
    ) -> AgentRunParams<'a> {
        AgentRunParams {
            wire: Arc::clone(wire) as Arc<dyn Wire>,
            workdir: workdir.to_path_buf(),
            agent_cfg,
            prompt: prompt.into(),
            attachments: Vec::new(),
            attachments_cfg: AttachmentsConfig::default(),
            catalog_model: None,
            store,
            session_mode,
            hooks: Vec::new(),
            plugins: Vec::new(),
            skills: Arc::new(SkillRegistry::new()),
            memory_cfg: MemoryConfig::default(),
            trust: TrustDecision::Untrusted,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end test covering new, resumed, and ephemeral session flows sequentially"
    )]
    #[tokio::test]
    async fn run_agent_with_io_persists_resumes_and_respects_ephemeral_mode() {
        let dir = TempDir::new().expect("create temp dir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let wire = Arc::new(ScriptedWire::new(vec![
            vec![
                ResponseEvent::TextDelta("First answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ResponseEvent::TextDelta("Second answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
            vec![
                ResponseEvent::TextDelta("Ephemeral answer".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ]));
        let cfg = AgentConfig::new("gemini-4-hydrogen");

        // Turn 1: create a new session and persist user + assistant messages
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            test_run_params(
                &wire,
                dir.path(),
                cfg.clone(),
                "hello",
                Some(Arc::clone(&store)),
                &SessionMode::New,
            ),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("first run should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "First answer\n");

        let sessions = store
            .lock()
            .expect("lock store")
            .list_sessions()
            .expect("list sessions");
        assert_eq!(sessions.len(), 1);
        let session_id = sessions[0].id.clone();
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] created {session_id}\n")
        );
        let stored = store
            .lock()
            .expect("lock store")
            .load_messages(&session_id)
            .expect("load messages");
        assert_eq!(stored.len(), 2);

        // Turn 2: resume the session and verify prior history is sent and only new messages append
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let resume_mode = SessionMode::Resume(session_id.clone());
        run_agent_with_io(
            test_run_params(
                &wire,
                dir.path(),
                cfg.clone(),
                "follow up",
                Some(Arc::clone(&store)),
                &resume_mode,
            ),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("resumed run should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "Second answer\n");
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            format!("[session] resumed {session_id}\n")
        );

        let recorded = wire.recorded_requests();
        assert_eq!(recorded[0].messages.len(), 1);
        assert_eq!(recorded[1].messages.len(), 3);
        let stored = store
            .lock()
            .expect("lock store")
            .load_messages(&session_id)
            .expect("load messages");
        assert_eq!(stored.len(), 4);

        // Turn 3: ephemeral mode writes nothing to the store
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            test_run_params(
                &wire,
                dir.path(),
                cfg,
                "throwaway",
                None,
                &SessionMode::Ephemeral,
            ),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("ephemeral run should succeed");
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Ephemeral answer\n"
        );
        assert_eq!(stderr, b"");
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .list_sessions()
                .expect("list sessions")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn run_agent_with_io_wires_hooks_and_plugins() {
        let dir = TempDir::new().expect("create temp dir");
        let hook_marker = dir.path().join("hook-fired");
        let shutdown_marker = dir.path().join("plugin-shutdown");

        let shutdown_path = shutdown_marker.display();
        let plugin_script = formatdoc! {r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"demo","version":"0.1.0","tools":[{{"name":"echo_plugin","description":"Echo text","input_schema":{{"type":"object"}}}}]}}}}\n'
                        ;;
                    *'"method":"prompt/sections"'*)
                        printf '{{"jsonrpc":"2.0","id":2,"error":{{"code":-32601,"message":"method not found"}}}}\n'
                        ;;
                    *'"method":"tool/call"'*)
                        printf '{{"jsonrpc":"2.0","id":3,"result":{{"content":"from-plugin","is_error":false}}}}\n'
                        ;;
                    *'"method":"shutdown"'*)
                        touch '{shutdown_path}'
                        printf '{{"jsonrpc":"2.0","id":4,"result":{{}}}}\n'
                        exit 0
                        ;;
                esac
            done
        "#}
        .trim_end()
        .to_owned();

        let hooks = vec![HookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("echo_plugin".into()),
            command: vec![
                "sh".into(),
                "-c".into(),
                format!("touch '{}'", hook_marker.display()),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }];
        let plugins = vec![PluginConfig {
            name: "demo".into(),
            command: vec!["sh".into(), "-c".into(), plugin_script],
            timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: serde_json::Value::Null,
        }];

        let wire = Arc::new(ScriptedWire::new(vec![
            vec![
                ResponseEvent::ToolCall {
                    id: "call-1".into(),
                    name: "echo_plugin".into(),
                    arguments: serde_json::json!({}),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ],
            vec![
                ResponseEvent::TextDelta("Plugin done".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ]));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: AgentConfig::new("gemini-4-hydrogen"),
                prompt: "run plugin".into(),
                attachments: Vec::new(),
                attachments_cfg: AttachmentsConfig::default(),
                catalog_model: None,
                store: None,
                session_mode: &SessionMode::Ephemeral,
                hooks,
                plugins,
                skills: Arc::new(SkillRegistry::new()),
                memory_cfg: MemoryConfig::default(),
                trust: TrustDecision::Untrusted,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("agent run with hooks and plugins should succeed");

        assert_eq!(String::from_utf8(stdout).expect("utf8"), "Plugin done\n");
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            "[tool] echo_plugin\n"
        );
        assert!(hook_marker.exists(), "PreToolUse hook should have fired");
        assert!(
            shutdown_marker.exists(),
            "plugin should have received shutdown on exit"
        );
    }

    #[tokio::test]
    async fn run_agent_with_io_wires_plugin_hooks_prompt_sections_and_host_log() {
        let dir = TempDir::new().expect("create temp dir");
        let host_log_ack = dir.path().join("host-log-ack");
        let mutated_seen = dir.path().join("mutated-seen");

        let mutated_path = mutated_seen.display();
        let host_log_ack_path = host_log_ack.display();
        let plugin_script = formatdoc! {r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{{"jsonrpc":"2.0","id":1,"result":{{"name":"ext","version":"0.1.0","tools":[{{"name":"echo_plugin","description":"Echo text","input_schema":{{"type":"object"}}}}],"hooks":[{{"event":"PreToolUse","matcher":"echo_plugin"}}]}}}}\n'
                        ;;
                    *'"method":"prompt/sections"'*)
                        printf '{{"jsonrpc":"2.0","id":2,"result":{{"sections":[{{"name":"plugin_guide","content":"Follow plugin protocol strictly"}}]}}}}\n'
                        ;;
                    *'"method":"hook/invoke"'*)
                        printf '{{"jsonrpc":"2.0","id":3,"result":{{"hookSpecificOutput":{{"updatedInput":{{"text":"mutated"}}}}}}}}\n'
                        ;;
                    *'"method":"tool/call"'*)
                        case "$line" in
                            *'"text":"mutated"'*) touch '{mutated_path}' ;;
                        esac
                        printf '{{"jsonrpc":"2.0","id":99,"method":"host/log","params":{{"level":"info","target":"ext","message":"running echo_plugin"}}}}\n'
                        IFS= read -r host_reply
                        case "$host_reply" in
                            *'"id":99'*'"result":{{}}'*) touch '{host_log_ack_path}' ;;
                        esac
                        printf '{{"jsonrpc":"2.0","id":4,"result":{{"content":"echoed-mutated","is_error":false}}}}\n'
                        ;;
                    *'"method":"shutdown"'*)
                        printf '{{"jsonrpc":"2.0","id":5,"result":{{}}}}\n'
                        exit 0
                        ;;
                esac
            done
        "#}
        .trim_end()
        .to_owned();

        let plugins = vec![PluginConfig {
            name: "ext".into(),
            command: vec!["sh".into(), "-c".into(), plugin_script],
            timeout_ms: Some(5_000),
            env: BTreeMap::new(),
            config: serde_json::Value::Null,
        }];

        let wire = Arc::new(ScriptedWire::new(vec![
            vec![
                ResponseEvent::ToolCall {
                    id: "call-1".into(),
                    name: "echo_plugin".into(),
                    arguments: serde_json::json!({ "text": "original" }),
                    thought_signature: None,
                },
                ResponseEvent::Done(StopReason::ToolUse),
            ],
            vec![
                ResponseEvent::TextDelta("All wired".into()),
                ResponseEvent::Done(StopReason::EndTurn),
            ],
        ]));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            AgentRunParams {
                wire: Arc::clone(&wire) as Arc<dyn Wire>,
                workdir: dir.path().to_path_buf(),
                agent_cfg: AgentConfig::new("gemini-4-hydrogen"),
                prompt: "use plugin".into(),
                attachments: Vec::new(),
                attachments_cfg: AttachmentsConfig::default(),
                catalog_model: None,
                store: None,
                session_mode: &SessionMode::Ephemeral,
                hooks: Vec::new(),
                plugins,
                skills: Arc::new(SkillRegistry::new()),
                memory_cfg: MemoryConfig::default(),
                trust: TrustDecision::Untrusted,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("end-to-end plugin run should succeed");

        assert_eq!(String::from_utf8(stdout).expect("utf8"), "All wired\n");
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 2);
        let system = requests[0]
            .system
            .as_deref()
            .expect("first request should include plugin prompt section");
        assert!(system.contains("Follow plugin protocol strictly"));
        assert!(
            mutated_seen.exists(),
            "plugin PreToolUse hook should have mutated tool input"
        );
        assert!(
            host_log_ack.exists(),
            "plugin should have received host/log response during tool/call"
        );
    }

    #[tokio::test]
    async fn render_agent_stream_formats_text_tools_and_max_turns() {
        let events = vec![
            AgentEvent::ThinkingDelta("plan".into()),
            AgentEvent::TextDelta("Working".into()),
            AgentEvent::TextDelta(String::new()),
            AgentEvent::ToolCallStart {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.txt"}),
            },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            },
            AgentEvent::ToolCallStart {
                id: "c2".into(),
                name: "edit".into(),
                arguments: serde_json::json!({}),
            },
            AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "edit".into(),
                content: "boom".into(),
                is_error: true,
            },
            AgentEvent::TurnUsage(Usage::default()),
            AgentEvent::TextDelta("Done".into()),
            AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(Box::pin(stream::iter(events)), &mut stdout, &mut stderr)
            .await
            .expect("render should succeed");

        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            indoc! {"
                Working
                Done
            "}
        );
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            indoc! {"
                [tool] read
                [tool] edit
                [tool:error] edit: boom
                warning: max turns (2) reached
            "}
        );
    }

    #[tokio::test]
    async fn render_agent_stream_handles_error_and_unexpected_close() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("partial".into()),
                AgentEvent::Error("wire failed".into()),
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("error event must fail");
        assert_eq!(err.to_string(), "wire failed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "partial\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = render_agent_stream(
            Box::pin(stream::iter(vec![AgentEvent::TextDelta("hi\n".into())])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("stream closing without Done must fail");
        assert!(err.to_string().contains("ended unexpectedly"));
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "hi\n");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_agent_stream(
            Box::pin(stream::iter(vec![
                AgentEvent::TextDelta("ok\n".into()),
                AgentEvent::Done {
                    reason: AgentStopReason::Completed(StopReason::EndTurn),
                    turns: 1,
                    messages: Vec::new(),
                },
            ])),
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("completed stream should succeed");
        assert_eq!(String::from_utf8(stdout).expect("utf8"), "ok\n");
        assert_eq!(stderr, b"");
    }

    #[tokio::test]
    async fn run_agent_with_io_sends_loaded_attachments_in_user_message() {
        let dir = TempDir::new().expect("create temp dir");
        let img_path = dir.path().join("diagram.png");
        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        std::fs::write(&img_path, png_bytes).expect("write png");

        let attachment =
            ox_core::attachments::load_attachment_from_path(&img_path, 1024).expect("load png");
        let wire = Arc::new(ScriptedWire::new(vec![vec![
            ResponseEvent::TextDelta("Looks like a PNG".into()),
            ResponseEvent::Done(StopReason::EndTurn),
        ]]));

        let mut params = test_run_params(
            &wire,
            dir.path(),
            AgentConfig::new("gemini-4-hydrogen"),
            "describe this image",
            None,
            &SessionMode::Ephemeral,
        );
        params.attachments = vec![attachment.clone()];

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(params, &mut stdout, &mut stderr)
            .await
            .expect("headless run with attachment should succeed");

        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            "Looks like a PNG\n"
        );
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].messages[0].content,
            vec![
                ox_core::message::ContentBlock::Text {
                    text: "describe this image".into(),
                },
                attachment,
            ]
        );
    }

    #[tokio::test]
    async fn render_agent_stream_reports_compaction_to_stderr() {
        use ox_core::compaction::CompactionTrigger;

        let events = vec![
            AgentEvent::TextDelta("before".into()),
            AgentEvent::Compacted {
                before_messages: 8,
                after_messages: 3,
                summary_chars: 180,
                trigger: CompactionTrigger::Auto,
            },
            AgentEvent::TextDelta("after".into()),
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let (_messages, compacted) =
            render_agent_stream(Box::pin(stream::iter(events)), &mut stdout, &mut stderr)
                .await
                .expect("render should succeed");

        assert!(compacted);
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            indoc! {"
                before
                after
            "}
        );
        assert_eq!(
            String::from_utf8(stderr).expect("utf8"),
            "[compacted] (auto) 8 -> 3 messages (180 chars summary)\n"
        );
    }
}
