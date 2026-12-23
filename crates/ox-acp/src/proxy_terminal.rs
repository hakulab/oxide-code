//! ACP client-proxied terminal tools (`bash`, `bash_output`, `bash_stop`) backed by
//! `terminal/create`, `terminal/wait_for_exit`, `terminal/output`, `terminal/kill`, and
//! `terminal/release`.

use std::collections::HashMap;
use std::fmt::Write as _;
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

use crate::client_rpc::{ClientRpcError, ClientRpcHandle, DEFAULT_CLIENT_RPC_TIMEOUT};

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
    description: Option<String>,
    finished: Option<TerminalExitStatus>,
}

/// Per-session registry of ACP client terminals created by `bash`, enabling `bash_output`,
/// `bash_stop`, and deterministic `terminal/release` teardown on session close.
pub(crate) struct ProxiedTerminalRegistry {
    rpc: ClientRpcHandle,
    terminals: Mutex<HashMap<String, ProxiedTerminalEntry>>,
}

impl ProxiedTerminalRegistry {
    /// Creates a new empty registry backed by `rpc`.
    pub(crate) fn new(rpc: ClientRpcHandle) -> Self {
        Self {
            rpc,
            terminals: Mutex::new(HashMap::new()),
        }
    }

    fn insert(&self, terminal_id: String, description: Option<String>) {
        lock_unpoisoned(&self.terminals).insert(
            terminal_id,
            ProxiedTerminalEntry {
                description,
                finished: None,
            },
        );
    }

    fn get(&self, terminal_id: &str) -> Option<ProxiedTerminalEntry> {
        lock_unpoisoned(&self.terminals).get(terminal_id).cloned()
    }

    fn mark_finished(&self, terminal_id: &str, status: TerminalExitStatus) {
        if let Some(entry) = lock_unpoisoned(&self.terminals).get_mut(terminal_id) {
            entry.finished = Some(status);
        }
    }

    fn remove(&self, terminal_id: &str) -> Option<ProxiedTerminalEntry> {
        lock_unpoisoned(&self.terminals).remove(terminal_id)
    }

    /// Best-effort kills any still-running tracked terminals and releases all of them on the
    /// ACP client.
    pub(crate) async fn release_all(&self) {
        let entries: Vec<(String, ProxiedTerminalEntry)> = {
            let mut guard = lock_unpoisoned(&self.terminals);
            guard.drain().collect()
        };
        let cancel = CancellationToken::new();
        for (terminal_id, entry) in entries {
            if entry.finished.is_none() {
                _ = self
                    .rpc
                    .call(
                        "terminal/kill",
                        json!({
                            "sessionId": self.rpc.session_id(),
                            "terminalId": terminal_id,
                        }),
                        &cancel,
                        Some(CLEANUP_RPC_TIMEOUT),
                    )
                    .await;
            }
            _ = self
                .rpc
                .call(
                    "terminal/release",
                    json!({
                        "sessionId": self.rpc.session_id(),
                        "terminalId": terminal_id,
                    }),
                    &cancel,
                    Some(CLEANUP_RPC_TIMEOUT),
                )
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
    rpc: ClientRpcHandle,
    registry: Arc<ProxiedTerminalRegistry>,
    default_timeout: Duration,
}

impl AcpBashTool {
    /// Creates a new proxied `bash` tool with the standard 120-second auto-background timeout.
    pub(crate) const fn new(rpc: ClientRpcHandle, registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self {
            rpc,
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
                        "description": "When true, run the command asynchronously in the background and return immediately with a task_id and output_path."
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
            backgroundable: true,
            subagent_only: false,
            display_arg: Some("command".to_owned()),
        }
    }

    fn supports_background(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        if args.timeout_secs == Some(0) {
            return Err(ToolError::InvalidArgs(
                "timeout_secs must be greater than 0".to_owned(),
            ));
        }

        if ctx.cancel.is_cancelled() {
            let mut display = ToolDisplay::default().with_preview("cancelled");
            if let Some(summary) = sanitize_single_line(&args.command) {
                display = display.with_summary(summary);
            }
            return Ok(attach_display(ToolOutput::error("[cancelled]"), &display));
        }

        let create_params = json!({
            "sessionId": self.rpc.session_id(),
            "command": "sh",
            "args": ["-c", args.command],
            "cwd": ctx.cwd.display().to_string(),
            "outputByteLimit": MAX_OUTPUT_BYTES,
        });
        let created = self
            .rpc
            .call(
                "terminal/create",
                create_params,
                &ctx.cancel,
                Some(DEFAULT_CLIENT_RPC_TIMEOUT),
            )
            .await
            .map_err(map_terminal_rpc_error)?;

        let Some(terminal_id) = created
            .get("terminalId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Err(ToolError::PreconditionFailed(
                "client terminal/create response missing non-empty `terminalId`".to_owned(),
            ));
        };

        self.registry
            .insert(terminal_id.clone(), args.description.clone());

        if args.run_in_background {
            return Ok(format_background_started(
                &terminal_id,
                &args.command,
                "Started background command.",
            ));
        }

        self.await_foreground(ctx, &terminal_id, &args).await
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
        terminal_id: &str,
        args: &BashArgs,
    ) -> Result<ToolOutput, ToolError> {
        let wait_params = json!({
            "sessionId": self.rpc.session_id(),
            "terminalId": terminal_id,
        });
        let timeout_duration = args
            .timeout_secs
            .map_or(self.default_timeout, Duration::from_secs);
        let wait_cancel = ctx.cancel.child_token();
        let wait_fut = self.rpc.call(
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
            WaitOutcome::Detached => Ok(format_background_started(
                terminal_id,
                &args.command,
                "Command moved to background.",
            )),

            WaitOutcome::Exited(Err(ClientRpcError::Cancelled)) => {
                self.kill_and_release(terminal_id).await;
                let mut display = ToolDisplay::default().with_preview("cancelled");
                if let Some(summary) = sanitize_single_line(&args.command) {
                    display = display.with_summary(summary);
                }
                Ok(attach_display(ToolOutput::error("[cancelled]"), &display))
            }

            WaitOutcome::Exited(Err(ClientRpcError::Timeout(_))) => {
                if let Some(explicit_secs) = args.timeout_secs {
                    self.kill_and_release(terminal_id).await;
                    Err(ToolError::Timeout(explicit_secs))
                } else {
                    let secs = timeout_duration.as_secs().max(1);
                    Ok(format_background_started(
                        terminal_id,
                        &args.command,
                        &format!("Command still running after {secs}s; moved to background."),
                    ))
                }
            }

            WaitOutcome::Exited(Err(err)) => {
                self.kill_and_release(terminal_id).await;
                Err(map_terminal_rpc_error(err))
            }

            WaitOutcome::Exited(Ok(wait_val)) => {
                let wait_status = TerminalExitStatus::from_value(&wait_val);
                let output_val = self
                    .rpc
                    .call(
                        "terminal/output",
                        json!({
                            "sessionId": self.rpc.session_id(),
                            "terminalId": terminal_id,
                        }),
                        &CancellationToken::new(),
                        Some(DEFAULT_CLIENT_RPC_TIMEOUT),
                    )
                    .await;
                self.release_only(terminal_id).await;

                let output_val = output_val.map_err(map_terminal_rpc_error)?;
                Ok(format_completed_terminal(
                    &args.command,
                    &output_val,
                    wait_status,
                ))
            }
        }
    }
    async fn kill_and_release(&self, terminal_id: &str) {
        self.registry.remove(terminal_id);
        let cancel = CancellationToken::new();
        _ = self
            .rpc
            .call(
                "terminal/kill",
                json!({
                    "sessionId": self.rpc.session_id(),
                    "terminalId": terminal_id,
                }),
                &cancel,
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;
        _ = self
            .rpc
            .call(
                "terminal/release",
                json!({
                    "sessionId": self.rpc.session_id(),
                    "terminalId": terminal_id,
                }),
                &cancel,
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;
    }

    async fn release_only(&self, terminal_id: &str) {
        self.registry.remove(terminal_id);
        _ = self
            .rpc
            .call(
                "terminal/release",
                json!({
                    "sessionId": self.rpc.session_id(),
                    "terminalId": terminal_id,
                }),
                &CancellationToken::new(),
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;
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
    rpc: ClientRpcHandle,
    registry: Arc<ProxiedTerminalRegistry>,
}

impl AcpBashOutputTool {
    /// Creates a new proxied `bash_output` tool.
    pub(crate) const fn new(rpc: ClientRpcHandle, registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self { rpc, registry }
    }
}

#[async_trait]
impl Tool for AcpBashOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".to_owned(),
            description: "Read buffered tail output, status, exit code, and output_path for a background bash task.".to_owned(),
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
                        "description": "Optional maximum number of trailing lines to return per stream."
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
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("task_id".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashOutputArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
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

        let Some(entry) = self.registry.get(task_id) else {
            return Err(ToolError::PreconditionFailed(format!(
                "unknown background task: {task_id}"
            )));
        };

        if let Some(wait_secs) = args.wait_secs
            && wait_secs > 0
            && entry.finished.is_none()
        {
            let wait_res = self
                .rpc
                .call(
                    "terminal/wait_for_exit",
                    json!({
                        "sessionId": self.rpc.session_id(),
                        "terminalId": task_id,
                    }),
                    &ctx.cancel,
                    Some(Duration::from_secs(wait_secs)),
                )
                .await;
            if let Ok(val) = wait_res
                && let Some(status) = TerminalExitStatus::from_value(&val)
            {
                self.registry.mark_finished(task_id, status);
            }
        }

        let output_val = self
            .rpc
            .call(
                "terminal/output",
                json!({
                    "sessionId": self.rpc.session_id(),
                    "terminalId": task_id,
                }),
                &ctx.cancel,
                Some(DEFAULT_CLIENT_RPC_TIMEOUT),
            )
            .await
            .map_err(map_terminal_rpc_error)?;

        let status = output_val
            .get("exitStatus")
            .and_then(TerminalExitStatus::from_value)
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
        Some(st) => _ = writeln!(text, "status: finished ({})", st.summary()),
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashStopArgs {
    task_id: String,
}

/// Proxied `bash_stop` tool terminating and releasing an ACP background terminal.
pub(crate) struct AcpBashStopTool {
    rpc: ClientRpcHandle,
    registry: Arc<ProxiedTerminalRegistry>,
}

impl AcpBashStopTool {
    /// Creates a new proxied `bash_stop` tool.
    pub(crate) const fn new(rpc: ClientRpcHandle, registry: Arc<ProxiedTerminalRegistry>) -> Self {
        Self { rpc, registry }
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
            backgroundable: false,
            subagent_only: false,
            display_arg: Some("task_id".to_owned()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashStopArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let task_id = args.task_id.trim();
        if task_id.is_empty() {
            return Err(ToolError::InvalidArgs(
                "task_id must not be empty".to_owned(),
            ));
        }

        let Some(entry) = self.registry.remove(task_id) else {
            return Err(ToolError::PreconditionFailed(format!(
                "unknown background task: {task_id}"
            )));
        };

        if entry.finished.is_none() {
            _ = self
                .rpc
                .call(
                    "terminal/kill",
                    json!({
                        "sessionId": self.rpc.session_id(),
                        "terminalId": task_id,
                    }),
                    &ctx.cancel,
                    Some(DEFAULT_CLIENT_RPC_TIMEOUT),
                )
                .await
                .map_err(map_terminal_rpc_error)?;
        }

        _ = self
            .rpc
            .call(
                "terminal/release",
                json!({
                    "sessionId": self.rpc.session_id(),
                    "terminalId": task_id,
                }),
                &CancellationToken::new(),
                Some(CLEANUP_RPC_TIMEOUT),
            )
            .await;

        let display = ToolDisplay::default()
            .with_summary(task_id.to_owned())
            .with_preview("stopped");
        Ok(attach_display(
            ToolOutput::ok(format!("Stopped background task `{task_id}`.")),
            &display,
        ))
    }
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
        _ = write!(content, "[{}]", st.summary());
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

fn slice_tail_lines(text: &str, tail_lines: Option<usize>) -> String {
    let Some(limit) = tail_lines else {
        return text.to_owned();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit);
    lines[start..].join("\n")
}

fn attach_display(output: ToolOutput, display: &ToolDisplay) -> ToolOutput {
    match serde_json::to_value(display) {
        Ok(value) => output.with_display(value),
        Err(_) => output,
    }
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
    use std::sync::Arc;
    use std::time::Duration;

    use ox_core::tools::{Tool as _, ToolContext};
    use ox_jsonrpc::Response as RpcResponse;
    use serde_json::{Value, json};

    use super::{AcpBashOutputTool, AcpBashStopTool, AcpBashTool, ProxiedTerminalRegistry};
    use crate::client_rpc::{ClientRpcHandle, PendingClientRpcRegistry};
    use crate::writer::OutboundWriter;

    #[tokio::test]
    async fn acp_bash_foreground_completes_and_releases_terminal() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc =
            ClientRpcHandle::new("session-term".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = Arc::new(ProxiedTerminalRegistry::new(rpc.clone()));
        let bash = AcpBashTool::new(rpc, Arc::clone(&term_registry));
        let ctx = ToolContext::new("/workspace");

        let task =
            tokio::spawn(async move { bash.execute(&ctx, json!({ "command": "echo hi" })).await });

        let create =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("create")).expect("json");
        assert_eq!(create["method"], "terminal/create");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "term-1" })
        )));

        let wait =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("wait")).expect("json");
        assert_eq!(wait["method"], "terminal/wait_for_exit");
        assert_eq!(wait["params"]["terminalId"], "term-1");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            wait["id"].clone(),
            json!({ "exitCode": 0 })
        )));

        let output =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("output")).expect("json");
        assert_eq!(output["method"], "terminal/output");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            output["id"].clone(),
            json!({ "output": "hi\n", "truncated": false, "exitStatus": { "exitCode": 0 } })
        )));

        let release =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("release")).expect("json");
        assert_eq!(release["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(release["id"].clone(), json!({}))));

        let result = task.await.expect("join").expect("bash ok");
        assert!(!result.is_error);
        assert_eq!(result.content, "hi\n");
    }

    #[tokio::test]
    async fn acp_bash_background_auto_promotes_and_supports_output_stop_and_release_all() {
        let (writer, mut out_rx, _closed) = OutboundWriter::channel();
        let rpc_registry = Arc::new(PendingClientRpcRegistry::new());
        let rpc = ClientRpcHandle::new("session-bg".to_owned(), writer, Arc::clone(&rpc_registry));
        let term_registry = Arc::new(ProxiedTerminalRegistry::new(rpc.clone()));
        let bash = AcpBashTool::new(rpc.clone(), Arc::clone(&term_registry))
            .with_default_timeout(Duration::from_millis(25));
        let bash_output = AcpBashOutputTool::new(rpc.clone(), Arc::clone(&term_registry));
        let bash_stop = AcpBashStopTool::new(rpc, Arc::clone(&term_registry));
        let ctx = ToolContext::new("/workspace");

        let bg_task = tokio::spawn({
            let ctx = ctx.clone();
            async move { bash.execute(&ctx, json!({ "command": "sleep 10" })).await }
        });

        let create =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("create")).expect("json");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            create["id"].clone(),
            json!({ "terminalId": "term-bg" })
        )));
        let _wait =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("wait")).expect("json");
        let _cancel =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("cancel")).expect("json");

        let promoted = bg_task.await.expect("join").expect("auto-background ok");
        assert!(!promoted.is_error);
        assert!(promoted.content.contains("term-bg"));

        let out_task = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                bash_output
                    .execute(&ctx, json!({ "task_id": "term-bg", "tail_lines": 1 }))
                    .await
            }
        });
        let out_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("out_req")).expect("json");
        assert_eq!(out_req["method"], "terminal/output");
        assert!(rpc_registry.resolve(RpcResponse::ok(
            out_req["id"].clone(),
            json!({ "output": "line1\nline2\n", "truncated": false })
        )));
        let output_reply = out_task.await.expect("join").expect("output ok");
        assert!(output_reply.content.contains("status: running"));
        assert!(output_reply.content.contains("line2"));
        assert!(!output_reply.content.contains("line1"));

        let stop_task = tokio::spawn(async move {
            bash_stop
                .execute(&ctx, json!({ "task_id": "term-bg" }))
                .await
        });
        let kill_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("kill")).expect("json");
        assert_eq!(kill_req["method"], "terminal/kill");
        assert!(rpc_registry.resolve(RpcResponse::ok(kill_req["id"].clone(), json!({}))));
        let rel_req =
            serde_json::from_str::<Value>(&out_rx.recv().await.expect("rel")).expect("json");
        assert_eq!(rel_req["method"], "terminal/release");
        assert!(rpc_registry.resolve(RpcResponse::ok(rel_req["id"].clone(), json!({}))));

        let stop_res = stop_task.await.expect("join").expect("stop ok");
        assert!(
            stop_res
                .content
                .contains("Stopped background task `term-bg`")
        );
    }
}
