//! Sub-state and scroll / tracking primitives backing [`super::App`].

mod composer;
mod scroll;
mod transcript;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ox_core::agent::{SteeringMessage, SteeringOrigin, SteeringSender};
use ox_core::catalog::ModelPricing;
use ox_core::client::{ReasoningEffort, Usage};
use ox_core::context::AgentContextMetadata;
use ox_core::message::ContentBlock;
use ox_core::permissions::SessionMode;
use ox_core::plugin::{
    PluginClient, PluginHint, PluginLifecycleEvent, PluginNoticeEvent, PluginTaskEvent,
};
use ox_core::session::{SessionRecord, SessionStore};
use ox_core::sqlite::now_millis;
use tokio::sync::mpsc;

pub(super) use self::composer::ComposerState;
pub use self::scroll::{ScrollState, TopScrollState};
pub(super) use self::transcript::TranscriptState;
pub(crate) use self::transcript::format_injected_shell_body;
pub use self::transcript::{ExpandOverrides, ExpandState, TrackedEntries};
use super::theme_picker::TuiOverrideLayers;
use super::{AppStatus, PendingPluginUiRequest, PluginLoadKind, PluginRestartStatus};
use crate::hints::HintStore;
use crate::input::history::HistoryStore;
use crate::permissions::{PendingPermissionRequest, PermissionRequestReceiver};
use crate::render::statusline::{RenderedStatusline, StatusLineConfig};
use crate::runner::PluginReloader;
use crate::style::theme::Theme;
use crate::ui_state::UiStateStore;

#[derive(Debug, Clone, Copy)]
pub(super) enum ModeSelection {
    Default,
    PendingAuto,
    Selected,
}

#[derive(Debug)]
pub(super) struct AppEnvironment {
    pub(super) workspace_trusted: Option<bool>,
    pub(super) sandbox_enabled: bool,
    pub(super) keyboard_enhancement: bool,
    pub(super) session_store: Option<Arc<Mutex<SessionStore>>>,
    pub(super) hint_store: Option<HintStore>,
    pub(super) history_store: Option<HistoryStore>,
    pub(super) ui_state_store: Option<UiStateStore>,
    pub(super) plugins: Vec<Arc<PluginClient>>,
    pub(super) recent_sessions: Vec<SessionRecord>,
    pub(super) app_version: Cow<'static, str>,
    pub(super) plugin_count_override: Option<usize>,
    task_clock_override: Option<Instant>,
    wall_clock_ms_override: Option<i64>,
}

impl Default for AppEnvironment {
    fn default() -> Self {
        Self {
            workspace_trusted: None,
            sandbox_enabled: false,
            keyboard_enhancement: false,
            session_store: None,
            hint_store: None,
            history_store: None,
            ui_state_store: None,
            plugins: Vec::new(),
            recent_sessions: Vec::new(),
            app_version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
            plugin_count_override: None,
            task_clock_override: None,
            wall_clock_ms_override: None,
        }
    }
}

impl AppEnvironment {
    pub(super) fn task_clock_now(&self) -> Instant {
        self.task_clock_override.unwrap_or_else(Instant::now)
    }

    pub(super) const fn set_task_clock_override(&mut self, now: Option<Instant>) {
        self.task_clock_override = now;
    }

    pub(super) fn wall_clock_now_ms(&self) -> i64 {
        self.wall_clock_ms_override.unwrap_or_else(now_millis)
    }

    pub(super) const fn set_wall_clock_ms_override(&mut self, now_ms: Option<i64>) {
        self.wall_clock_ms_override = now_ms;
    }
}

#[derive(Debug)]
pub(super) struct SessionMeta {
    pub(super) model: String,
    pub(super) active_model_key: Option<String>,
    pub(super) active_profile: Option<String>,
    pub(super) model_display_name: Option<String>,
    pub(super) provider: Option<String>,
    pub(super) reasoning_effort: Option<ReasoningEffort>,
    pub(super) max_parallel_tool_calls: Option<usize>,
    pub(super) session_id: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) session_mode: SessionMode,
    pub(super) has_permission_classifier: bool,
    pub(super) mode_selection: ModeSelection,
}

impl SessionMeta {
    pub(super) fn new(model: String) -> Self {
        Self {
            model,
            active_model_key: None,
            active_profile: None,
            model_display_name: None,
            provider: None,
            reasoning_effort: None,
            max_parallel_tool_calls: None,
            session_id: None,
            cwd: None,
            session_mode: SessionMode::default(),
            has_permission_classifier: false,
            mode_selection: ModeSelection::Default,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct StatuslineState {
    pub(super) config: StatusLineConfig,
    pub(super) cached: RenderedStatusline,
}

#[derive(Debug, Default)]
pub(super) struct UsageState {
    pub(super) usage: Usage,
    pub(super) latest_context_tokens: u64,
    pub(super) context_window: Option<u64>,
    pub(super) model_pricing: Option<ModelPricing>,
    pub(super) session_cost_micros: Option<i64>,
    pub(super) today_cost_usd: Option<f64>,
    pub(super) last_output_tokens_per_sec: Option<f64>,
    pub(super) context_metadata: AgentContextMetadata,
}

impl UsageState {
    pub(super) fn record_turn(&mut self, turn: Usage) {
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(turn.input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(turn.output_tokens);
        self.usage.reasoning_tokens = self
            .usage
            .reasoning_tokens
            .saturating_add(turn.reasoning_tokens);
        self.usage.cache_read_tokens = self
            .usage
            .cache_read_tokens
            .saturating_add(turn.cache_read_tokens);
        self.usage.cache_write_tokens = self
            .usage
            .cache_write_tokens
            .saturating_add(turn.cache_write_tokens);
        self.latest_context_tokens = turn.context_fill();
        if let Some(turn_cost) = self
            .model_pricing
            .and_then(|pricing| pricing.estimate_cost_micros(&turn))
        {
            self.add_cost_micros(turn_cost);
        }
    }

    pub(super) const fn add_cost_micros(&mut self, delta: i64) {
        let current = match self.session_cost_micros {
            Some(existing) => existing,
            None => 0,
        };
        self.session_cost_micros = Some(current.saturating_add(delta));
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "throughput is a display-only f64 rate in tokens per second"
    )]
    pub(super) fn record_throughput(&mut self, output_tokens: u64, duration_ms: Option<i64>) {
        if output_tokens == 0 {
            return;
        }
        let Some(ms) = duration_ms.filter(|&ms| ms > 0) else {
            return;
        };
        let tps = (output_tokens as f64) / ((ms as f64) / 1000.0);
        self.last_output_tokens_per_sec = tps.is_finite().then_some(tps);
    }

    pub(super) const fn reset_context(&mut self) {
        self.latest_context_tokens = 0;
    }
}

#[derive(Debug, Default)]
pub(super) enum PendingSteeringSource {
    #[default]
    None,
    Local(SteeringSender),
    Daemon(Vec<SteeringMessage>),
}

#[derive(Debug)]
pub(super) struct ActivityState {
    status: AppStatus,
    turn_started_at: Option<Instant>,
    elapsed_turn_secs_override: Option<u64>,
    spinner_tick: usize,
    pending_steering: PendingSteeringSource,
    last_activity_at: Instant,
    last_typing_at: Option<Instant>,
    idle_compacted_this_window: bool,
    recapped_this_window: bool,
}

impl Default for ActivityState {
    fn default() -> Self {
        Self {
            status: AppStatus::Idle,
            turn_started_at: None,
            elapsed_turn_secs_override: None,
            spinner_tick: 0,
            pending_steering: PendingSteeringSource::None,
            last_activity_at: Instant::now(),
            last_typing_at: None,
            idle_compacted_this_window: false,
            recapped_this_window: false,
        }
    }
}

impl ActivityState {
    pub(super) fn start_turn(&mut self, now: Instant) {
        self.status = AppStatus::Thinking;
        self.turn_started_at = Some(now);
        self.spinner_tick = 0;
        self.pending_steering = PendingSteeringSource::None;
    }

    pub(super) fn set_busy(&mut self, status: AppStatus, now: Instant) {
        debug_assert!(!matches!(status, AppStatus::Idle));
        if self.turn_started_at.is_none() {
            self.turn_started_at = Some(now);
            self.spinner_tick = 0;
        }
        self.status = status;
    }

    pub(super) fn clear_busy(&mut self) {
        self.status = AppStatus::Idle;
        self.turn_started_at = None;
        self.spinner_tick = 0;
        self.pending_steering = PendingSteeringSource::None;
    }

    pub(super) fn set_active_steering(&mut self, steering: Option<SteeringSender>) {
        self.pending_steering = match steering {
            Some(sender) => PendingSteeringSource::Local(sender),
            None => PendingSteeringSource::None,
        };
    }

    pub(super) fn set_daemon_pending_steering(&mut self, pending: Vec<SteeringMessage>) {
        self.pending_steering = if pending.is_empty() {
            PendingSteeringSource::None
        } else {
            PendingSteeringSource::Daemon(pending)
        };
    }

    pub(super) fn clear_daemon_pending_steering(&mut self) {
        if matches!(self.pending_steering, PendingSteeringSource::Daemon(_)) {
            self.pending_steering = PendingSteeringSource::None;
        }
    }

    pub(super) const fn active_steering(&self) -> Option<&SteeringSender> {
        match &self.pending_steering {
            PendingSteeringSource::Local(sender) => Some(sender),
            PendingSteeringSource::None | PendingSteeringSource::Daemon(_) => None,
        }
    }

    pub(super) const fn has_daemon_pending_steering(&self) -> bool {
        matches!(self.pending_steering, PendingSteeringSource::Daemon(_))
    }

    pub(super) fn pending_steering(&self) -> Vec<SteeringMessage> {
        match &self.pending_steering {
            PendingSteeringSource::None => Vec::new(),
            PendingSteeringSource::Local(sender) => sender
                .snapshot()
                .into_iter()
                .filter(|msg| msg.origin == SteeringOrigin::User)
                .collect(),
            PendingSteeringSource::Daemon(items) => items.clone(),
        }
    }

    pub(super) fn pending_steering_attachment_count(&self) -> usize {
        self.pending_steering()
            .iter()
            .flat_map(|msg| msg.display_content().iter())
            .filter(|block| matches!(block, ContentBlock::Attachment { .. }))
            .count()
    }

    pub(super) fn take_pending_steering(&mut self) -> Vec<SteeringMessage> {
        match std::mem::take(&mut self.pending_steering) {
            PendingSteeringSource::None => Vec::new(),
            PendingSteeringSource::Local(sender) => {
                let mut drained = Vec::new();
                while let Some((msg, _mode)) = sender.pop_last() {
                    if !msg.is_empty() {
                        drained.push(msg);
                    }
                }
                drained.reverse();
                drained
            }
            PendingSteeringSource::Daemon(items) => items,
        }
    }

    pub(super) const fn is_busy(&self) -> bool {
        !matches!(self.status, AppStatus::Idle)
    }

    pub(super) const fn status(&self) -> &AppStatus {
        &self.status
    }

    pub(super) const fn turn_started_at(&self) -> Option<Instant> {
        self.turn_started_at
    }

    pub(super) const fn last_activity_at(&self) -> Instant {
        self.last_activity_at
    }

    pub(super) const fn record_activity(&mut self, now: Instant) {
        self.last_activity_at = now;
        self.idle_compacted_this_window = false;
        self.recapped_this_window = false;
    }

    pub(super) const fn record_typing(&mut self, now: Instant) {
        self.last_typing_at = Some(now);
    }

    pub(super) const fn clear_typing(&mut self) {
        self.last_typing_at = None;
    }

    pub(super) fn take_recent_typing(&mut self, now: Instant, window: Duration) -> bool {
        self.last_typing_at
            .take()
            .is_some_and(|typed_at| now.saturating_duration_since(typed_at) < window)
    }

    pub(super) fn idle_compaction_deadline(&self, timeout: Duration) -> Option<Instant> {
        (!self.idle_compacted_this_window).then(|| self.last_activity_at + timeout)
    }

    pub(super) const fn mark_idle_compacted(&mut self) {
        self.idle_compacted_this_window = true;
    }

    pub(super) fn is_return_recap_due(&self, now: Instant, threshold: Duration) -> bool {
        !self.recapped_this_window
            && now.saturating_duration_since(self.last_activity_at) >= threshold
    }

    pub(super) const fn mark_recapped(&mut self) {
        self.recapped_this_window = true;
    }

    pub(super) fn elapsed_turn_secs(&self, now: Instant) -> Option<u64> {
        if let Some(secs) = self.elapsed_turn_secs_override {
            return Some(secs);
        }
        self.turn_started_at
            .map(|started| now.saturating_duration_since(started).as_secs())
    }

    pub(super) const fn set_elapsed_turn_secs_override(&mut self, secs: Option<u64>) {
        self.elapsed_turn_secs_override = secs;
    }

    pub(super) const fn spinner_tick(&self) -> usize {
        self.spinner_tick
    }

    pub(super) const fn tick_spinner(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
    }

    #[cfg(test)]
    pub(super) const fn set_turn_started_at(&mut self, started_at: Option<Instant>) {
        self.turn_started_at = started_at;
    }
}

pub(super) struct DebugOpaque<T: ?Sized>(pub(super) Arc<T>);

impl<T: ?Sized> fmt::Debug for DebugOpaque<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::any::type_name::<T>())
    }
}

#[derive(Debug)]
pub(super) struct ThemeState {
    pub(super) theme: Theme,
    pub(super) active_name: String,
    pub(super) dir: Option<PathBuf>,
    pub(super) dir_is_config_local: bool,
    pub(super) tui_layers: Option<TuiOverrideLayers>,
}

impl Default for ThemeState {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            active_name: Theme::builtin_names()[0].to_owned(),
            dir: None,
            dir_is_config_local: true,
            tui_layers: None,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct PluginRuntimeState {
    pub(super) hint_rx: Option<mpsc::UnboundedReceiver<(String, PluginHint)>>,
    pub(super) ui_rx: Option<mpsc::UnboundedReceiver<PendingPluginUiRequest>>,
    pub(super) lifecycle_rx: Option<mpsc::UnboundedReceiver<PluginLifecycleEvent>>,
    pub(super) task_event_rx: Option<mpsc::UnboundedReceiver<PluginTaskEvent>>,
    pub(super) notice_rx: Option<mpsc::UnboundedReceiver<PluginNoticeEvent>>,
    pub(super) restarting: Vec<PluginRestartStatus>,
    pub(super) reloading: BTreeSet<String>,
    pub(super) restarting_services: BTreeSet<(String, String)>,
    pub(super) unavailable: BTreeMap<String, Option<String>>,
    pub(super) reloader: Option<DebugOpaque<dyn PluginReloader>>,
    pub(super) startup_load: bool,
    pub(super) load_kind: Option<PluginLoadKind>,
}

#[derive(Debug)]
pub(super) struct PermissionQueue {
    pub(super) rx: Option<PermissionRequestReceiver>,
    pub(super) active: Option<(u64, PendingPermissionRequest)>,
    pub(super) queued: VecDeque<PendingPermissionRequest>,
    pub(super) next_id: u64,
}

impl Default for PermissionQueue {
    fn default() -> Self {
        Self {
            rx: None,
            active: None,
            queued: VecDeque::new(),
            next_id: 1,
        }
    }
}

#[cfg(test)]
mod tests;
