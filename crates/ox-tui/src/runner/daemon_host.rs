//! Async Unix-socket daemon [`RunnerHost`] implementation and ACP frame translation.

mod handshake;
mod pump;
mod translate;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use ox_core::agent::{
    AgentEvent, AgentEventStream, CancellationToken, DetachHandle, SteeringMessage, SteeringMode,
    SteeringOrigin, SteeringReceiver,
};
use ox_core::client::ReasoningEffort;
use ox_core::compaction::{CompactionError, CompactionTrigger};
use ox_core::config::format_max_parallel_tool_calls;
use ox_core::context::AgentContextMetadata;
use ox_core::doctor::DoctorRunner;
use ox_core::hooks::HookInput;
use ox_core::message::{AttachmentSource, ContentBlock, Message, MessageDisplay, Role};
use ox_core::permissions::SessionMode;
use ox_core::plugin::{PluginCommandOutput, PluginError};
use ox_core::session::{ForkPoint, SessionRecord};
use ox_core::subagent::{ForkedSession, ModelResolution, SpawnRun, TeamEvent};
use ox_daemon::{
    AcpPromptBlock, DAEMON_LIST_SESSIONS_METHOD, DaemonAttachMode, DaemonClient,
    DaemonListSessionsParams, DaemonListSessionsResult, SESSION_COMPACT_METHOD,
    SESSION_FORK_METHOD, SESSION_INVOKE_PLUGIN_COMMAND_METHOD, SESSION_REWIND_METHOD,
    SessionCompactParams, SessionCompactResult, SessionForkParams, SessionForkResult,
    SessionInvokePluginCommandParams, SessionInvokePluginCommandResult, SessionRewindParams,
    SessionRewindResult, encode_prompt_blocks,
};
use ox_sys::sync::lock_unpoisoned;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use self::handshake::{apply_initial_session_options, perform_startup_session};
use self::pump::{DaemonPump, DaemonPumpInit};
pub(crate) use self::translate::{ConcurrencyUpdate, DaemonConfigUpdate, EffortUpdate};
use super::actions::{copy_to_system_clipboard, parse_plugin_view};
use super::host::{
    CompactPrepared, DaemonPluginCommandRequest, DetachedCompactFuture, EditorOutcome,
    ForkSessionFuture, PersistMessagesFuture, RewindFuture, RunnerHost, StartSideTurnFuture,
    SwitchSessionFuture,
};
use super::state::{BackgroundEvent, PluginCommandOutcome};
use super::terminal::{
    resume_terminal, set_terminal_mouse_capture, suspend_and_edit, suspend_and_resume,
};
use crate::app::App;
use crate::clipboard::CopySummary;
use crate::input::command::DaemonCommandSpec;
use crate::notices::NoticeSeverity;
use crate::permissions::PendingPermissionRequest;

const ACP_CONFIG_ID_MODEL: &str = "model";
const ACP_CONFIG_ID_THOUGHT_LEVEL: &str = "thought_level";
const ACP_CONFIG_ID_MAX_PARALLEL_TOOL_CALLS: &str = "max_parallel_tool_calls";
const ACP_CANCEL_REQUEST_METHOD: &str = "$/cancel_request";
const DETACH_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const READ_ONLY_ERROR: &str = "Session is attached in read-only observer mode.";

/// Startup action for [`run_tui_daemon`](super::run_tui_daemon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonSessionStartup {
    /// Create a brand-new daemon-hosted session (`session/new`).
    New,
    /// Attach to an already-live daemon session (`daemon/attach`).
    Attach {
        session_id: String,
        mode: DaemonAttachMode,
    },
    /// Attach if live in daemon, otherwise load from SQLite (`session/load`).
    Resume(String),
    /// Resume the most recently updated session for `cwd`, or create a new one if none exists.
    Continue,
    /// Fork an existing session (`session/fork`), or the latest session when `None`.
    Fork(Option<String>),
    /// Open the interactive `/resume` picker without creating a session immediately.
    Pick,
}

/// Configuration for launching the interactive TUI backed by `ox daemon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonTuiOptions {
    pub cwd: PathBuf,
    pub startup: DaemonSessionStartup,
    pub initial_model: Option<String>,
    pub initial_effort: Option<ReasoningEffort>,
    pub initial_mode: Option<SessionMode>,
    pub untrusted: bool,
}

/// Outcome returned when [`run_tui_daemon`](super::run_tui_daemon) exits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonTuiExit {
    /// Session ID detached cleanly without stopping the daemon session.
    pub detached_session_id: Option<String>,
    /// Number of other clients still attached when `/quit` detached while keeping the session live.
    pub detached_other_clients: usize,
}

impl DaemonTuiExit {
    /// Formats the terminal status line to print on stderr when the session was detached.
    #[must_use]
    pub fn detach_notice(&self) -> Option<String> {
        let session_id = self.detached_session_id.as_deref()?;
        let other_clients = self.detached_other_clients;
        if other_clients > 0 {
            let noun = if other_clients == 1 {
                "client"
            } else {
                "clients"
            };
            Some(format!(
                "[daemon] detached from {session_id} ({other_clients} other {noun} still attached, re-attach with: ox attach {session_id})"
            ))
        } else {
            Some(format!(
                "[daemon] detached from {session_id} (re-attach with: ox attach {session_id})"
            ))
        }
    }
}

/// Out-of-band events delivered from the daemon socket-pump task to the TUI event loop.
#[derive(Debug)]
pub(super) enum DaemonHostEvent {
    /// Clears the active session transcript before applying snapshot replay frames.
    SnapshotReset,
    /// Signals that history replay finished and reports whether the session is currently busy.
    ReplayComplete { is_busy: bool },
    /// Replayed or peer-submitted user content chunk.
    UserMessageChunk {
        block: ContentBlock,
        display: Option<MessageDisplay>,
        append: bool,
    },
    /// Updated pending user steering queue from the daemon.
    SteeringQueueUpdated { pending: Vec<SteeringMessage> },
    /// Recalled pending user steering message from `_session/steering` (`pop_last`).
    SteeringRecalled { message: SteeringMessage },
    /// Agent event received while no local turn stream is active.
    OutOfBandAgentEvent { event: AgentEvent },
    /// An out-of-band turn completed on the primary session.
    TurnComplete,
    /// Usage and cumulative cost update from the daemon.
    UsageUpdate {
        used_tokens: u64,
        context_window: Option<u64>,
        cost_micros: Option<i64>,
    },
    /// Structured notice emitted by the daemon.
    Notice {
        key: Option<String>,
        level: String,
        message: Option<String>,
        started_at_ms: Option<i64>,
    },
    /// Session mode changed by the daemon or another attached client.
    ModeUpdated { mode: SessionMode },
    /// Session configuration options updated by the daemon.
    ConfigOptionsUpdated(DaemonConfigUpdate),
    /// Confirmed or rejected model switch reply from `session/set_config_option`.
    ModelSwitchResult(std::result::Result<String, String>),
    /// Background subagent or team event emitted by the daemon.
    TeamEvent(TeamEvent),
    /// Session was rewound on the daemon.
    SessionRewound { turn_index: usize, files_only: bool },
    /// Slash commands advertised by the daemon for the active session.
    AvailableCommands(Vec<DaemonCommandSpec>),
    /// Static context metadata refreshed from `_session/context_metadata`.
    ContextMetadata(AgentContextMetadata),
    /// Tool permission prompt delivered in FIFO order with cancellation notifications.
    PermissionRequest(PendingPermissionRequest),
    /// Another attached client resolved a pending permission (`$/cancel_request`).
    CancelPermissionRequest { request_id: String },
    /// Active session ID changed after `session/new` or `session/fork`.
    SessionBound { session_id: String },
    /// Side chat session ID bound after a lazy daemon `session/fork`.
    SideSessionBound { session_id: String },
    /// Daemon socket closed or errored.
    Disconnected(String),
}

/// Steering sub-action dispatched through [`DaemonCommand::Steer`].
enum DaemonSteeringAction {
    Send {
        message: SteeringMessage,
        mode: SteeringMode,
    },
    Recall,
    Promote,
}

/// Commands sent from [`DaemonRunnerHost`] to the dedicated socket-pump task.
enum DaemonCommand {
    Rpc {
        id: Option<u64>,
        method: &'static str,
        params: Value,
        reply_tx: Option<oneshot::Sender<std::result::Result<Value, String>>>,
    },
    CancelRpc {
        rpc_id: u64,
    },
    StartPrompt {
        session_id: Option<String>,
        cwd: String,
        prompt: Vec<Value>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    Steer {
        session_id: String,
        action: DaemonSteeringAction,
    },
    CancelTurn {
        session_id: Option<String>,
    },
    DetachTask {
        session_id: String,
    },
    SetConfigOption {
        session_id: String,
        config_id: String,
        value: Value,
    },
    StartBtw {
        rpc_id: u64,
        session_id: String,
        prompt: String,
        btw_id: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    StartSideTurn {
        session_id: Option<String>,
        source_session_id: Option<String>,
        cwd: String,
        prompt: String,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
    },
    CancelSideTurn {
        session_id: Option<String>,
    },
    CloseSideSession {
        session_id: Option<String>,
    },
    SwitchSession {
        old_session_id: Option<String>,
        new_session_id: String,
        reply_tx: oneshot::Sender<std::result::Result<(), String>>,
    },
    DetachSession {
        session_id: Option<String>,
    },
    PermissionResponse {
        rpc_id: Value,
        option_id: String,
    },
    QueryContextMetadata {
        session_id: String,
    },
    InjectContext {
        session_id: Option<String>,
        cwd: String,
        content: String,
    },
    DetachAndClose {
        session_id: Option<String>,
        ack_tx: oneshot::Sender<()>,
    },
    CloseAndShutdown {
        session_id: Option<String>,
        ack_tx: oneshot::Sender<DaemonTuiExit>,
    },
}

enum PendingExitAck {
    Detach(oneshot::Receiver<()>),
    Quit(oneshot::Receiver<DaemonTuiExit>),
}

/// [`RunnerHost`] implementation backed by an `ox daemon` Unix-socket connection.
pub(super) struct DaemonRunnerHost {
    cmd_tx: mpsc::UnboundedSender<DaemonCommand>,
    daemon_rx: Option<mpsc::UnboundedReceiver<DaemonHostEvent>>,
    session_id: Arc<Mutex<Option<String>>>,
    next_rpc_id: Arc<AtomicU64>,
    cwd: PathBuf,
    read_only: bool,
    untrusted: bool,
    detached: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    detached_session_id: Option<String>,
    exit_ack_rx: Option<PendingExitAck>,
    pump_task: Option<JoinHandle<()>>,
    btw_counter: AtomicU64,
    doctor_runner: Option<Arc<dyn DoctorRunner>>,
    keyboard_enhancement: bool,
}

pub(super) struct DaemonHandshakeResult {
    pub(super) host: DaemonRunnerHost,
    pub(super) initial_session_id: Option<String>,
    pub(super) initial_read_only: bool,
    pub(super) initial_config: DaemonConfigUpdate,
    pub(super) context_metadata: Option<AgentContextMetadata>,
}

impl DaemonRunnerHost {
    /// Performs the ACP `initialize` handshake and startup session attach/create/load on `client`,
    /// then spawns the background socket-pump task.
    pub(super) async fn connect(
        mut client: DaemonClient,
        options: DaemonTuiOptions,
        doctor_runner: Option<Arc<dyn DoctorRunner>>,
        keyboard_enhancement: bool,
    ) -> Result<DaemonHandshakeResult> {
        let caps = json!({
            "session": {
                "notices": true,
                "compaction": true,
                "team": true,
            }
        });
        _ = client
            .initialize(Some(caps))
            .await
            .context("daemon initialize handshake failed")?;

        let cwd_str = options.cwd.display().to_string();
        let mut startup =
            perform_startup_session(&mut client, options.startup, &cwd_str, options.untrusted)
                .await?;
        if !startup.read_only
            && let Some(sid) = startup.session_id.clone()
        {
            apply_initial_session_options(
                &mut client,
                &sid,
                options.initial_model,
                options.initial_effort,
                options.initial_mode,
                &mut startup,
            )
            .await?;
        }
        let context_metadata = match startup.session_id.as_deref() {
            Some(sid) => client.session_context_metadata(sid).await.ok(),
            None => None,
        };

        let (reader, writer, next_id, buffered_frames) = client.into_parts();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (daemon_tx, daemon_rx) = mpsc::unbounded_channel();
        let shared_session_id = Arc::new(Mutex::new(startup.session_id.clone()));
        let next_rpc_id = Arc::new(AtomicU64::new(next_id));
        let disconnected = Arc::new(AtomicBool::new(false));
        let read_only = startup.read_only;

        let mut pump = DaemonPump::new(DaemonPumpInit {
            reader,
            writer,
            next_id: Arc::clone(&next_rpc_id),
            buffered_frames,
            cmd_tx: cmd_tx.clone(),
            daemon_tx,
            shared_session_id: Arc::clone(&shared_session_id),
            disconnected: Arc::clone(&disconnected),
            primary_session_id: startup.session_id.clone(),
            read_only,
            untrusted: options.untrusted,
            replay: startup.replay,
        });
        let pump_task = tokio::spawn(async move {
            pump.run(cmd_rx).await;
        });

        let host = Self {
            cmd_tx,
            daemon_rx: Some(daemon_rx),
            session_id: shared_session_id,
            next_rpc_id,
            cwd: options.cwd,
            read_only,
            untrusted: options.untrusted,
            detached: Arc::new(AtomicBool::new(false)),
            disconnected,
            detached_session_id: None,
            exit_ack_rx: None,
            pump_task: Some(pump_task),
            btw_counter: AtomicU64::new(1),
            doctor_runner,
            keyboard_enhancement,
        };

        Ok(DaemonHandshakeResult {
            host,
            initial_session_id: startup.session_id,
            initial_read_only: read_only,
            initial_config: startup.config,
            context_metadata,
        })
    }

    /// Waits briefly for the background pump to flush detach or close + `shutdown` and returns
    /// the resulting [`DaemonTuiExit`].
    pub(super) async fn finish(mut self) -> DaemonTuiExit {
        if !self.detached.load(Ordering::Acquire) && !self.disconnected.load(Ordering::Acquire) {
            _ = self.detach_inner();
        }
        let exit_ack = self.exit_ack_rx.take();
        let exit = match exit_ack {
            Some(PendingExitAck::Detach(ack_rx)) => {
                _ = tokio::time::timeout(DETACH_FLUSH_TIMEOUT, ack_rx).await;
                let disconnected = self.disconnected.load(Ordering::Acquire);
                DaemonTuiExit {
                    detached_session_id: (!disconnected)
                        .then_some(self.detached_session_id)
                        .flatten(),
                    detached_other_clients: 0,
                }
            }
            Some(PendingExitAck::Quit(ack_rx)) => {
                match tokio::time::timeout(DETACH_FLUSH_TIMEOUT, ack_rx).await {
                    Ok(Ok(exit)) if !self.disconnected.load(Ordering::Acquire) => exit,
                    _ => DaemonTuiExit::default(),
                }
            }
            None => DaemonTuiExit::default(),
        };
        if let Some(task) = self.pump_task.take() {
            task.abort();
        }
        exit
    }

    fn detach_inner(&mut self) -> bool {
        if self.detached.swap(true, Ordering::AcqRel) {
            return true;
        }
        if self.disconnected.load(Ordering::Acquire) {
            return true;
        }
        let sid = self.current_session_id();
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(DaemonCommand::DetachAndClose {
                session_id: sid.clone(),
                ack_tx,
            })
            .is_ok()
        {
            self.detached_session_id = sid;
            self.exit_ack_rx = Some(PendingExitAck::Detach(ack_rx));
        }
        true
    }

    fn quit_inner(&mut self) -> bool {
        if self.read_only {
            return self.detach_inner();
        }
        if self.detached.swap(true, Ordering::AcqRel) {
            return true;
        }
        if self.disconnected.load(Ordering::Acquire) {
            return true;
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(DaemonCommand::CloseAndShutdown {
                session_id: self.current_session_id(),
                ack_tx,
            })
            .is_ok()
        {
            self.exit_ack_rx = Some(PendingExitAck::Quit(ack_rx));
        }
        true
    }

    fn current_session_id(&self) -> Option<String> {
        lock_unpoisoned(&self.session_id).clone()
    }

    async fn call_rpc<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &'static str,
        params: P,
    ) -> std::result::Result<R, String> {
        call_rpc_on(&self.cmd_tx, method, params).await
    }

    fn send_rpc_fire_and_forget(&self, method: &'static str, params: Value) {
        _ = self.cmd_tx.send(DaemonCommand::Rpc {
            id: None,
            method,
            params,
            reply_tx: None,
        });
    }
}

impl<B: Backend> RunnerHost<B> for DaemonRunnerHost
where
    B: DaemonTerminalBackend,
{
    fn is_daemon_mode(&self) -> bool {
        true
    }

    fn send_subagent_message(&mut self, app: &mut App, _to: &str, _body: &str) {
        app.push_notice(
            "subagent.message",
            NoticeSeverity::Info,
            "Subagent messaging is read-only in daemon mode.",
        );
    }

    fn detach_from_daemon(&mut self) -> bool {
        self.detach_inner()
    }

    fn quit_daemon_session(&mut self) -> bool {
        self.quit_inner()
    }

    fn reset_session_state(&mut self) {
        <Self as RunnerHost<B>>::detach_session(self);
    }

    fn detach_session(&mut self) {
        let old_id = lock_unpoisoned(&self.session_id).take();
        _ = self
            .cmd_tx
            .send(DaemonCommand::DetachSession { session_id: old_id });
    }

    fn close_side_session(&mut self, session_id: Option<&str>) {
        if self.read_only {
            return;
        }
        _ = self.cmd_tx.send(DaemonCommand::CloseSideSession {
            session_id: session_id.map(str::to_owned),
        });
    }

    fn cancel_active_turn(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.current_session_id() {
            _ = self.cmd_tx.send(DaemonCommand::CancelTurn {
                session_id: Some(session_id),
            });
        }
    }

    fn send_daemon_steering(&mut self, message: SteeringMessage, mode: SteeringMode) -> bool {
        if self.read_only {
            return true;
        }
        if let Some(session_id) = self.current_session_id() {
            _ = self.cmd_tx.send(DaemonCommand::Steer {
                session_id,
                action: DaemonSteeringAction::Send { message, mode },
            });
        }
        true
    }

    fn recall_daemon_steering(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.current_session_id() {
            _ = self.cmd_tx.send(DaemonCommand::Steer {
                session_id,
                action: DaemonSteeringAction::Recall,
            });
        }
    }

    fn promote_daemon_steering(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.current_session_id() {
            _ = self.cmd_tx.send(DaemonCommand::Steer {
                session_id,
                action: DaemonSteeringAction::Promote,
            });
        }
    }

    fn detach_daemon_task(&mut self) -> bool {
        if self.read_only {
            return true;
        }
        if let Some(session_id) = self.current_session_id() {
            _ = self.cmd_tx.send(DaemonCommand::DetachTask { session_id });
        }
        true
    }

    fn switch_daemon_model(&mut self, target: &str) -> Option<std::result::Result<(), String>> {
        if self.read_only {
            return Some(Err(READ_ONLY_ERROR.to_owned()));
        }
        let Some(session_id) = self.current_session_id() else {
            return Some(Err("no active daemon session".to_owned()));
        };
        if self
            .cmd_tx
            .send(DaemonCommand::SetConfigOption {
                session_id,
                config_id: ACP_CONFIG_ID_MODEL.to_owned(),
                value: Value::String(target.to_owned()),
            })
            .is_err()
        {
            return Some(Err("daemon connection closed".to_owned()));
        }
        Some(Ok(()))
    }

    fn inject_daemon_context(
        &mut self,
        content: String,
    ) -> Option<std::result::Result<(), String>> {
        if self.read_only {
            return Some(Err(READ_ONLY_ERROR.to_owned()));
        }
        let session_id = self.current_session_id();
        let cwd = self.cwd.display().to_string();
        if self
            .cmd_tx
            .send(DaemonCommand::InjectContext {
                session_id,
                cwd,
                content,
            })
            .is_err()
        {
            return Some(Err("daemon connection closed".to_owned()));
        }
        Some(Ok(()))
    }

    fn invoke_daemon_plugin_command(
        &mut self,
        req: DaemonPluginCommandRequest,
        tx: &mpsc::UnboundedSender<BackgroundEvent>,
    ) -> bool {
        let Some(session_id) = self.current_session_id() else {
            _ = tx.send(BackgroundEvent::PluginCommand(Box::new(
                PluginCommandOutcome {
                    plugin: req.plugin,
                    command: req.command,
                    args: req.args,
                    viewport: req.viewport,
                    resize_generation: req.resize_generation,
                    recursion_depth: req.recursion_depth,
                    parsed_view: None,
                    refreshed_prompt_sections: None,
                    result: Err(PluginError::Protocol("no active daemon session".to_owned())),
                },
            )));
            return true;
        };
        let params = SessionInvokePluginCommandParams {
            session_id,
            plugin: req.plugin.clone(),
            command: req.command.clone(),
            args: req.args.clone(),
            render: req.render,
        };
        let cmd_tx = self.cmd_tx.clone();
        let session_id_handle = Arc::clone(&self.session_id);
        let bg_tx = tx.clone();
        tokio::spawn(async move {
            let mut manifest_refreshed = false;
            let outcome = match call_rpc_on::<_, SessionInvokePluginCommandResult>(
                &cmd_tx,
                SESSION_INVOKE_PLUGIN_COMMAND_METHOD,
                params,
            )
            .await
            {
                Ok(res) => {
                    manifest_refreshed = res.manifest_refreshed;
                    let parsed_view =
                        parse_plugin_view(&req.plugin, &req.command, res.view.clone());
                    PluginCommandOutcome {
                        plugin: req.plugin,
                        command: req.command,
                        args: req.args,
                        viewport: req.viewport,
                        resize_generation: req.resize_generation,
                        recursion_depth: req.recursion_depth,
                        parsed_view,
                        refreshed_prompt_sections: None,
                        result: Ok(PluginCommandOutput {
                            mode: res.mode,
                            content: res.content,
                            description: res.description,
                            view: res.view,
                            manifest: None,
                            context_tags: res.context_tags,
                        }),
                    }
                }
                Err(msg) => PluginCommandOutcome {
                    plugin: req.plugin,
                    command: req.command,
                    args: req.args,
                    viewport: req.viewport,
                    resize_generation: req.resize_generation,
                    recursion_depth: req.recursion_depth,
                    parsed_view: None,
                    refreshed_prompt_sections: None,
                    result: Err(PluginError::Protocol(msg)),
                },
            };
            _ = bg_tx.send(BackgroundEvent::PluginCommand(Box::new(outcome)));
            if manifest_refreshed && let Some(sid) = lock_unpoisoned(&session_id_handle).clone() {
                _ = cmd_tx.send(DaemonCommand::QueryContextMetadata { session_id: sid });
            }
        });
        true
    }

    fn take_daemon_event_rx(&mut self) -> Option<mpsc::UnboundedReceiver<DaemonHostEvent>> {
        self.daemon_rx.take()
    }

    fn fetch_daemon_sessions(
        &self,
        cwd: Option<PathBuf>,
        tx: &mpsc::UnboundedSender<BackgroundEvent>,
    ) {
        let cmd_tx = self.cmd_tx.clone();
        let bg_tx = tx.clone();
        tokio::spawn(async move {
            if let Ok(res) = call_rpc_on::<_, DaemonListSessionsResult>(
                &cmd_tx,
                DAEMON_LIST_SESSIONS_METHOD,
                DaemonListSessionsParams { cwd },
            )
            .await
            {
                _ = bg_tx.send(BackgroundEvent::DaemonSessionsLoaded(res.sessions));
            }
        });
    }

    fn start_turn(
        &mut self,
        messages: Vec<Message>,
        _steering: SteeringReceiver,
        cancel: CancellationToken,
        _detach: DetachHandle,
        _prompt_origin: SteeringOrigin,
    ) -> AgentEventStream {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        if self.read_only {
            _ = event_tx.send(AgentEvent::Error(READ_ONLY_ERROR.to_owned()));
            return Box::pin(unbounded_receiver_stream(event_rx));
        }
        let prompt_blocks = encode_last_user_prompt(&messages);
        let session_id = self.current_session_id();
        let cwd = self.cwd.display().to_string();

        if self
            .cmd_tx
            .send(DaemonCommand::StartPrompt {
                session_id: session_id.clone(),
                cwd,
                prompt: prompt_blocks,
                event_tx: event_tx.clone(),
            })
            .is_err()
        {
            _ = event_tx.send(AgentEvent::Error(
                "daemon connection closed before prompt could be sent".to_owned(),
            ));
        }

        let cancel_cmd = self.cmd_tx.clone();
        let detached_flag = Arc::clone(&self.detached);
        tokio::spawn(async move {
            cancel.cancelled().await;
            if !detached_flag.load(Ordering::Acquire) {
                _ = cancel_cmd.send(DaemonCommand::CancelTurn { session_id });
            }
        });

        Box::pin(unbounded_receiver_stream(event_rx))
    }

    fn start_ephemeral_fork(
        &mut self,
        _history: Vec<Message>,
        prompt: String,
        cancel: CancellationToken,
    ) -> std::result::Result<AgentEventStream, String> {
        if self.read_only {
            return Err(READ_ONLY_ERROR.to_owned());
        }
        let Some(session_id) = self.current_session_id() else {
            return Err("no active daemon session for /btw".to_owned());
        };
        let btw_num = self.btw_counter.fetch_add(1, Ordering::Relaxed);
        let btw_id = format!("btw-{btw_num}");
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        self.cmd_tx
            .send(DaemonCommand::StartBtw {
                rpc_id,
                session_id,
                prompt,
                btw_id,
                event_tx,
            })
            .map_err(|_| "daemon connection closed".to_owned())?;

        let cancel_cmd = self.cmd_tx.clone();
        let detached_flag = Arc::clone(&self.detached);
        tokio::spawn(async move {
            cancel.cancelled().await;
            if !detached_flag.load(Ordering::Acquire) {
                _ = cancel_cmd.send(DaemonCommand::CancelRpc { rpc_id });
            }
        });

        Ok(Box::pin(unbounded_receiver_stream(event_rx)))
    }

    fn start_side_turn(
        &mut self,
        _history: Vec<Message>,
        prompt: String,
        session_id: Option<String>,
        cancel: CancellationToken,
    ) -> StartSideTurnFuture<'_> {
        let result = (|| {
            if self.read_only {
                return Err(READ_ONLY_ERROR.to_owned());
            }
            let (event_tx, event_rx) = mpsc::unbounded_channel();
            self.cmd_tx
                .send(DaemonCommand::StartSideTurn {
                    session_id: session_id.clone(),
                    source_session_id: self.current_session_id(),
                    cwd: self.cwd.display().to_string(),
                    prompt,
                    event_tx,
                })
                .map_err(|_| "daemon connection closed".to_owned())?;

            let cancel_cmd = self.cmd_tx.clone();
            let detached_flag = Arc::clone(&self.detached);
            let cancel_sid = session_id.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                if !detached_flag.load(Ordering::Acquire) {
                    _ = cancel_cmd.send(DaemonCommand::CancelSideTurn {
                        session_id: cancel_sid,
                    });
                }
            });

            Ok(SpawnRun {
                session_id,
                stream: Box::pin(unbounded_receiver_stream(event_rx)),
                model: String::new(),
                pricing: None,
                provider: None,
                resolution: ModelResolution::Inherited,
            })
        })();
        Box::pin(std::future::ready(result))
    }

    fn persist_turn_messages<'a>(
        &'a mut self,
        _messages: &'a [Message],
        _persisted_prefix_len: usize,
        _compacted: bool,
    ) -> PersistMessagesFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn persist_side_messages<'a>(
        &'a mut self,
        _session_id: Option<&'a str>,
        _messages: &'a [Message],
        _prefix_len: usize,
        _compacted: bool,
    ) -> PersistMessagesFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn on_rewind(&mut self, turn_index: usize) -> RewindFuture<'_> {
        Box::pin(async move {
            if self.read_only {
                return Err(READ_ONLY_ERROR.to_owned());
            }
            let Some(session_id) = self.current_session_id() else {
                return Ok(());
            };
            let params = SessionRewindParams {
                session_id,
                turn_index,
                restore_files: Some(false),
                files_only: false,
                force_overwrite: false,
            };
            let _: SessionRewindResult = self.call_rpc(SESSION_REWIND_METHOD, params).await?;
            Ok(())
        })
    }

    fn open_editor(&mut self, terminal: &mut Terminal<B>, initial: &str) -> Result<EditorOutcome> {
        B::open_editor(terminal, initial, self.keyboard_enhancement)
    }

    fn fork_session<'a>(
        &'a mut self,
        source_id: Option<&'a str>,
        at: ForkPoint,
        title: Option<&'a str>,
        read_only: bool,
    ) -> ForkSessionFuture<'a> {
        Box::pin(async move {
            if self.read_only {
                return Err(anyhow!(READ_ONLY_ERROR));
            }
            let current = self.current_session_id();
            let Some(source) = source_id.or(current.as_deref()) else {
                return Err(anyhow!("nothing to fork yet, send a message first"));
            };
            let params = SessionForkParams {
                session_id: source.to_owned(),
                cwd: Some(self.cwd.clone()),
                mcp_servers: None,
                read_only,
                untrusted: self.untrusted,
                fork_point: (!matches!(at, ForkPoint::Head)).then(|| at.into()),
            };
            let result: SessionForkResult = self
                .call_rpc(SESSION_FORK_METHOD, params)
                .await
                .map_err(anyhow::Error::msg)?;
            let now = ox_core::sqlite::now_millis();
            Ok(Some(ForkedSession {
                record: SessionRecord {
                    id: result.session_id,
                    title: title.unwrap_or("Forked session").to_owned(),
                    model: String::new(),
                    working_dir: self.cwd.display().to_string(),
                    parent_session_id: Some(source.to_owned()),
                    forked_from_seq: None,
                    created_at: now,
                    updated_at: now,
                    archived_at: None,
                    cost_micros: None,
                },
                messages: Vec::new(),
            }))
        })
    }

    fn switch_session<'a>(&'a mut self, session_id: &'a str) -> SwitchSessionFuture<'a> {
        Box::pin(async move {
            let old_session_id = self.current_session_id();
            let (reply_tx, reply_rx) = oneshot::channel();
            self.cmd_tx
                .send(DaemonCommand::SwitchSession {
                    old_session_id,
                    new_session_id: session_id.to_owned(),
                    reply_tx,
                })
                .map_err(|_| anyhow!("daemon connection closed"))?;
            reply_rx
                .await
                .map_err(|_| anyhow!("daemon connection closed during switch"))?
                .map_err(anyhow::Error::msg)?;
            Ok((Vec::new(), false))
        })
    }

    fn start_compact(
        &mut self,
        _messages: Vec<Message>,
        _trigger: CompactionTrigger,
        focus: Option<String>,
        cancel: CancellationToken,
    ) -> Option<DetachedCompactFuture> {
        if self.read_only {
            return None;
        }
        let session_id = self.current_session_id()?;
        let params = serde_json::to_value(SessionCompactParams { session_id, focus }).ok()?;
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let cmd_tx = self.cmd_tx.clone();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(DaemonCommand::Rpc {
                id: Some(rpc_id),
                method: SESSION_COMPACT_METHOD,
                params,
                reply_tx: Some(reply_tx),
            })
            .ok()?;
        Some(Box::pin(async move {
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    _ = cmd_tx.send(DaemonCommand::CancelRpc { rpc_id });
                    return None;
                }
                reply = reply_rx => match reply {
                    Ok(Ok(val)) => match serde_json::from_value::<SessionCompactResult>(val) {
                        Ok(res) if res.compacted => Ok(CompactPrepared::Daemon),
                        Ok(_) => Err(CompactionError::NothingToCompact),
                        Err(err) => Err(CompactionError::Failed(format!(
                            "failed to decode daemon response: {err}"
                        ))),
                    },
                    Ok(Err(msg)) => Err(CompactionError::Failed(msg)),
                    Err(_) => return None,
                },
            };
            Some(outcome)
        }))
    }

    fn set_reasoning_effort(
        &mut self,
        requested: ReasoningEffort,
        _active_model_key: Option<&str>,
    ) -> Option<ReasoningEffort> {
        if self.read_only {
            return None;
        }
        if let Some(session_id) = self.current_session_id()
            && let Ok(val) = serde_json::to_value(requested)
        {
            _ = self.cmd_tx.send(DaemonCommand::SetConfigOption {
                session_id,
                config_id: ACP_CONFIG_ID_THOUGHT_LEVEL.to_owned(),
                value: val,
            });
        }
        Some(requested)
    }

    fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.current_session_id() {
            let value = format_max_parallel_tool_calls(limit);
            _ = self.cmd_tx.send(DaemonCommand::SetConfigOption {
                session_id,
                config_id: ACP_CONFIG_ID_MAX_PARALLEL_TOOL_CALLS.to_owned(),
                value: Value::String(value),
            });
        }
    }

    fn doctor_runner(&self) -> Option<Arc<dyn DoctorRunner>> {
        self.doctor_runner.clone()
    }

    fn sync_context_metadata(&self, _app: &mut App) {
        if let Some(session_id) = self.current_session_id() {
            _ = self
                .cmd_tx
                .send(DaemonCommand::QueryContextMetadata { session_id });
        }
    }

    fn set_session_mode(&mut self, mode: SessionMode) {
        if self.read_only {
            return;
        }
        if let Some(session_id) = self.current_session_id() {
            self.send_rpc_fire_and_forget(
                "session/set_mode",
                json!({ "sessionId": session_id, "modeId": mode.as_str() }),
            );
        }
    }

    fn set_mouse_capture(&mut self, terminal: &mut Terminal<B>, enabled: bool) -> Result<()> {
        B::set_mouse_capture(terminal, enabled)
    }

    fn copy_to_clipboard(&mut self, text: &str) -> io::Result<CopySummary> {
        copy_to_system_clipboard(text)
    }

    fn on_suspend(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        B::on_suspend(terminal, self.keyboard_enhancement)
    }

    fn on_resume(&mut self, terminal: &mut Terminal<B>) -> Result<()> {
        B::on_resume(terminal, self.keyboard_enhancement)
    }

    fn on_prompt_wait(&mut self, _input: HookInput) {}
}

/// Terminal control hooks abstracted over `CrosstermBackend` and `TestBackend`.
pub(super) trait DaemonTerminalBackend: Backend + Sized {
    fn open_editor(
        terminal: &mut Terminal<Self>,
        initial: &str,
        keyboard_enhancement: bool,
    ) -> Result<EditorOutcome>;

    fn set_mouse_capture(terminal: &mut Terminal<Self>, enabled: bool) -> Result<()>;

    fn on_suspend(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()>;

    fn on_resume(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()>;
}

impl DaemonTerminalBackend for CrosstermBackend<io::Stdout> {
    fn open_editor(
        terminal: &mut Terminal<Self>,
        initial: &str,
        keyboard_enhancement: bool,
    ) -> Result<EditorOutcome> {
        suspend_and_edit(terminal, initial, keyboard_enhancement)
    }

    fn set_mouse_capture(terminal: &mut Terminal<Self>, enabled: bool) -> Result<()> {
        set_terminal_mouse_capture(terminal, enabled).map_err(Into::into)
    }

    fn on_suspend(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()> {
        suspend_and_resume(terminal, keyboard_enhancement)
    }

    fn on_resume(terminal: &mut Terminal<Self>, keyboard_enhancement: bool) -> Result<()> {
        resume_terminal(terminal, keyboard_enhancement)
    }
}

impl DaemonTerminalBackend for ratatui::backend::TestBackend {
    fn open_editor(
        _terminal: &mut Terminal<Self>,
        initial: &str,
        _keyboard_enhancement: bool,
    ) -> Result<EditorOutcome> {
        Ok(EditorOutcome::Updated(initial.to_owned()))
    }

    fn set_mouse_capture(_terminal: &mut Terminal<Self>, _enabled: bool) -> Result<()> {
        Ok(())
    }

    fn on_suspend(_terminal: &mut Terminal<Self>, _keyboard_enhancement: bool) -> Result<()> {
        Ok(())
    }

    fn on_resume(_terminal: &mut Terminal<Self>, _keyboard_enhancement: bool) -> Result<()> {
        Ok(())
    }
}

async fn call_rpc_on<P: Serialize, R: DeserializeOwned>(
    cmd_tx: &mpsc::UnboundedSender<DaemonCommand>,
    method: &'static str,
    params: P,
) -> std::result::Result<R, String> {
    let params = serde_json::to_value(params)
        .map_err(|err| format!("failed to encode daemon request: {err}"))?;
    let (reply_tx, reply_rx) = oneshot::channel();
    cmd_tx
        .send(DaemonCommand::Rpc {
            id: None,
            method,
            params,
            reply_tx: Some(reply_tx),
        })
        .map_err(|_| "daemon connection closed".to_owned())?;
    let value = reply_rx
        .await
        .map_err(|_| "daemon connection closed".to_owned())??;
    serde_json::from_value(value).map_err(|err| format!("failed to decode daemon response: {err}"))
}

fn encode_last_user_prompt(messages: &[Message]) -> Vec<Value> {
    let Some(last_user) = messages.iter().rev().find(|m| m.role == Role::User) else {
        return Vec::new();
    };
    encode_content_blocks(&last_user.content)
}

fn encode_content_blocks(blocks: &[ContentBlock]) -> Vec<Value> {
    let acp_blocks: Vec<AcpPromptBlock> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !text.is_empty() => {
                Some(AcpPromptBlock::Text { text: text.clone() })
            }
            ContentBlock::Attachment {
                media_type,
                filename,
                source: AttachmentSource::Base64 { data },
            } => Some(AcpPromptBlock::Base64Attachment {
                media_type: media_type.clone(),
                filename: filename.clone(),
                data: data.clone(),
            }),
            _ => None,
        })
        .collect();
    encode_prompt_blocks(&acp_blocks)
}

fn unbounded_receiver_stream(
    mut rx: mpsc::UnboundedReceiver<AgentEvent>,
) -> impl futures_util::Stream<Item = AgentEvent> + Send + 'static {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

#[cfg(test)]
mod tests;
