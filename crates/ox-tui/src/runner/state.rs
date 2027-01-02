use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use ox_core::agent::{AgentEventStream, CancellationToken, DetachHandle, SteeringSender};
use ox_core::compaction::CompactionError;
use ox_core::doctor::DoctorReport;
use ox_core::hooks::{HookInput, PromptWaitKind};
use ox_core::plugin::{
    AuthLoginResult, PluginClient, PluginCommandOutput, PluginError, PluginHint,
    PluginLifecycleEvent, PluginNoticeEvent, PluginTaskEvent, StatsSummaryResult,
};
use ox_core::prompt::PromptSection;
use ox_core::subagent::TeamEvent;
use ox_protocol::plugin::HostCompleteResult;
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use super::actions::{cancel_active_recap, spawn_plugin_load};
use super::daemon_host::DaemonHostEvent;
use super::events::{PromptSuggestTracker, request_today_cost_refresh, spawn_diff_refresh_if_open};
use super::host::{CompactPrepared, PluginReloadOutcome, PreparedPlugins, RunnerHost};
use super::statusline::StatuslineRefresher;
use crate::app::{App, PendingPluginUiRequest, PluginLoadKind, SessionTarget};
use crate::diff::DiffSnapshot;
use crate::permissions::PermissionRequestReceiver;
use crate::render::plugin_view_types::CachedPluginView;

pub(super) enum LoopControl {
    Continue,
    Break,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TurnPersistence {
    persisted_prefix_len: usize,
    unsaved_turn_compacted: Option<bool>,
}

impl TurnPersistence {
    pub(super) const fn new(persisted_prefix_len: usize) -> Self {
        Self {
            persisted_prefix_len,
            unsaved_turn_compacted: None,
        }
    }

    pub(super) const fn prefix_len(self) -> usize {
        self.persisted_prefix_len
    }

    pub(super) const fn unsaved_compacted(self) -> Option<bool> {
        self.unsaved_turn_compacted
    }

    pub(super) const fn has_unsaved_turn(self) -> bool {
        self.unsaved_turn_compacted.is_some()
    }

    pub(super) const fn reset(&mut self, prefix_len: usize) {
        self.persisted_prefix_len = prefix_len;
        self.unsaved_turn_compacted = None;
    }

    pub(super) fn clamp_to(&mut self, message_len: usize) {
        self.persisted_prefix_len = self.persisted_prefix_len.min(message_len);
        if self.persisted_prefix_len >= message_len {
            self.unsaved_turn_compacted = None;
        }
    }

    pub(super) fn mark_unsaved(&mut self, compacted: bool) {
        self.unsaved_turn_compacted =
            Some(self.unsaved_turn_compacted.unwrap_or(false) || compacted);
    }
}

#[derive(Default)]
pub(super) struct ActiveTurn {
    pub(super) stream: Option<AgentEventStream>,
    pub(super) steering: Option<SteeringSender>,
    pub(super) cancel: Option<CancellationToken>,
    pub(super) detach: Option<DetachHandle>,
    pub(super) active_tool_calls: HashSet<String>,
    pub(super) model_turn_started_at: Option<Instant>,
    pub(super) peer_steering_injected: usize,
    pub(super) compacted: bool,
}

impl ActiveTurn {
    pub(super) fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.stream = None;
        self.steering = None;
        self.detach = None;
        self.clear_turn_metrics();
    }

    /// Drops the local turn stream without triggering `CancellationToken::cancel` (used when
    /// detaching from a daemon session so the running turn continues in the daemon).
    pub(super) fn detach_and_clear(&mut self) {
        self.cancel = None;
        self.stream = None;
        self.steering = None;
        self.detach = None;
        self.clear_turn_metrics();
    }

    pub(super) fn clear_turn_metrics(&mut self) {
        self.active_tool_calls.clear();
        self.model_turn_started_at = None;
        self.peer_steering_injected = 0;
        self.compacted = false;
    }

    pub(super) fn reset_model_turn(&mut self) {
        self.model_turn_started_at = Some(Instant::now());
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
pub(super) struct ActiveBtw {
    pub(super) stream: Option<AgentEventStream>,
    pub(super) cancel: Option<CancellationToken>,
}

impl ActiveBtw {
    pub(super) fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.stream = None;
    }

    pub(super) fn detach_and_clear(&mut self) {
        self.cancel = None;
        self.stream = None;
    }
}

impl Drop for ActiveBtw {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
pub(super) struct ActiveSideTurn {
    pub(super) stream: Option<AgentEventStream>,
    pub(super) cancel: Option<CancellationToken>,
    pub(super) session_id: Option<String>,
    pub(super) prefix_len: usize,
    pub(super) compacted: bool,
}

impl ActiveSideTurn {
    pub(super) fn clear(&mut self) {
        self.stream = None;
        self.cancel = None;
        self.session_id = None;
        self.prefix_len = 0;
        self.compacted = false;
    }

    pub(super) fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.clear();
    }

    pub(super) fn detach_and_clear(&mut self) {
        self.clear();
    }
}

impl Drop for ActiveSideTurn {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

#[derive(Default)]
pub(super) struct ActivePluginLoad {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ActivePluginLoad {
    pub(super) fn set(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.abort_and_clear();
        self.task = Some(handle);
    }

    pub(super) fn clear(&mut self) {
        self.task = None;
    }

    pub(super) fn abort_and_clear(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

impl Drop for ActivePluginLoad {
    fn drop(&mut self) {
        self.abort_and_clear();
    }
}

#[derive(Default)]
pub(super) struct ActiveBackgroundOp {
    cancel: Option<CancellationToken>,
    generation: u64,
}

impl ActiveBackgroundOp {
    pub(super) const fn is_active(&self) -> bool {
        self.cancel.is_some()
    }

    pub(super) fn start(&mut self) -> (u64, CancellationToken) {
        self.cancel_and_clear();
        self.generation = self.generation.wrapping_add(1);
        let token = CancellationToken::new();
        self.cancel = Some(token.clone());
        (self.generation, token)
    }

    pub(super) fn take_if_matching(&mut self, generation: u64) -> bool {
        if self.cancel.is_some() && self.generation == generation {
            self.cancel = None;
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_and_clear(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

impl Drop for ActiveBackgroundOp {
    fn drop(&mut self) {
        self.cancel_and_clear();
    }
}

pub(super) struct CancelOnDrop(CancellationToken);

impl CancelOnDrop {
    pub(super) fn new() -> Self {
        Self(CancellationToken::new())
    }

    pub(super) fn child_token(&self) -> CancellationToken {
        self.0.child_token()
    }

    pub(super) fn cancel(&self) {
        self.0.cancel();
    }

    pub(super) fn reset(&mut self) {
        self.0.cancel();
        self.0 = CancellationToken::new();
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(super) struct PluginCommandOutcome {
    pub(super) plugin: String,
    pub(super) command: String,
    pub(super) args: String,
    pub(super) viewport: (u16, u16),
    pub(super) resize_generation: Option<u64>,
    pub(super) recursion_depth: u8,
    pub(super) parsed_view: Option<CachedPluginView>,
    pub(super) refreshed_prompt_sections: Option<Vec<PromptSection>>,
    pub(super) result: Result<PluginCommandOutput, PluginError>,
}

pub(super) struct ShellCommandOutcome {
    pub(super) command: String,
    pub(super) output: String,
    pub(super) exit_code: Option<i32>,
    pub(super) inject: bool,
    pub(super) session_generation: u64,
}

pub(super) enum PreparedPluginPayload {
    Prepared(Result<PreparedPlugins>),
    InPlace(PluginReloadOutcome),
}

pub(super) struct PluginLoadOutcome {
    pub(super) kind: PluginLoadKind,
    pub(super) payload: PreparedPluginPayload,
}

pub(super) enum SinglePluginPayload {
    Prepared(Result<PreparedPlugins>),
    InPlace(std::result::Result<Arc<PluginClient>, String>),
}

pub(super) struct SinglePluginTaskOutcome {
    pub(super) target: String,
    pub(super) payload: SinglePluginPayload,
}

pub(super) enum ServiceRestartOutcome {
    Completed(std::result::Result<Option<Vec<PromptSection>>, String>),
    FallbackToPluginReload,
}

pub(super) struct ServiceRestartTaskOutcome {
    pub(super) plugin: String,
    pub(super) service: String,
    pub(super) outcome: ServiceRestartOutcome,
}

pub(super) type ClipboardPasteOutcome =
    std::result::Result<crate::clipboard::ClipboardContent, String>;

pub(super) struct DiffRefreshOutcome {
    pub(super) generation: u64,
    pub(super) manual: bool,
    pub(super) result: std::result::Result<DiffSnapshot, String>,
}

pub(super) struct DoctorRunOutcome {
    pub(super) generation: u64,
    pub(super) result: std::result::Result<DoctorReport, String>,
}

pub(super) struct CompactOutcome {
    pub(super) generation: u64,
    pub(super) manual: bool,
    pub(super) result: std::result::Result<CompactPrepared, CompactionError>,
}

pub(super) struct RecapOutcome {
    pub(super) generation: u64,
    pub(super) manual: bool,
    pub(super) result: std::result::Result<HostCompleteResult, String>,
}

#[derive(Debug, Default)]
pub(super) struct TodayCostTracker {
    pub(super) in_flight: bool,
    pub(super) pending_refresh: bool,
    pub(super) generation: u64,
    pub(super) resets_at_ms: Option<i64>,
}

pub(super) struct TodayCostOutcome {
    pub(super) generation: u64,
    pub(super) result: std::result::Result<StatsSummaryResult, PluginError>,
}

pub(super) struct AuthLoginOutcome {
    pub(super) generation: u64,
    pub(super) provider_name: String,
    pub(super) result: std::result::Result<AuthLoginResult, String>,
}

pub(super) enum BackgroundEvent {
    PluginCommand(Box<PluginCommandOutcome>),
    PluginLoad(PluginLoadOutcome),
    SinglePluginTask(SinglePluginTaskOutcome),
    ServiceRestart(ServiceRestartTaskOutcome),
    AuthLogin(AuthLoginOutcome),
    ShellCommand(ShellCommandOutcome),
    ClipboardPaste(ClipboardPasteOutcome),
    TaskCancelNotice(String),
    DiffRefresh(DiffRefreshOutcome),
    Doctor(DoctorRunOutcome),
    Compact(Box<CompactOutcome>),
    Recap(RecapOutcome),
    TodayCost(TodayCostOutcome),
    PromptSuggest {
        target: SessionTarget,
        draft_seq: u64,
        suggestion: Option<String>,
    },
    DaemonSessionsLoaded(Vec<ox_daemon::DaemonSessionInfo>),
}

pub(super) struct LoopContext<'ctx, B: Backend, H: RunnerHost<B>> {
    pub(super) terminal: &'ctx mut Terminal<B>,
    pub(super) app: &'ctx mut App,
    pub(super) state: &'ctx mut LoopState,
    pub(super) host: &'ctx mut H,
}

impl<B: Backend, H: RunnerHost<B>> LoopContext<'_, B, H> {
    pub(super) fn cancel_all_active(&mut self) {
        self.state.active_turn.cancel_and_clear();
        self.state.active_btw.cancel_and_clear();
        self.state.active_side.cancel_and_clear();
        self.state.active_plugin_load.abort_and_clear();
        self.state.active_manual_compact.cancel_and_clear();
        self.state.active_idle_compact.cancel_and_clear();
        self.state.active_auth_login.cancel_and_clear();
        self.app.finish_auth_login();
        cancel_active_recap(self.app, &mut self.state.active_recap);
        self.state.shell_cancel.cancel();
        self.state.pending_injected_shells.clear();
    }

    pub(super) fn detach_all_active(&mut self) {
        self.state.active_turn.detach_and_clear();
        self.state.active_btw.detach_and_clear();
        self.state.active_side.detach_and_clear();
        self.state.active_plugin_load.abort_and_clear();
        self.state.active_manual_compact.cancel_and_clear();
        self.state.active_idle_compact.cancel_and_clear();
        self.state.active_auth_login.cancel_and_clear();
        self.app.finish_auth_login();
        cancel_active_recap(self.app, &mut self.state.active_recap);
        self.state.shell_cancel.cancel();
        self.state.pending_injected_shells.clear();
    }
}

pub(super) struct LoopState {
    pub(super) terminal_size: (u16, u16),
    pub(super) plugin_view_resize_deadline: Option<Instant>,
    pub(super) session_generation: u64,
    pub(super) turn_persistence: TurnPersistence,
    pub(super) active_turn: ActiveTurn,
    pub(super) active_btw: ActiveBtw,
    pub(super) active_side: ActiveSideTurn,
    pub(super) active_plugin_load: ActivePluginLoad,
    pub(super) active_manual_compact: ActiveBackgroundOp,
    pub(super) active_idle_compact: ActiveBackgroundOp,
    pub(super) active_recap: ActiveBackgroundOp,
    pub(super) active_auth_login: ActiveBackgroundOp,
    pub(super) shell_cancel: CancelOnDrop,
    pub(super) pending_injected_shells: Vec<ShellCommandOutcome>,
    pub(super) refresher: StatuslineRefresher,
    pub(super) today_cost: TodayCostTracker,
    pub(super) prompt_suggest: PromptSuggestTracker,
    pub(super) background_tx: mpsc::UnboundedSender<BackgroundEvent>,
    pub(super) background_rx: mpsc::UnboundedReceiver<BackgroundEvent>,
    pub(super) plugin_hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    pub(super) plugin_ui_rx: Option<mpsc::UnboundedReceiver<PendingPluginUiRequest>>,
    pub(super) plugin_lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    pub(super) plugin_task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    pub(super) plugin_notice_rx: Option<mpsc::UnboundedReceiver<PluginNoticeEvent>>,
    pub(super) team_event_rx: Option<mpsc::UnboundedReceiver<TeamEvent>>,
    pub(super) permission_rx: Option<PermissionRequestReceiver>,
    pub(super) daemon_event_rx: Option<mpsc::UnboundedReceiver<DaemonHostEvent>>,
    pub(super) mailbox_notify: Option<Arc<Notify>>,
    pub(super) prompt_wait: PromptWaitTracker,
    pub(super) spinner_tick: Option<tokio::time::Interval>,
    pub(super) signals_closed: bool,
    pub(super) redraw: RedrawState,
}

impl LoopState {
    pub(super) fn new<B: Backend, H: RunnerHost<B>>(
        initial_size: (u16, u16),
        app: &mut App,
        host: &H,
    ) -> Self {
        let (background_tx, background_rx) = mpsc::unbounded_channel();
        let mut active_plugin_load = ActivePluginLoad::default();

        if !app.dock().has_persisted_override()
            && app.tui_config().layout.diff_pane
            && initial_size.0 >= app.tui_config().layout.side_breakpoint
            && !app.is_diff_pane_open()
        {
            app.show_diff_pane(false);
        }
        if app.is_diff_pane_open() {
            spawn_diff_refresh_if_open(app, false, &background_tx);
        }

        if app.take_startup_plugin_load() {
            _ = spawn_plugin_load(
                app,
                host,
                &background_tx,
                &mut active_plugin_load,
                PluginLoadKind::Startup,
            );
        }

        app.record_activity(Instant::now().into_std());

        let mut state = Self {
            terminal_size: initial_size,
            plugin_view_resize_deadline: None,
            session_generation: 0,
            turn_persistence: TurnPersistence::new(app.messages().len()),
            active_turn: ActiveTurn::default(),
            active_btw: ActiveBtw::default(),
            active_side: ActiveSideTurn::default(),
            active_plugin_load,
            active_manual_compact: ActiveBackgroundOp::default(),
            active_idle_compact: ActiveBackgroundOp::default(),
            active_recap: ActiveBackgroundOp::default(),
            active_auth_login: ActiveBackgroundOp::default(),
            shell_cancel: CancelOnDrop::new(),
            pending_injected_shells: Vec::new(),
            refresher: StatuslineRefresher::new(),
            today_cost: TodayCostTracker::default(),
            prompt_suggest: PromptSuggestTracker::default(),
            background_tx,
            background_rx,
            plugin_hint_rx: app.take_plugin_hint_receiver(),
            plugin_ui_rx: app.take_plugin_ui_receiver(),
            plugin_lifecycle_rx: app.take_plugin_lifecycle_receiver(),
            plugin_task_event_rx: app.take_plugin_task_event_receiver(),
            plugin_notice_rx: app.take_plugin_notice_receiver(),
            team_event_rx: app.take_team_event_receiver(),
            permission_rx: app.take_permission_receiver(),
            daemon_event_rx: None,
            mailbox_notify: app.take_mailbox_notify(),
            prompt_wait: PromptWaitTracker::new(app),
            spinner_tick: None,
            signals_closed: false,
            redraw: RedrawState::default(),
        };
        request_today_cost_refresh(app, &mut state);
        state
    }

    pub(super) fn advance_session_generation(&mut self) {
        self.session_generation = self.session_generation.wrapping_add(1);
        self.shell_cancel.reset();
        self.pending_injected_shells.clear();
    }

    pub(super) fn context<'a, B: Backend, H: RunnerHost<B>>(
        &'a mut self,
        terminal: &'a mut Terminal<B>,
        app: &'a mut App,
        host: &'a mut H,
    ) -> LoopContext<'a, B, H> {
        LoopContext {
            terminal,
            app,
            state: self,
            host,
        }
    }
}

pub(super) struct PromptWaitTracker {
    was_busy: bool,
    last_permission_id: Option<u64>,
}

impl PromptWaitTracker {
    pub(super) fn new(app: &App) -> Self {
        Self {
            was_busy: app.root_is_busy(),
            last_permission_id: None,
        }
    }

    pub(super) fn sync<B: Backend, H: RunnerHost<B>>(&mut self, app: &App, host: &mut H) {
        let is_busy = app.root_is_busy();
        if self.was_busy && !is_busy {
            host.on_prompt_wait(
                HookInput::prompt_wait(
                    prompt_wait_cwd(app),
                    app.root_session_id().map(str::to_owned),
                    PromptWaitKind::IdlePrompt,
                )
                .with_trusted(app.workspace_trusted()),
            );
        }
        self.was_busy = is_busy;

        if let Some((id, tool_name, arguments, reason)) = app.active_permission_prompt() {
            if self.last_permission_id != Some(id) {
                self.last_permission_id = Some(id);
                host.on_prompt_wait(
                    HookInput::prompt_wait_permission(
                        prompt_wait_cwd(app),
                        app.session_id().map(str::to_owned),
                        tool_name,
                        arguments.clone(),
                        reason.map(str::to_owned),
                    )
                    .with_trusted(app.workspace_trusted()),
                );
            }
        } else {
            self.last_permission_id = None;
        }
    }
}

pub(super) fn prompt_wait_cwd(app: &App) -> PathBuf {
    app.cwd()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default()
}

pub(super) struct RedrawState {
    pub(super) needs_redraw: bool,
    pub(super) redraw_pending: bool,
    pub(super) last_draw: Option<Instant>,
}

impl Default for RedrawState {
    fn default() -> Self {
        Self {
            needs_redraw: true,
            redraw_pending: false,
            last_draw: None,
        }
    }
}
