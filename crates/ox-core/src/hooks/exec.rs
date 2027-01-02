//! Out-of-process command hook execution and output interpretation.

use std::process::{Output, Stdio};

use ox_sys::process::{ProcessGroupChild, ProcessOutput};
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{
    DEFAULT_HOOK_TIMEOUT_MS, HookConfig, HookError, HookInput, HookSpecificOutput,
    PermissionHookOutcome,
};
use crate::plugin::PluginHookResult;

const MAX_HOOK_OUTPUT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookStdoutEnvelope {
    system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
}

pub(super) enum ExecutedOutcome {
    Allow {
        system_message: Option<String>,
        updated_input: Option<Value>,
        context_tags: Vec<String>,
        preserved_context: Option<String>,
        preserved_context_tags: Vec<String>,
    },
    Block {
        reason: String,
    },
}

pub(super) struct ExecutedHook {
    pub(super) outcome: ExecutedOutcome,
    pub(super) permission: Option<PermissionHookOutcome>,
    pub(super) exit_code: Option<i32>,
}

pub(super) async fn execute_hook(
    hook: &HookConfig,
    input: &HookInput,
    cancel: Option<&CancellationToken>,
) -> Result<ExecutedHook, HookError> {
    let (program, args) = hook.command.split_first().ok_or(HookError::EmptyCommand)?;
    let payload = serde_json::to_vec(input)?;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(&input.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = ProcessGroupChild::spawn(&mut cmd).map_err(|source| HookError::Spawn {
        program: program.clone(),
        source,
    })?;

    let timeout_ms = hook.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS);
    let output = match child
        .wait_with_bounded_output(
            Some(&payload),
            Some(hook.timeout()),
            cancel,
            MAX_HOOK_OUTPUT_BYTES,
        )
        .await
        .map_err(|source| HookError::Io {
            program: program.clone(),
            source,
        })? {
        ProcessOutput::Completed(output) => output,
        ProcessOutput::TimedOut => {
            return Err(HookError::Timeout {
                program: program.clone(),
                timeout_ms,
            });
        }
        ProcessOutput::Cancelled => {
            return Err(HookError::Cancelled {
                program: program.clone(),
            });
        }
    };

    interpret_hook_output(program, &output)
}

fn interpret_hook_output(program: &str, output: &Output) -> Result<ExecutedHook, HookError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    match output.status.code() {
        Some(0) => Ok(parse_allow_stdout(&stdout)),

        Some(2) => {
            let reason =
                pick_message(&stderr, &stdout).unwrap_or_else(|| "blocked by hook".to_owned());
            Ok(ExecutedHook {
                outcome: ExecutedOutcome::Block { reason },
                permission: None,
                exit_code: Some(2),
            })
        }

        code => {
            let message = pick_message(&stderr, &stdout).unwrap_or_default();
            Err(HookError::ExitStatus {
                program: program.to_owned(),
                status: output.status.to_string(),
                exit_code: code,
                message,
            })
        }
    }
}

pub(super) fn executed_hook_from_plugin(result: PluginHookResult) -> ExecutedHook {
    if result.block {
        let reason = result
            .reason
            .filter(|r| !r.trim().is_empty())
            .unwrap_or_else(|| "blocked by hook".to_owned());
        return ExecutedHook {
            outcome: ExecutedOutcome::Block { reason },
            permission: None,
            exit_code: None,
        };
    }

    executed_hook_from_fields(result.system_message, result.hook_specific_output, None)
}

fn parse_allow_stdout(stdout: &str) -> ExecutedHook {
    let Ok(envelope) = serde_json::from_str::<HookStdoutEnvelope>(stdout.trim()) else {
        return ExecutedHook {
            outcome: ExecutedOutcome::Allow {
                system_message: None,
                updated_input: None,
                context_tags: Vec::new(),
                preserved_context: None,
                preserved_context_tags: Vec::new(),
            },
            permission: None,
            exit_code: Some(0),
        };
    };

    executed_hook_from_fields(
        envelope.system_message,
        envelope.hook_specific_output,
        Some(0),
    )
}

fn executed_hook_from_fields(
    envelope_system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
    exit_code: Option<i32>,
) -> ExecutedHook {
    let (
        additional_context,
        updated_input,
        permission,
        context_tags,
        preserved_context,
        preserved_context_tags,
    ) = match hook_specific_output {
        Some(specific) => {
            let permission = specific
                .permission_decision
                .map(|decision| PermissionHookOutcome {
                    decision,
                    reason: specific.permission_decision_reason,
                });
            (
                specific.additional_context,
                specific.updated_input,
                permission,
                specific.context_tags,
                specific.preserved_context,
                specific.preserved_context_tags,
            )
        }

        None => (None, None, None, Vec::new(), None, Vec::new()),
    };

    let system_message = match (envelope_system_message, additional_context) {
        (Some(sys), Some(ctx)) => Some(format!("{sys}\n{ctx}")),
        (Some(sys), None) => Some(sys),
        (None, Some(ctx)) => Some(ctx),
        (None, None) => None,
    };

    ExecutedHook {
        outcome: ExecutedOutcome::Allow {
            system_message,
            updated_input,
            context_tags,
            preserved_context,
            preserved_context_tags,
        },
        permission,
        exit_code,
    }
}

fn pick_message(stderr: &str, stdout: &str) -> Option<String> {
    [stderr, stdout]
        .into_iter()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}
