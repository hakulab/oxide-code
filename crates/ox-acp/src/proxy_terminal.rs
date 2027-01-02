//! ACP client-proxied terminal tools (`bash`, `bash_output`, `bash_stop`) backed by
//! `terminal/create`, `terminal/wait_for_exit`, `terminal/output`, `terminal/kill`, and
//! `terminal/release`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ox_core::agent::CancellationToken;
use ox_core::message::ToolSpec;
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput};
use ox_protocol::display::{ToolDisplay, sanitize_single_line};
use ox_sys::sync::lock_unpoisoned;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::DropGuard;

use crate::attach_display;
use crate::capability_router::CapabilityRouter;
use crate::client_rpc::{ClientRpcError, ClientRpcHandle, DEFAULT_CLIENT_RPC_TIMEOUT};
use crate::event_bus::ClientId;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_WAIT_SECS: u64 = 60;
const MAX_OUTPUT_BYTES: usize = 32 * 1024;
const CLEANUP_RPC_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalExitStatus {
    exit_code: Option<i64>,
    signal: Option<String>,
}

impl TerminalExitStatus {
    fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let exit_code = obj.get("exitCode").and_then(Value::as_i64);
        let signal = obj.get("signal").and_then(Value::as_str).map(str::to_owned);
        if exit_code.is_none() && signal.is_none() {
            return None;
        }
        Some(Self { exit_code, signal })
    }

    const fn is_success(&self) -> bool {
        matches!(self.exit_code, Some(0)) && self.signal.is_none()
    }

    fn summary(&self) -> String {
        match (self.exit_code, &self.signal) {
            (Some(code), _) => format!("exit code {code}"),
            (None, Some(sig)) => format!("signal {sig}"),
            (None, None) => "exited".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct ProxiedTerminalEntry {
    owner_client: ClientId,
    client_terminal_id: String,
    description: Option<String>,
    finished: Option<TerminalExitStatus>,
}

struct TrackedTerminal {
    entry: ProxiedTerminalEntry,
    timeout_guard: Option<DropGuard>,
}

enum ResolvedTerminalTarget {
    Owned {
        entry: ProxiedTerminalEntry,
        rpc: ClientRpcHandle,
    },
    Fallback(Arc<dyn Tool>),
}

/// Per-session registry of ACP client terminals created by `bash`, enabling `bash_output`,
/// `bash_stop`, per-client invalidation on disconnect, and deterministic `terminal/release`
/// teardown on session close.
pub(crate) struct ProxiedTerminalRegistry {
    router: Arc<CapabilityRouter>,
    next_task_id: AtomicU64,
    terminals: Mutex<HashMap<String, TrackedTerminal>>,
    invalidated_ids: Mutex<HashSet<String>>,
}

impl ProxiedTerminalRegistry {
    /// Creates a new empty registry backed by `router`.
    pub(crate) fn new(router: Arc<CapabilityRouter>) -> Self {
        Self {
            router,
            next_task_id: AtomicU64::new(1),
            terminals: Mutex::new(HashMap::new()),
            invalidated_ids: Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn router(&self) -> &Arc<CapabilityRouter> {
        &self.router
    }

    fn insert(
        &self,
        owner_client: ClientId,
        client_terminal_id: String,
        description: Option<String>,
    ) -> String {
        let seq = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("acp-term-{seq}");
        lock_unpoisoned(&self.invalidated_ids).remove(&task_id);
        lock_unpoisoned(&self.terminals).insert(
            task_id.clone(),
            TrackedTerminal {
                entry: ProxiedTerminalEntry {
                    owner_client,
                    client_terminal_id,
                    description,
                    finished: None,
                },
                timeout_guard: None,
            },
        );
        task_id
    }

    fn get(&self, task_id: &str) -> Option<ProxiedTerminalEntry> {
        lock_unpoisoned(&self.terminals)
            .get(task_id)
            .map(|tracked| tracked.entry.clone())
    }

    fn is_invalidated(&self, task_id: &str) -> bool {
        lock_unpoisoned(&self.invalidated_ids).contains(task_id)
    }

    fn resolve_owned_or_fallback(
        &self,
        task_id: &str,
        fallback_tool_name: &str,
    ) -> Result<ResolvedTerminalTarget, ToolError> {
        let Some(entry) = self.get(task_id) else {
            if self.is_invalidated(task_id) {
                return Err(ToolError::PreconditionFailed(format!(
                    "background terminal `{task_id}` is no longer available: owning client disconnected"
                )));
            }
            if let Some(fallback) = self.router.fallback_tool(fallback_tool_name) {
                return Ok(ResolvedTerminalTarget::Fallback(fallback));
            }
            return Err(ToolError::PreconditionFailed(format!(
                "unknown background task: {task_id}"
            )));
        };

        let Some(rpc) = self.router.rpc_for_client(entry.owner_client) else {
            return Err(ToolError::PreconditionFailed(format!(
                "background terminal `{task_id}` is no longer available: owning client disconnected"
            )));
        };

        Ok(ResolvedTerminalTarget::Owned { entry, rpc })
    }

    fn mark_finished(&self, task_id: &str, status: TerminalExitStatus) {
        if let Some(tracked) = lock_unpoisoned(&self.terminals).get_mut(task_id) {
            tracked.entry.finished = Some(status);
            tracked.timeout_guard = None;
        }
    }

    fn cancel_timeout(&self, task_id: &str) {
        if let Some(tracked) = lock_unpoisoned(&self.terminals).get_mut(task_id) {
            tracked.timeout_guard = None;
        }
    }

    fn schedule_background_timeout(self: &Arc<Self>, task_id: String, timeout: Duration) {
        let cancel = CancellationToken::new();
        {
            let mut terminals = lock_unpoisoned(&self.terminals);
            let Some(tracked) = terminals.get_mut(&task_id) else {
                return;
            };
            tracked.timeout_guard = Some(cancel.clone().drop_guard());
        }
        let weak_registry = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(timeout) => {}
            }
            let Some(registry) = weak_registry.upgrade() else {
                return;
            };
            let target = {
                let mut terminals = lock_unpoisoned(&registry.terminals);
                if cancel.is_cancelled() {
                    return;
                }
                let Some(tracked) = terminals.get_mut(&task_id) else {
                    return;
                };
                tracked.timeout_guard = None;
                tracked.entry.finished.is_none().then(|| {
                    (
                        tracked.entry.owner_client,
                        tracked.entry.client_terminal_id.clone(),
                    )
                })
            };
            let Some((owner_client, client_terminal_id)) = target else {
                return;
            };
            if let Some(rpc) = registry.router.rpc_for_client(owner_client) {
                registry.kill_best_effort(&rpc, &client_terminal_id).await;
            }
        });
    }

    fn remove(&self, task_id: &str) -> Option<ProxiedTerminalEntry> {
        lock_unpoisoned(&self.terminals)
            .remove(task_id)
            .map(|tracked| tracked.entry)
    }

    /// Invalidates all client-owned terminals belonging to `client_id` when that client
    /// disconnects, preventing stale terminal IDs from hanging or routing to another client.
    pub(crate) fn invalidate_client(&self, client_id: ClientId) {
        let mut terminals = lock_unpoisoned(&self.terminals);
        let removed: Vec<String> = terminals
            .iter()
            .filter(|(_, tracked)| tracked.entry.owner_client == client_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &removed {
            terminals.remove(id);
        }
        drop(terminals);
        if !removed.is_empty() {
            lock_unpoisoned(&self.invalidated_ids).extend(removed);
        }
    }

    async fn kill_best_effort(&self, rpc: &ClientRpcHandle, client_terminal_id: &str) {
        _ = rpc
            .call(
                "terminal/kill",
                json!({
                    "sessionId": rpc.session_id(),
                    "terminalId": client_terminal_id,
                }),
                &CancellationToken::new(),
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;
    }

    async fn release_best_effort(&self, rpc: &ClientRpcHandle, client_terminal_id: &str) {
        _ = rpc
            .call(
                "terminal/release",
                json!({
                    "sessionId": rpc.session_id(),
                    "terminalId": client_terminal_id,
                }),
                &CancellationToken::new(),
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;
    }

    async fn kill_and_release(
        &self,
        rpc: &ClientRpcHandle,
        task_id: &str,
        client_terminal_id: &str,
    ) {
        self.remove(task_id);
        self.kill_best_effort(rpc, client_terminal_id).await;
        self.release_best_effort(rpc, client_terminal_id).await;
    }

    async fn release_tracked(
        &self,
        rpc: &ClientRpcHandle,
        task_id: &str,
        client_terminal_id: &str,
    ) {
        self.remove(task_id);
        self.release_best_effort(rpc, client_terminal_id).await;
    }

    /// Best-effort kills any still-running tracked terminals and releases all of them on their
    /// owning ACP clients.
    pub(crate) async fn release_all(&self) {
        let entries: Vec<ProxiedTerminalEntry> = {
            let mut guard = lock_unpoisoned(&self.terminals);
            guard.drain().map(|(_, tracked)| tracked.entry).collect()
        };
        for entry in entries {
            let Some(rpc) = self.router.rpc_for_client(entry.owner_client) else {
                continue;
            };
            if entry.finished.is_none() {
                self.kill_best_effort(&rpc, &entry.client_terminal_id).await;
            }
            self.release_best_effort(&rpc, &entry.client_terminal_id)
                .await;
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_secs: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
    description: Option<String>,
}

/// Proxied `bash` tool forwarding shell commands to the ACP client's `terminal/*` methods.
pub(crate) struct AcpBashTool {
    registry: Arc<ProxiedTerminalRegistry>,
    default_timeout: Duration,
}

impl AcpBashTool {
    /// Creates a new proxied `bash` tool with the standard 120-second auto-background timeout.
    pub(crate) const fn new(registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self {
            registry,
            default_timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
        }
    }

    #[cfg(test)]
    const fn with_default_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }
}

#[async_trait]
impl Tool for AcpBashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".to_owned(),
            description: "Execute a shell command via `sh -c` in the workspace directory."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command string to execute."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional hard timeout in seconds. When omitted, foreground commands automatically move to a background task after 120 seconds (background commands are unbounded unless specified)."
                    },
                    "run_in_background": {
                        "type": "boolean",
                        "description": "When true, run the command asynchronously in the background and return immediately with a task_id."
                    },
                    "description": {
                        "type": "string",
                        "description": "Optional short description of the command shown in background task status."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: true,
            subagent_only: false,
            display_arg: Some("command".to_owned()),
        }
    }

    fn supports_background(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let Some((client_id, rpc)) = self.registry.router().rpc_for_terminal() else {
            return match self.registry.router().fallback_tool("bash") {
                Some(fallback) => fallback.execute(ctx, args).await,
                None => Err(ToolError::PreconditionFailed(
                    "no attached client advertises terminal capability".to_owned(),
                )),
            };
        };

        let args: BashArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        if args.timeout_secs == Some(0) {
            return Err(ToolError::InvalidArgs(
                "timeout_secs must be greater than 0".to_owned(),
            ));
        }

        if ctx.cancel.is_cancelled() {
            return Ok(format_cancelled_terminal(&args.command));
        }

        let create_params = json!({
            "sessionId": rpc.session_id(),
            "command": "sh",
            "args": ["-c", args.command],
            "cwd": ctx.cwd.display().to_string(),
            "outputByteLimit": MAX_OUTPUT_BYTES,
        });
        let created = rpc
            .call(
                "terminal/create",
                create_params,
                &ctx.cancel,
                Some(DEFAULT_CLIENT_RPC_TIMEOUT),
            )
            .await
            .map_err(map_terminal_rpc_error)?;

        let Some(client_terminal_id) = created
            .get("terminalId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Err(ToolError::PreconditionFailed(
                "client terminal/create response missing non-empty `terminalId`".to_owned(),
            ));
        };

        let task_id = self.registry.insert(
            client_id,
            client_terminal_id.clone(),
            args.description.clone(),
        );

        if args.run_in_background {
            if let Some(timeout_secs) = args.timeout_secs {
                self.registry.schedule_background_timeout(
                    task_id.clone(),
                    Duration::from_secs(timeout_secs),
                );
            }
            return Ok(format_background_started(
                &task_id,
                &args.command,
                "Started background command.",
            ));
        }

        self.await_foreground(ctx, &rpc, &task_id, &client_terminal_id, &args)
            .await
    }
}

enum WaitOutcome {
    Exited(Result<Value, ClientRpcError>),
    Detached,
}

impl AcpBashTool {
    async fn await_foreground(
        &self,
        ctx: &ToolContext,
        rpc: &ClientRpcHandle,
        task_id: &str,
        client_terminal_id: &str,
        args: &BashArgs,
    ) -> Result<ToolOutput, ToolError> {
        let wait_params = json!({
            "sessionId": rpc.session_id(),
            "terminalId": client_terminal_id,
        });
        let timeout_duration = args
            .timeout_secs
            .map_or(self.default_timeout, Duration::from_secs);
        let started = tokio::time::Instant::now();
        let wait_cancel = ctx.cancel.child_token();
        let wait_fut = rpc.call(
            "terminal/wait_for_exit",
            wait_params,
            &wait_cancel,
            Some(timeout_duration),
        );
        tokio::pin!(wait_fut);

        let outcome = tokio::select! {
            biased;
            () = ctx.detach.cancelled() => {
                wait_cancel.cancel();
                _ = wait_fut.await;
                WaitOutcome::Detached
            }
            res = &mut wait_fut => WaitOutcome::Exited(res),
        };

        match outcome {
            WaitOutcome::Detached => {
                if let Some(timeout_secs) = args.timeout_secs {
                    let remaining =
                        Duration::from_secs(timeout_secs).saturating_sub(started.elapsed());
                    self.registry
                        .schedule_background_timeout(task_id.to_owned(), remaining);
                }
                Ok(format_background_started(
                    task_id,
                    &args.command,
                    "Command moved to background.",
                ))
            }

            WaitOutcome::Exited(Err(ClientRpcError::Cancelled)) => {
                self.registry
                    .kill_and_release(rpc, task_id, client_terminal_id)
                    .await;
                Ok(format_cancelled_terminal(&args.command))
            }

            WaitOutcome::Exited(Err(ClientRpcError::Timeout(_))) => {
                if let Some(explicit_secs) = args.timeout_secs {
                    self.registry
                        .kill_and_release(rpc, task_id, client_terminal_id)
                        .await;
                    Err(ToolError::Timeout(explicit_secs))
                } else {
                    let secs = timeout_duration.as_secs().max(1);
                    Ok(format_background_started(
                        task_id,
                        &args.command,
                        &format!("Command still running after {secs}s; moved to background."),
                    ))
                }
            }

            WaitOutcome::Exited(Err(err)) => {
                self.registry
                    .kill_and_release(rpc, task_id, client_terminal_id)
                    .await;
                Err(map_terminal_rpc_error(err))
            }

            WaitOutcome::Exited(Ok(wait_val)) => {
                let wait_status = TerminalExitStatus::from_value(&wait_val);
                let output_val = rpc
                    .call(
                        "terminal/output",
                        json!({
                            "sessionId": rpc.session_id(),
                            "terminalId": client_terminal_id,
                        }),
                        &CancellationToken::new(),
                        Some(DEFAULT_CLIENT_RPC_TIMEOUT),
                    )
                    .await;
                self.registry
                    .release_tracked(rpc, task_id, client_terminal_id)
                    .await;

                let output_val = output_val.map_err(map_terminal_rpc_error)?;
                Ok(format_completed_terminal(
                    &args.command,
                    &output_val,
                    wait_status,
                ))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashOutputArgs {
    task_id: String,
    tail_lines: Option<usize>,
    wait_secs: Option<u64>,
}

/// Proxied `bash_output` tool reading buffered output from an ACP background terminal.
pub(crate) struct AcpBashOutputTool {
    registry: Arc<ProxiedTerminalRegistry>,
}

impl AcpBashOutputTool {
    /// Creates a new proxied `bash_output` tool.
    pub(crate) const fn new(registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for AcpBashOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".to_owned(),
            description:
                "Read buffered tail output, status, and exit code for a background bash task."
                    .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Background task ID returned by `bash` with `run_in_background: true`."
                    },
                    "tail_lines": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of trailing lines to return."
                    },
                    "wait_secs": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_WAIT_SECS,
                        "description": "Optional seconds to wait for the task to finish before reading (defaults to 0, non-blocking)."
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: true,
            parallel_safe: true,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("task_id".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, raw_args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashOutputArgs = serde_json::from_value(raw_args.clone())
            .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let task_id = args.task_id.trim();
        if task_id.is_empty() {
            return Err(ToolError::InvalidArgs(
                "task_id must not be empty".to_owned(),
            ));
        }
        if args.tail_lines == Some(0) {
            return Err(ToolError::InvalidArgs("tail_lines must be >= 1".to_owned()));
        }
        if let Some(wait_secs) = args.wait_secs
            && wait_secs > MAX_WAIT_SECS
        {
            return Err(ToolError::InvalidArgs(format!(
                "wait_secs must be <= {MAX_WAIT_SECS}"
            )));
        }

        let (entry, rpc) = match self
            .registry
            .resolve_owned_or_fallback(task_id, "bash_output")?
        {
            ResolvedTerminalTarget::Owned { entry, rpc } => (entry, rpc),
            ResolvedTerminalTarget::Fallback(fallback) => {
                return fallback.execute(ctx, raw_args).await;
            }
        };
        let mut waited_status = None;
        if let Some(wait_secs) = args.wait_secs
            && wait_secs > 0
            && entry.finished.is_none()
        {
            let wait_res = rpc
                .call(
                    "terminal/wait_for_exit",
                    json!({
                        "sessionId": rpc.session_id(),
                        "terminalId": entry.client_terminal_id,
                    }),
                    &ctx.cancel,
                    Some(Duration::from_secs(wait_secs)),
                )
                .await;
            if let Ok(val) = wait_res
                && let Some(status) = TerminalExitStatus::from_value(&val)
            {
                self.registry.mark_finished(task_id, status.clone());
                waited_status = Some(status);
            }
        }

        let output_val = rpc
            .call(
                "terminal/output",
                json!({
                    "sessionId": rpc.session_id(),
                    "terminalId": entry.client_terminal_id,
                }),
                &ctx.cancel,
                Some(DEFAULT_CLIENT_RPC_TIMEOUT),
            )
            .await
            .map_err(map_terminal_rpc_error)?;

        let status = output_val
            .get("exitStatus")
            .and_then(TerminalExitStatus::from_value)
            .or(waited_status)
            .or(entry.finished);
        if let Some(ref st) = status {
            self.registry.mark_finished(task_id, st.clone());
        }

        Ok(format_bash_output_response(
            task_id,
            entry.description.as_deref(),
            status.as_ref(),
            &output_val,
            args.tail_lines,
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashStopArgs {
    task_id: String,
}

/// Proxied `bash_stop` tool terminating and releasing an ACP background terminal.
pub(crate) struct AcpBashStopTool {
    registry: Arc<ProxiedTerminalRegistry>,
}

impl AcpBashStopTool {
    /// Creates a new proxied `bash_stop` tool.
    pub(crate) const fn new(registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for AcpBashStopTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_stop".to_owned(),
            description: "Stop a running background bash task and terminate its process group."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Background task ID to stop."
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }),
            deferred: true,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("task_id".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, raw_args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashStopArgs = serde_json::from_value(raw_args.clone())
            .map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let task_id = args.task_id.trim();
        if task_id.is_empty() {
            return Err(ToolError::InvalidArgs(
                "task_id must not be empty".to_owned(),
            ));
        }

        let (entry, rpc) = match self
            .registry
            .resolve_owned_or_fallback(task_id, "bash_stop")?
        {
            ResolvedTerminalTarget::Owned { entry, rpc } => (entry, rpc),
            ResolvedTerminalTarget::Fallback(fallback) => {
                return fallback.execute(ctx, raw_args).await;
            }
        };
        self.registry.cancel_timeout(task_id);
        let mut kill_err = None;
        if entry.finished.is_none() {
            match rpc
                .call(
                    "terminal/kill",
                    json!({
                        "sessionId": rpc.session_id(),
                        "terminalId": entry.client_terminal_id,
                    }),
                    &ctx.cancel,
                    Some(DEFAULT_CLIENT_RPC_TIMEOUT),
                )
                .await
            {
                Ok(_) => {}
                Err(ClientRpcError::Cancelled) => {
                    return Err(map_terminal_rpc_error(ClientRpcError::Cancelled));
                }
                Err(err) => {
                    kill_err = Some(err);
                }
            }
        }

        self.registry
            .release_tracked(&rpc, task_id, &entry.client_terminal_id)
            .await;
        if let Some(err) = kill_err {
            return Err(map_terminal_rpc_error(err));
        }

        let display = ToolDisplay::default()
            .with_summary(task_id.to_owned())
            .with_preview("stopped");
        Ok(attach_display(
            ToolOutput::ok(format!("Stopped background task `{task_id}`.")),
            &display,
        ))
    }
}

fn format_cancelled_terminal(command: &str) -> ToolOutput {
    let mut display = ToolDisplay::default().with_preview("cancelled");
    if let Some(summary) = sanitize_single_line(command) {
        display = display.with_summary(summary);
    }
    attach_display(ToolOutput::error("[cancelled]"), &display)
}

fn format_background_started(terminal_id: &str, command: &str, headline: &str) -> ToolOutput {
    let text = format!(
        "{headline}\ntask_id: {terminal_id}\nUse `bash_output` with this task_id to check output or `bash_stop` to stop it."
    );
    let mut display = ToolDisplay::default().with_preview(format!("background ({terminal_id})"));
    if let Some(summary) = sanitize_single_line(command) {
        display = display.with_summary(summary);
    }
    attach_display(ToolOutput::ok(text), &display)
}

fn format_completed_terminal(
    command: &str,
    output_val: &Value,
    wait_status: Option<TerminalExitStatus>,
) -> ToolOutput {
    let status = output_val
        .get("exitStatus")
        .and_then(TerminalExitStatus::from_value)
        .or(wait_status);
    let raw_output = output_val
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let truncated = output_val
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut content = raw_output.to_owned();
    if truncated {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str("[output truncated]");
    }
    let is_error = status.as_ref().is_some_and(|st| !st.is_success());
    if is_error && let Some(st) = &status {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        let summary = st.summary();
        _ = write!(content, "[{summary}]");
    }

    let mut display = ToolDisplay::default();
    if let Some(summary) = sanitize_single_line(command) {
        display = display.with_summary(summary);
    }
    if let Some(st) = &status {
        display = display.with_preview(st.summary());
    }
    let out = if is_error {
        ToolOutput::error(content)
    } else {
        ToolOutput::ok(content)
    };
    attach_display(out, &display)
}

fn format_bash_output_response(
    task_id: &str,
    description: Option<&str>,
    status: Option<&TerminalExitStatus>,
    output_val: &Value,
    tail_lines: Option<usize>,
) -> ToolOutput {
    let raw_output = output_val
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let truncated = output_val
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sliced = slice_tail_lines(raw_output, tail_lines);

    let mut text = String::new();
    _ = writeln!(text, "task_id: {task_id}");
    if let Some(desc) = description {
        _ = writeln!(text, "description: {desc}");
    }
    match status {
        Some(st) => {
            let summary = st.summary();
            _ = writeln!(text, "status: finished ({summary})");
        }
        None => _ = writeln!(text, "status: running"),
    }
    if !sliced.is_empty() {
        _ = writeln!(text, "output:\n{sliced}");
    }
    if truncated {
        _ = writeln!(text, "[output truncated]");
    }
    let preview = status.map_or_else(|| "running".to_owned(), TerminalExitStatus::summary);
    let display = ToolDisplay::default()
        .with_summary(task_id.to_owned())
        .with_preview(preview);
    attach_display(ToolOutput::ok(text.trim_end().to_owned()), &display)
}

fn slice_tail_lines(text: &str, tail_lines: Option<usize>) -> String {
    let Some(limit) = tail_lines else {
        return text.to_owned();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
}

fn map_terminal_rpc_error(err: ClientRpcError) -> ToolError {
    match err {
        ClientRpcError::Rpc(rpc) => ToolError::PreconditionFailed(rpc.message),
        ClientRpcError::Timeout(dur) => ToolError::Timeout(dur.as_secs().max(1)),
        ClientRpcError::Cancelled | ClientRpcError::Closed => {
            ToolError::PreconditionFailed(err.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ox_core::agent::CancellationToken;
    use ox_core::message::ToolSpec;
    use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput};
    use ox_jsonrpc::{Response as RpcResponse, RpcError};
    use serde_json::{Value, json};

    use super::{
        AcpBashOutputTool, AcpBashStopTool, AcpBashTool, ProxiedTerminalRegistry,
        TerminalExitStatus, format_completed_terminal,
    };
    use crate::ACP_CANCEL_REQUEST_METHOD;
    use crate::capability_router::{CapabilityRouter, DynamicToolsMask};
    use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
    use crate::server::protocol::AcpClientCapabilities;
    use crate::writer::OutboundWriter;

    fn test_terminal_registry(
        session_id: &str,
        rpc: ClientRpcHandle,
    ) -> Arc<ProxiedTerminalRegistry> {
        let router = Arc::new(CapabilityRouter::new(session_id.to_owned(), true));
        router.attach_client(
            1,
            AcpClientCapabilities {
                terminal: true,
                ..AcpClientCapabilities::default()
            },
            rpc,
        );
        Arc::new(ProxiedTerminalRegistry::new(router))
    }

    #[test]
    fn format_completed_terminal_handles_nonzero_exit_signal_and_truncation() {
        let nonzero = format_completed_terminal(
            "false",
            &json!({ "output": "boom", "truncated": true, "exitStatus": { "exitCode": 2 } }),
            None,
        );
        assert!(nonzero.is_error);
        assert_eq!(nonzero.content, "boom\n[output truncated]\n[exit code 2]");

        let signaled = format_completed_terminal(
            "kill -9 $$",
            &json!({ "output": "", "truncated": false }),
            Some(TerminalExitStatus {
                exit_code: None,
                signal: Some("SIGKILL".to_owned()),
            }),
        );
        assert!(signaled.is_error);
        assert_eq!(signaled.content, "[signal SIGKILL]");
    }

    #[tokio::test]
    async fn acp_bash_foreground_completes_and_releases_terminal() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc =
            ClientRpcHandle::new("session-term".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = test_terminal_registry("session-term", rpc);
        let bash = AcpBashTool::new(Arc::clone(&term_registry));
        let ctx = ToolContext::new("/workspace");

        let task =
            tokio::spawn(async move { bash.execute(&ctx, json!({ "command": "echo hi" })).await });

        let create =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("create")).expect("json");
        assert_eq!(create["method"], "terminal/create");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "term-1" }),
        )));

        let wait =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("wait")).expect("json");
        assert_eq!(wait["method"], "terminal/wait_for_exit");
        assert_eq!(wait["params"]["terminalId"], "term-1");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            wait["id"].clone(),
            json!({ "exitCode": 0 }),
        )));

        let output =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("output")).expect("json");
        assert_eq!(output["method"], "terminal/output");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            output["id"].clone(),
            json!({ "output": "hi\n", "truncated": false, "exitStatus": { "exitCode": 0 } }),
        )));

        let release =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("release")).expect("json");
        assert_eq!(release["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(release["id"].clone(), json!({}))));

        let result = task.await.expect("join").expect("bash ok");
        assert!(!result.is_error);
        assert_eq!(result.content, "hi\n");
    }

    #[tokio::test(start_paused = true)]
    async fn acp_bash_explicit_timeout_kills_and_releases() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc =
            ClientRpcHandle::new("session-term".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = test_terminal_registry("session-term", rpc);

        let bash_timeout = AcpBashTool::new(Arc::clone(&term_registry));
        let ctx_timeout = ToolContext::new("/workspace");
        let timeout_task = tokio::spawn(async move {
            bash_timeout
                .execute(
                    &ctx_timeout,
                    json!({ "command": "sleep 30", "timeout_secs": 3 }),
                )
                .await
        });
        let c1 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("c1")).expect("json");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            c1["id"].clone(),
            json!({ "terminalId": "term-timeout" }),
        )));
        let w1 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("w1")).expect("json");
        assert_eq!(w1["method"], "terminal/wait_for_exit");

        tokio::time::advance(Duration::from_secs(3)).await;
        let cancel_msg =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("cancel")).expect("json");
        assert_eq!(cancel_msg["method"], ACP_CANCEL_REQUEST_METHOD);
        let kill_msg =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("kill")).expect("json");
        assert_eq!(kill_msg["method"], "terminal/kill");
        assert!(rpc_registry.resolve(RpcResponse::ok(kill_msg["id"].clone(), json!({}))));
        let rel_msg =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("rel")).expect("json");
        assert_eq!(rel_msg["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(rel_msg["id"].clone(), json!({}))));
        assert!(matches!(
            timeout_task.await.expect("join"),
            Err(ToolError::Timeout(3))
        ));
    }

    #[tokio::test]
    async fn acp_bash_detach_vs_cancel_behave_distinctly() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc =
            ClientRpcHandle::new("session-term".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = test_terminal_registry("session-term", rpc);

        // ctx.detach promotes to background without killing, keeping the terminal tracked for
        // release_all.
        let detach_token = CancellationToken::new();
        let bash_detach = AcpBashTool::new(Arc::clone(&term_registry));
        let ctx_detach = ToolContext::new("/workspace").with_detach(detach_token.clone());
        let detach_task = tokio::spawn(async move {
            bash_detach
                .execute(&ctx_detach, json!({ "command": "sleep 60" }))
                .await
        });
        let c2 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("c2")).expect("json");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            c2["id"].clone(),
            json!({ "terminalId": "term-detach" }),
        )));
        let w2 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("w2")).expect("json");
        assert_eq!(w2["method"], "terminal/wait_for_exit");
        detach_token.cancel();
        let detach_cancel =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("dc")).expect("json");
        assert_eq!(detach_cancel["method"], ACP_CANCEL_REQUEST_METHOD);
        let detached = detach_task.await.expect("join").expect("detach ok");
        assert!(detached.content.contains("task_id: acp-term-1"));

        // release_all kills and releases the detached terminal.
        let release_all_task = tokio::spawn({
            let reg = Arc::clone(&term_registry);
            async move { reg.release_all().await }
        });
        let ra_kill =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("ra_kill")).expect("json");
        assert_eq!(ra_kill["method"], "terminal/kill");
        assert_eq!(ra_kill["params"]["terminalId"], "term-detach");
        assert!(rpc_registry.resolve(RpcResponse::ok(ra_kill["id"].clone(), json!({}))));
        let ra_rel =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("ra_rel")).expect("json");
        assert_eq!(ra_rel["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(ra_rel["id"].clone(), json!({}))));
        release_all_task.await.expect("join release_all");

        // ctx.cancel kills and releases the foreground terminal and returns [cancelled].
        let cancel_token = CancellationToken::new();
        let bash_cancel = AcpBashTool::new(Arc::clone(&term_registry));
        let ctx_cancel = ToolContext::new("/workspace").with_cancel(cancel_token.clone());
        let cancel_task = tokio::spawn(async move {
            bash_cancel
                .execute(&ctx_cancel, json!({ "command": "sleep 60" }))
                .await
        });
        let c3 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("c3")).expect("json");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            c3["id"].clone(),
            json!({ "terminalId": "term-cancel" }),
        )));
        let w3 = serde_json::from_str::<Value>(&out_rx.recv().await.expect("w3")).expect("json");
        assert_eq!(w3["method"], "terminal/wait_for_exit");
        cancel_token.cancel();
        let cancel_notice =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("cn")).expect("json");
        assert_eq!(cancel_notice["method"], ACP_CANCEL_REQUEST_METHOD);
        let c_kill =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("ck")).expect("json");
        assert_eq!(c_kill["method"], "terminal/kill");
        assert!(rpc_registry.resolve(RpcResponse::ok(c_kill["id"].clone(), json!({}))));
        let c_rel = serde_json::from_str::<Value>(&out_rx.recv().await.expect("cr")).expect("json");
        assert_eq!(c_rel["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(c_rel["id"].clone(), json!({}))));
        let cancelled_out = cancel_task.await.expect("join").expect("cancelled output");
        assert!(cancelled_out.is_error);
        assert_eq!(cancelled_out.content, "[cancelled]");
    }

    #[tokio::test(start_paused = true)]
    async fn acp_bash_background_auto_promotes_and_supports_output_and_stop_release_on_error() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-bg".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = test_terminal_registry("session-term", rpc);
        let bash = AcpBashTool::new(Arc::clone(&term_registry))
            .with_default_timeout(Duration::from_millis(25));
        let bash_output = AcpBashOutputTool::new(Arc::clone(&term_registry));
        let bash_stop = AcpBashStopTool::new(Arc::clone(&term_registry));
        let ctx = ToolContext::new("/workspace");

        let bg_task = tokio::spawn({
            let ctx = ctx.clone();
            async move { bash.execute(&ctx, json!({ "command": "sleep 10" })).await }
        });

        let create =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("create")).expect("json");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "term-bg" }),
        )));
        let wait =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("wait")).expect("json");
        assert_eq!(wait["method"], "terminal/wait_for_exit");
        tokio::time::advance(Duration::from_millis(25)).await;
        let cancel =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("cancel")).expect("json");
        assert_eq!(cancel["method"], ACP_CANCEL_REQUEST_METHOD);

        let promoted = bg_task.await.expect("join").expect("auto-background ok");
        assert!(!promoted.is_error);
        let promoted_task_id = promoted
            .content
            .lines()
            .find_map(|line| line.strip_prefix("task_id: "))
            .expect("promoted task_id")
            .to_owned();

        // bash_output with wait_secs uses waited_status even when terminal/output omits exitStatus.
        let out_task = tokio::spawn({
            let ctx = ctx.clone();
            let promoted_task_id = promoted_task_id.clone();
            async move {
                bash_output
                    .execute(
                        &ctx,
                        json!({ "task_id": promoted_task_id, "tail_lines": 1, "wait_secs": 2 }),
                    )
                    .await
            }
        });
        let out_wait =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("out_wait")).expect("json");
        assert_eq!(out_wait["method"], "terminal/wait_for_exit");
        assert_eq!(out_wait["params"]["terminalId"], "term-bg");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            out_wait["id"].clone(),
            json!({ "exitCode": 0 }),
        )));
        let out_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("out_req")).expect("json");
        assert_eq!(out_req["method"], "terminal/output");
        assert_eq!(out_req["params"]["terminalId"], "term-bg");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            out_req["id"].clone(),
            json!({ "output": "line1\nline2\n", "truncated": false }),
        )));
        let output_reply = out_task.await.expect("join").expect("output ok");
        assert!(
            output_reply
                .content
                .contains("status: finished (exit code 0)")
        );
        assert!(output_reply.content.contains("line2"));
        assert!(!output_reply.content.contains("line1"));

        // Register another running terminal and verify bash_stop still releases on kill RPC error.
        let err_task_id = term_registry.insert(1, "term-err".to_owned(), None);
        let stop_task = tokio::spawn({
            let err_task_id = err_task_id.clone();
            async move {
                bash_stop
                    .execute(&ctx, json!({ "task_id": err_task_id }))
                    .await
            }
        });
        let kill_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("kill")).expect("json");
        assert_eq!(kill_req["method"], "terminal/kill");
        assert_eq!(kill_req["params"]["terminalId"], "term-err");
        assert!(rpc_registry.resolve(RpcResponse::err(
            kill_req["id"].clone(),
            RpcError::internal_error("process already gone"),
        )));
        let rel_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("rel")).expect("json");
        assert_eq!(rel_req["method"], "terminal/release");
        assert_eq!(rel_req["params"]["terminalId"], "term-err");
        assert!(rpc_registry.resolve(RpcResponse::ok(rel_req["id"].clone(), json!({}))));

        let stop_err = stop_task
            .await
            .expect("join")
            .expect_err("kill error must propagate after release");
        assert!(
            matches!(stop_err, ToolError::PreconditionFailed(msg) if msg.contains("process already gone"))
        );
        assert!(term_registry.get(&err_task_id).is_none());
    }

    #[tokio::test]
    async fn client_disconnect_invalidates_owned_terminals_and_falls_back_for_future_bash() {
        struct FallbackBashTool;

        #[async_trait]
        impl Tool for FallbackBashTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "bash".to_owned(),
                    description: "workspace fallback bash".to_owned(),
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
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::ok("ran-via-workspace-fallback"))
            }
        }

        let (writer, _out_rx, _closed_rx) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("s-1".to_owned(), writer, rpc_registry);
        let router = Arc::new(CapabilityRouter::new("s-1".to_owned(), true));
        let (_tools, term_registry) = router.build_dynamic_tools(DynamicToolsMask::TERMINAL);
        let term_registry = term_registry.expect("terminal registry");
        router.set_fallback_tool("bash", Arc::new(FallbackBashTool));
        router.attach_client(
            42,
            AcpClientCapabilities {
                terminal: true,
                ..Default::default()
            },
            rpc,
        );

        let task_42 = term_registry.insert(42, "term-1".to_owned(), Some("bg".to_owned()));
        let task_99 = term_registry.insert(99, "term-1".to_owned(), None);
        assert_ne!(
            task_42, task_99,
            "identical client-local terminalIds from different clients must not collide"
        );
        assert!(term_registry.get(&task_42).is_some());

        // Detaching client 42 invalidates only client 42's terminals.
        router.detach_client(42);
        assert!(term_registry.get(&task_42).is_none());
        assert!(term_registry.get(&task_99).is_some());

        // `bash_output` and `bash_stop` fail cleanly for the invalidated terminal ID.
        let ctx = ToolContext::new(PathBuf::from("/tmp"));
        let bash_output = AcpBashOutputTool::new(Arc::clone(&term_registry));
        let bash_stop = AcpBashStopTool::new(Arc::clone(&term_registry));
        assert!(
            bash_output
                .execute(&ctx, json!({ "task_id": task_42 }))
                .await
                .is_err()
        );
        assert!(
            bash_stop
                .execute(&ctx, json!({ "task_id": task_42 }))
                .await
                .is_err()
        );

        // Subsequent `bash` calls transparently fall back to the workspace tool.
        let bash = AcpBashTool::new(Arc::clone(&term_registry));
        let out = bash
            .execute(&ctx, json!({ "command": "echo hi" }))
            .await
            .expect("fallback bash succeeds");
        assert_eq!(out.content, "ran-via-workspace-fallback");
    }

    #[tokio::test]
    async fn multi_client_colliding_terminal_ids_route_independently() {
        let router = Arc::new(CapabilityRouter::new("s-multi".to_owned(), true));
        let (_tools, term_registry) = router.build_dynamic_tools(DynamicToolsMask::TERMINAL);
        let term_registry = term_registry.expect("terminal registry");
        let bash = AcpBashTool::new(Arc::clone(&term_registry));
        let bash_stop = AcpBashStopTool::new(Arc::clone(&term_registry));
        let ctx = ToolContext::new(PathBuf::from("/workspace"));

        let term_caps = AcpClientCapabilities {
            terminal: true,
            ..Default::default()
        };

        // Client 1 spawns a background terminal returning client-local `terminalId: "1"`.
        let (w1, mut rx1, _c1) = OutboundWriter::channel();
        let first_rpc = Arc::new(PendingClientRpcRegistry::new());
        router.attach_client(
            1,
            term_caps,
            ClientRpcHandle::new("s-multi".to_owned(), w1, Arc::clone(&first_rpc)),
        );
        let t1 = tokio::spawn({
            let ctx = ctx.clone();
            let reg = Arc::clone(&term_registry);
            async move {
                AcpBashTool::new(reg)
                    .execute(
                        &ctx,
                        json!({ "command": "sleep 60", "run_in_background": true }),
                    )
                    .await
            }
        });
        let first_create =
            serde_json::from_str::<Value>(&rx1.recv().await.expect("c1 create")).expect("json");
        assert!(first_rpc.resolve(RpcResponse::ok(
            first_create["id"].clone(),
            json!({ "terminalId": "1" }),
        )));
        let out1 = t1.await.expect("join t1").expect("t1 ok");
        let task1 = out1
            .content
            .lines()
            .find_map(|line| line.strip_prefix("task_id: "))
            .expect("task1")
            .to_owned();

        // Client 2 attaches and spawns a background terminal ALSO returning `terminalId: "1"`.
        let (w2, mut rx2, _c2) = OutboundWriter::channel();
        let second_rpc = Arc::new(PendingClientRpcRegistry::new());
        router.attach_client(
            2,
            term_caps,
            ClientRpcHandle::new("s-multi".to_owned(), w2, Arc::clone(&second_rpc)),
        );
        let t2 = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                bash.execute(
                    &ctx,
                    json!({ "command": "sleep 60", "run_in_background": true }),
                )
                .await
            }
        });
        let second_create =
            serde_json::from_str::<Value>(&rx2.recv().await.expect("c2 create")).expect("json");
        assert!(second_rpc.resolve(RpcResponse::ok(
            second_create["id"].clone(),
            json!({ "terminalId": "1" }),
        )));
        let out2 = t2.await.expect("join t2").expect("t2 ok");
        let task2 = out2
            .content
            .lines()
            .find_map(|line| line.strip_prefix("task_id: "))
            .expect("task2")
            .to_owned();

        assert_ne!(task1, task2, "host-scoped task IDs must not collide");

        // Stopping `task1` must send `terminal/kill` + `terminal/release` for `"1"` ONLY to
        // Client 1, leaving Client 2's terminal untouched.
        let stop1 = tokio::spawn({
            let ctx = ctx.clone();
            let task1 = task1.clone();
            async move { bash_stop.execute(&ctx, json!({ "task_id": task1 })).await }
        });
        let first_kill =
            serde_json::from_str::<Value>(&rx1.recv().await.expect("c1 kill")).expect("json");
        assert_eq!(first_kill["method"], "terminal/kill");
        assert_eq!(first_kill["params"]["terminalId"], "1");
        assert!(rx2.try_recv().is_err(), "client 2 must not be killed");
        assert!(first_rpc.resolve(RpcResponse::ok(first_kill["id"].clone(), json!({}))));
        let first_release =
            serde_json::from_str::<Value>(&rx1.recv().await.expect("c1 rel")).expect("json");
        assert_eq!(first_release["method"], "terminal/release");
        assert_eq!(first_release["params"]["terminalId"], "1");
        assert!(first_rpc.resolve(RpcResponse::ok(first_release["id"].clone(), json!({}))));
        stop1.await.expect("join stop1").expect("stop1 ok");

        assert!(term_registry.get(&task1).is_none());
        assert!(term_registry.get(&task2).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn background_bash_enforces_timeout_secs() {
        let router = Arc::new(CapabilityRouter::new("s-bg-timeout".to_owned(), true));
        let (writer, mut rx, _closed) = OutboundWriter::channel();
        let pending = Arc::new(PendingClientRpcRegistry::new());
        router.attach_client(
            1,
            AcpClientCapabilities {
                terminal: true,
                ..Default::default()
            },
            ClientRpcHandle::new("s-bg-timeout".to_owned(), writer, Arc::clone(&pending)),
        );

        let term_registry = Arc::new(ProxiedTerminalRegistry::new(Arc::clone(&router)));
        let bash = Arc::new(AcpBashTool::new(Arc::clone(&term_registry)));
        let dir = tempfile::TempDir::new().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let handle = tokio::spawn({
            let bash = Arc::clone(&bash);
            let ctx = ctx.clone();
            async move {
                bash.execute(
                    &ctx,
                    json!({ "command": "sleep 60", "run_in_background": true, "timeout_secs": 2 }),
                )
                .await
            }
        });
        let create =
            serde_json::from_str::<Value>(&rx.recv().await.expect("create")).expect("json");
        assert!(pending.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "bg-1" }),
        )));
        _ = handle.await.expect("join").expect("ok");

        tokio::time::advance(Duration::from_secs(2)).await;
        let kill = serde_json::from_str::<Value>(&rx.recv().await.expect("kill")).expect("json");
        assert_eq!(kill["method"], "terminal/kill");
        assert_eq!(kill["params"]["terminalId"], "bg-1");
        assert!(pending.resolve(RpcResponse::ok(kill["id"].clone(), json!({}))));
    }

    #[tokio::test(start_paused = true)]
    async fn bash_stop_cancels_scheduled_background_timeout_before_kill_completes() {
        let router = Arc::new(CapabilityRouter::new("s-bg-stop".to_owned(), true));
        let (writer, mut rx, _closed) = OutboundWriter::channel();
        let pending = Arc::new(PendingClientRpcRegistry::new());
        router.attach_client(
            1,
            AcpClientCapabilities {
                terminal: true,
                ..Default::default()
            },
            ClientRpcHandle::new("s-bg-stop".to_owned(), writer, Arc::clone(&pending)),
        );

        let term_registry = Arc::new(ProxiedTerminalRegistry::new(Arc::clone(&router)));
        let bash = Arc::new(AcpBashTool::new(Arc::clone(&term_registry)));
        let bash_stop = Arc::new(AcpBashStopTool::new(Arc::clone(&term_registry)));
        let dir = tempfile::TempDir::new().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let handle = tokio::spawn({
            let bash = Arc::clone(&bash);
            let ctx = ctx.clone();
            async move {
                bash.execute(
                    &ctx,
                    json!({ "command": "sleep 60", "run_in_background": true, "timeout_secs": 5 }),
                )
                .await
            }
        });
        let create =
            serde_json::from_str::<Value>(&rx.recv().await.expect("create")).expect("json");
        assert!(pending.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "bg-2" }),
        )));
        let out = handle.await.expect("join").expect("ok");
        let task_id = out
            .content
            .lines()
            .find_map(|line| line.strip_prefix("task_id: "))
            .expect("task_id")
            .to_owned();

        let stop = tokio::spawn({
            let bash_stop = Arc::clone(&bash_stop);
            let ctx = ctx.clone();
            async move { bash_stop.execute(&ctx, json!({ "task_id": task_id })).await }
        });
        let stop_kill =
            serde_json::from_str::<Value>(&rx.recv().await.expect("stop kill")).expect("json");
        assert_eq!(stop_kill["method"], "terminal/kill");

        // Advance past the original timeout while `bash_stop`'s `terminal/kill` is still in flight.
        // The cancelled timer must not emit a duplicate `terminal/kill`.
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        assert!(
            rx.try_recv().is_err(),
            "in-flight bash_stop must not race a duplicate timeout kill"
        );

        assert!(pending.resolve(RpcResponse::ok(stop_kill["id"].clone(), json!({}))));
        let stop_release =
            serde_json::from_str::<Value>(&rx.recv().await.expect("stop release")).expect("json");
        assert_eq!(stop_release["method"], "terminal/release");
        assert!(pending.resolve(RpcResponse::ok(stop_release["id"].clone(), json!({}))));
        stop.await.expect("join stop").expect("stop ok");
    }
}
