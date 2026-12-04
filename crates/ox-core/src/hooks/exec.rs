//! Out-of-process command hook execution and output interpretation.

use std::io::ErrorKind;
use std::process::{Output, Stdio};

use serde::Deserialize;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::plugin::PluginHookResult;

use super::{
    DEFAULT_HOOK_TIMEOUT_MS, HookConfig, HookError, HookInput, HookOutcome, HookSpecificOutput,
    PermissionHookOutcome,
};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookStdoutEnvelope {
    system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
}

pub(super) struct ExecutedHook {
    pub(super) outcome: HookOutcome,
    pub(super) permission: Option<PermissionHookOutcome>,
}

pub(super) async fn execute_hook(
    hook: &HookConfig,
    input: &HookInput,
) -> Result<ExecutedHook, HookError> {
    let (program, args) = hook.command.split_first().ok_or(HookError::EmptyCommand)?;
    let payload = serde_json::to_vec(input)?;

    let mut child = Command::new(program)
        .args(args)
        .current_dir(&input.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| HookError::Spawn {
            program: program.clone(),
            source,
        })?;

    let stdin = child.stdin.take();
    let timeout_ms = hook.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS);
    let write_stdin = async move {
        if let Some(mut stdin) = stdin {
            if let Err(source) = stdin.write_all(&payload).await
                && source.kind() != ErrorKind::BrokenPipe
            {
                return Err(source);
            }
            drop(stdin);
        }
        Ok(())
    };

    let (write_res, output_res) = tokio::time::timeout(hook.timeout(), async {
        tokio::join!(write_stdin, child.wait_with_output())
    })
    .await
    .map_err(|_| HookError::Timeout {
        program: program.clone(),
        timeout_ms,
    })?;

    write_res.map_err(|source| HookError::Io {
        program: program.clone(),
        source,
    })?;

    let output = output_res.map_err(|source| HookError::Io {
        program: program.clone(),
        source,
    })?;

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
                outcome: HookOutcome::Block { reason },
                permission: None,
            })
        }

        _ => {
            let message = pick_message(&stderr, &stdout).unwrap_or_default();
            Err(HookError::ExitStatus {
                program: program.to_owned(),
                status: output.status.to_string(),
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
            outcome: HookOutcome::Block { reason },
            permission: None,
        };
    }

    executed_hook_from_fields(result.system_message, result.hook_specific_output)
}

fn parse_allow_stdout(stdout: &str) -> ExecutedHook {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return ExecutedHook {
            outcome: HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            },
            permission: None,
        };
    }

    let Ok(envelope) = serde_json::from_str::<HookStdoutEnvelope>(trimmed) else {
        return ExecutedHook {
            outcome: HookOutcome::Allow {
                system_message: None,
                updated_input: None,
            },
            permission: None,
        };
    };

    executed_hook_from_fields(envelope.system_message, envelope.hook_specific_output)
}

fn executed_hook_from_fields(
    envelope_system_message: Option<String>,
    hook_specific_output: Option<HookSpecificOutput>,
) -> ExecutedHook {
    let (additional_context, updated_input, permission) = match hook_specific_output {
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
            )
        }

        None => (None, None, None),
    };

    let system_message = match (envelope_system_message, additional_context) {
        (Some(sys), Some(ctx)) => Some(format!("{sys}\n{ctx}")),
        (Some(sys), None) => Some(sys),
        (None, Some(ctx)) => Some(ctx),
        (None, None) => None,
    };

    ExecutedHook {
        outcome: HookOutcome::Allow {
            system_message,
            updated_input,
        },
        permission,
    }
}

fn pick_message(stderr: &str, stdout: &str) -> Option<String> {
    let err_trimmed = stderr.trim();
    if !err_trimmed.is_empty() {
        return Some(err_trimmed.to_owned());
    }

    let out_trimmed = stdout.trim();
    if !out_trimmed.is_empty() {
        return Some(out_trimmed.to_owned());
    }

    None
}
