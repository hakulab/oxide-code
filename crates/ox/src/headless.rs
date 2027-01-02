//! Headless agent execution, single-turn completion, and stream rendering.

use std::io::Write;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use futures_util::StreamExt as _;
use ox_core::agent::{
    AgentConfig, AgentEvent, AgentEventStream, AgentStopReason, CancellationToken, RunOptions,
    steering_channel,
};
use ox_core::attachments::load_attachment_from_path;
use ox_core::client::{Request, ResponseEvent, Wire};
use ox_core::mailbox::{AgentMailbox, ROOT_PEER_ID};
use ox_core::message::{
    ContentBlock, Message, format_server_tool_result, format_server_tool_summary,
};
use ox_core::session::{SessionLease, SessionStore, generate_session_id, with_session_store};
use ox_core::subagent::{TeamEvent, TeamHandle};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::RunArgs;
use crate::runtime::{resolve_default_config_path, wait_for_shutdown_signal};
use crate::sessions::{SessionContext, SessionMode, open_optional_session_store, prepare_session};
use crate::workspace::{
    AssembleAgentInputs, PluginChannels, ResolveWorkspaceOptions, WorkspaceRuntime,
    shutdown_plugins, start_peer_session_handle,
};

pub(crate) async fn run_headless(args: RunArgs, config_from_cli: bool) -> Result<()> {
    if let Some(target) =
        crate::daemon::resolve_daemon_client_target(crate::daemon::DaemonClientTargetRequest {
            flags: &args.daemon,
            detach: args.detach,
            workspace: &args.workspace,
            storage: &args.session.storage,
            config_from_cli,
            mode: crate::daemon::DaemonOverrideMode::Run,
        })
        .await?
    {
        return crate::daemon::run_headless_via_daemon(
            args,
            &target.socket_path,
            target.attachment_max_bytes,
            std::io::stdout(),
            std::io::stderr(),
        )
        .await;
    }

    let ws = WorkspaceRuntime::resolve(
        &args.workspace,
        resolve_default_config_path(),
        ResolveWorkspaceOptions::default(),
    )
    .await?;

    let session_mode = args.session.to_mode();
    let store =
        open_optional_session_store(session_mode.as_ref(), args.session.storage.session_db)?;
    let attachments = args
        .attach
        .iter()
        .map(|path| load_attachment_from_path(path, ws.runtime.extensions.attachments.max_bytes))
        .collect::<Result<Vec<_>, _>>()?;
    let explicit_system = args.workspace.provider.system.clone();
    let agent_cfg = ws
        .runtime
        .agent_config(explicit_system.clone(), args.workspace.max_turns);
    let session = store.as_ref().zip(session_mode.as_ref());
    run_agent_with_io(
        &ws,
        agent_cfg,
        HeadlessRunInput {
            prompt: args.prompt,
            explicit_system,
            attachments,
            session,
            requested_mode: args.workspace.mode,
            enable_peer_ipc: true,
        },
        std::io::stdout(),
        std::io::stderr(),
    )
    .await
}

pub(crate) async fn run_complete(wire: &dyn Wire, req: Request, mut out: impl Write) -> Result<()> {
    let mut stream = wire.stream(req).await?;
    let mut wrote_text = false;
    let mut ends_with_newline = false;
    while let Some(event) = stream.next().await {
        if let ResponseEvent::TextDelta(text) = event?
            && !text.is_empty()
        {
            write!(out, "{text}")?;
            out.flush()?;
            wrote_text = true;
            ends_with_newline = text.ends_with('\n');
        }
    }
    if wrote_text && !ends_with_newline {
        writeln!(out)?;
    }
    Ok(())
}

type SessionArg<'a> = Option<(&'a Arc<Mutex<SessionStore>>, &'a SessionMode)>;

struct HeadlessRunInput<'a> {
    prompt: String,
    explicit_system: Option<String>,
    attachments: Vec<ContentBlock>,
    session: SessionArg<'a>,
    requested_mode: Option<ox_core::permissions::SessionMode>,
    enable_peer_ipc: bool,
}

async fn run_agent_with_io(
    ws: &WorkspaceRuntime,
    agent_cfg: AgentConfig,
    input: HeadlessRunInput<'_>,
    stdout: impl Write,
    mut stderr: impl Write,
) -> Result<()> {
    let HeadlessRunInput {
        prompt,
        explicit_system,
        attachments,
        session,
        requested_mode,
        enable_peer_ipc,
    } = input;
    let model_name = agent_cfg.model.clone();
    let session_ctx = SessionContext {
        model: &model_name,
        workdir: &ws.workdir,
        prompt: &prompt,
    };
    let is_new_session = matches!(session, Some((_, SessionMode::New)));
    let defer_session_prepare = is_new_session
        || matches!(
            session,
            Some((_, SessionMode::Fork(_) | SessionMode::ForkLatest))
        );
    let mut prepared = if defer_session_prepare {
        PreparedHeadlessSession::empty()
    } else {
        prepare_headless_session(session, &session_ctx, &mut stderr).await?
    };

    let mailbox = Arc::new(AgentMailbox::new());
    let (steering_tx, steering_rx) = steering_channel();
    _ = mailbox.register(ROOT_PEER_ID, steering_tx);
    let (team_event_tx, mut team_event_rx) = mpsc::unbounded_channel();
    let assembled = ws
        .assemble_agent(
            AssembleAgentInputs {
                agent_cfg,
                explicit_system,
                channels: PluginChannels::default(),
                model_resolver: None,
                permission_handler: None,
                mailbox: Some(Arc::clone(&mailbox)),
                session_store: session.map(|(store, _)| Arc::clone(store)),
                team_event_tx: Some(team_event_tx),
            },
            requested_mode,
        )
        .await?;
    let mut agent = assembled.agent;
    let plugin_clients = assembled.plugins;
    let team = assembled.team;
    if defer_session_prepare {
        match prepare_deferred_headless_session(session, &session_ctx, is_new_session, &mut stderr)
            .await
        {
            Ok(created) => prepared = created,
            Err(err) => {
                shutdown_headless_runtime(team, None, &plugin_clients).await;
                return Err(err);
            }
        }
    }
    prepared
        .messages
        .push(Message::user_with_attachments(prompt, attachments));
    if let (Some((store, _)), Some(id)) = (session, &prepared.session_id) {
        agent = agent
            .with_session_async(Arc::clone(store), id.clone())
            .await;
    }
    let peer_handle = enable_peer_ipc.then(|| {
        let peer_session_id = prepared
            .session_id
            .clone()
            .unwrap_or_else(generate_session_id);
        start_peer_session_handle(
            mailbox,
            peer_session_id,
            ws.workdir.clone(),
            prepared.session_title.take(),
        )
    });
    let peer_handle = peer_handle.flatten();
    let cancel = CancellationToken::new();
    let opts = RunOptions::default()
        .with_steering(steering_rx)
        .with_cancel(cancel.clone());
    let stream = agent.run(std::mem::take(&mut prepared.messages), opts);
    let shutdown = wait_for_shutdown_signal();
    let run_result = render_agent_stream(stream, stdout, &mut stderr, &cancel, shutdown).await;
    if let Some(team) = &team
        && run_result.is_ok()
    {
        drain_active_oneshot_agents(team, &mut team_event_rx).await;
    }
    shutdown_headless_runtime(team, peer_handle, &plugin_clients).await;
    finalize_headless_session(session, is_new_session, prepared, run_result, &mut stderr).await
}

async fn finalize_headless_session(
    session: SessionArg<'_>,
    is_new_session: bool,
    prepared: PreparedHeadlessSession,
    run_result: Result<(Vec<Message>, bool)>,
    stderr: &mut impl Write,
) -> Result<()> {
    let (final_messages, compacted) = match run_result {
        Ok(completed) => completed,
        Err(err) => {
            if is_new_session
                && let (Some((store, _)), Some(id)) = (session, prepared.session_id.as_deref())
            {
                cleanup_empty_new_session(store, id).await;
            }
            return Err(err);
        }
    };

    if let (Some((store, _)), Some(id)) = (session, prepared.session_id) {
        persist_run_messages(store, &id, &final_messages, prepared.prior_count, compacted).await?;
        if is_new_session {
            writeln!(stderr, "[session] created {id}")?;
        }
    }
    drop(prepared.session_lease);

    Ok(())
}

async fn shutdown_headless_runtime(
    team: Option<Arc<TeamHandle>>,
    peer_handle: Option<ox_core::mailbox::PeerSessionHandle>,
    plugin_clients: &[Arc<ox_core::plugin::PluginClient>],
) {
    if let Some(team) = team {
        _ = team.shutdown_all().await;
    }
    if let Some(handle) = peer_handle {
        handle.shutdown().await;
    }
    shutdown_plugins(plugin_clients).await;
}

async fn drain_active_oneshot_agents(
    team: &TeamHandle,
    event_rx: &mut mpsc::UnboundedReceiver<TeamEvent>,
) {
    if !team.has_active_oneshot() {
        return;
    }

    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    while team.has_active_oneshot() {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            event = event_rx.recv() => {
                if event.is_none() {
                    break;
                }
            }
        }
    }
}

struct PreparedHeadlessSession {
    messages: Vec<Message>,
    prior_count: usize,
    session_id: Option<String>,
    session_title: Option<String>,
    session_lease: Option<SessionLease>,
}

impl PreparedHeadlessSession {
    fn empty() -> Self {
        Self {
            messages: Vec::new(),
            prior_count: 0,
            session_id: None,
            session_title: None,
            session_lease: None,
        }
    }
}

async fn prepare_deferred_headless_session(
    session: SessionArg<'_>,
    ctx: &SessionContext<'_>,
    silence_stderr: bool,
    stderr: &mut impl Write,
) -> Result<PreparedHeadlessSession> {
    if silence_stderr {
        let mut sink = std::io::sink();
        prepare_headless_session(session, ctx, &mut sink).await
    } else {
        prepare_headless_session(session, ctx, stderr).await
    }
}

async fn prepare_headless_session(
    session: SessionArg<'_>,
    ctx: &SessionContext<'_>,
    stderr: &mut impl Write,
) -> Result<PreparedHeadlessSession> {
    let Some((store, session_mode)) = session else {
        return Ok(PreparedHeadlessSession::empty());
    };
    let session_mode = session_mode.clone();
    let model = ctx.model.to_owned();
    let workdir = ctx.workdir.to_path_buf();
    let prompt = ctx.prompt.to_owned();
    let (result, notice_bytes) = with_session_store(store, move |guard| {
        let mut notice_buf = Vec::new();
        let owned_ctx = SessionContext {
            model: &model,
            workdir: &workdir,
            prompt: &prompt,
        };
        let prepared = prepare_session(guard, &session_mode, &owned_ctx, &mut notice_buf).and_then(
            |session| {
                let session_lease = guard.acquire_lease(&session.id).with_context(|| {
                    format!("failed to acquire lease for session {}", session.id)
                })?;
                let prior_count = session.prior_messages.len();
                Ok(PreparedHeadlessSession {
                    messages: session.prior_messages,
                    prior_count,
                    session_id: Some(session.id),
                    session_title: Some(session.title),
                    session_lease,
                })
            },
        );
        (prepared, notice_buf)
    })
    .await;
    if !notice_bytes.is_empty() {
        stderr.write_all(&notice_bytes)?;
    }
    result
}

async fn cleanup_empty_new_session(store: &Arc<Mutex<SessionStore>>, session_id: &str) {
    let id = session_id.to_owned();
    with_session_store(store, move |guard| {
        let has_messages = guard
            .load_messages(&id)
            .map_or(true, |msgs| !msgs.is_empty());
        let has_children = guard
            .list_child_sessions(&id)
            .map_or(true, |children| !children.is_empty());
        if !has_messages && !has_children {
            _ = guard.delete_session(&id);
        }
    })
    .await;
}

async fn persist_run_messages(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    final_messages: &[Message],
    prior_count: usize,
    compacted: bool,
) -> Result<()> {
    let id = session_id.to_owned();
    let messages = final_messages.to_vec();
    with_session_store(store, move |guard| {
        guard.append_turn_messages(&id, &messages, prior_count, compacted)
    })
    .await
    .with_context(|| format!("failed to persist messages to session {session_id}"))
}

async fn render_agent_stream(
    mut stream: AgentEventStream,
    stdout: impl Write,
    stderr: impl Write,
    cancel: &CancellationToken,
    shutdown: impl Future<Output = ()>,
) -> Result<(Vec<Message>, bool)> {
    let mut renderer = StreamRenderer::new(stdout, stderr);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => {
                cancel.cancel();
                renderer.ensure_newline()?;
                return Err(anyhow!("interrupted"));
            }
            event = stream.next() => {
                let Some(event) = event else {
                    break;
                };
                renderer.handle_event(event)?;
            }
        }
    }
    renderer.finish()
}

struct StreamRenderer<WOut, WErr> {
    stdout: WOut,
    stderr: WErr,
    wrote_text: bool,
    ends_with_newline: bool,
    final_messages: Option<Vec<Message>>,
    compacted: bool,
}

impl<WOut: Write, WErr: Write> StreamRenderer<WOut, WErr> {
    fn new(stdout: WOut, stderr: WErr) -> Self {
        Self {
            stdout,
            stderr,
            wrote_text: false,
            ends_with_newline: false,
            final_messages: None,
            compacted: false,
        }
    }

    fn handle_event(&mut self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::TextDelta(text) => {
                if !text.is_empty() {
                    write!(self.stdout, "{text}")?;
                    self.stdout.flush()?;
                    self.wrote_text = true;
                    self.ends_with_newline = text.ends_with('\n');
                }
            }

            AgentEvent::ToolCallStart { name, .. } => {
                self.ensure_newline()?;
                writeln!(self.stderr, "[tool] {name}")?;
            }

            AgentEvent::ToolResult {
                name,
                content,
                is_error,
                ..
            } => {
                if is_error {
                    writeln!(self.stderr, "[tool:error] {name}: {content}")?;
                }
            }

            AgentEvent::ServerToolUse { name, input, .. } => {
                self.write_server_tool_use(&name, &input)?;
            }

            AgentEvent::ServerToolResult {
                content, is_error, ..
            } if is_error => {
                let rendered = format_server_tool_result(&content, true);
                writeln!(self.stderr, "[server-tool:error] {rendered}")?;
            }

            AgentEvent::Compacted {
                before_messages,
                after_messages,
                summary_chars,
                trigger,
                ..
            } => {
                self.write_compacted(before_messages, after_messages, summary_chars, trigger)?;
            }

            AgentEvent::CompactionFailed { error, attempts } => {
                self.ensure_newline()?;
                let unit = if attempts == 1 { "attempt" } else { "attempts" };
                writeln!(
                    self.stderr,
                    "[compaction:error] automatic compaction failed after {attempts} {unit}: {error}. Continuing without compacting, and automatic compaction is paused until context usage drops below the threshold."
                )?;
            }

            AgentEvent::CompactionWarning(warning) => {
                self.ensure_newline()?;
                writeln!(self.stderr, "[compaction:warning] {warning}")?;
            }

            AgentEvent::Done {
                reason,
                turns,
                messages,
            } => {
                self.final_messages = Some(messages);
                self.ensure_newline()?;
                if matches!(reason, AgentStopReason::MaxTurnsReached) {
                    writeln!(self.stderr, "warning: max turns ({turns}) reached")?;
                }
            }

            AgentEvent::PromptRejected { reason } => {
                self.ensure_newline()?;
                return Err(anyhow!("Blocked by hook: {reason}"));
            }

            AgentEvent::SteeringRejected { reason } => {
                self.ensure_newline()?;
                writeln!(self.stderr, "[hook:blocked] {reason}")?;
            }

            AgentEvent::Error(err) => {
                self.ensure_newline()?;
                return Err(anyhow!("{err}"));
            }

            AgentEvent::SteeringInjected { message, .. } => {
                self.ensure_newline()?;
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                writeln!(self.stderr, "[peer] {text}")?;
            }

            AgentEvent::ThinkingDelta(_)
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::ServerToolResult { .. }
            | AgentEvent::Citation(_)
            | AgentEvent::TurnUsage(_)
            | AgentEvent::Compacting { .. }
            | AgentEvent::SessionModeChanged(_) => {}
        }
        Ok(())
    }

    fn write_server_tool_use(&mut self, name: &str, input: &Value) -> Result<()> {
        self.ensure_newline()?;
        match format_server_tool_summary(input) {
            Some(summary) => writeln!(self.stderr, "[server-tool] {name}: {summary}")?,
            None => writeln!(self.stderr, "[server-tool] {name}")?,
        }
        Ok(())
    }

    fn write_compacted(
        &mut self,
        before_messages: usize,
        after_messages: usize,
        summary_chars: usize,
        trigger: ox_core::compaction::CompactionTrigger,
    ) -> Result<()> {
        self.compacted = true;
        self.ensure_newline()?;
        let trigger_label = trigger.as_str();
        writeln!(
            self.stderr,
            "[compacted] ({trigger_label}) {before_messages} -> {after_messages} messages ({summary_chars} chars summary)"
        )?;
        Ok(())
    }

    fn finish(self) -> Result<(Vec<Message>, bool)> {
        let messages = self
            .final_messages
            .context("agent stream ended unexpectedly without completing")?;
        Ok((messages, self.compacted))
    }

    fn ensure_newline(&mut self) -> Result<()> {
        if self.wrote_text && !self.ends_with_newline {
            writeln!(self.stdout)?;
            self.ends_with_newline = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures_util::stream;
    use ox_core::agent::{AgentConfig, AgentEvent, AgentStopReason};
    use ox_core::attachments::load_attachment_from_path;
    use ox_core::client::{ClientError, EventStream, Request, StopReason, Usage, Wire};
    use ox_core::compaction::CompactionTrigger;
    use ox_core::config::{ProviderConfig, ProviderWire};
    use ox_core::hooks::{HookConfig, HookErrorPolicy, HookEvent};
    use ox_core::message::{ContentBlock, Message};
    use ox_core::plugin::PluginConfig;
    use ox_core::session::SessionStore;
    use ox_core::test_support::{ScriptedWire, TEST_MODEL, error_turn, text_turn, tool_call_turn};
    use ox_core::trust::TrustDecision;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{
        HeadlessRunInput, SessionArg, cleanup_empty_new_session, persist_run_messages,
        render_agent_stream, run_agent_with_io, run_complete,
    };
    use crate::runtime::{
        ModelRuntime, RawTuiConfig, ResolvedRuntime, SubagentRuntimeConfig, WorkspaceExtensions,
    };
    use crate::sessions::SessionMode;
    use crate::test_support::mock_plugin_command;
    use crate::workspace::WorkspaceRuntime;

    #[tokio::test]
    async fn run_complete_appends_single_trailing_newline() {
        for (label, reply, expected) in [
            ("without newline", "hello", "hello\n"),
            ("already has newline", "hello\n", "hello\n"),
            ("empty reply", "", ""),
        ] {
            let wire = ScriptedWire::from_turns([text_turn(reply)]);
            let req = Request {
                model: TEST_MODEL.to_owned(),
                system: None,
                messages: vec![Message::user("hi")],
                tools: Vec::new(),
                server_tools: Vec::new(),
                extra_body: BTreeMap::new(),
                max_output_tokens: None,
                reasoning_effort: None,
                prompt_cache_key: None,
            };
            let mut out = Vec::new();
            run_complete(&wire, req, &mut out)
                .await
                .expect("run_complete should succeed");
            assert_eq!(
                String::from_utf8(out).expect("utf8"),
                expected,
                "case: {label}"
            );
        }
    }

    #[tokio::test]
    async fn run_agent_with_io_persists_and_resumes_session() {
        let dir = TempDir::new().expect("create temp dir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let wire = Arc::new(ScriptedWire::from_turns([
            text_turn("First answer"),
            text_turn("Second answer"),
        ]));

        let (stdout, stderr) = run_text_turn(
            &wire,
            dir.path(),
            "hello",
            Some(Arc::clone(&store)),
            Some(&SessionMode::New),
        )
        .await;

        assert_eq!(stdout, "First answer\n");
        let sessions = store
            .lock()
            .expect("lock store")
            .list_sessions(ox_core::session::SessionArchiveFilter::Active)
            .expect("list sessions");
        assert_eq!(sessions.len(), 1);
        let session_id = sessions[0].id.clone();
        assert_eq!(stderr, format!("[session] created {session_id}\n"));
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages(&session_id)
                .expect("load messages")
                .len(),
            2
        );

        let resume_mode = SessionMode::Resume(session_id.clone());
        let (stdout, stderr) = run_text_turn(
            &wire,
            dir.path(),
            "follow up",
            Some(Arc::clone(&store)),
            Some(&resume_mode),
        )
        .await;

        assert_eq!(stdout, "Second answer\n");
        assert_eq!(stderr, format!("[session] resumed {session_id}\n"));
        let recorded = wire.recorded_requests();
        assert_eq!(recorded[0].messages.len(), 1);
        assert_eq!(recorded[1].messages.len(), 3);
        assert_eq!(
            store
                .lock()
                .expect("lock store")
                .load_messages(&session_id)
                .expect("load messages")
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn run_agent_with_io_failed_new_session_leaves_no_orphan_record() {
        let dir = TempDir::new().expect("create temp dir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let failing_wire = Arc::new(ScriptedWire::from_turns([error_turn(
            ClientError::StreamParse("provider unavailable".to_owned()),
        )]));
        let ws = test_workspace(&failing_wire, dir.path());

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = run_agent_with_io(
            &ws,
            AgentConfig::new(TEST_MODEL),
            HeadlessRunInput {
                prompt: "initial prompt".into(),
                explicit_system: None,
                attachments: Vec::new(),
                session: Some((&store, &SessionMode::New)),
                requested_mode: None,
                enable_peer_ipc: false,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("wire error must fail run");

        assert!(err.to_string().contains("provider unavailable"));
        assert!(
            store
                .lock()
                .expect("lock store")
                .list_sessions(ox_core::session::SessionArchiveFilter::Active)
                .expect("list sessions")
                .is_empty(),
            "failed initial ox run must not leave an orphaned 0-message session"
        );
        assert!(
            !String::from_utf8(stderr)
                .expect("utf8")
                .contains("[session] created"),
            "failed initial ox run must not announce a created session"
        );

        // Resuming an existing session that fails must preserve the existing session.
        let existing_id = "existing-session";
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session(existing_id, "Existing", TEST_MODEL, "/tmp")
                .expect("create existing session");
            guard
                .append_message(existing_id, &Message::user("prior"))
                .expect("append prior user");
            guard
                .append_message(existing_id, &Message::assistant("prior reply"))
                .expect("append prior assistant");
        }
        let failing_resume_wire = Arc::new(ScriptedWire::from_turns([error_turn(
            ClientError::StreamParse("resume boom".to_owned()),
        )]));
        let ws_resume = test_workspace(&failing_resume_wire, dir.path());
        let resume_mode = SessionMode::Resume(existing_id.to_owned());

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = run_agent_with_io(
            &ws_resume,
            AgentConfig::new(TEST_MODEL),
            HeadlessRunInput {
                prompt: "follow up".into(),
                explicit_system: None,
                attachments: Vec::new(),
                session: Some((&store, &resume_mode)),
                requested_mode: None,
                enable_peer_ipc: false,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("resumed wire error must fail run");

        assert!(err.to_string().contains("resume boom"));
        let guard = store.lock().expect("lock store");
        assert!(
            guard
                .get_session(existing_id)
                .expect("get session")
                .is_some(),
            "failed resume must preserve existing session"
        );
        assert_eq!(
            guard
                .load_messages(existing_id)
                .expect("load messages")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn run_agent_with_io_failed_assembly_does_not_create_forked_session() {
        let dir = TempDir::new().expect("create temp dir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let source_id = "fork-source";
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session(source_id, "Source", TEST_MODEL, "/tmp")
                .expect("create source session");
            guard
                .append_message(source_id, &Message::user("prior"))
                .expect("append prior user");
        }

        let wire = Arc::new(ScriptedWire::from_turns([]));
        let mut ws = test_workspace(&wire, dir.path());
        ws.runtime.extensions.plugins.push(PluginConfig {
            name: "broken-plugin".into(),
            command: vec!["/nonexistent/ox-plugin-binary".into()],
            enabled: Some(true),
            timeout_ms: None,
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: serde_json::Value::Null,
        });

        for mode in [
            SessionMode::Fork(source_id.to_owned()),
            SessionMode::ForkLatest,
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let err = run_agent_with_io(
                &ws,
                AgentConfig::new(TEST_MODEL),
                HeadlessRunInput {
                    prompt: "branch prompt".into(),
                    explicit_system: None,
                    attachments: Vec::new(),
                    session: Some((&store, &mode)),
                    requested_mode: None,
                    enable_peer_ipc: false,
                },
                &mut stdout,
                &mut stderr,
            )
            .await
            .expect_err("broken plugin must fail agent assembly");

            assert!(
                err.to_string().contains("broken-plugin"),
                "unexpected error: {err:#}"
            );
            assert!(
                !String::from_utf8(stderr)
                    .expect("utf8")
                    .contains("[session] forked"),
                "failed assembly must not announce a forked session"
            );
            let sessions = store
                .lock()
                .expect("lock store")
                .list_sessions(ox_core::session::SessionArchiveFilter::Active)
                .expect("list sessions");
            assert_eq!(sessions.len(), 1);
            assert_eq!(sessions[0].id, source_id);
        }
    }

    #[tokio::test]
    async fn run_agent_with_io_ephemeral_mode_omits_session_output() {
        let dir = TempDir::new().expect("create temp dir");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("Ephemeral answer")]));

        let (stdout, stderr) = run_text_turn(&wire, dir.path(), "throwaway", None, None).await;

        assert_eq!(stdout, "Ephemeral answer\n");
        assert_eq!(stderr, "");
    }

    #[tokio::test]
    async fn run_agent_with_io_sends_loaded_attachments_in_user_message() {
        let dir = TempDir::new().expect("create temp dir");
        let img_path = dir.path().join("diagram.png");
        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        std::fs::write(&img_path, png_bytes).expect("write png");

        let attachment = load_attachment_from_path(&img_path, 1024).expect("load png");
        let wire = Arc::new(ScriptedWire::from_turns([text_turn("Looks like a PNG")]));

        let ws = test_workspace(&wire, dir.path());
        let (stdout, _stderr) =
            run_with_captured_io(&ws, "describe this image", vec![attachment.clone()], None).await;

        assert_eq!(stdout, "Looks like a PNG\n");
        let requests = wire.recorded_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].messages[0].content,
            vec![
                ContentBlock::Text {
                    text: "describe this image".into(),
                    citations: Vec::new(),
                },
                attachment,
            ]
        );
    }

    #[tokio::test]
    async fn run_agent_with_io_wires_hooks_and_plugins() {
        let dir = TempDir::new().expect("create temp dir");
        let hook_marker = dir.path().join("hook-fired");
        let shutdown_marker = dir.path().join("plugin-shutdown");

        let hooks = vec![HookConfig {
            event: HookEvent::PreToolUse,
            matchers: vec!["echo_plugin".into()],
            command: vec!["touch".into(), hook_marker.display().to_string()],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }];
        let plugins = vec![PluginConfig {
            name: "demo".into(),
            command: mock_plugin_command("echo_shutdown", &[&shutdown_marker]),
            enabled: None,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: serde_json::Value::Null,
        }];

        let wire = Arc::new(ScriptedWire::from_turns([
            tool_call_turn("call-1", "echo_plugin", json!({})),
            text_turn("Plugin done"),
        ]));

        let mut ws = test_workspace(&wire, dir.path());
        ws.runtime.extensions.hooks = hooks;
        ws.runtime
            .extensions
            .hooks
            .push(allow_all_permission_hook());
        ws.runtime.extensions.plugins = plugins;
        let (stdout, stderr) = run_with_captured_io(&ws, "run plugin", Vec::new(), None).await;

        assert_eq!(stdout, "Plugin done\n");
        assert_eq!(stderr, "[tool] echo_plugin\n");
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

        let plugins = vec![PluginConfig {
            name: "ext".into(),
            command: mock_plugin_command("ext_hook_log", &[&mutated_seen, &host_log_ack]),
            enabled: None,
            timeout_ms: Some(5_000),
            startup_timeout_ms: None,
            env: BTreeMap::new(),
            config: serde_json::Value::Null,
        }];

        let wire = Arc::new(ScriptedWire::from_turns([
            tool_call_turn("call-1", "echo_plugin", json!({ "text": "original" })),
            text_turn("All wired"),
        ]));

        let mut ws = test_workspace(&wire, dir.path());
        ws.runtime
            .extensions
            .hooks
            .push(allow_all_permission_hook());
        ws.runtime.extensions.plugins = plugins;
        let (stdout, _stderr) = run_with_captured_io(&ws, "use plugin", Vec::new(), None).await;

        assert_eq!(stdout, "All wired\n");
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
    async fn cleanup_empty_new_session_deletes_only_empty_childless_sessions() {
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("empty", "Empty", TEST_MODEL, "/tmp")
                .expect("create empty session");
            guard
                .create_session("with-msg", "Has message", TEST_MODEL, "/tmp")
                .expect("create message session");
            guard
                .append_message("with-msg", &Message::user("hello"))
                .expect("append message");
            guard
                .create_session("with-child", "Parent", TEST_MODEL, "/tmp")
                .expect("create parent session");
            guard
                .create_child_session("child-1", "Child", TEST_MODEL, "/tmp", "with-child")
                .expect("create child session");
        }

        cleanup_empty_new_session(&store, "empty").await;
        cleanup_empty_new_session(&store, "with-msg").await;
        cleanup_empty_new_session(&store, "with-child").await;

        let guard = store.lock().expect("lock store");
        assert!(guard.get_session("empty").expect("lookup empty").is_none());
        assert!(
            guard
                .get_session("with-msg")
                .expect("lookup with-msg")
                .is_some()
        );
        assert!(
            guard
                .get_session("with-child")
                .expect("lookup with-child")
                .is_some()
        );
    }

    #[tokio::test]
    async fn persist_run_messages_skips_active_messages_after_compaction() {
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let summary_msg = {
            let guard = store.lock().expect("lock store");
            guard
                .create_session("session-compact", "Compacted run", TEST_MODEL, "/tmp")
                .expect("create session");
            for msg in [
                Message::user("old 1"),
                Message::assistant("reply 1"),
                Message::user("old 2"),
                Message::assistant("reply 2"),
            ] {
                guard
                    .append_message("session-compact", &msg)
                    .expect("append prior message");
            }
            let stored = guard.load_messages("session-compact").expect("load");
            guard
                .record_compaction("session-compact", stored[1].seq, "summary", "auto")
                .expect("record compaction")
                .to_summary_message()
        };

        let final_messages = vec![
            summary_msg,
            Message::user("old 2"),
            Message::assistant("reply 2"),
            Message::user("new prompt"),
            Message::assistant("new answer"),
        ];

        let prior_count = 4;
        persist_run_messages(
            &store,
            "session-compact",
            &final_messages,
            prior_count,
            true,
        )
        .await
        .expect("persist compacted run messages");

        let active = store
            .lock()
            .expect("lock store")
            .load_active_messages("session-compact")
            .expect("load active messages");
        assert_eq!(active, final_messages);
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
                arguments: json!({"path": "a.txt"}),
                summary: None,
            },
            AgentEvent::ToolProgress {
                call_id: "c1".into(),
                name: "read".into(),
                detail: "turn 1 · read".into(),
            },
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
            AgentEvent::ToolCallStart {
                id: "c2".into(),
                name: "edit".into(),
                arguments: json!({}),
                summary: None,
            },
            AgentEvent::ToolResult {
                call_id: "c2".into(),
                name: "edit".into(),
                content: "boom".into(),
                is_error: true,
                display: None,
            },
            AgentEvent::TurnUsage(Usage::default()),
            AgentEvent::TextDelta("Done".into()),
            AgentEvent::Done {
                reason: AgentStopReason::MaxTurnsReached,
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let (result, stdout, stderr) = render_events(events).await;
        result.expect("render should succeed");

        let combined = format!("=== stdout ===\n{stdout}=== stderr ===\n{stderr}");
        insta::assert_snapshot!(combined, @"
        === stdout ===
        Working
        Done
        === stderr ===
        [tool] read
        [tool] edit
        [tool:error] edit: boom
        warning: max turns (2) reached
        ");
    }

    #[tokio::test]
    async fn render_agent_stream_preserves_existing_trailing_newline() {
        let (result, stdout, stderr) = render_events(vec![
            AgentEvent::TextDelta("ok\n".into()),
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            },
        ])
        .await;
        result.expect("completed stream should succeed");
        assert_eq!(stdout, "ok\n");
        assert_eq!(stderr, "");
    }

    #[tokio::test]
    async fn render_agent_stream_reports_compaction_to_stderr() {
        let events = vec![
            AgentEvent::TextDelta("before".into()),
            AgentEvent::Compacting {
                attempt: 1,
                max_attempts: 3,
            },
            AgentEvent::Compacted {
                before_messages: 8,
                after_messages: 3,
                summary_chars: 180,
                trigger: CompactionTrigger::Auto,
                messages: Vec::new(),
            },
            AgentEvent::CompactionWarning("Post-compaction usage stayed high.".into()),
            AgentEvent::CompactionFailed {
                error: "timeout".into(),
                attempts: 3,
            },
            AgentEvent::TextDelta("after".into()),
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                messages: Vec::new(),
            },
        ];

        let (result, stdout, stderr) = render_events(events).await;
        let (_messages, compacted) = result.expect("render should succeed");

        assert!(compacted);
        let combined = format!("=== stdout ===\n{stdout}=== stderr ===\n{stderr}");
        insta::assert_snapshot!(combined, @"
        === stdout ===
        before
        after
        === stderr ===
        [compacted] (auto) 8 -> 3 messages (180 chars summary)
        [compaction:warning] Post-compaction usage stayed high.
        [compaction:error] automatic compaction failed after 3 attempts: timeout. Continuing without compacting, and automatic compaction is paused until context usage drops below the threshold.
        ");
    }

    #[tokio::test]
    async fn render_agent_stream_handles_error_and_unexpected_close() {
        let (result, stdout, _stderr) = render_events(vec![
            AgentEvent::TextDelta("partial".into()),
            AgentEvent::Error("wire failed".into()),
        ])
        .await;
        let err = result.expect_err("error event must fail");
        assert_eq!(err.to_string(), "wire failed");
        assert_eq!(stdout, "partial\n");

        let (result, stdout, _stderr) =
            render_events(vec![AgentEvent::TextDelta("hi\n".into())]).await;
        let err = result.expect_err("stream closing without Done must fail");
        assert!(err.to_string().contains("ended unexpectedly"));
        assert_eq!(stdout, "hi\n");
    }

    #[tokio::test]
    async fn render_agent_stream_reports_injected_steering_to_stderr() {
        let injected = Message::new(
            ox_core::message::Role::User,
            vec![
                ContentBlock::Text {
                    text: "[Message from session:peer-1]: rebase now".into(),
                    citations: Vec::new(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".into(),
                    filename: None,
                    source: ox_core::message::AttachmentSource::Base64 {
                        data: "AAAA".into(),
                    },
                },
            ],
        );
        let (result, stdout, stderr) = render_events(vec![
            AgentEvent::TextDelta("partial".into()),
            AgentEvent::SteeringInjected {
                mode: ox_core::agent::SteeringMode::Queue,
                origin: ox_core::agent::SteeringOrigin::User,
                message: injected,
            },
            AgentEvent::TextDelta("done".into()),
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 2,
                messages: Vec::new(),
            },
        ])
        .await;
        result.expect("render should succeed");
        assert_eq!(stdout, "partial\ndone\n");
        assert_eq!(stderr, "[peer] [Message from session:peer-1]: rebase now\n");
    }

    #[tokio::test]
    async fn run_agent_with_io_drains_active_oneshot_background_subagent_before_exit() {
        struct GatedBackgroundWire {
            bg_started: Arc<tokio::sync::Notify>,
            release_bg: Arc<tokio::sync::Notify>,
            root_finished: Arc<tokio::sync::Notify>,
            bg_finished: Arc<AtomicBool>,
        }

        #[async_trait]
        impl Wire for GatedBackgroundWire {
            async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
                let is_background = req.messages.iter().any(|msg| {
                    msg.content.iter().any(|block| {
                        matches!(block, ContentBlock::Text { text, .. } if text == "background job")
                    })
                });
                if is_background {
                    self.bg_started.notify_one();
                    self.release_bg.notified().await;
                    self.bg_finished.store(true, Ordering::SeqCst);
                    return Ok(Box::pin(stream::iter(text_turn("bg done")?)));
                }

                let has_tool_result = req.messages.iter().any(|msg| {
                    msg.content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
                });
                if has_tool_result {
                    self.root_finished.notify_one();
                    return Ok(Box::pin(stream::iter(text_turn("root done")?)));
                }

                let call_turn = tool_call_turn(
                    "call-bg-1",
                    "invoke_subagent",
                    json!({
                        "prompt": "background job",
                        "background": true,
                        "name": "bg-worker",
                    }),
                )?;
                Ok(Box::pin(stream::iter(call_turn)))
            }
        }

        let dir = TempDir::new().expect("create temp dir");
        let bg_started = Arc::new(tokio::sync::Notify::new());
        let release_bg = Arc::new(tokio::sync::Notify::new());
        let root_finished = Arc::new(tokio::sync::Notify::new());
        let bg_finished = Arc::new(AtomicBool::new(false));
        let wire: Arc<dyn Wire> = Arc::new(GatedBackgroundWire {
            bg_started: Arc::clone(&bg_started),
            release_bg: Arc::clone(&release_bg),
            root_finished: Arc::clone(&root_finished),
            bg_finished: Arc::clone(&bg_finished),
        });
        let mut ws = test_workspace_with_wire(wire, dir.path());
        ws.runtime.subagent.profiles.insert(
            "worker".to_owned(),
            ox_core::config::AgentProfile::default(),
        );
        ws.runtime
            .extensions
            .hooks
            .push(ox_core::hooks::HookConfig {
                event: ox_core::hooks::HookEvent::PermissionRequest,
                matchers: vec!["invoke_subagent".into()],
                command: vec![
                    "printf".into(),
                    r"%s\n".into(),
                    r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#.into(),
                ],
                timeout_ms: Some(5_000),
                on_error: ox_core::hooks::HookErrorPolicy::default(),
            });

        let run_handle = tokio::spawn(async move {
            let (stdout, _stderr) =
                run_with_captured_io(&ws, "spawn background", Vec::new(), None).await;
            stdout
        });

        bg_started.notified().await;
        root_finished.notified().await;
        tokio::task::yield_now().await;
        assert!(
            !run_handle.is_finished(),
            "ox run must wait for active one-shot background subagent before exiting"
        );

        release_bg.notify_one();
        let stdout = run_handle.await.expect("run task should join cleanly");

        assert!(
            bg_finished.load(Ordering::SeqCst),
            "background subagent should finish before ox run exits"
        );
        assert_eq!(stdout, "root done\n");
    }

    #[tokio::test]
    async fn run_agent_with_io_persists_child_session_for_background_subagent() {
        struct BackgroundChildWire;

        #[async_trait]
        impl Wire for BackgroundChildWire {
            async fn stream(&self, req: Request) -> Result<EventStream, ClientError> {
                let is_background = req.messages.iter().any(|msg| {
                    msg.content.iter().any(|block| {
                        matches!(block, ContentBlock::Text { text, .. } if text == "child task")
                    })
                });
                if is_background {
                    return Ok(Box::pin(stream::iter(text_turn("child persisted answer")?)));
                }

                let has_tool_result = req.messages.iter().any(|msg| {
                    msg.content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
                });
                if has_tool_result {
                    return Ok(Box::pin(stream::iter(text_turn("parent done")?)));
                }

                let call_turn = tool_call_turn(
                    "call-child-1",
                    "invoke_subagent",
                    json!({
                        "prompt": "child task",
                        "background": true,
                        "name": "child-worker",
                        "description": "Child background session",
                    }),
                )?;
                Ok(Box::pin(stream::iter(call_turn)))
            }
        }

        let dir = TempDir::new().expect("create temp dir");
        let store = Arc::new(Mutex::new(
            SessionStore::open_in_memory().expect("open in-memory store"),
        ));
        let mut ws = test_workspace_with_wire(Arc::new(BackgroundChildWire), dir.path());
        ws.runtime.subagent.profiles.insert(
            "worker".to_owned(),
            ox_core::config::AgentProfile::default(),
        );
        ws.runtime
            .extensions
            .hooks
            .push(allow_all_permission_hook());

        let (stdout, _stderr) = run_with_captured_io(
            &ws,
            "spawn child",
            Vec::new(),
            Some((&store, &SessionMode::New)),
        )
        .await;

        assert_eq!(stdout, "parent done\n");
        let guard = store.lock().expect("lock store");
        let sessions = guard
            .list_sessions(ox_core::session::SessionArchiveFilter::Active)
            .expect("list sessions");
        assert_eq!(sessions.len(), 2, "expected parent and child sessions");
        let parent = sessions
            .iter()
            .find(|session| session.parent_session_id.is_none())
            .expect("parent session should exist");
        let child = sessions
            .iter()
            .find(|session| session.parent_session_id.as_deref() == Some(parent.id.as_str()))
            .expect("child session should link to parent session");
        assert_eq!(child.title, "Child background session");
        let child_messages = guard
            .load_active_messages(&child.id)
            .expect("load child session messages");
        assert_eq!(
            child_messages,
            vec![
                Message::user("child task"),
                Message::assistant("child persisted answer"),
            ]
        );
    }

    async fn run_text_turn(
        wire: &Arc<ScriptedWire>,
        workdir: &Path,
        prompt: &str,
        store: Option<Arc<Mutex<SessionStore>>>,
        session_mode: Option<&SessionMode>,
    ) -> (String, String) {
        let ws = test_workspace(wire, workdir);
        run_with_captured_io(&ws, prompt, Vec::new(), store.as_ref().zip(session_mode)).await
    }

    async fn run_with_captured_io(
        ws: &WorkspaceRuntime,
        prompt: &str,
        attachments: Vec<ContentBlock>,
        session: SessionArg<'_>,
    ) -> (String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_agent_with_io(
            ws,
            AgentConfig::new(TEST_MODEL),
            HeadlessRunInput {
                prompt: prompt.into(),
                explicit_system: None,
                attachments,
                session,
                requested_mode: None,
                enable_peer_ipc: false,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect("agent run should succeed");
        (
            String::from_utf8(stdout).expect("utf8 stdout"),
            String::from_utf8(stderr).expect("utf8 stderr"),
        )
    }

    #[tokio::test]
    async fn headless_run_rejects_auto_mode_without_permission_classifier() {
        let dir = TempDir::new().expect("temp dir");
        let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::new(vec![]));
        let ws = test_workspace_with_wire(wire, dir.path());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let err = run_agent_with_io(
            &ws,
            AgentConfig::new(TEST_MODEL),
            HeadlessRunInput {
                prompt: "hello".into(),
                explicit_system: None,
                attachments: Vec::new(),
                session: None,
                requested_mode: Some(ox_core::permissions::SessionMode::Auto),
                enable_peer_ipc: false,
            },
            &mut stdout,
            &mut stderr,
        )
        .await
        .expect_err("--mode auto without classifier must fail fast");

        assert!(
            err.to_string()
                .contains(ox_core::permissions::AUTO_MODE_REQUIRES_CLASSIFIER_MESSAGE),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn render_agent_stream_formats_server_tool_use_and_error_on_stderr() {
        let (result, stdout, stderr) = render_events(vec![
            AgentEvent::TextDelta("Checking".into()),
            AgentEvent::ServerToolUse {
                id: "srv_1".into(),
                name: "web_search".into(),
                input: json!({ "query": "oxide code" }),
            },
            AgentEvent::ServerToolResult {
                tool_use_id: "srv_1".into(),
                content: json!({ "type": "web_search_tool_result_error", "error_code": "unavailable" }),
                is_error: true,
            },
            AgentEvent::Done {
                reason: AgentStopReason::Completed(StopReason::EndTurn),
                turns: 1,
                messages: Vec::new(),
            },
        ])
        .await;
        result.expect("stream succeeds");
        assert_eq!(stdout, "Checking\n");
        assert!(
            stderr.contains("[server-tool] web_search: oxide code"),
            "stderr: {stderr}"
        );
        assert!(stderr.contains("[server-tool:error]"), "stderr: {stderr}");
    }

    fn test_workspace(wire: &Arc<ScriptedWire>, workdir: &Path) -> WorkspaceRuntime {
        test_workspace_with_wire(Arc::clone(wire) as Arc<dyn Wire>, workdir)
    }

    fn allow_all_permission_hook() -> HookConfig {
        HookConfig {
            event: HookEvent::PermissionRequest,
            matchers: Vec::new(),
            command: vec![
                "printf".into(),
                r"%s\n".into(),
                r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#.into(),
            ],
            timeout_ms: Some(5_000),
            on_error: HookErrorPolicy::default(),
        }
    }

    fn test_workspace_with_wire(wire: Arc<dyn Wire>, workdir: &Path) -> WorkspaceRuntime {
        WorkspaceRuntime {
            workdir: workdir.to_path_buf(),
            trust: TrustDecision::Untrusted,
            runtime: ResolvedRuntime {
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
                        extra_headers: BTreeMap::new(),
                        wire_hints: ox_core::config::ProviderWireHints::default(),
                        server_tools: Vec::new(),
                        extra_body: BTreeMap::new(),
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
                    extra_body: BTreeMap::new(),
                    catalog_model: None,
                },
                active_profile: None,
                extensions: WorkspaceExtensions::default(),
                tui: RawTuiConfig::default(),
                acp: toml::Table::new(),
                subagent: SubagentRuntimeConfig::default(),
                auth_registry: ox_core::client::AuthPluginRegistry::new(),
            },
            wire,
        }
    }

    async fn render_events(
        events: Vec<AgentEvent>,
    ) -> (anyhow::Result<(Vec<Message>, bool)>, String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let cancel = super::CancellationToken::new();
        let result = render_agent_stream(
            Box::pin(stream::iter(events)),
            &mut stdout,
            &mut stderr,
            &cancel,
            std::future::pending(),
        )
        .await;
        (
            result,
            String::from_utf8(stdout).expect("utf8 stdout"),
            String::from_utf8(stderr).expect("utf8 stderr"),
        )
    }

    #[tokio::test]
    async fn render_agent_stream_cancels_and_returns_interrupted_on_shutdown() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let cancel = super::CancellationToken::new();
        let stream = Box::pin(stream::pending());

        let err = render_agent_stream(stream, &mut stdout, &mut stderr, &cancel, async {})
            .await
            .expect_err("resolving shutdown future must interrupt stream");

        assert!(cancel.is_cancelled());
        assert!(err.to_string().contains("interrupted"), "{err:#}");
    }
}
