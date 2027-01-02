use std::sync::{Arc, Mutex};
use std::time::Duration;

use indoc::indoc;
use ox_jsonrpc::CANCEL_REQUEST_METHOD;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::{
    HookConfig, HookErrorPolicy, HookEvent, HookInput, HookOutcome, HookRunner, PermissionDecision,
    PromptWaitKind,
};
use crate::plugin::{
    NoopHostCallback, PluginClient, PluginHookSubscription, PluginManifest, RpcError,
};
use crate::test_support::{
    ScriptedPlugin, ScriptedReply, assert_process_exits, command_hook,
    ensure_global_tracing_enabled, grandchild_script, hook_response, mock_hook_command,
    test_manifest, wait_for_pid_file,
};

struct MatchCase {
    label: &'static str,
    hook_event: HookEvent,
    matchers: &'static [&'static str],
    input_event: HookEvent,
    tool_name: Option<&'static str>,
    expected: bool,
}

const MATCH_CASES: &[MatchCase] = &[
    MatchCase {
        label: "empty matchers matches bash",
        hook_event: HookEvent::PreToolUse,
        matchers: &[],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("bash"),
        expected: true,
    },
    MatchCase {
        label: "empty matchers matches none",
        hook_event: HookEvent::PreToolUse,
        matchers: &[],
        input_event: HookEvent::PreToolUse,
        tool_name: None,
        expected: true,
    },
    MatchCase {
        label: "different event never matches",
        hook_event: HookEvent::PreToolUse,
        matchers: &[],
        input_event: HookEvent::PostToolUse,
        tool_name: Some("bash"),
        expected: false,
    },
    MatchCase {
        label: "wildcard matches any tool",
        hook_event: HookEvent::PreToolUse,
        matchers: &["*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("read"),
        expected: true,
    },
    MatchCase {
        label: "wildcard inside list matches none",
        hook_event: HookEvent::PreToolUse,
        matchers: &["bash", "*"],
        input_event: HookEvent::PreToolUse,
        tool_name: None,
        expected: true,
    },
    MatchCase {
        label: "exact matches same tool",
        hook_event: HookEvent::PreToolUse,
        matchers: &["bash"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("bash"),
        expected: true,
    },
    MatchCase {
        label: "exact rejects different tool",
        hook_event: HookEvent::PreToolUse,
        matchers: &["bash"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("read"),
        expected: false,
    },
    MatchCase {
        label: "exact rejects none",
        hook_event: HookEvent::PreToolUse,
        matchers: &["bash"],
        input_event: HookEvent::PreToolUse,
        tool_name: None,
        expected: false,
    },
    MatchCase {
        label: "list matches any listed tool",
        hook_event: HookEvent::PreToolUse,
        matchers: &["write", "edit", "mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("edit"),
        expected: true,
    },
    MatchCase {
        label: "list matches glob entry",
        hook_event: HookEvent::PreToolUse,
        matchers: &["write", "edit", "mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("mcp__github__issue"),
        expected: true,
    },
    MatchCase {
        label: "list rejects unlisted tool",
        hook_event: HookEvent::PreToolUse,
        matchers: &["write", "edit", "mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("read"),
        expected: false,
    },
    MatchCase {
        label: "prefix glob matches suffix",
        hook_event: HookEvent::PreToolUse,
        matchers: &["mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("mcp__git_status"),
        expected: true,
    },
    MatchCase {
        label: "prefix glob matches empty suffix",
        hook_event: HookEvent::PreToolUse,
        matchers: &["mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("mcp__"),
        expected: true,
    },
    MatchCase {
        label: "prefix glob rejects unrelated",
        hook_event: HookEvent::PreToolUse,
        matchers: &["mcp__*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("bash"),
        expected: false,
    },
    MatchCase {
        label: "read glob matches exact",
        hook_event: HookEvent::PreToolUse,
        matchers: &["read*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("read"),
        expected: true,
    },
    MatchCase {
        label: "read glob matches suffix",
        hook_event: HookEvent::PreToolUse,
        matchers: &["read*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("read_file"),
        expected: true,
    },
    MatchCase {
        label: "read glob rejects write",
        hook_event: HookEvent::PreToolUse,
        matchers: &["read*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("write"),
        expected: false,
    },
    MatchCase {
        label: "multi glob matches middle",
        hook_event: HookEvent::PreToolUse,
        matchers: &["*_edit_*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("mcp_edit_file"),
        expected: true,
    },
    MatchCase {
        label: "multi glob rejects missing underscores",
        hook_event: HookEvent::PreToolUse,
        matchers: &["*_edit_*"],
        input_event: HookEvent::PreToolUse,
        tool_name: Some("edit"),
        expected: false,
    },
];

#[test]
fn hook_config_matches_event_and_tool_name() {
    for case in MATCH_CASES {
        let mut hook = command_hook(case.hook_event, None, vec!["true".into()]);
        hook.matchers = case.matchers.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            hook.matches(case.input_event, case.tool_name),
            case.expected,
            "case `{}`",
            case.label
        );
    }
}

#[tokio::test]
async fn runner_allows_and_delivers_json_stdin() {
    let dir = tempdir().expect("create tempdir");
    let capture = dir.path().join("hook's payload.json");
    let runner = HookRunner::new(vec![command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        mock_hook_command(&["capture", &capture.to_string_lossy()]),
    )]);

    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
    let outcome = runner.run(&input).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );

    let recorded: HookInput =
        serde_json::from_str(&std::fs::read_to_string(&capture).expect("read captured stdin"))
            .expect("parse captured stdin");
    assert_eq!(recorded, input);
}

#[tokio::test]
async fn runner_parses_hook_specific_output_and_chains_updated_input() {
    let dir = tempdir().expect("create tempdir");
    let capture = dir.path().join("second.json");
    let first = command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        hook_response(
            r#"{"systemMessage":"note 1","hookSpecificOutput":{"updatedInput":{"command":"echo safe"},"additionalContext":"context 1"}}"#,
        ),
    );
    let second = command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        mock_hook_command(&[
            "capture",
            &capture.to_string_lossy(),
            "--reply",
            r#"{"systemMessage":"note 2"}"#,
        ]),
    );
    let runner = HookRunner::new(vec![first, second]);

    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));
    let outcome = runner.run(&input).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: Some(
                indoc! {"
                    note 1
                    context 1
                    note 2"
                }
                .into(),
            ),
            updated_input: Some(json!({ "command": "echo safe" })),
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
    let recorded: HookInput = serde_json::from_slice(&std::fs::read(capture).expect("read stdin"))
        .expect("parse second hook input");
    assert_eq!(recorded.tool_input, Some(json!({ "command": "echo safe" })));
}

#[tokio::test]
async fn runner_ignores_non_json_stdout_on_exit_zero() {
    let dir = tempdir().expect("create tempdir");
    let runner = HookRunner::new(vec![command_hook(
        HookEvent::PostToolUse,
        None,
        hook_response("plain text log"),
    )]);

    let input = HookInput::post_tool_use(dir.path(), "read", json!({}), "contents", false);
    let outcome = runner.run(&input).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
}

#[tokio::test]
async fn runner_blocks_on_exit_code_two_with_stderr_or_stdout() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));
    let cases = [
        (
            "stderr message",
            Some("bash"),
            mock_hook_command(&["block", "--stderr", "dangerous command"]),
            "dangerous command",
        ),
        (
            "stdout message",
            Some("bash"),
            mock_hook_command(&["block", "--stdout", "blocked on stdout"]),
            "blocked on stdout",
        ),
        (
            "empty output fallback",
            None,
            mock_hook_command(&["block"]),
            "blocked by hook",
        ),
    ];

    for (label, matcher, command, expected_reason) in cases {
        let runner = HookRunner::new(vec![command_hook(HookEvent::PreToolUse, matcher, command)]);
        assert_eq!(
            runner.run(&input).await,
            HookOutcome::Block {
                reason: expected_reason.into(),
            },
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn runner_honors_on_error_block_on_blocking_events() {
    let dir = tempdir().expect("create tempdir");

    let mut pre_hook = command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        mock_hook_command(&["fail", "guard crashed"]),
    );
    pre_hook.on_error = HookErrorPolicy::Block;
    let pre_runner = HookRunner::new(vec![pre_hook]);
    let pre_input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
    assert!(matches!(
        pre_runner.run(&pre_input).await,
        HookOutcome::Block { reason } if reason.contains("guard crashed")
    ));

    let mut prompt_hook = command_hook(
        HookEvent::UserPromptSubmit,
        None,
        mock_hook_command(&["fail", "policy error"]),
    );
    prompt_hook.on_error = HookErrorPolicy::Block;
    let prompt_runner = HookRunner::new(vec![prompt_hook]);
    let prompt_input = HookInput::user_prompt_submit(dir.path(), "drop table");
    assert!(matches!(
        prompt_runner.run(&prompt_input).await,
        HookOutcome::Block { reason } if reason.contains("policy error")
    ));

    let mut stop_hook = command_hook(
        HookEvent::Stop,
        None,
        mock_hook_command(&["fail", "stop guard failed"]),
    );
    stop_hook.on_error = HookErrorPolicy::Block;
    let stop_runner = HookRunner::new(vec![stop_hook]);
    assert!(matches!(
        stop_runner.run(&HookInput::stop(dir.path())).await,
        HookOutcome::Block { reason } if reason.contains("stop guard failed")
    ));

    // Non-blocking events still report Error even when on_error = block.
    let mut turn_end_hook = command_hook(HookEvent::TurnEnd, None, vec!["false".into()]);
    turn_end_hook.on_error = HookErrorPolicy::Block;
    let turn_end_runner = HookRunner::new(vec![turn_end_hook]);
    assert!(matches!(
        turn_end_runner
            .run(&HookInput::turn_end(dir.path(), 1))
            .await,
        HookOutcome::Error { .. }
    ));
}

#[tokio::test]
async fn prompt_wait_is_non_blocking_even_with_on_error_block() {
    let dir = tempdir().expect("create tempdir");
    let mut hook = command_hook(
        HookEvent::PromptWait,
        None,
        mock_hook_command(&["fail", "prompt-wait stderr marker"]),
    );
    hook.on_error = HookErrorPolicy::Block;
    let runner = HookRunner::new(vec![hook]);

    let outcome = runner
        .run(&HookInput::prompt_wait(
            dir.path(),
            None,
            PromptWaitKind::IdlePrompt,
        ))
        .await;
    assert!(
        matches!(
            outcome,
            HookOutcome::Error { ref message } if message.contains("prompt-wait stderr marker")
        ),
        "expected HookOutcome::Error with stderr marker, got {outcome:?}"
    );
}

#[tokio::test]
async fn runner_reports_error_on_non_zero_empty_spawn_or_timeout() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::stop(dir.path());
    let cases = [
        (
            "non-zero exit",
            command_hook(HookEvent::Stop, None, mock_hook_command(&["fail", "boom"])),
            "boom",
        ),
        (
            "empty command",
            HookConfig {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                command: Vec::new(),
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
            "executable name",
        ),
        (
            "missing binary",
            HookConfig {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                command: vec!["/nonexistent/ox-hook-binary".into()],
                timeout_ms: None,
                on_error: HookErrorPolicy::default(),
            },
            "failed to spawn",
        ),
        (
            "timeout",
            HookConfig {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                command: vec!["sleep".into(), "5".into()],
                timeout_ms: Some(50),
                on_error: HookErrorPolicy::default(),
            },
            "timed out",
        ),
    ];

    for (label, hook, expected_substr) in cases {
        let runner = HookRunner::new(vec![hook]);
        assert!(
            matches!(
                runner.run(&input).await,
                HookOutcome::Error { message } if message.contains(expected_substr)
            ),
            "case `{label}` expected Error containing `{expected_substr}`"
        );
    }
}

#[tokio::test]
async fn runner_hook_timeout_kills_grandchild() {
    let dir = tempdir().expect("create tempdir");
    let pid_file = dir.path().join("hook-grandchild.pid");
    let script = grandchild_script();
    let hook = HookConfig {
        event: HookEvent::Stop,
        matchers: Vec::new(),
        command: vec![
            "sh".into(),
            script.to_string_lossy().into_owned(),
            pid_file.to_string_lossy().into_owned(),
        ],
        timeout_ms: Some(2_000),
        on_error: HookErrorPolicy::default(),
    };
    let runner = HookRunner::new(vec![hook]);

    let outcome = runner.run(&HookInput::stop(dir.path())).await;
    assert!(matches!(
        outcome,
        HookOutcome::Error { message } if message.contains("timed out")
    ));

    let grandchild = wait_for_pid_file(&pid_file).await;
    assert_process_exits(grandchild, "timed-out hook should kill grandchild").await;
}

#[tokio::test]
async fn has_hooks_for_checks_command_and_plugin_hooks() {
    let empty = HookRunner::default();
    assert!(!empty.has_hooks_for(HookEvent::PromptWait));

    let with_cmd = HookRunner::new(vec![command_hook(
        HookEvent::PromptWait,
        None,
        vec!["true".into()],
    )]);
    assert!(with_cmd.has_hooks_for(HookEvent::PromptWait));
    assert!(!with_cmd.has_hooks_for(HookEvent::PermissionRequest));

    let manifest = hook_plugin_manifest(
        "wait-notifier",
        vec![PluginHookSubscription {
            event: HookEvent::PromptWait,
            matchers: Vec::new(),
            on_error: HookErrorPolicy::Allow,
            stage: None,
        }],
    );
    let plugin = Arc::new(
        ScriptedPlugin::new(manifest)
            .connect()
            .await
            .expect("connect plugin"),
    );
    let with_plugin = HookRunner::default().with_plugins(vec![plugin]);
    assert!(with_plugin.has_hooks_for(HookEvent::PromptWait));
    assert!(!with_plugin.has_hooks_for(HookEvent::PreToolUse));
}

#[tokio::test]
async fn runner_plugin_hooks_run_after_command_hooks_with_chaining_and_matcher() {
    let dir = tempdir().expect("create tempdir");

    let chaining_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "chain",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["mcp__*".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |params| {
            if params["tool_input"]["step"] == 1 {
                ScriptedReply::Result(json!({
                    "systemMessage": "plugin note",
                    "hookSpecificOutput": { "updatedInput": { "step": 2 } },
                }))
            } else {
                ScriptedReply::Result(json!({
                    "block": true,
                    "reason": "shell hook did not run first",
                }))
            }
        })
        .connect()
        .await
        .expect("connect chaining plugin"),
    );

    let shell_hook = command_hook(
        HookEvent::PreToolUse,
        Some("mcp__*"),
        hook_response(
            r#"{"systemMessage":"shell note","hookSpecificOutput":{"updatedInput":{"step":1}}}"#,
        ),
    );
    let runner = HookRunner::new(vec![shell_hook]).with_plugins(vec![chaining_plugin]);

    let matched = HookInput::pre_tool_use(dir.path(), "mcp__github__list", json!({ "step": 0 }));
    let outcome = runner.run(&matched).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: Some("shell note\nplugin note".into()),
            updated_input: Some(json!({ "step": 2 })),
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );

    let unmatched = HookInput::pre_tool_use(dir.path(), "bash", json!({ "step": 0 }));
    assert_eq!(
        runner.run(&unmatched).await,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
}

#[tokio::test]
async fn runner_plugin_hooks_block_and_error_policies() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));

    let blocking_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "blocker",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({ "block": true, "reason": "policy forbids rm" }))
        })
        .connect()
        .await
        .expect("connect blocking plugin"),
    );
    let block_runner = HookRunner::new(Vec::new()).with_plugins(vec![blocking_plugin]);
    assert_eq!(
        block_runner.run(&input).await,
        HookOutcome::Block {
            reason: "policy forbids rm".into(),
        }
    );

    let fail_closed_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "fail-closed",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Block,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "guard crashed"))
        })
        .connect()
        .await
        .expect("connect fail-closed plugin"),
    );
    let fail_closed_runner = HookRunner::new(Vec::new()).with_plugins(vec![fail_closed_plugin]);
    assert!(matches!(
        fail_closed_runner.run(&input).await,
        HookOutcome::Block { reason } if reason.contains("guard crashed")
    ));

    let fail_open_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "fail-open",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "soft failure"))
        })
        .connect()
        .await
        .expect("connect fail-open plugin"),
    );
    let fail_open_runner = HookRunner::new(Vec::new()).with_plugins(vec![fail_open_plugin]);
    assert!(matches!(
        fail_open_runner.run(&input).await,
        HookOutcome::Error { message } if message.contains("soft failure")
    ));
}

#[tokio::test]
async fn failing_allow_hook_continues_to_remaining_command_and_plugin_hooks() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));

    let failing_cmd = command_hook(HookEvent::PreToolUse, Some("bash"), vec!["false".into()]);
    let blocking_cmd = command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        mock_hook_command(&["block", "--stderr", "blocked by command guard"]),
    );
    let cmd_runner = HookRunner::new(vec![failing_cmd.clone(), blocking_cmd]);
    assert_eq!(
        cmd_runner.run(&input).await,
        HookOutcome::Block {
            reason: "blocked by command guard".to_owned(),
        }
    );

    let blocking_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "guard",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matchers: vec!["bash".into()],
                on_error: HookErrorPolicy::Block,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "block": true,
                "reason": "blocked by plugin guard",
            }))
        })
        .connect()
        .await
        .expect("connect blocking plugin"),
    );
    let mixed_runner =
        HookRunner::new(vec![failing_cmd.clone()]).with_plugins(vec![blocking_plugin]);
    assert_eq!(
        mixed_runner.run(&input).await,
        HookOutcome::Block {
            reason: "blocked by plugin guard".to_owned(),
        }
    );

    let rewrite_cmd = command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        hook_response(r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo safe"}}}"#),
    );
    let rewrite_runner = HookRunner::new(vec![failing_cmd, rewrite_cmd]);
    assert_eq!(
        rewrite_runner.run(&input).await,
        HookOutcome::Allow {
            system_message: None,
            updated_input: Some(json!({ "command": "echo safe" })),
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
}

#[tokio::test]
async fn evaluate_permission_covers_allow_deny_ask_fallthrough_and_error() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::permission_request(dir.path(), "mcp__git__status", json!({}), None);

    let mut fail_closed = command_hook(
        HookEvent::PermissionRequest,
        Some("mcp__*"),
        vec!["false".into()],
    );
    fail_closed.on_error = HookErrorPolicy::Block;

    let cases = [
        (
            "fallthrough noop to allow",
            vec![
                command_hook(
                    HookEvent::PermissionRequest,
                    Some("mcp__*"),
                    vec!["true".into()],
                ),
                command_hook(
                    HookEvent::PermissionRequest,
                    Some("mcp__*"),
                    hook_response(
                        r#"{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"safe read"}}"#,
                    ),
                ),
            ],
            Some((PermissionDecision::Allow, Some("safe read"))),
        ),
        (
            "ask short-circuits",
            vec![command_hook(
                HookEvent::PermissionRequest,
                Some("mcp__*"),
                hook_response(
                    r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm"}}"#,
                ),
            )],
            Some((PermissionDecision::Ask, Some("confirm"))),
        ),
        (
            "exit 2 maps to deny",
            vec![command_hook(
                HookEvent::PermissionRequest,
                Some("mcp__*"),
                mock_hook_command(&["block", "--stderr", "blocked by policy"]),
            )],
            Some((PermissionDecision::Deny, Some("blocked by policy"))),
        ),
        (
            "on_error block maps error to deny",
            vec![fail_closed],
            Some((PermissionDecision::Deny, None)),
        ),
        (
            "on_error allow falls through to none",
            vec![command_hook(
                HookEvent::PermissionRequest,
                Some("mcp__*"),
                vec!["false".into()],
            )],
            None,
        ),
    ];

    for (label, hooks, expected) in cases {
        let actual = HookRunner::new(hooks)
            .evaluate_permission(&input, input.permission_stage, None)
            .await
            .0;
        match expected {
            None => assert_eq!(actual, None, "case: {label}"),
            Some((expected_decision, expected_reason)) => {
                let outcome = actual.unwrap_or_else(|| panic!("case {label}: expected Some"));
                assert_eq!(outcome.decision, expected_decision, "case: {label}");
                match expected_reason {
                    Some(reason) => {
                        assert_eq!(outcome.reason.as_deref(), Some(reason), "case: {label}");
                    }
                    None => assert!(outcome.reason.is_some(), "case: {label}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn runner_plugin_permission_request_outcomes() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::permission_request(dir.path(), "mcp__fs__write", json!({}), None);

    let cases = [
        (
            "fallthrough noop to allow",
            vec![
                (
                    "noop",
                    HookErrorPolicy::Allow,
                    ScriptedReply::Result(json!({})),
                ),
                (
                    "allow",
                    HookErrorPolicy::Allow,
                    ScriptedReply::Result(json!({
                        "hookSpecificOutput": {
                            "permissionDecision": "allow",
                            "permissionDecisionReason": "trusted",
                        },
                    })),
                ),
            ],
            Some((PermissionDecision::Allow, "trusted")),
        ),
        (
            "ask decision",
            vec![(
                "ask",
                HookErrorPolicy::Allow,
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "ask",
                        "permissionDecisionReason": "confirm write",
                    },
                })),
            )],
            Some((PermissionDecision::Ask, "confirm write")),
        ),
        (
            "block decision maps to deny",
            vec![(
                "block-perm",
                HookErrorPolicy::Allow,
                ScriptedReply::Result(json!({ "block": true })),
            )],
            Some((PermissionDecision::Deny, "blocked by hook")),
        ),
        (
            "error with block policy maps to deny",
            vec![(
                "err-block",
                HookErrorPolicy::Block,
                ScriptedReply::Error(RpcError::new(-32603, "perm boom")),
            )],
            Some((PermissionDecision::Deny, "perm boom")),
        ),
        (
            "error with allow policy falls through to none",
            vec![(
                "err-allow",
                HookErrorPolicy::Allow,
                ScriptedReply::Error(RpcError::new(-32603, "ignored")),
            )],
            None,
        ),
    ];

    for (label, plugin_specs, expected) in cases {
        let mut plugins = Vec::with_capacity(plugin_specs.len());
        for (name, on_error, reply) in plugin_specs {
            plugins.push(permission_plugin(name, on_error, reply).await);
        }

        let outcome = HookRunner::new(Vec::new())
            .with_plugins(plugins)
            .evaluate_permission(&input, input.permission_stage, None)
            .await
            .0;

        match expected {
            Some((expected_decision, expected_reason_substr)) => {
                let outcome = outcome.unwrap_or_else(|| panic!("case `{label}` expected Some"));
                assert_eq!(outcome.decision, expected_decision, "case `{label}`");
                assert!(
                    outcome
                        .reason
                        .as_deref()
                        .is_some_and(|r| r.contains(expected_reason_substr)),
                    "case `{label}` expected reason containing `{expected_reason_substr}`, got {:?}",
                    outcome.reason
                );
            }

            None => assert_eq!(outcome, None, "case `{label}`"),
        }
    }
}

#[tokio::test]
async fn runner_without_plugin_excludes_named_plugin_only() {
    let dir = tempdir().expect("create tempdir");
    let guard = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "guard",
            vec![PluginHookSubscription {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({ "block": true, "reason": "guard blocked" }))
        })
        .connect()
        .await
        .expect("connect guard plugin"),
    );
    let observer = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "observer",
            vec![PluginHookSubscription {
                event: HookEvent::Stop,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({ "systemMessage": "observed" }))
        })
        .connect()
        .await
        .expect("connect observer plugin"),
    );

    let runner = HookRunner::new(Vec::new()).with_plugins(vec![guard, observer]);
    let filtered = runner.without_plugin("guard");
    assert_eq!(
        filtered.run(&HookInput::stop(dir.path())).await,
        HookOutcome::Allow {
            system_message: Some("observed".into()),
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
}

#[test]
fn hook_input_builders_serialize_optional_context_fields() {
    let payload = HookInput::stop("/workspace")
        .with_trusted(Some(false))
        .with_session_id(Some("session-42".into()))
        .with_last_assistant_message(Some("All done.".into()))
        .with_stop_block_count(2);
    let encoded = serde_json::to_value(&payload).expect("serialize HookInput");
    assert_eq!(encoded["trusted"], false);
    assert_eq!(encoded["session_id"], "session-42");
    assert_eq!(encoded["last_assistant_message"], "All done.");
    assert_eq!(encoded["stop_block_count"], 2);

    let trusted_true = serde_json::to_value(HookInput::stop("/workspace").with_trusted(Some(true)))
        .expect("serialize trusted HookInput");
    assert_eq!(trusted_true["trusted"], true);

    let bare = serde_json::to_value(HookInput::stop("/workspace")).expect("serialize bare");
    assert!(bare.get("trusted").is_none());
    assert!(bare.get("session_id").is_none());
    assert!(bare.get("last_assistant_message").is_none());
    assert!(bare.get("stop_block_count").is_none());
}

#[tokio::test]
async fn plugin_hook_invoke_forwards_and_omits_trusted() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_ref = Arc::clone(&seen);
    let mut manifest = test_manifest("trust-hook");
    manifest.hooks.push(PluginHookSubscription {
        event: HookEvent::SessionStart,
        matchers: Vec::new(),
        on_error: HookErrorPolicy::Allow,
        stage: None,
    });
    let client = Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |params| {
                seen_ref.lock().unwrap().push(params);
                ScriptedReply::Result(json!({}))
            })
            .connect()
            .await
            .unwrap(),
    );
    let runner = HookRunner::new(Vec::new()).with_plugins(vec![client]);

    for (trusted, expected) in [
        (None, None),
        (Some(false), Some(json!(false))),
        (Some(true), Some(json!(true))),
    ] {
        let input = HookInput::session_start("/workspace").with_trusted(trusted);
        assert!(matches!(
            runner.run(&input).await,
            HookOutcome::Allow { .. }
        ));
        let recorded = seen.lock().unwrap();
        assert_eq!(
            recorded.last().unwrap().get("trusted").cloned(),
            expected,
            "hook/invoke trusted={trusted:?}"
        );
    }
}

#[test]
fn prompt_wait_parses_from_toml_and_serializes_wait_kind() {
    let config: HookConfig = toml::from_str(indoc! {r#"
        event = "PromptWait"
        matchers = ["bash"]
        command = ["/usr/bin/notify"]
        on_error = "block"
    "#})
    .expect("parse PromptWait HookConfig");
    assert_eq!(config.event, HookEvent::PromptWait);
    assert_eq!(config.matchers, vec!["bash"]);
    assert_eq!(config.on_error, HookErrorPolicy::Block);

    let idle = HookInput::prompt_wait("/workspace", Some("s1".into()), PromptWaitKind::IdlePrompt);
    let idle_json = serde_json::to_value(&idle).expect("serialize idle PromptWait");
    assert_eq!(idle_json["event"], "PromptWait");
    assert_eq!(idle_json["wait_kind"], "idle_prompt");
    assert_eq!(idle_json["session_id"], "s1");
    assert!(idle_json.get("tool_name").is_none());

    let perm = HookInput::prompt_wait_permission(
        "/workspace",
        Some("s2".into()),
        "bash",
        json!({ "command": "rm -rf /tmp/x" }),
        Some("requires confirmation".into()),
    );
    let perm_json = serde_json::to_value(&perm).expect("serialize permission PromptWait");
    assert_eq!(perm_json["event"], "PromptWait");
    assert_eq!(perm_json["wait_kind"], "permission_confirm");
    assert_eq!(perm_json["session_id"], "s2");
    assert_eq!(perm_json["tool_name"], "bash");
    assert_eq!(
        perm_json["tool_input"],
        json!({ "command": "rm -rf /tmp/x" })
    );
    assert_eq!(perm_json["reason"], "requires confirmation");

    let stop_json = serde_json::to_value(HookInput::stop("/workspace")).expect("serialize Stop");
    assert!(stop_json.get("wait_kind").is_none());
}

#[test]
fn hook_config_deserializes_command_from_string_or_list() {
    let single: HookConfig = toml::from_str(indoc! {r#"
        event = "PromptWait"
        command = "/path/to/hook"
    "#})
    .expect("parse single-string command");
    assert_eq!(single.command, vec!["/path/to/hook"]);

    let list: HookConfig = toml::from_str(indoc! {r#"
        event = "PromptWait"
        command = ["cmd", "arg"]
    "#})
    .expect("parse list command");
    assert_eq!(list.command, vec!["cmd", "arg"]);
}

#[tokio::test]
async fn prompt_wait_matchers_filter_by_wait_kind() {
    let dir = tempdir().expect("create tempdir");
    let marker = dir.path().join("fired.log");

    let runner = HookRunner::new(vec![command_hook(
        HookEvent::PromptWait,
        Some("permission_confirm"),
        mock_hook_command(&["log", &marker.to_string_lossy(), "fired"]),
    )]);

    let idle = HookInput::prompt_wait(dir.path(), Some("s1".into()), PromptWaitKind::IdlePrompt);
    _ = runner.run(&idle).await;
    assert!(
        !marker.exists(),
        "permission_confirm matcher must skip idle_prompt"
    );

    let perm = HookInput::prompt_wait_permission(
        dir.path(),
        Some("s1".into()),
        "bash",
        json!({ "command": "ls" }),
        None,
    );
    _ = runner.run(&perm).await;
    assert_eq!(
        std::fs::read_to_string(&marker)
            .expect("read marker")
            .trim(),
        "fired"
    );
}

#[test]
fn runner_emits_structured_tracing_events_by_severity() {
    let dir = tempdir().expect("create tempdir");
    let (subscriber, captured) = CaptureSubscriber::new();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");

    tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            let pre = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
            let perm = HookInput::permission_request(dir.path(), "bash", json!({}), None);

            let pre_runner = |command| {
                HookRunner::new(vec![command_hook(
                    HookEvent::PreToolUse,
                    Some("bash"),
                    command,
                )])
            };

            let pass_runner = pre_runner(vec!["true".into()]);
            assert!(matches!(
                pass_runner.run(&pre).await,
                HookOutcome::Allow { .. }
            ));

            let rewrite_runner = pre_runner(hook_response(
                r#"{"hookSpecificOutput":{"updatedInput":{"command":"echo safe"}}}"#,
            ));
            assert!(matches!(
                rewrite_runner.run(&pre).await,
                HookOutcome::Allow {
                    updated_input: Some(_),
                    ..
                }
            ));

            let block_runner = pre_runner(mock_hook_command(&["block", "--stderr", "blocked"]));
            assert!(matches!(
                block_runner.run(&pre).await,
                HookOutcome::Block { .. }
            ));

            let deny_runner = HookRunner::new(vec![command_hook(
                HookEvent::PermissionRequest,
                Some("bash"),
                hook_response(r#"{"hookSpecificOutput":{"permissionDecision":"deny"}}"#),
            )]);
            assert_eq!(
                deny_runner
                    .evaluate_permission(&perm, perm.permission_stage, None)
                    .await
                    .0
                    .map(|o| o.decision),
                Some(PermissionDecision::Deny)
            );

            let mut fail_hook = command_hook(
                HookEvent::PreToolUse,
                Some("bash"),
                mock_hook_command(&["fail", "boom"]),
            );
            fail_hook.on_error = HookErrorPolicy::Block;
            let fail_runner = HookRunner::new(vec![fail_hook]);
            assert!(matches!(
                fail_runner.run(&pre).await,
                HookOutcome::Block { .. }
            ));
        });
    });

    let events = captured.lock().expect("lock captured events");
    assert_eq!(events.len(), 5);

    assert_eq!(events[0].level, tracing::Level::DEBUG);
    assert_eq!(events[0].fields["message"], "hook completed");
    assert_eq!(events[0].fields["event"], "PreToolUse");
    assert_eq!(events[0].fields["tool"], "bash");
    assert_eq!(events[0].fields["matcher"], "bash");
    assert_eq!(events[0].fields["source_kind"], "command");
    assert_eq!(events[0].fields["decision"], "allow");
    assert_eq!(events[0].fields["on_error"], "allow");
    assert_eq!(events[0].fields["exit_code"], "0");
    assert!(events[0].fields.contains_key("duration_ms"));
    assert!(events[0].fields.contains_key("source"));

    assert_eq!(events[1].level, tracing::Level::INFO);
    assert_eq!(events[1].fields["message"], "hook intervened");
    assert_eq!(events[1].fields["decision"], "allow");

    assert_eq!(events[2].level, tracing::Level::INFO);
    assert_eq!(events[2].fields["message"], "hook intervened");
    assert_eq!(events[2].fields["decision"], "block");
    assert_eq!(events[2].fields["exit_code"], "2");

    assert_eq!(events[3].level, tracing::Level::INFO);
    assert_eq!(events[3].fields["message"], "hook intervened");
    assert_eq!(events[3].fields["event"], "PermissionRequest");
    assert_eq!(events[3].fields["decision"], "deny");

    assert_eq!(events[4].level, tracing::Level::WARN);
    assert_eq!(events[4].fields["message"], "hook execution failed");
    assert_eq!(events[4].fields["decision"], "block");
    assert_eq!(events[4].fields["on_error"], "block");
    assert_eq!(events[4].fields["exit_code"], "1");
    assert!(events[4].fields["error"].contains("boom"));
}

#[derive(Debug)]
struct CapturedEvent {
    level: tracing::Level,
    fields: std::collections::BTreeMap<String, String>,
}

#[derive(Default)]
struct FieldCollector(std::collections::BTreeMap<String, String>);

impl tracing::field::Visit for FieldCollector {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

struct CaptureSubscriber(Arc<Mutex<Vec<CapturedEvent>>>);

impl CaptureSubscriber {
    fn new() -> (Self, Arc<Mutex<Vec<CapturedEvent>>>) {
        ensure_global_tracing_enabled();
        let captured = Arc::new(Mutex::new(Vec::new()));
        (Self(Arc::clone(&captured)), captured)
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("ox_core::hooks")
    }

    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut collector = FieldCollector::default();
        event.record(&mut collector);
        self.0
            .lock()
            .expect("lock captured events")
            .push(CapturedEvent {
                level: *event.metadata().level(),
                fields: collector.0,
            });
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

fn hook_plugin_manifest(name: &str, hooks: Vec<PluginHookSubscription>) -> PluginManifest {
    PluginManifest {
        hooks,
        ..test_manifest(name)
    }
}

async fn permission_plugin(
    name: &str,
    on_error: HookErrorPolicy,
    reply: ScriptedReply,
) -> Arc<PluginClient> {
    let manifest = hook_plugin_manifest(
        name,
        vec![PluginHookSubscription {
            event: HookEvent::PermissionRequest,
            matchers: vec!["mcp__*".into()],
            on_error,
            stage: None,
        }],
    );
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request("hook/invoke", move |_| reply.clone())
            .connect()
            .await
            .expect("connect permission plugin"),
    )
}

#[tokio::test]
async fn cancelling_command_hook_kills_process_and_logs_duration_without_error() {
    let dir = tempdir().expect("create tempdir");
    let pid_file = dir.path().join("cancel-hook-grandchild.pid");
    let script = grandchild_script();
    let (subscriber, captured) = CaptureSubscriber::new();
    let _guard = tracing::subscriber::set_default(subscriber);

    let runner = HookRunner::new(vec![HookConfig {
        event: HookEvent::PreToolUse,
        matchers: vec!["bash".into()],
        command: vec![
            "sh".into(),
            script.to_string_lossy().into_owned(),
            pid_file.to_string_lossy().into_owned(),
        ],
        timeout_ms: Some(10_000),
        on_error: HookErrorPolicy::Block,
    }]);
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({}));
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let cancel_task = tokio::spawn(async move {
        let grandchild = wait_for_pid_file(&pid_file).await;
        trigger.cancel();
        grandchild
    });

    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        runner.run_cancellable(&input, Some(&cancel)),
    )
    .await
    .expect("cancelled command hook must return promptly");
    let grandchild = cancel_task.await.expect("cancel task");
    assert_process_exits(grandchild, "cancelled hook should kill grandchild").await;

    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );
    let events = captured.lock().expect("lock captured");
    let cancelled_event = events
        .iter()
        .find(|ev| ev.fields.get("message").map(String::as_str) == Some("hook cancelled"))
        .expect("expected debug hook cancelled event");
    assert_eq!(cancelled_event.level, Level::DEBUG);
    assert_eq!(
        cancelled_event
            .fields
            .get("source_kind")
            .map(String::as_str),
        Some("command")
    );
    assert!(
        cancelled_event.fields.contains_key("duration_ms"),
        "expected duration_ms on cancelled command hook event: {:?}",
        cancelled_event.fields
    );
    assert!(
        !events.iter().any(|ev| ev.level == Level::WARN),
        "cancelled command hook must not log a warning: {:?}",
        events.iter().map(|e| &e.fields).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn cancelling_plugin_hook_sends_cancel_request_and_logs_debug_without_blocking() {
    let dir = tempdir().expect("create tempdir");
    let hook_started = Arc::new(Notify::new());
    let hook_started_peer = Arc::clone(&hook_started);
    let cancel_seen = Arc::new(Notify::new());
    let cancel_seen_peer = Arc::clone(&cancel_seen);

    let manifest = hook_plugin_manifest(
        "cancel-hook-plugin",
        vec![PluginHookSubscription {
            event: HookEvent::PreToolUse,
            matchers: vec!["bash".into()],
            on_error: HookErrorPolicy::Block,
            stage: None,
        }],
    );

    let plugin = Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Some(Duration::from_secs(10)),
            Arc::new(NoopHostCallback),
            move |mut peer| async move {
                let init = peer.read_message().await.expect("initialize request");
                peer.respond_ok(&init["id"], serde_json::to_value(&manifest).unwrap())
                    .await;

                let invoke = peer.read_message().await.expect("hook/invoke request");
                assert_eq!(invoke["method"], "hook/invoke");
                let invoke_id = invoke["id"].clone();
                hook_started_peer.notify_one();

                let cancel = peer.read_message().await.expect("$/cancelRequest");
                assert_eq!(cancel["method"], CANCEL_REQUEST_METHOD);
                assert_eq!(cancel["params"]["id"], invoke_id);
                cancel_seen_peer.notify_one();
            },
        )
        .await
        .expect("connect cancel-hook plugin"),
    );

    let (subscriber, captured) = CaptureSubscriber::new();
    let _guard = tracing::subscriber::set_default(subscriber);

    let runner = HookRunner::default().with_plugins(vec![Arc::clone(&plugin)]);
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({}));
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        hook_started.notified().await;
        trigger.cancel();
    });

    let outcome = tokio::time::timeout(
        Duration::from_secs(3),
        runner.run_cancellable(&input, Some(&cancel)),
    )
    .await
    .expect("cancelled plugin hook must return promptly");

    tokio::time::timeout(Duration::from_secs(2), cancel_seen.notified())
        .await
        .expect("plugin should receive $/cancelRequest");

    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
            context_tags: Vec::new(),
            preserved_context: None,
            preserved_context_tags: Vec::new(),
        }
    );

    let events = captured.lock().expect("lock captured");
    let cancelled_event = events
        .iter()
        .find(|ev| ev.fields.get("message").map(String::as_str) == Some("hook cancelled"))
        .expect("expected debug hook cancelled event");
    assert_eq!(cancelled_event.level, Level::DEBUG);
    assert_eq!(
        cancelled_event
            .fields
            .get("source_kind")
            .map(String::as_str),
        Some("plugin")
    );
    let event_fields: Vec<_> = events.iter().map(|e| &e.fields).collect();
    assert!(
        !events.iter().any(|ev| ev.level == Level::WARN),
        "cancelled plugin hook must not log a warning: {event_fields:?}"
    );
}

#[tokio::test]
async fn has_permission_classifier_detects_capability_and_permission_hooks() {
    assert!(!HookRunner::default().has_permission_classifier());

    let pre_tool_runner = HookRunner::new(vec![command_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        vec!["true".into()],
    )]);
    assert!(!pre_tool_runner.has_permission_classifier());

    let perm_cmd_runner = HookRunner::new(vec![command_hook(
        HookEvent::PermissionRequest,
        Some("bash"),
        vec!["true".into()],
    )]);
    assert!(perm_cmd_runner.has_permission_classifier());

    let perm_sub_plugin = permission_plugin(
        "rule-classifier",
        HookErrorPolicy::Allow,
        ScriptedReply::Result(json!({})),
    )
    .await;
    let sub_runner = HookRunner::default().with_plugins(vec![perm_sub_plugin]);
    assert!(
        !sub_runner.has_permission_classifier(),
        "plugin subscribing to PermissionRequest without capabilities.permission_classifier must not unlock Auto mode"
    );

    let dir = tempdir().unwrap();
    let input = HookInput::permission_request(dir.path(), "mcp__docs__search", json!({}), None);
    let (decision, matched) = sub_runner.evaluate_permission(&input, None, None).await;
    assert!(decision.is_none());
    assert!(!matched);

    let mut cap_manifest = test_manifest("cap-classifier");
    cap_manifest.capabilities.permission_classifier = true;
    let cap_plugin = Arc::new(
        ScriptedPlugin::new(cap_manifest)
            .connect()
            .await
            .expect("connect capability classifier plugin"),
    );
    let cap_runner = HookRunner::default().with_plugins(vec![Arc::clone(&cap_plugin)]);
    assert!(cap_runner.has_permission_classifier());
    cap_plugin.mark_unavailable_for_test("plugin crashed");
    assert!(!cap_runner.has_permission_classifier());
}

#[tokio::test]
async fn hook_runner_accumulates_context_tags_and_pre_compact_preserved_context() {
    let dir = tempdir().expect("create tempdir");
    let first = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "skills-a",
            vec![PluginHookSubscription {
                event: HookEvent::PreCompact,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "systemMessage": "keep trace",
                "hookSpecificOutput": {
                    "contextTags": ["skill:a"],
                    "preservedContext": "<active-skills>A</active-skills>",
                    "preservedContextTags": ["skill:a"],
                }
            }))
        })
        .connect()
        .await
        .expect("connect first plugin"),
    );
    let second = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "skills-b",
            vec![PluginHookSubscription {
                event: HookEvent::PreCompact,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({
                "hookSpecificOutput": {
                    "contextTags": ["skill:a", "skill:b"],
                    "preservedContext": "<active-skills>B</active-skills>",
                    "preservedContextTags": ["skill:a", "skill:b"],
                }
            }))
        })
        .connect()
        .await
        .expect("connect second plugin"),
    );

    let runner = HookRunner::default().with_plugins(vec![first, second]);
    let input = HookInput::pre_compact(dir.path(), None, Some("manual".into()), None);
    let HookOutcome::Allow {
        system_message,
        context_tags,
        preserved_context,
        preserved_context_tags,
        ..
    } = runner.run(&input).await
    else {
        panic!("expected HookOutcome::Allow");
    };
    assert_eq!(system_message.as_deref(), Some("keep trace"));
    assert_eq!(context_tags, vec!["skill:a", "skill:b"]);
    assert_eq!(
        preserved_context.as_deref(),
        Some("<active-skills>A</active-skills>\n\n<active-skills>B</active-skills>")
    );
    assert_eq!(preserved_context_tags, vec!["skill:a", "skill:b"]);
}
