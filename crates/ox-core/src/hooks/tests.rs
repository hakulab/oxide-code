use std::sync::Arc;

use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;

use crate::plugin::{PluginHookSubscription, PluginManifest, RpcError};
use crate::test_support::{ScriptedPlugin, ScriptedReply};

use super::{
    DEFAULT_HOOK_TIMEOUT_MS, HookConfig, HookErrorPolicy, HookEvent, HookInput, HookOutcome,
    HookRunner, PermissionDecision, PermissionHookOutcome,
};

fn sh_hook(event: HookEvent, matcher: Option<&str>, script: &str) -> HookConfig {
    HookConfig {
        event,
        matcher: matcher.map(str::to_owned),
        command: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
}

fn hook_plugin_manifest(name: &str, hooks: Vec<PluginHookSubscription>) -> PluginManifest {
    PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        tools: Vec::new(),
        commands: Vec::new(),
        hooks,
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
    }
}

#[test]
fn hook_config_matches_event_and_tool_name() {
    let any_tool = sh_hook(HookEvent::PreToolUse, None, "exit 0");
    assert!(any_tool.matches(HookEvent::PreToolUse, Some("bash")));
    assert!(any_tool.matches(HookEvent::PreToolUse, None));
    assert!(!any_tool.matches(HookEvent::PostToolUse, Some("bash")));

    let wildcard = sh_hook(HookEvent::PreToolUse, Some("*"), "exit 0");
    assert!(wildcard.matches(HookEvent::PreToolUse, Some("read")));

    let exact = sh_hook(HookEvent::PreToolUse, Some("bash"), "exit 0");
    assert!(exact.matches(HookEvent::PreToolUse, Some("bash")));
    assert!(!exact.matches(HookEvent::PreToolUse, Some("read")));
    assert!(!exact.matches(HookEvent::PreToolUse, None));

    let prefix_glob = sh_hook(HookEvent::PreToolUse, Some("mcp__*"), "exit 0");
    assert!(prefix_glob.matches(HookEvent::PreToolUse, Some("mcp__git_status")));
    assert!(prefix_glob.matches(HookEvent::PreToolUse, Some("mcp__")));
    assert!(!prefix_glob.matches(HookEvent::PreToolUse, Some("bash")));

    let read_glob = sh_hook(HookEvent::PreToolUse, Some("read*"), "exit 0");
    assert!(read_glob.matches(HookEvent::PreToolUse, Some("read")));
    assert!(read_glob.matches(HookEvent::PreToolUse, Some("read_file")));
    assert!(!read_glob.matches(HookEvent::PreToolUse, Some("write")));

    let multi_glob = sh_hook(HookEvent::PreToolUse, Some("*_edit_*"), "exit 0");
    assert!(multi_glob.matches(HookEvent::PreToolUse, Some("mcp_edit_file")));
    assert!(!multi_glob.matches(HookEvent::PreToolUse, Some("edit")));
}

#[test]
fn hook_config_timeout_uses_default_when_unset() {
    let mut cfg = sh_hook(HookEvent::Stop, None, "exit 0");
    assert_eq!(
        cfg.timeout().as_millis(),
        u128::from(DEFAULT_HOOK_TIMEOUT_MS)
    );

    cfg.timeout_ms = Some(250);
    assert_eq!(cfg.timeout().as_millis(), 250);
}

#[test]
fn hook_input_constructors_populate_expected_fields() {
    let start = HookInput::session_start("/tmp");
    assert_eq!(start.event, HookEvent::SessionStart);
    assert!(start.prompt.is_none());
    assert!(start.turn.is_none());

    let end = HookInput::session_end("/tmp");
    assert_eq!(end.event, HookEvent::SessionEnd);

    let submit = HookInput::user_prompt_submit("/tmp", "hello");
    assert_eq!(submit.event, HookEvent::UserPromptSubmit);
    assert_eq!(submit.prompt.as_deref(), Some("hello"));

    let turn_end = HookInput::turn_end("/tmp", 2);
    assert_eq!(turn_end.event, HookEvent::TurnEnd);
    assert_eq!(turn_end.turn, Some(2));

    let perm = HookInput::permission_request(
        "/tmp",
        "mcp__github__list_issues",
        json!({ "repo": "ox" }),
        Some("network tool".into()),
    );
    assert_eq!(perm.event, HookEvent::PermissionRequest);
    assert_eq!(perm.tool_name.as_deref(), Some("mcp__github__list_issues"));
    assert_eq!(perm.reason.as_deref(), Some("network tool"));

    let pre_compact = HookInput::pre_compact("/tmp", None, None, None);
    assert_eq!(pre_compact.event, HookEvent::PreCompact);

    let subagent_stop = HookInput::subagent_stop("/tmp");
    assert_eq!(subagent_stop.event, HookEvent::SubagentStop);
}

#[tokio::test]
async fn evaluate_permission_covers_allow_deny_ask_fallthrough_and_error() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::permission_request(dir.path(), "mcp__git__status", json!({}), None);

    // No-opinion hook falls through to a decisive allow hook matched by mcp__* glob.
    let allow_runner = HookRunner::new(vec![
        sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 0"),
        sh_hook(
            HookEvent::PermissionRequest,
            Some("mcp__*"),
            r#"printf '{"hookSpecificOutput":{"permissionDecision":"allow","permissionDecisionReason":"safe read"}}'"#,
        ),
    ]);
    assert_eq!(
        allow_runner.evaluate_permission(&input).await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Allow,
            reason: Some("safe read".into()),
        })
    );

    // Ask decision short-circuits.
    let ask_runner = HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some("mcp__*"),
        r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"confirm"}}'"#,
    )]);
    assert_eq!(
        ask_runner.evaluate_permission(&input).await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Ask,
            reason: Some("confirm".into()),
        })
    );

    // Exit code 2 maps to Deny.
    let exit2_runner = HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some("mcp__*"),
        "printf 'blocked by policy\\n' >&2; exit 2",
    )]);
    assert_eq!(
        exit2_runner.evaluate_permission(&input).await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            reason: Some("blocked by policy".into()),
        })
    );

    // on_error = block maps error to Deny, while on_error = allow falls through to None.
    let mut fail_closed = sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 1");
    fail_closed.on_error = HookErrorPolicy::Block;
    assert!(matches!(
        HookRunner::new(vec![fail_closed])
            .evaluate_permission(&input)
            .await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            reason: Some(_),
        })
    ));

    let fail_open = sh_hook(HookEvent::PermissionRequest, Some("mcp__*"), "exit 1");
    assert_eq!(
        HookRunner::new(vec![fail_open])
            .evaluate_permission(&input)
            .await,
        None
    );
}

#[tokio::test]
async fn runner_allows_and_delivers_json_stdin() {
    let dir = tempdir().expect("create tempdir");
    let capture = dir.path().join("payload.json");
    let script = format!("cat > '{}'", capture.display());
    let runner = HookRunner::new(vec![sh_hook(HookEvent::PreToolUse, Some("bash"), &script)]);

    assert!(!runner.is_empty());
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
    let outcome = runner.run(&input).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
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
    let first = sh_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        r#"printf '{"systemMessage":"note 1","hookSpecificOutput":{"updatedInput":{"command":"echo safe"},"additionalContext":"context 1"}}'"#,
    );
    let second = sh_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        r#"cat | grep -q 'echo safe' && printf '{"systemMessage":"note 2"}'"#,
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
                    note 2
                "}
                .trim_end()
                .into(),
            ),
            updated_input: Some(json!({ "command": "echo safe" })),
        }
    );
}

#[tokio::test]
async fn runner_ignores_non_json_stdout_on_exit_zero() {
    let dir = tempdir().expect("create tempdir");
    let runner = HookRunner::new(vec![sh_hook(
        HookEvent::PostToolUse,
        None,
        "printf 'plain text log\\n'",
    )]);

    let input = HookInput::post_tool_use(dir.path(), "read", json!({}), "contents", false);
    let outcome = runner.run(&input).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
        }
    );
}

#[tokio::test]
async fn runner_blocks_on_exit_code_two_with_stderr_or_stdout() {
    let dir = tempdir().expect("create tempdir");
    let stderr_runner = HookRunner::new(vec![sh_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        "printf 'dangerous command\\n' >&2; exit 2",
    )]);
    let input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "rm -rf /" }));
    assert_eq!(
        stderr_runner.run(&input).await,
        HookOutcome::Block {
            reason: "dangerous command".into(),
        }
    );

    let stdout_runner = HookRunner::new(vec![sh_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        "printf 'blocked on stdout\\n'; exit 2",
    )]);
    assert_eq!(
        stdout_runner.run(&input).await,
        HookOutcome::Block {
            reason: "blocked on stdout".into(),
        }
    );

    let empty_runner = HookRunner::new(vec![sh_hook(HookEvent::PreToolUse, None, "exit 2")]);
    assert_eq!(
        empty_runner.run(&input).await,
        HookOutcome::Block {
            reason: "blocked by hook".into(),
        }
    );
}

#[tokio::test]
async fn runner_honors_on_error_block_on_blocking_events() {
    let dir = tempdir().expect("create tempdir");

    let mut pre_hook = sh_hook(
        HookEvent::PreToolUse,
        Some("bash"),
        "printf 'guard crashed\\n' >&2; exit 1",
    );
    pre_hook.on_error = HookErrorPolicy::Block;
    let pre_runner = HookRunner::new(vec![pre_hook]);
    let pre_input = HookInput::pre_tool_use(dir.path(), "bash", json!({ "command": "ls" }));
    assert!(matches!(
        pre_runner.run(&pre_input).await,
        HookOutcome::Block { reason } if reason.contains("guard crashed")
    ));

    let mut prompt_hook = sh_hook(
        HookEvent::UserPromptSubmit,
        None,
        "printf 'policy error\\n' >&2; exit 1",
    );
    prompt_hook.on_error = HookErrorPolicy::Block;
    let prompt_runner = HookRunner::new(vec![prompt_hook]);
    let prompt_input = HookInput::user_prompt_submit(dir.path(), "drop table");
    assert!(matches!(
        prompt_runner.run(&prompt_input).await,
        HookOutcome::Block { reason } if reason.contains("policy error")
    ));

    // Non-blocking events still report Error even when on_error = block.
    let mut stop_hook = sh_hook(HookEvent::Stop, None, "exit 1");
    stop_hook.on_error = HookErrorPolicy::Block;
    let stop_runner = HookRunner::new(vec![stop_hook]);
    assert!(matches!(
        stop_runner.run(&HookInput::stop(dir.path())).await,
        HookOutcome::Error { .. }
    ));
}

#[tokio::test]
async fn runner_reports_error_on_non_zero_empty_spawn_or_timeout() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::stop(dir.path());

    let exit_one = HookRunner::new(vec![sh_hook(
        HookEvent::Stop,
        None,
        "printf 'boom\\n' >&2; exit 1",
    )]);
    assert!(matches!(
        exit_one.run(&input).await,
        HookOutcome::Error { message } if message.contains("boom")
    ));

    let empty_cmd = HookRunner::new(vec![HookConfig {
        event: HookEvent::Stop,
        matcher: None,
        command: Vec::new(),
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);
    assert!(matches!(
        empty_cmd.run(&input).await,
        HookOutcome::Error { message } if message.contains("executable name")
    ));

    let missing_bin = HookRunner::new(vec![HookConfig {
        event: HookEvent::Stop,
        matcher: None,
        command: vec!["/nonexistent/ox-hook-binary".into()],
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }]);
    assert!(matches!(
        missing_bin.run(&input).await,
        HookOutcome::Error { message } if message.contains("failed to spawn")
    ));

    let timeout_runner = HookRunner::new(vec![HookConfig {
        event: HookEvent::Stop,
        matcher: None,
        command: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
        timeout_ms: Some(50),
        on_error: HookErrorPolicy::default(),
    }]);
    assert!(matches!(
        timeout_runner.run(&input).await,
        HookOutcome::Error { message } if message.contains("timed out")
    ));
}

#[tokio::test]
async fn runner_plugin_hooks_run_after_command_hooks_with_chaining_and_matcher() {
    let dir = tempdir().expect("create tempdir");

    let no_hooks_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest("silent", Vec::new()))
            .connect()
            .await
            .expect("connect silent plugin"),
    );
    assert!(
        HookRunner::new(Vec::new())
            .with_plugins(vec![no_hooks_plugin])
            .is_empty()
    );

    let chaining_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "chain",
            vec![PluginHookSubscription {
                event: HookEvent::PreToolUse,
                matcher: Some("mcp__*".into()),
                on_error: HookErrorPolicy::Allow,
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

    let shell_hook = sh_hook(
        HookEvent::PreToolUse,
        Some("mcp__*"),
        r#"printf '{"systemMessage":"shell note","hookSpecificOutput":{"updatedInput":{"step":1}}}'"#,
    );
    let mut runner = HookRunner::new(vec![shell_hook]);
    runner.add_plugin(chaining_plugin);
    assert!(!runner.is_empty());

    let matched = HookInput::pre_tool_use(dir.path(), "mcp__github__list", json!({ "step": 0 }));
    let outcome = runner.run(&matched).await;
    assert_eq!(
        outcome,
        HookOutcome::Allow {
            system_message: Some("shell note\nplugin note".into()),
            updated_input: Some(json!({ "step": 2 })),
        }
    );

    let unmatched = HookInput::pre_tool_use(dir.path(), "bash", json!({ "step": 0 }));
    assert_eq!(
        runner.run(&unmatched).await,
        HookOutcome::Allow {
            system_message: None,
            updated_input: None,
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
                matcher: Some("bash".into()),
                on_error: HookErrorPolicy::Allow,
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
                matcher: Some("bash".into()),
                on_error: HookErrorPolicy::Block,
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
                matcher: Some("bash".into()),
                on_error: HookErrorPolicy::Allow,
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
async fn runner_plugin_permission_request_decisions_and_fallthrough() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::permission_request(dir.path(), "mcp__fs__write", json!({}), None);

    let perm_sub = || {
        vec![PluginHookSubscription {
            event: HookEvent::PermissionRequest,
            matcher: Some("mcp__*".into()),
            on_error: HookErrorPolicy::Allow,
        }]
    };

    let no_opinion_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest("noop", perm_sub()))
            .on_request("hook/invoke", |_| ScriptedReply::Result(json!({})))
            .connect()
            .await
            .expect("connect noop plugin"),
    );
    let allow_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest("allow", perm_sub()))
            .on_request("hook/invoke", |_| {
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "allow",
                        "permissionDecisionReason": "trusted",
                    },
                }))
            })
            .connect()
            .await
            .expect("connect allow plugin"),
    );
    let fallthrough_runner =
        HookRunner::new(Vec::new()).with_plugins(vec![no_opinion_plugin, allow_plugin]);
    assert_eq!(
        fallthrough_runner.evaluate_permission(&input).await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Allow,
            reason: Some("trusted".into()),
        })
    );

    let ask_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest("ask", perm_sub()))
            .on_request("hook/invoke", |_| {
                ScriptedReply::Result(json!({
                    "hookSpecificOutput": {
                        "permissionDecision": "ask",
                        "permissionDecisionReason": "confirm write",
                    },
                }))
            })
            .connect()
            .await
            .expect("connect ask plugin"),
    );
    assert_eq!(
        HookRunner::new(Vec::new())
            .with_plugins(vec![ask_plugin])
            .evaluate_permission(&input)
            .await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Ask,
            reason: Some("confirm write".into()),
        })
    );
}

#[tokio::test]
async fn runner_plugin_permission_request_block_and_error_policies() {
    let dir = tempdir().expect("create tempdir");
    let input = HookInput::permission_request(dir.path(), "mcp__fs__write", json!({}), None);

    let block_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "block-perm",
            vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matcher: Some("mcp__*".into()),
                on_error: HookErrorPolicy::Allow,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Result(json!({ "block": true }))
        })
        .connect()
        .await
        .expect("connect block plugin"),
    );
    assert_eq!(
        HookRunner::new(Vec::new())
            .with_plugins(vec![block_plugin])
            .evaluate_permission(&input)
            .await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            reason: Some("blocked by hook".into()),
        })
    );

    let err_block_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "err-block",
            vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matcher: Some("mcp__*".into()),
                on_error: HookErrorPolicy::Block,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "perm boom"))
        })
        .connect()
        .await
        .expect("connect err-block plugin"),
    );
    assert!(matches!(
        HookRunner::new(Vec::new())
            .with_plugins(vec![err_block_plugin])
            .evaluate_permission(&input)
            .await,
        Some(PermissionHookOutcome {
            decision: PermissionDecision::Deny,
            reason: Some(reason),
        }) if reason.contains("perm boom")
    ));

    let err_allow_plugin = Arc::new(
        ScriptedPlugin::new(hook_plugin_manifest(
            "err-allow",
            vec![PluginHookSubscription {
                event: HookEvent::PermissionRequest,
                matcher: Some("mcp__*".into()),
                on_error: HookErrorPolicy::Allow,
            }],
        ))
        .on_request("hook/invoke", |_| {
            ScriptedReply::Error(RpcError::new(-32603, "ignored"))
        })
        .connect()
        .await
        .expect("connect err-allow plugin"),
    );
    assert_eq!(
        HookRunner::new(Vec::new())
            .with_plugins(vec![err_allow_plugin])
            .evaluate_permission(&input)
            .await,
        None
    );
}
