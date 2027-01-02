//! Multi-turn streaming agent loop coordinating a [`Wire`] and [`ToolRegistry`].

mod compaction;
mod complete;
mod hooks;
mod steering;
mod tool_output;
mod tools;
mod turn;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures_util::Stream;
use indoc::indoc;
use ox_sys::sync::{lock_unpoisoned, read_unpoisoned, write_unpoisoned};
use serde_json::Value;
use tokio::sync::mpsc;

use self::compaction::AutoCompactionState;
use self::hooks::{
    TurnEndTelemetry, last_role_text, message_text, run_session_end_for_runtime,
    run_session_end_hook, run_session_start_hooks, run_stop_hook, run_turn_end_hook,
};
use self::tools::{ToolBatchParams, ToolBatchResult, execute_tools};
use self::turn::{TurnResult, run_turn, strip_unfinished_server_tool_uses};
use crate::attachments::{AttachmentResolver, decode_text_attachments_in_messages};
use crate::catalog::ModelPricing;
use crate::client::{ReasoningEffort, Request, StopReason, Usage, Wire};
use crate::compaction::{CompactionTrigger, collect_active_context_tags};
use crate::config::{AttachmentsConfig, CompactionConfig};
use crate::hooks::{
    HookOutcome, HookRunner, HookUsage, PermissionDecision, SESSION_END_REASON_CLOSE,
};
use crate::mailbox::SEND_MESSAGE_TOOL_NAME;
use crate::message::{ContentBlock, Message, MessageDisplay, Role, ToolSpec};
use crate::plugin::PluginManager;
use crate::prompt::PromptTokenBreakdown;
use crate::session::{
    SessionError, SessionLease, SessionStore, generate_session_id, with_session_store,
};
use crate::subagent::ResolvedModelTarget;
use crate::tools::{
    ToolContext, ToolRegistry, exit_plan_mode_spec, format_deferred_tools_section,
    load_tool_schemas_spec,
};

pub use self::compaction::PreparedCompaction;
pub use self::complete::{HostCompleteError, run_host_complete_cancellable};
pub use self::steering::{
    SteeringMessage, SteeringMode, SteeringOrigin, SteeringReceiver, SteeringSender,
    steering_channel,
};
pub use crate::elicitation::{
    ASK_USER_TOOL_NAME, AskUserTool, ElicitationError, ElicitationHandler, ElicitationMode,
    ElicitationOutcome, ElicitationRequest,
};
pub use crate::permissions::{PermissionRequest, SessionMode};
pub use tokio_util::sync::CancellationToken;

/// Guidance appended to the system prompt while [`SessionMode::Plan`] is active.
pub const PLAN_MODE_GUIDANCE: &str = indoc! {"
    ## Plan Mode

    You are currently in Plan mode (read-only). Inspect the codebase, analyze requirements, and \
    formulate a concrete implementation plan without modifying files or executing mutating \
    commands. When your plan is ready for user review, call `exit_plan_mode` with a concise \
    summary to request user confirmation before leaving Plan mode."
};

const PLAN_MODE_SUBAGENT_GUIDANCE: &str = indoc! {"
    ## Plan Mode

    You are currently in Plan mode (read-only). Inspect the codebase, analyze requirements, and \
    formulate a concrete implementation plan without modifying files or executing mutating \
    commands."
};

/// Default maximum number of [`HookEvent::Stop`] blocks allowed in a single run.
///
/// [`HookEvent::Stop`]: crate::hooks::HookEvent::Stop
pub const DEFAULT_MAX_STOP_BLOCKS: usize = 3;

/// Safety cap on consecutive [`StopReason::PauseTurn`] continuations within a single agent run.
pub const DEFAULT_MAX_PAUSE_TURNS: usize = 10;

/// Default agent identifier assigned to top-level [`Agent`] instances.
pub const ROOT_AGENT_ID: &str = "root";

/// Configuration for a multi-turn [`Agent`] run.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    /// Wire model identifier passed in each completion request.
    pub model: String,
    /// Optional provider identifier reported in [`HookEvent::TurnEnd`] telemetry payloads.
    ///
    /// [`HookEvent::TurnEnd`]: crate::hooks::HookEvent::TurnEnd
    pub provider: Option<String>,
    /// Optional agent profile name reported in [`HookEvent::TurnEnd`] telemetry payloads.
    ///
    /// [`HookEvent::TurnEnd`]: crate::hooks::HookEvent::TurnEnd
    pub agent_profile: Option<String>,
    /// Optional per-model token pricing rates used to compute estimated turn cost in USD.
    pub pricing: Option<ModelPricing>,
    /// Optional model context window in tokens used to compute the auto-compaction threshold.
    pub context_window: Option<u64>,
    /// Optional maximum output tokens per turn.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort level per turn.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Provider-native server-side tool JSON objects appended verbatim to the wire `tools` array.
    pub server_tools: Vec<Value>,
    /// Additional top-level JSON fields merged into the outbound wire request body.
    pub extra_body: BTreeMap<String, Value>,
    /// Optional system instruction sent with each turn.
    pub system: Option<String>,
    /// Optional per-source estimated token breakdown for [`Self::system`].
    pub system_breakdown: Option<PromptTokenBreakdown>,
    /// Pinned context identifiers configured for this session (forwarded to `prompt/sections`
    /// and `PreCompact` hooks).
    pub pinned_context: Vec<String>,
    /// Context tags already preloaded into the system prompt at session start.
    pub preloaded_context_tags: Vec<String>,
    /// Optional maximum number of model turns before stopping (`None` means unlimited).
    pub max_turns: Option<usize>,
    /// Maximum number of [`HookEvent::Stop`](crate::hooks::HookEvent::Stop) hook blocks allowed
    /// before the agent stops anyway. Set to `0` to disable blocking `Stop` hooks.
    pub max_stop_blocks: usize,
    /// Optional maximum number of parallel-safe tool calls executed concurrently in a single wave
    /// (`None` runs the entire parallel wave concurrently).
    pub max_parallel_tool_calls: Option<usize>,
    /// Conversation compaction settings.
    pub compaction: CompactionConfig,
    /// Initial execution and approval posture for the session.
    pub session_mode: SessionMode,
}

impl AgentConfig {
    /// Creates an [`AgentConfig`] for `model` with unlimited turns (`max_turns: None`) and
    /// [`DEFAULT_MAX_STOP_BLOCKS`].
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            provider: None,
            agent_profile: None,
            pricing: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
            system: None,
            system_breakdown: None,
            pinned_context: Vec::new(),
            preloaded_context_tags: Vec::new(),
            max_turns: None,
            max_stop_blocks: DEFAULT_MAX_STOP_BLOCKS,
            max_parallel_tool_calls: None,
            compaction: CompactionConfig::default(),
            session_mode: SessionMode::default(),
        }
    }
}

/// Reason the agent loop terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStopReason {
    /// Model finished without requesting further tool calls.
    Completed(StopReason),
    /// Reached [`AgentConfig::max_turns`] while tool calls were still pending.
    MaxTurnsReached,
}

/// Incremental event emitted while an [`Agent`] executes a multi-turn run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// Incremental plain text output from the model.
    TextDelta(String),
    /// Incremental reasoning / thinking text from the model.
    ThinkingDelta(String),
    /// A tool call is about to be executed.
    ToolCallStart {
        /// Call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// JSON arguments passed to the tool.
        arguments: Value,
        /// Optional concise single-line summary extracted from the tool arguments.
        summary: Option<String>,
    },
    /// Concise live progress update for an in-flight tool call.
    ToolProgress {
        /// Call identifier matching [`AgentEvent::ToolCallStart::id`].
        call_id: String,
        /// Tool name.
        name: String,
        /// Sanitized single-line status detail.
        detail: String,
    },
    /// A tool call finished executing.
    ToolResult {
        /// Call identifier matching [`AgentEvent::ToolCallStart::id`].
        call_id: String,
        /// Tool name.
        name: String,
        /// Textual output returned to the model.
        content: String,
        /// Whether the tool execution failed.
        is_error: bool,
        /// Optional opaque structured presentation payload produced by the tool.
        display: Option<Value>,
    },
    /// A provider-native server-side tool invocation was emitted by the model.
    ServerToolUse {
        /// Call identifier.
        id: String,
        /// Server tool name.
        name: String,
        /// JSON input arguments.
        input: Value,
    },
    /// A provider-native server-side tool finished on the provider side.
    ServerToolResult {
        /// Call identifier matching [`AgentEvent::ServerToolUse::id`].
        tool_use_id: String,
        /// Provider-native JSON result payload.
        content: Value,
        /// Whether the server tool invocation reported an error.
        is_error: bool,
    },
    /// Citation or grounding metadata attached to the active assistant text block.
    Citation(Value),
    /// Token usage reported for a turn.
    TurnUsage(Usage),
    /// A mid-stream steering message was injected into the conversation.
    SteeringInjected {
        /// Injected user message (text, attachments, or both).
        message: Message,
        /// Delivery mode used to inject the steering message.
        mode: SteeringMode,
        /// Source of the injected steering message.
        origin: SteeringOrigin,
    },
    /// A mid-stream user steering message was blocked by a [`HookEvent::UserPromptSubmit`] hook.
    ///
    /// [`HookEvent::UserPromptSubmit`]: crate::hooks::HookEvent::UserPromptSubmit
    SteeringRejected {
        /// Human-readable rejection reason returned by the hook.
        reason: String,
    },
    /// The submitted user prompt was blocked by a [`HookEvent::UserPromptSubmit`] hook.
    ///
    /// [`HookEvent::UserPromptSubmit`]: crate::hooks::HookEvent::UserPromptSubmit
    PromptRejected {
        /// Human-readable rejection reason returned by the hook.
        reason: String,
    },
    /// Automatic conversation compaction attempt is starting.
    Compacting {
        /// One-based attempt number (`1..=max_attempts`).
        attempt: u32,
        /// Maximum number of attempts configured for automatic compaction.
        max_attempts: u32,
    },
    /// Conversation history was compacted.
    Compacted {
        /// Number of messages before compaction.
        before_messages: usize,
        /// Number of messages after compaction (including the summary message).
        after_messages: usize,
        /// Character length of the generated summary message.
        summary_chars: usize,
        /// Trigger that initiated compaction.
        trigger: CompactionTrigger,
        /// Active post-compaction conversation messages (summary followed by kept recent turns).
        messages: Vec<Message>,
    },
    /// Automatic compaction failed after exhausting its configured attempts.
    CompactionFailed {
        /// Underlying error from the final attempt.
        error: String,
        /// Total attempts made before pausing automatic compaction.
        attempts: u32,
    },
    /// Non-fatal warning emitted during automatic compaction.
    CompactionWarning(String),
    /// Active [`SessionMode`] changed after user confirmation.
    SessionModeChanged(SessionMode),
    /// Agent loop finished cleanly.
    Done {
        /// Why the loop stopped.
        reason: AgentStopReason,
        /// Total number of model turns executed.
        turns: usize,
        /// Full conversation history including assistant and tool-result messages.
        messages: Vec<Message>,
    },
    /// Unrecoverable error from the wire or stream.
    Error(String),
}

/// Shared handle for signaling in-flight detachable foreground tools to move to the background.
#[derive(Debug, Default, Clone)]
pub struct DetachHandle {
    next_id: Arc<AtomicU64>,
    tokens: Arc<Mutex<BTreeMap<u64, CancellationToken>>>,
}

impl DetachHandle {
    /// Creates an empty [`DetachHandle`] with no armed tool calls.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when a foreground tool call is armed for background promotion.
    #[must_use]
    pub fn can_detach(&self) -> bool {
        lock_unpoisoned(&self.tokens)
            .values()
            .any(|token| !token.is_cancelled())
    }

    /// Signals every armed foreground tool call to move to the background.
    #[must_use]
    pub fn request_detach(&self) -> bool {
        let tokens = std::mem::take(&mut *lock_unpoisoned(&self.tokens));
        let mut signalled = false;
        for token in tokens.into_values() {
            if !token.is_cancelled() {
                token.cancel();
                signalled = true;
            }
        }
        signalled
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn arm_for_test(&self, token: CancellationToken) -> DetachGuard {
        self.arm(token)
    }

    pub(super) fn arm(&self, token: CancellationToken) -> DetachGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.tokens).insert(id, token);
        DetachGuard {
            id,
            tokens: Arc::clone(&self.tokens),
        }
    }
}

#[doc(hidden)]
pub struct DetachGuard {
    id: u64,
    tokens: Arc<Mutex<BTreeMap<u64, CancellationToken>>>,
}

impl Drop for DetachGuard {
    fn drop(&mut self) {
        _ = lock_unpoisoned(&self.tokens).remove(&self.id);
    }
}

/// Optional mid-stream controls for an [`Agent::run`] execution.
#[derive(Debug, Default)]
pub struct RunOptions {
    /// Optional mid-stream steering receiver for queued or interrupting user input.
    pub steering: Option<SteeringReceiver>,
    /// Optional external cancellation token to abort the run.
    pub cancel: Option<CancellationToken>,
    /// Optional handle for promoting detachable foreground tool calls to the background.
    pub detach: Option<DetachHandle>,
    /// Origin of the initial prompt starting this run (defaults to [`SteeringOrigin::User`]).
    pub prompt_origin: SteeringOrigin,
    pub(crate) cancelled_messages: Option<Arc<Mutex<Option<Vec<Message>>>>>,
}

impl RunOptions {
    /// Attaches a mid-stream [`SteeringReceiver`] to this run.
    #[must_use]
    pub fn with_steering(mut self, steering: SteeringReceiver) -> Self {
        self.steering = Some(steering);
        self
    }

    /// Attaches an external [`CancellationToken`] to this run.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Attaches a [`DetachHandle`] to promote detachable foreground tools to the background.
    #[must_use]
    pub fn with_detach(mut self, detach: DetachHandle) -> Self {
        self.detach = Some(detach);
        self
    }

    /// Sets the [`SteeringOrigin`] of the prompt initiating this run.
    #[must_use]
    pub const fn with_prompt_origin(mut self, origin: SteeringOrigin) -> Self {
        self.prompt_origin = origin;
        self
    }

    #[must_use]
    pub(crate) fn with_cancelled_messages_sink(
        mut self,
        sink: Arc<Mutex<Option<Vec<Message>>>>,
    ) -> Self {
        self.cancelled_messages = Some(sink);
        self
    }
}

/// Boxed stream of [`AgentEvent`] items produced by [`Agent::run`].
pub type AgentEventStream = Pin<Box<dyn Stream<Item = AgentEvent> + Send>>;

/// Fallback permission handler consulted when [`HookEvent::PermissionRequest`] hooks ask for
/// approval or render no decision.
///
/// [`HookEvent::PermissionRequest`]: crate::hooks::HookEvent::PermissionRequest
#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// Whether this handler is consulted when no `PermissionRequest` hook matched or rendered a
    /// decision (`true` by default).
    ///
    /// Interactive confirmation handlers return `false` so unmatched tools proceed without
    /// prompting while explicit [`PermissionDecision::Ask`] outcomes still require approval.
    fn handles_unspecified(&self) -> bool {
        true
    }

    /// Looks up a cached session permission decision for `request`, if this handler maintains one.
    fn lookup_cached(&self, _request: &PermissionRequest<'_>) -> Option<PermissionDecision> {
        None
    }

    /// Decides whether `request` may execute.
    async fn check(&self, request: &PermissionRequest<'_>) -> PermissionDecision;
}

/// Callback invoked to rebuild the base system prompt and its token breakdown for the active wire
/// model identifier.
pub type SystemPromptRefresher =
    Arc<dyn Fn(&str) -> (Option<String>, Option<PromptTokenBreakdown>) + Send + Sync>;

/// Session-scoped active deferred tool state persisted across [`Agent::run`] calls.
#[derive(Debug, Default)]
struct ActiveDeferredToolsState {
    tools: BTreeMap<String, DeferredToolUsage>,
    next_seq: usize,
}

#[derive(Debug)]
struct DeferredToolUsage {
    first_activation: usize,
    last_use: usize,
}

impl ActiveDeferredToolsState {
    fn activate(&mut self, name: String) {
        self.next_seq = self.next_seq.saturating_add(1);
        self.tools
            .entry(name)
            .and_modify(|usage| usage.last_use = self.next_seq)
            .or_insert(DeferredToolUsage {
                first_activation: self.next_seq,
                last_use: self.next_seq,
            });
    }

    fn prune(&mut self, registry: &ToolRegistry, max_chars: usize) {
        let recency = self
            .tools
            .iter()
            .map(|(name, usage)| (name.clone(), usage.last_use))
            .collect();
        let kept = crate::compaction::prune_deferred_tools(&recency, registry, max_chars);
        self.tools.retain(|name, _| kept.contains_key(name));
    }

    fn retain_registered(&mut self, registry: &ToolRegistry) {
        self.tools.retain(|name, _| {
            registry
                .get_with_spec(name)
                .is_some_and(|(_, s)| s.deferred)
        });
    }
}

/// Session-scoped `SessionStart` hook cache persisted across [`Agent::run`] calls.
#[derive(Debug, Default)]
struct SessionStartState {
    completed: bool,
    context: Option<String>,
}

struct LateBoundSession {
    store: Arc<Mutex<SessionStore>>,
    session_id: String,
    _lease: Option<Arc<SessionLease>>,
}

/// Handle for late-binding a lazily created child session onto an in-flight [`Agent`] runtime.
#[derive(Clone)]
pub(crate) struct SessionBinder {
    late_session: Arc<OnceLock<LateBoundSession>>,
}

impl SessionBinder {
    pub(crate) fn bind_with_lease(
        &self,
        store: Arc<Mutex<SessionStore>>,
        session_id: String,
        lease: Option<Arc<SessionLease>>,
    ) {
        _ = self.late_session.set(LateBoundSession {
            store,
            session_id,
            _lease: lease,
        });
    }
}

/// Shared runtime dependencies cloned once per [`Agent`] run.
#[derive(Clone)]
pub(super) struct AgentRuntime {
    pub(super) wire: Arc<dyn Wire>,
    pub(super) tools: Arc<ToolRegistry>,
    include_deferred_catalog: bool,
    pub(super) tool_ctx: ToolContext,
    pub(super) hooks: HookRunner,
    pub(super) plugins: Option<Arc<PluginManager>>,
    pub(super) system_refresher: Option<SystemPromptRefresher>,
    pub(super) permission_handler: Option<Arc<dyn PermissionHandler>>,
    pub(super) attachment_resolver: Option<Arc<AttachmentResolver>>,
    pub(super) attachments_config: Option<AttachmentsConfig>,
    pub(super) session: Option<(Arc<Mutex<SessionStore>>, String)>,
    late_session: Option<Arc<OnceLock<LateBoundSession>>>,
    pub(super) parent_cost_session: Option<(Arc<Mutex<SessionStore>>, String)>,
    pub(super) session_lease: Option<Arc<SessionLease>>,
    pub(super) persist_steering_messages: bool,
    pub(super) shared_session_id: Option<Arc<RwLock<Option<String>>>>,
    pub(super) session_mode: Arc<RwLock<SessionMode>>,
    pub(super) max_parallel_tool_calls: Arc<AtomicUsize>,
    pub(super) session_close_count: Arc<AtomicU64>,
    pub(super) closing: Arc<AtomicBool>,
    auto_compaction_state: Arc<Mutex<AutoCompactionState>>,
    active_deferred_tools: Arc<Mutex<ActiveDeferredToolsState>>,
    session_start_state: Arc<Mutex<SessionStartState>>,
    telemetry_session_id: Option<String>,
    ephemeral_cache_key: String,
    pub(super) tool_output_spill_root: Option<std::path::PathBuf>,
}

struct ActiveToolSpecs {
    specs: Vec<ToolSpec>,
    registered: u64,
    catalog: Option<String>,
}

impl AgentRuntime {
    pub(super) fn bound_session(&self) -> Option<(Arc<Mutex<SessionStore>>, String)> {
        if let Some((store, id)) = &self.session {
            return Some((Arc::clone(store), id.clone()));
        }
        self.late_session
            .as_deref()
            .and_then(OnceLock::get)
            .map(|bound| (Arc::clone(&bound.store), bound.session_id.clone()))
    }

    pub(super) fn session_id(&self) -> Option<String> {
        self.bound_session()
            .map(|(_, id)| id)
            .or_else(|| self.tool_ctx.session_id.clone())
    }

    fn telemetry_session_id(&self) -> Option<String> {
        self.telemetry_session_id
            .clone()
            .or_else(|| self.session_id())
    }

    fn prompt_cache_key(&self) -> String {
        self.telemetry_session_id()
            .unwrap_or_else(|| self.ephemeral_cache_key.clone())
    }

    fn build_active_tool_specs(&self, mode: SessionMode) -> ActiveToolSpecs {
        let (mut specs, mut deferred): (Vec<_>, Vec<_>) = self
            .tools
            .available_specs_for_mode(mode == SessionMode::Plan)
            .partition(|spec| !spec.deferred);
        let registered = u64::try_from(specs.len() + deferred.len()).unwrap_or(u64::MAX);

        if mode == SessionMode::Plan
            && self.is_teammate()
            && !specs.iter().any(|spec| spec.name == SEND_MESSAGE_TOOL_NAME)
            && let Some(tool) = self.tools.get(SEND_MESSAGE_TOOL_NAME)
        {
            specs.push(tool.spec());
        }
        if !deferred.is_empty() {
            specs.push(load_tool_schemas_spec());
        }
        if mode == SessionMode::Plan && self.is_root_agent() {
            specs.push(exit_plan_mode_spec());
        }

        let catalog = if self.include_deferred_catalog {
            format_deferred_tools_section(&deferred)
        } else {
            None
        };

        // New activations append to the request prefix, independent of recency and tool names.
        if !deferred.is_empty() {
            let active = lock_unpoisoned(&self.active_deferred_tools);
            deferred.retain(|spec| active.tools.contains_key(&spec.name));
            deferred.sort_by_key(|spec| active.tools[&spec.name].first_activation);
            specs.extend(deferred);
        }
        ActiveToolSpecs {
            specs,
            registered,
            catalog,
        }
    }

    fn is_root_agent(&self) -> bool {
        self.tool_ctx.agent_id.as_deref() == Some(ROOT_AGENT_ID)
    }

    fn is_teammate(&self) -> bool {
        self.tool_ctx
            .agent_id
            .as_deref()
            .is_some_and(|id| id.starts_with("teammate:"))
    }
}

/// Multi-turn streaming agent that coordinates a [`Wire`] and a [`ToolRegistry`].
pub struct Agent {
    runtime: AgentRuntime,
    config: AgentConfig,
}

impl Agent {
    /// Creates a new [`Agent`] with the given wire, tool registry, tool context, and config.
    pub fn new(
        wire: Arc<dyn Wire>,
        tools: Arc<ToolRegistry>,
        mut tool_ctx: ToolContext,
        mut config: AgentConfig,
    ) -> Self {
        if tool_ctx.agent_id.is_none() {
            tool_ctx.agent_id = Some(ROOT_AGENT_ID.to_owned());
        }
        let session_mode = Arc::new(RwLock::new(config.session_mode));
        let normalized_concurrency = config.max_parallel_tool_calls.map(|n| n.max(1));
        config.max_parallel_tool_calls = normalized_concurrency;
        let max_parallel_tool_calls =
            Self::new_max_parallel_tool_calls_handle(normalized_concurrency);
        Self {
            runtime: AgentRuntime {
                wire,
                tools,
                include_deferred_catalog: false,
                tool_ctx,
                hooks: HookRunner::default(),
                plugins: None,
                system_refresher: None,
                permission_handler: None,
                attachment_resolver: None,
                attachments_config: None,
                session: None,
                late_session: None,
                parent_cost_session: None,
                session_lease: None,
                persist_steering_messages: true,
                shared_session_id: None,
                session_mode,
                max_parallel_tool_calls,
                session_close_count: Arc::new(AtomicU64::new(0)),
                closing: Arc::new(AtomicBool::new(false)),
                auto_compaction_state: Arc::default(),
                active_deferred_tools: Arc::default(),
                session_start_state: Arc::default(),
                telemetry_session_id: None,
                ephemeral_cache_key: generate_session_id(),
                tool_output_spill_root: None,
            },
            config,
        }
    }

    /// Attaches a [`HookRunner`] to fire lifecycle hooks during [`Agent::run`].
    #[must_use]
    pub fn with_hooks(mut self, hooks: HookRunner) -> Self {
        self.runtime.hooks = hooks;
        self
    }

    #[must_use]
    pub(crate) fn with_deferred_tool_catalog(mut self) -> Self {
        self.runtime.include_deferred_catalog = true;
        self
    }

    /// Attaches a [`PluginManager`] for plugin-backed compaction (`compaction/compact`).
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginManager>) -> Self {
        self.runtime.plugins = Some(plugins);
        self
    }

    /// Marks whether the agent's working directory is trusted to load project-local extensions.
    #[must_use]
    pub fn with_workspace_trust(mut self, trusted: bool) -> Self {
        self.runtime.tool_ctx.trusted = Some(trusted);
        self
    }

    /// Attaches a [`SystemPromptRefresher`] invoked on compaction and wire-model changes to
    /// rebuild [`AgentConfig::system`] and [`AgentConfig::system_breakdown`].
    #[must_use]
    pub fn with_system_refresher(mut self, refresher: SystemPromptRefresher) -> Self {
        self.runtime.system_refresher = Some(refresher);
        self
    }

    /// Attaches a fallback [`PermissionHandler`] consulted after `PermissionRequest` hooks.
    #[must_use]
    pub fn with_permission_handler(mut self, handler: Arc<dyn PermissionHandler>) -> Self {
        self.runtime.permission_handler = Some(handler);
        self
    }

    /// Attaches a shared [`SessionMode`] handle so this agent observes live mode updates from its
    /// parent or host.
    #[must_use]
    pub fn with_session_mode_handle(mut self, handle: Arc<RwLock<SessionMode>>) -> Self {
        let current = *read_unpoisoned(&handle);
        self.config.session_mode = current;
        self.runtime.session_mode = handle;
        self
    }

    /// Attaches a shared parallel tool concurrency handle (`0` = unlimited, `>= 1` = cap) so this
    /// agent observes live concurrency updates from its parent or host.
    #[must_use]
    pub fn with_max_parallel_tool_calls_handle(mut self, handle: Arc<AtomicUsize>) -> Self {
        self.config.max_parallel_tool_calls = decode_concurrency(handle.load(Ordering::Acquire));
        self.runtime.max_parallel_tool_calls = handle;
        self
    }

    /// Attaches a shared session-id handle kept in sync whenever the active session changes.
    #[must_use]
    pub fn with_shared_session_id(mut self, handle: Arc<RwLock<Option<String>>>) -> Self {
        let current = self.runtime.tool_ctx.session_id.clone();
        *write_unpoisoned(&handle) = current;
        self.runtime.shared_session_id = Some(handle);
        self
    }

    /// Attaches an [`AttachmentResolver`] to resolve message attachments before sending requests to
    /// the provider wire.
    #[must_use]
    pub fn with_attachment_resolver(mut self, resolver: Arc<AttachmentResolver>) -> Self {
        self.runtime.attachments_config = Some(resolver.config().clone());
        self.runtime.attachment_resolver = Some(resolver);
        self
    }

    /// Attaches a persistent [`SessionStore`] and session identifier for steering persistence and
    /// compaction recording.
    #[must_use]
    pub fn with_session(
        mut self,
        store: Arc<Mutex<SessionStore>>,
        session_id: impl Into<String>,
    ) -> Self {
        self.set_session(store, session_id);
        self
    }

    /// Attaches a persistent [`SessionStore`] and session identifier asynchronously, acquiring the
    /// liveness lease on Tokio's blocking pool.
    pub async fn with_session_async(
        mut self,
        store: Arc<Mutex<SessionStore>>,
        session_id: impl Into<String>,
    ) -> Self {
        self.set_session_async(store, session_id).await;
        self
    }

    /// Attaches or replaces the persistent [`SessionStore`] and active session identifier.
    ///
    /// Acquires a liveness lease for the new session before releasing any previous lease.
    pub fn set_session(&mut self, store: Arc<Mutex<SessionStore>>, session_id: impl Into<String>) {
        self.bind_session(Some(store), session_id.into());
    }

    /// Attaches or replaces the persistent [`SessionStore`] and active session identifier without
    /// blocking an async worker thread while acquiring the liveness lease.
    pub async fn set_session_async(
        &mut self,
        store: Arc<Mutex<SessionStore>>,
        session_id: impl Into<String>,
    ) {
        let id = session_id.into();
        let new_lease = acquire_agent_lease(&store, &id).await;
        self.apply_session_binding(Some(store), id, new_lease);
    }

    fn bind_session(&mut self, store: Option<Arc<Mutex<SessionStore>>>, id: String) {
        let new_lease = store
            .as_ref()
            .and_then(|store| acquire_agent_lease_sync(store, &id));
        self.apply_session_binding(store, id, new_lease);
    }

    fn apply_session_binding(
        &mut self,
        store: Option<Arc<Mutex<SessionStore>>>,
        id: String,
        new_lease: Option<Arc<SessionLease>>,
    ) {
        let session_changed = self.runtime.session_id().as_deref() != Some(id.as_str());
        self.runtime.telemetry_session_id = None;
        self.runtime.tool_ctx.session_id = Some(id.clone());
        if let Some(shared) = &self.runtime.shared_session_id {
            *write_unpoisoned(shared) = Some(id.clone());
        }
        self.runtime.session = store.map(|store| (store, id));
        self.runtime.late_session = None;
        self.runtime.session_lease = new_lease;
        if session_changed {
            self.reset_session_state();
        } else {
            self.reset_context_fill();
        }
    }

    /// Detaches any persistent [`SessionStore`] binding and releases its liveness lease.
    pub fn clear_session(&mut self) {
        self.runtime.telemetry_session_id = None;
        self.runtime.tool_ctx.session_id = None;
        if let Some(shared) = &self.runtime.shared_session_id {
            *write_unpoisoned(shared) = None;
        }
        self.runtime.session = None;
        self.runtime.late_session = None;
        self.runtime.session_lease = None;
        self.reset_session_state();
    }

    /// Returns the active [`AgentConfig`] for this agent.
    ///
    /// [`AgentConfig::session_mode`] records the initial or last explicitly set posture. Call
    /// [`Agent::session_mode`] for the live mode after in-turn transitions such as
    /// `exit_plan_mode`.
    pub const fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Replaces the preloaded context tags seeded from startup prompt sections.
    pub fn set_preloaded_context_tags(&mut self, tags: Vec<String>) {
        self.config.preloaded_context_tags = tags;
    }

    /// Returns the working directory bound to this agent's tool context.
    pub fn workdir(&self) -> &std::path::Path {
        &self.runtime.tool_ctx.cwd
    }

    /// Returns the [`ToolRegistry`] attached to this agent.
    pub const fn tools(&self) -> &Arc<ToolRegistry> {
        &self.runtime.tools
    }

    /// Returns the [`HookRunner`] attached to this agent.
    pub const fn hooks(&self) -> &HookRunner {
        &self.runtime.hooks
    }

    /// Returns the attached [`SessionStore`] and active session identifier, if any.
    pub fn session(&self) -> Option<(&Arc<Mutex<SessionStore>>, &str)> {
        self.runtime
            .session
            .as_ref()
            .map(|(store, id)| (store, id.as_str()))
    }

    pub(crate) fn enable_late_session_binding(&mut self) {
        _ = self
            .runtime
            .late_session
            .get_or_insert_with(|| Arc::new(OnceLock::new()));
    }

    pub(crate) fn session_binder(&mut self) -> SessionBinder {
        let late_session = self
            .runtime
            .late_session
            .get_or_insert_with(|| Arc::new(OnceLock::new()));
        SessionBinder {
            late_session: Arc::clone(late_session),
        }
    }

    pub(crate) fn wire_model(&self) -> &str {
        &self.config.model
    }

    pub(crate) const fn tool_ctx(&self) -> &ToolContext {
        &self.runtime.tool_ctx
    }

    /// Returns the active [`Wire`] attached to this agent.
    pub const fn wire(&self) -> &Arc<dyn Wire> {
        &self.runtime.wire
    }

    /// Returns whether the workspace bound to this agent is trusted, if known.
    pub const fn trusted(&self) -> Option<bool> {
        self.runtime.tool_ctx.trusted
    }

    /// Returns the [`PluginManager`] attached to this agent, if any.
    pub fn plugins(&self) -> Option<&Arc<PluginManager>> {
        self.runtime.plugins.as_ref()
    }

    pub(crate) const fn without_steering_persistence(mut self) -> Self {
        self.runtime.persist_steering_messages = false;
        self
    }

    /// Attaches a parent session to receive rolled-up turn cost deltas for subagent runs.
    #[must_use]
    pub(crate) fn with_parent_cost_session(
        mut self,
        store: Arc<Mutex<SessionStore>>,
        session_id: impl Into<String>,
    ) -> Self {
        self.runtime.parent_cost_session = Some((store, session_id.into()));
        self
    }

    pub(crate) fn with_telemetry_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.runtime.telemetry_session_id = Some(session_id.into());
        self
    }

    #[cfg(test)]
    pub(crate) fn with_tool_output_spill_root(mut self, dir: std::path::PathBuf) -> Self {
        self.runtime.tool_output_spill_root = Some(dir);
        self
    }

    /// Returns the active [`AttachmentResolver`] attached to this agent, if any.
    pub fn attachment_resolver(&self) -> Option<&Arc<AttachmentResolver>> {
        self.runtime.attachment_resolver.as_ref()
    }

    pub(crate) fn permission_handler(&self) -> Option<&Arc<dyn PermissionHandler>> {
        self.runtime.permission_handler.as_ref()
    }

    /// Returns the active [`SessionMode`] for this agent.
    #[must_use]
    pub fn session_mode(&self) -> SessionMode {
        *read_unpoisoned(&self.runtime.session_mode)
    }

    /// Updates the active [`SessionMode`] from direct human input.
    pub fn set_session_mode(&mut self, mode: SessionMode) {
        self.config.session_mode = mode;
        *write_unpoisoned(&self.runtime.session_mode) = mode;
    }

    /// Returns a shared read / write handle tracking the live [`SessionMode`] for host callbacks.
    #[must_use]
    pub fn session_mode_handle(&self) -> Arc<RwLock<SessionMode>> {
        Arc::clone(&self.runtime.session_mode)
    }

    /// Returns the active parallel tool concurrency limit (`None` means unlimited).
    #[must_use]
    pub fn max_parallel_tool_calls(&self) -> Option<usize> {
        decode_concurrency(self.runtime.max_parallel_tool_calls.load(Ordering::Acquire))
    }

    /// Updates the active parallel tool concurrency limit (`None` means unlimited).
    ///
    /// Takes effect on the next parallel tool wave, including waves within an in-flight run.
    pub fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        let normalized = limit.map(|n| n.max(1));
        self.config.max_parallel_tool_calls = normalized;
        self.runtime
            .max_parallel_tool_calls
            .store(encode_concurrency(normalized), Ordering::Release);
    }

    /// Creates a shared atomic handle (`0` = unlimited, `>= 1` = cap) initialized from `limit`,
    /// normalizing `Some(0)` to `Some(1)`.
    #[must_use]
    pub fn new_max_parallel_tool_calls_handle(limit: Option<usize>) -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(encode_concurrency(limit)))
    }

    /// Returns a shared atomic handle (`0` = unlimited, `>= 1` = cap) tracking live parallel tool
    /// concurrency for spawned subagents.
    #[must_use]
    pub fn max_parallel_tool_calls_handle(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.runtime.max_parallel_tool_calls)
    }

    /// Returns the currently active tool specifications and total registered tool count.
    #[must_use]
    pub fn active_tool_specs(&self) -> (Vec<ToolSpec>, u64) {
        let tools = self.runtime.build_active_tool_specs(self.session_mode());
        (tools.specs, tools.registered)
    }

    /// Replaces the [`ToolRegistry`] attached to this agent.
    pub fn set_tools(&mut self, tools: Arc<ToolRegistry>) {
        lock_unpoisoned(&self.runtime.active_deferred_tools).retain_registered(&tools);
        self.runtime.tools = tools;
    }

    /// Replaces the [`HookRunner`] attached to this agent.
    pub fn set_hooks(&mut self, hooks: HookRunner) {
        self.runtime.hooks = hooks;
    }

    /// Replaces the optional [`PluginManager`] attached to this agent.
    pub fn set_plugins(&mut self, plugins: Option<Arc<PluginManager>>) {
        if let Some(resolver) = &self.runtime.attachment_resolver {
            self.runtime.attachment_resolver =
                Some(Arc::new(resolver.with_optional_plugins(plugins.clone())));
        }
        self.runtime.plugins = plugins;
    }

    /// Replaces the optional [`AttachmentResolver`] attached to this agent.
    pub fn set_attachment_resolver(&mut self, resolver: Option<Arc<AttachmentResolver>>) {
        if let Some(ref resolver) = resolver {
            self.runtime.attachments_config = Some(resolver.config().clone());
        }
        self.runtime.attachment_resolver = resolver;
    }

    /// Replaces the active wire and model parameters from a resolved target, refreshing or
    /// clearing any attached [`AttachmentResolver`] to match `target.catalog_model` and refreshing
    /// the system prompt when the wire model identifier changes.
    pub fn apply_model_target(&mut self, target: &ResolvedModelTarget) {
        let resolver = self.runtime.attachments_config.as_ref().and_then(|config| {
            let plugins = self.runtime.plugins.clone().or_else(|| {
                self.runtime
                    .attachment_resolver
                    .as_ref()
                    .and_then(|resolver| resolver.plugins().cloned())
            });
            AttachmentResolver::from_optional_model(config.clone(), target.catalog_model.clone())
                .map(|resolver| Arc::new(resolver.with_optional_plugins(plugins)))
        });
        self.apply_model_target_with_resolver(target, resolver);
    }

    pub(crate) fn apply_model_target_with_resolver(
        &mut self,
        target: &ResolvedModelTarget,
        resolver: Option<Arc<AttachmentResolver>>,
    ) {
        let model_changed = self.config.model != target.model;
        self.runtime.wire = Arc::clone(&target.wire);
        self.config.model.clone_from(&target.model);
        self.config.provider.clone_from(&target.provider);
        self.config.pricing = target.pricing;
        self.config.context_window = target.context_window;
        self.config.max_output_tokens = target.max_output_tokens;
        self.config.reasoning_effort = target.reasoning_effort;
        self.config.server_tools.clone_from(&target.server_tools);
        self.config.extra_body.clone_from(&target.extra_body);
        self.runtime.attachment_resolver = resolver;
        if model_changed {
            self.refresh_system_prompt();
        }
    }

    /// Updates the active reasoning effort level used on subsequent turns.
    pub const fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.config.reasoning_effort = effort;
    }

    /// Updates the active agent profile name reported in telemetry hooks.
    pub fn set_agent_profile(&mut self, profile: Option<String>) {
        self.config.agent_profile = profile;
    }

    /// Replaces the pinned context identifiers forwarded to `prompt/sections` and compaction hooks.
    pub fn set_pinned_context(&mut self, pinned_context: Vec<String>) {
        self.config.pinned_context = pinned_context;
    }

    /// Updates the optional maximum turn cap for subsequent runs.
    pub const fn set_max_turns(&mut self, max_turns: Option<usize>) {
        self.config.max_turns = max_turns;
    }

    /// Replaces the system prompt, optional token breakdown, and [`SystemPromptRefresher`]
    /// invoked on compaction and wire-model changes.
    pub fn set_system_prompt(
        &mut self,
        system: Option<String>,
        system_breakdown: Option<PromptTokenBreakdown>,
        system_refresher: Option<SystemPromptRefresher>,
    ) {
        self.config.system = system;
        self.config.system_breakdown = system_breakdown;
        self.runtime.system_refresher = system_refresher;
    }

    /// Updates the active session identifier on the tool context and, when attached, the
    /// [`SessionStore`] binding and its liveness lease.
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        let store = self
            .runtime
            .session
            .as_ref()
            .map(|(store, _)| Arc::clone(store));
        self.bind_session(store, session_id.into());
    }

    /// Resets context fill and the high-water circuit breaker for future runs.
    /// Runs already in progress keep their own state so late usage cannot undo the reset.
    pub fn reset_context_fill(&mut self) {
        self.runtime.auto_compaction_state = Arc::default();
    }

    /// Starts a fresh prompt cache and context budget without changing the session binding or mode.
    pub fn reset_session_state(&mut self) {
        self.runtime.auto_compaction_state = Arc::default();
        self.runtime.active_deferred_tools = Arc::default();
        self.runtime.session_start_state = Arc::default();
        self.runtime.ephemeral_cache_key = generate_session_id();
    }

    /// Fires configured [`HookEvent::SessionEnd`](crate::hooks::HookEvent::SessionEnd) hooks with
    /// [`SESSION_END_REASON_CLOSE`] to signal explicit session closure.
    pub async fn run_session_close_hooks(&self) {
        run_session_end_for_runtime(&self.runtime, Some(SESSION_END_REASON_CLOSE)).await;
    }

    /// Marks this agent as closing so an in-flight aborted run tags its
    /// [`HookEvent::SessionEnd`](crate::hooks::HookEvent::SessionEnd) hook with
    /// [`SESSION_END_REASON_CLOSE`].
    pub fn mark_closing(&self) {
        self.runtime.closing.store(true, Ordering::Release);
    }

    /// Returns the number of times [`HookEvent::SessionEnd`](crate::hooks::HookEvent::SessionEnd)
    /// hooks have been invoked with [`SESSION_END_REASON_CLOSE`] for this agent instance.
    pub fn session_close_hook_count(&self) -> u64 {
        self.runtime.session_close_count.load(Ordering::Acquire)
    }

    /// Starts the multi-turn agent loop with `messages` and `options`, returning a stream of
    /// [`AgentEvent`]s.
    pub fn run(&self, messages: Vec<Message>, options: RunOptions) -> AgentEventStream {
        let RunOptions {
            mut steering,
            cancel: external_cancel,
            detach,
            prompt_origin,
            cancelled_messages,
        } = options;
        if let (Some(receiver), Some(parent)) = (steering.as_mut(), external_cancel.as_ref()) {
            receiver.attach_parent_cancel(parent.clone());
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = RunContext {
            runtime: self.runtime.clone(),
            tx,
        };
        let mut config = self.config.clone();
        config.session_mode = self.session_mode();

        let latest_user_prompt = if prompt_origin == SteeringOrigin::User {
            messages.iter().rev().find_map(extract_user_prompt)
        } else {
            None
        };

        tokio::spawn(
            LoopState {
                ctx,
                config,
                messages,
                persisted_prefix_len: 0,
                steering,
                external_cancel,
                detach,
                prompt_origin,
                latest_user_prompt,
                cancelled_messages,
                turns: 0,
                stop_block_count: 0,
                consecutive_pause_turns: 0,
                active_context_tags: HashSet::new(),
                session_start_context: None,
            }
            .run(),
        );

        Box::pin(ReceiverStream(rx))
    }
}

pub(super) struct RunContext {
    pub(super) runtime: AgentRuntime,
    pub(super) tx: mpsc::UnboundedSender<AgentEvent>,
}

impl RunContext {
    pub(super) fn session_id(&self) -> Option<String> {
        self.runtime.session_id()
    }

    pub(super) fn session_mode(&self) -> SessionMode {
        *read_unpoisoned(&self.runtime.session_mode)
    }

    pub(super) fn set_session_mode(&self, mode: SessionMode) {
        *write_unpoisoned(&self.runtime.session_mode) = mode;
    }

    pub(super) fn max_parallel_tool_calls(&self) -> Option<usize> {
        decode_concurrency(self.runtime.max_parallel_tool_calls.load(Ordering::Acquire))
    }
}

fn encode_concurrency(limit: Option<usize>) -> usize {
    limit.map_or(0, |n| n.max(1))
}

const fn decode_concurrency(raw: usize) -> Option<usize> {
    if raw > 0 { Some(raw) } else { None }
}

struct ReceiverStream(mpsc::UnboundedReceiver<AgentEvent>);

impl Stream for ReceiverStream {
    type Item = AgentEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

enum StepOutcome {
    Continue,
    Finished,
    Aborted,
}

struct LoopState {
    ctx: RunContext,
    config: AgentConfig,
    messages: Vec<Message>,
    persisted_prefix_len: usize,
    steering: Option<SteeringReceiver>,
    external_cancel: Option<CancellationToken>,
    detach: Option<DetachHandle>,
    prompt_origin: SteeringOrigin,
    latest_user_prompt: Option<String>,
    cancelled_messages: Option<Arc<Mutex<Option<Vec<Message>>>>>,
    turns: usize,
    stop_block_count: usize,
    consecutive_pause_turns: usize,
    active_context_tags: HashSet<String>,
    session_start_context: Option<String>,
}

impl LoopState {
    async fn run(mut self) {
        if is_cancelled(self.external_cancel.as_ref()) {
            if let Some(sink) = &self.cancelled_messages {
                *lock_unpoisoned(sink) = Some(std::mem::take(&mut self.messages));
            }
            return;
        }

        if let Some((store, session_id)) = self.ctx.runtime.bound_session() {
            let message_count = self.messages.len();
            self.persisted_prefix_len = with_session_store(&store, move |guard| {
                guard
                    .load_active_messages(&session_id)
                    .ok()
                    .map_or(0, |active| active.len().min(message_count))
            })
            .await;
        }

        self.sync_system_and_context_tags(false);
        let start = run_session_start_hooks(
            &self.ctx,
            &mut self.messages,
            &mut self.active_context_tags,
            self.prompt_origin,
            self.external_cancel.as_ref(),
        )
        .await;
        if !start.proceed {
            if is_cancelled(self.external_cancel.as_ref())
                && let Some(sink) = &self.cancelled_messages
            {
                *lock_unpoisoned(sink) = Some(std::mem::take(&mut self.messages));
            }
            return;
        }
        self.session_start_context = start.session_start_context;
        self.sync_system_and_context_tags(true);
        discard_stale_unlinked_snapshots(&self.ctx).await;

        while self.has_remaining_turns() {
            match self.step_turn().await {
                StepOutcome::Continue => {}
                StepOutcome::Finished => return,
                StepOutcome::Aborted => {
                    strip_unfinished_server_tool_uses(&mut self.messages);
                    if let Some(sink) = &self.cancelled_messages {
                        *lock_unpoisoned(sink) = Some(std::mem::take(&mut self.messages));
                    }
                    run_session_end_hook(&self.ctx).await;
                    return;
                }
            }
        }

        strip_unfinished_server_tool_uses(&mut self.messages);
        _ = run_stop_hook(&self.ctx, &self.messages, self.stop_block_count).await;
        run_session_end_hook(&self.ctx).await;
        _ = self.ctx.tx.send(AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: self.turns,
            messages: self.messages,
        });
    }

    fn sync_system_and_context_tags(&mut self, apply_system_additions: bool) {
        if apply_system_additions && let Some(session_ctx) = self.session_start_context.as_deref() {
            append_system_context(&mut self.config.system, session_ctx);
        }
        self.active_context_tags = self
            .config
            .preloaded_context_tags
            .iter()
            .cloned()
            .chain(collect_active_context_tags(&self.messages))
            .collect();
    }

    fn has_remaining_turns(&self) -> bool {
        self.config.max_turns.is_none_or(|limit| self.turns < limit)
    }

    async fn step_turn(&mut self) -> StepOutcome {
        if is_cancelled(self.external_cancel.as_ref()) {
            return StepOutcome::Aborted;
        }

        let mut cancel = self
            .steering
            .as_ref()
            .map(SteeringReceiver::active_token)
            .or_else(|| self.external_cancel.clone());

        self.maybe_auto_compact(cancel.as_ref()).await;

        if is_cancelled(self.external_cancel.as_ref()) {
            return StepOutcome::Aborted;
        }

        if is_cancelled(cancel.as_ref()) {
            if self.inject_steering().await.is_err() {
                return StepOutcome::Aborted;
            }
            cancel = self
                .steering
                .as_ref()
                .map(SteeringReceiver::active_token)
                .or_else(|| self.external_cancel.clone());
        }

        self.turns += 1;

        let Some(wire_messages) = resolve_wire_messages(&self.ctx, &self.messages).await else {
            return StepOutcome::Aborted;
        };

        let mode = self.ctx.session_mode();
        let tools = self.ctx.runtime.build_active_tool_specs(mode);
        let req = build_turn_request(
            &self.config,
            mode,
            self.ctx.runtime.is_root_agent(),
            wire_messages,
            tools,
            self.ctx.runtime.prompt_cache_key(),
        );

        let turn = match run_turn(&*self.ctx.runtime.wire, req, &self.ctx.tx, cancel.as_ref()).await
        {
            TurnResult::Completed(turn) => turn,

            TurnResult::Failed {
                duration_ms,
                ttft_ms,
            } => {
                self.emit_turn_end(None, duration_ms, ttft_ms, true).await;
                return StepOutcome::Aborted;
            }

            TurnResult::Closed => return StepOutcome::Aborted,
        };

        if is_cancelled(self.external_cancel.as_ref()) {
            return StepOutcome::Aborted;
        }

        if let Some(usage) = turn.usage {
            let context_fill = usage.context_fill();
            let threshold = self
                .config
                .context_window
                .map(|window| self.config.compaction.effective_threshold(window));
            let tripped_threshold = {
                let mut state = lock_unpoisoned(&self.ctx.runtime.auto_compaction_state);
                state.last_context_fill = context_fill;
                threshold
                    .filter(|&threshold| state.guard.observe_turn_usage(context_fill, threshold))
            };
            if let Some(threshold) = tripped_threshold {
                _ = self.ctx.tx.send(AgentEvent::CompactionWarning(format!(
                    "Post-compaction context usage ({context_fill} tokens) remains at or above \
                     the threshold ({threshold} tokens), likely due to fixed prompt or tool \
                     overhead or a low threshold. Automatic compaction is paused until usage \
                     drops below the threshold or you run /compact."
                )));
            }
        }

        if !turn.assistant_blocks.is_empty() {
            self.messages
                .push(Message::new(Role::Assistant, turn.assistant_blocks));
        }

        self.emit_turn_end(turn.usage, turn.duration_ms, turn.ttft_ms, false)
            .await;

        if is_cancelled(self.external_cancel.as_ref()) {
            if !turn.tool_calls.is_empty() {
                let call_ids: Vec<String> =
                    turn.tool_calls.into_iter().map(|(id, _, _)| id).collect();
                self.append_cancelled_tool_results(&call_ids, Vec::new(), Vec::new());
            }
            return StepOutcome::Aborted;
        }

        if turn.tool_calls.is_empty() {
            return self.finish_no_tools(turn.stop_reason).await;
        }

        self.execute_turn_tools(turn.tool_calls, cancel.as_ref())
            .await
    }

    async fn emit_turn_end(
        &self,
        usage: Option<Usage>,
        duration_ms: u64,
        ttft_ms: Option<u64>,
        is_error: bool,
    ) {
        if let Some(cost_micros) = usage
            .as_ref()
            .and_then(|u| self.config.pricing?.estimate_cost_micros(u))
        {
            self.persist_turn_cost_micros(cost_micros).await;
        }
        let hook_usage = usage.map(|usage| build_hook_usage(usage, self.config.pricing));
        run_turn_end_hook(
            &self.ctx,
            TurnEndTelemetry {
                turn: self.turns,
                model: &self.config.model,
                provider: self.config.provider.as_deref(),
                usage: hook_usage,
                duration_ms,
                ttft_ms,
                is_error,
                agent_profile: self.config.agent_profile.as_deref(),
            },
        )
        .await;
    }

    async fn persist_turn_cost_micros(&self, cost_micros: i64) {
        let bound = self.ctx.runtime.bound_session();
        if let Some((store, session_id)) = &bound {
            persist_session_cost(store, session_id, cost_micros).await;
        }
        if let Some((store, parent_id)) = &self.ctx.runtime.parent_cost_session
            && bound.as_ref().is_none_or(|(_, id)| id != parent_id)
        {
            persist_session_cost(store, parent_id, cost_micros).await;
        }
    }

    async fn finish_no_tools(&mut self, stop_reason: StopReason) -> StepOutcome {
        if self.has_remaining_turns() {
            match self.inject_steering().await {
                Ok(injected) if injected > 0 => {
                    self.consecutive_pause_turns = 0;
                    return StepOutcome::Continue;
                }
                Ok(_) => {}
                Err(()) => return StepOutcome::Aborted,
            }
        }

        if stop_reason == StopReason::PauseTurn {
            if self.consecutive_pause_turns < DEFAULT_MAX_PAUSE_TURNS && self.has_remaining_turns()
            {
                self.consecutive_pause_turns += 1;
                return StepOutcome::Continue;
            }
            tracing::warn!(
                consecutive_pause_turns = self.consecutive_pause_turns,
                max_pause_turns = DEFAULT_MAX_PAUSE_TURNS,
                turns = self.turns,
                max_turns = self.config.max_turns,
                "pause_turn continuation limit reached, stopping turn"
            );
        } else {
            self.consecutive_pause_turns = 0;
        }

        strip_unfinished_server_tool_uses(&mut self.messages);

        if let HookOutcome::Block { reason } =
            run_stop_hook(&self.ctx, &self.messages, self.stop_block_count).await
        {
            if self.stop_block_count < self.config.max_stop_blocks && self.has_remaining_turns() {
                self.stop_block_count += 1;
                self.messages
                    .push(Message::user(format!("Stop blocked by hook: {reason}")));
                return StepOutcome::Continue;
            }
            tracing::warn!(
                stop_block_count = self.stop_block_count,
                max_stop_blocks = self.config.max_stop_blocks,
                turns = self.turns,
                max_turns = self.config.max_turns,
                reason = %reason,
                "Stop hook blocked completion after reaching limit, allowing stop"
            );
        }

        run_session_end_hook(&self.ctx).await;
        _ = self.ctx.tx.send(AgentEvent::Done {
            reason: AgentStopReason::Completed(stop_reason),
            turns: self.turns,
            messages: std::mem::take(&mut self.messages),
        });
        StepOutcome::Finished
    }

    async fn execute_turn_tools(
        &mut self,
        tool_calls: Vec<(String, String, Value)>,
        cancel: Option<&CancellationToken>,
    ) -> StepOutcome {
        self.consecutive_pause_turns = 0;
        let call_ids: Vec<String> = tool_calls.iter().map(|(id, _, _)| id.clone()).collect();
        let last_assistant_message = last_role_text(&self.messages, Role::Assistant);
        let ToolBatchResult {
            tool_results,
            batch_context_tags,
            closed,
        } = execute_tools(
            &self.ctx,
            ToolBatchParams {
                active_context_tags: &mut self.active_context_tags,
                tool_calls,
                last_assistant_message: last_assistant_message.as_deref(),
                user_prompt: self.latest_user_prompt.as_deref(),
                model: Some(self.config.model.as_str()),
                provider: self.config.provider.as_deref(),
                cancel,
                detach: self.detach.as_ref(),
            },
        )
        .await;

        if closed || is_cancelled(self.external_cancel.as_ref()) {
            self.append_cancelled_tool_results(&call_ids, tool_results, batch_context_tags);
            return StepOutcome::Aborted;
        }

        self.messages
            .push(Message::new(Role::User, tool_results).with_context_tags(batch_context_tags));

        if self.has_remaining_turns() && self.inject_steering().await.is_err() {
            return StepOutcome::Aborted;
        }

        StepOutcome::Continue
    }

    fn append_cancelled_tool_results(
        &mut self,
        tool_call_ids: &[String],
        tool_results: Vec<ContentBlock>,
        batch_context_tags: Vec<String>,
    ) {
        let mut by_call_id: HashMap<String, ContentBlock> = tool_results
            .into_iter()
            .filter_map(|block| match &block {
                ContentBlock::ToolResult { call_id, .. } => Some((call_id.clone(), block)),
                _ => None,
            })
            .collect();
        let ordered: Vec<ContentBlock> = tool_call_ids
            .iter()
            .map(|call_id| {
                by_call_id
                    .remove(call_id)
                    .unwrap_or_else(|| ContentBlock::ToolResult {
                        call_id: call_id.clone(),
                        content: crate::CANCELLED_BY_USER_MESSAGE.to_owned(),
                        is_error: true,
                    })
            })
            .collect();
        if !ordered.is_empty() {
            self.messages
                .push(Message::new(Role::User, ordered).with_context_tags(batch_context_tags));
        }
    }
}

async fn resolve_wire_messages(ctx: &RunContext, messages: &[Message]) -> Option<Vec<Message>> {
    let result = match &ctx.runtime.attachment_resolver {
        Some(resolver) => resolver.resolve_messages(messages).await,
        None => decode_text_attachments_in_messages(messages),
    };
    match result {
        Ok(wire_messages) => Some(wire_messages),
        Err(err) => {
            _ = ctx.tx.send(AgentEvent::Error(err.to_string()));
            None
        }
    }
}

fn build_turn_request(
    config: &AgentConfig,
    session_mode: SessionMode,
    is_root_agent: bool,
    messages: Vec<Message>,
    tools: ActiveToolSpecs,
    prompt_cache_key: String,
) -> Request {
    let mut system = config.system.clone();
    if let Some(catalog) = tools.catalog.as_deref() {
        append_system_context(&mut system, catalog);
    }
    if session_mode == SessionMode::Plan {
        let guidance = if is_root_agent {
            PLAN_MODE_GUIDANCE
        } else {
            PLAN_MODE_SUBAGENT_GUIDANCE
        };
        append_system_context(&mut system, guidance);
    }
    Request {
        model: config.model.clone(),
        system,
        messages,
        tools: tools.specs,
        server_tools: config.server_tools.clone(),
        extra_body: config.extra_body.clone(),
        max_output_tokens: config.max_output_tokens,
        reasoning_effort: config.reasoning_effort,
        prompt_cache_key: Some(prompt_cache_key),
    }
}

pub(crate) const MAX_PERMISSION_USER_PROMPT_BYTES: usize = 2 * 1024;
const USER_PROMPT_TRUNCATED_SUFFIX: &str = " [truncated]";

async fn discard_stale_unlinked_snapshots(ctx: &RunContext) {
    let Some((store, session_id)) = ctx.runtime.bound_session() else {
        return;
    };
    let id = session_id.clone();
    if let Err(err) = with_session_store(&store, move |guard| {
        guard.discard_unlinked_file_snapshots(&id)
    })
    .await
    {
        tracing::warn!(
            session_id = %session_id,
            error = %err,
            "failed to discard stale unlinked file snapshots"
        );
    }
}

pub(super) fn extract_user_prompt(msg: &Message) -> Option<String> {
    if !crate::session::is_user_turn(msg)
        || matches!(
            msg.display_metadata(),
            Some(MessageDisplay::BackgroundNotifications { .. })
        )
    {
        return None;
    }
    let text = message_text(msg)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(cap_user_prompt(trimmed))
}

fn cap_user_prompt(text: &str) -> String {
    if text.len() <= MAX_PERMISSION_USER_PROMPT_BYTES {
        return text.to_owned();
    }
    let budget =
        MAX_PERMISSION_USER_PROMPT_BYTES.saturating_sub(USER_PROMPT_TRUNCATED_SUFFIX.len());
    let cut = text.floor_char_boundary(budget);
    let prefix = text[..cut].trim_end();
    format!("{prefix}{USER_PROMPT_TRUNCATED_SUFFIX}")
}

async fn persist_session_cost(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
    cost_micros: i64,
) {
    let id = session_id.to_owned();
    match with_session_store(store, move |guard| {
        guard.add_session_cost_micros(&id, cost_micros)
    })
    .await
    {
        Ok(()) | Err(SessionError::NotFound { .. }) => {}
        Err(err) => {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to persist turn cost delta"
            );
        }
    }
}

fn is_cancelled(token: Option<&CancellationToken>) -> bool {
    token.is_some_and(CancellationToken::is_cancelled)
}

fn build_hook_usage(usage: Usage, pricing: Option<ModelPricing>) -> HookUsage {
    let cost_usd = pricing.and_then(|rates| rates.estimate_cost_usd(&usage));
    HookUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        cost_usd,
    }
}

pub(crate) fn append_system_context(system: &mut Option<String>, ctx: &str) {
    match system {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(ctx);
        }

        _ => *system = Some(ctx.to_owned()),
    }
}

pub(crate) async fn acquire_agent_lease(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> Option<Arc<SessionLease>> {
    let id = session_id.to_owned();
    let result = with_session_store(store, move |guard| guard.acquire_lease(&id)).await;
    log_agent_lease_result(session_id, result)
}

fn acquire_agent_lease_sync(
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> Option<Arc<SessionLease>> {
    log_agent_lease_result(session_id, lock_unpoisoned(store).acquire_lease(session_id))
}

fn log_agent_lease_result(
    session_id: &str,
    result: Result<Option<SessionLease>, SessionError>,
) -> Option<Arc<SessionLease>> {
    match result {
        Ok(lease) => lease.map(Arc::new),
        Err(err) => {
            tracing::warn!(
                session_id = %session_id,
                error = %err,
                "failed to acquire session lease"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests;
