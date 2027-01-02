use std::collections::{BTreeMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent};
use futures_util::stream;
use ox_core::agent::{AgentEvent, AgentStopReason, PermissionHandler, RunOptions};
use ox_core::client::{StopReason, Usage, Wire};
use ox_core::hooks::{
    HookConfig, HookErrorPolicy, HookEvent, HookInput, HookRunner, PromptWaitKind,
};
use ox_core::message::ToolSpec;
use ox_core::subagent::{
    AgentSpawner, SpawnSpec, TeamEvent, TeamHandle, TeamSpawnOptions, TeammateSnapshot,
    TeammateState,
};
use ox_core::test_support::{
    AgentTestBuilder, RoutingWire, StubTool, TEST_MODEL, find_tool_result, text_turn,
    tool_call_turn,
};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::state::PromptWaitTracker;
use super::super::{run_loop, spawn_prompt_wait_hooks};
use super::{
    QuitOnRenderBackend, RUN_LOOP_TEST_TIMEOUT, SnapshotBackend, TestHost, wait_for_frame,
};
use crate::app::{App, SessionTarget, ToolCallStatus, TranscriptEntry};
use crate::permissions::{PermissionRequestReceiver, TuiPermissionHandler, permission_channel};
use crate::test_support::{ctrl, key, test_app};

struct EchoTool(&'static str);

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.0.to_owned(),
            description: "echo".to_owned(),
            input_schema: json!({ "type": "object" }),
            deferred: false,
            read_only: false,
            parallel_safe: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(&self, _ctx: &ToolContext, arguments: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::ok(arguments.to_string()))
    }
}

fn echo_tool_registry(name: &'static str) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(EchoTool(name)));
    registry
}

fn command_hook(event: HookEvent, matcher: Option<&str>, command: &[&str]) -> HookConfig {
    HookConfig {
        event,
        matchers: matcher.map(str::to_owned).into_iter().collect(),
        command: command.iter().map(|arg| (*arg).to_owned()).collect(),
        timeout_ms: None,
        on_error: HookErrorPolicy::default(),
    }
}

#[tokio::test]
async fn idle_prompt_wait_fires_once_on_turn_completion_without_startup_or_idle_duplicates() {
    let mut app = test_app()
        .with_cwd("/workspace")
        .with_session_id("session-1");
    let agent = AgentTestBuilder::new(".")
        .turns([text_turn("done")])
        .build();

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);

    let tx_render = tx.clone();
    let post_done_stage = Arc::new(Mutex::new(0u8));
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), move |text| {
        if text.contains("done") && !text.contains("Thinking...") {
            let mut stage = post_done_stage.lock().expect("lock stage");
            if *stage == 0 {
                *stage = 1;
                _ = tx_render.send(Ok(Event::Key(key('x'))));
                _ = tx_render.send(Ok(Event::Key(key(KeyCode::Backspace))));
                _ = tx_render.send(Ok(Event::Resize(90, 14)));
                return false;
            }
            *stage += 1;
            return *stage >= 3;
        }
        false
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Resize(80, 12))).expect("send resize");
    tx.send(Ok(Event::Key(key('h')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let host = TestHost {
        start_turn: Box::new(move |messages, steering, cancel| {
            agent.run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock recorded").push(input);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop timed out")
    .expect("run_loop failed");

    let hooks = recorded.lock().expect("lock recorded");
    assert_eq!(
        hooks.len(),
        1,
        "expected exactly one IdlePrompt event: {hooks:?}"
    );
    assert_eq!(hooks[0].event, HookEvent::PromptWait);
    assert_eq!(hooks[0].wait_kind, Some(PromptWaitKind::IdlePrompt));
    assert_eq!(hooks[0].session_id.as_deref(), Some("session-1"));
    assert_eq!(hooks[0].cwd, std::path::PathBuf::from("/workspace"));
}

#[tokio::test]
async fn permission_confirm_allows_tool_and_fires_prompt_wait_once() {
    for case in [
        PermissionConfirmCase {
            hook_output: r#"{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"needs approval"}}"#,
            tool_msg: "hello",
            final_text: "all good",
            expected_reason: Some("needs approval"),
            confirm_events: vec![
                Event::Key(key(KeyCode::Tab)),
                Event::Resize(82, 16),
                Event::Key(key('y')),
            ],
        },
        PermissionConfirmCase {
            hook_output: r#"{"hookSpecificOutput":{"permissionDecision":"ask"}}"#,
            tool_msg: "allow me",
            final_text: "allowed",
            expected_reason: Some("Manual mode requires approval"),
            confirm_events: vec![Event::Key(key(KeyCode::Enter))],
        },
    ] {
        Box::pin(assert_permission_confirm_allows_tool(case)).await;
    }
}

struct PermissionConfirmCase {
    hook_output: &'static str,
    tool_msg: &'static str,
    final_text: &'static str,
    expected_reason: Option<&'static str>,
    confirm_events: Vec<Event>,
}

async fn assert_permission_confirm_allows_tool(case: PermissionConfirmCase) {
    let PermissionConfirmCase {
        hook_output,
        tool_msg,
        final_text,
        expected_reason,
        confirm_events,
    } = case;

    let (handler, permission_rx) = permission_channel();
    let mut app = test_app()
        .with_cwd("/workspace")
        .with_session_id("session-perm")
        .with_permission_receiver(permission_rx);

    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::PermissionRequest,
        Some("echo_tool"),
        &["printf", r"%s\n", hook_output],
    )]);
    let agent = AgentTestBuilder::new(".")
        .turns([
            tool_call_turn("c1", "echo_tool", json!({ "msg": tool_msg })),
            text_turn(final_text),
        ])
        .tools(echo_tool_registry("echo_tool"))
        .build()
        .with_hooks(hooks)
        .with_permission_handler(handler);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);

    let tx_render = tx.clone();
    let sent_confirm = Arc::new(Mutex::new(false));
    let backend = QuitOnRenderBackend::new(80, 16, tx.clone(), move |text| {
        if text.contains("Permission Required") {
            let mut flag = sent_confirm.lock().expect("lock confirm flag");
            if !*flag {
                *flag = true;
                for ev in &confirm_events {
                    _ = tx_render.send(Ok(ev.clone()));
                }
            }
            return false;
        }
        text.contains(final_text) && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('g')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let host = TestHost {
        start_turn: Box::new(move |messages, steering, cancel| {
            agent.run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock recorded").push(input);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop timed out")
    .expect("run_loop failed");

    assert!(
        app.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::ToolCall {
                name,
                status: ToolCallStatus::Ok(msg),
                ..
            } if name == "echo_tool" && msg.contains(tool_msg)
        )),
        "tool_msg {tool_msg:?}: expected echo_tool ok entry"
    );

    let fired = recorded.lock().expect("lock recorded");
    assert_permission_confirm_hooks(&fired, tool_msg, expected_reason);
}

fn assert_permission_confirm_hooks(
    fired: &[HookInput],
    tool_msg: &str,
    expected_reason: Option<&str>,
) {
    assert_eq!(
        fired.len(),
        2,
        "tool_msg {tool_msg:?}: expected PermissionConfirm then IdlePrompt: {fired:?}"
    );
    assert_eq!(
        fired[0].wait_kind,
        Some(PromptWaitKind::PermissionConfirm),
        "tool_msg {tool_msg:?}"
    );
    assert_eq!(
        fired[0].tool_name.as_deref(),
        Some("echo_tool"),
        "tool_msg {tool_msg:?}"
    );
    assert_eq!(
        fired[0].tool_input,
        Some(json!({ "msg": tool_msg })),
        "tool_msg {tool_msg:?}"
    );
    assert_eq!(
        fired[0].reason.as_deref(),
        expected_reason,
        "tool_msg {tool_msg:?}"
    );
    assert_eq!(
        fired[1].wait_kind,
        Some(PromptWaitKind::IdlePrompt),
        "tool_msg {tool_msg:?}"
    );
}

#[tokio::test]
async fn auto_resolved_permissions_never_open_dialog_or_fire_permission_prompt_wait() {
    for (decision, expected_ok) in [("allow", true), ("deny", false)] {
        let (handler, permission_rx) = permission_channel();
        let mut app = test_app().with_permission_receiver(permission_rx);

        let output = json!({ "hookSpecificOutput": { "permissionDecision": decision } });
        let hooks = HookRunner::new(vec![command_hook(
            HookEvent::PermissionRequest,
            Some("echo_tool"),
            &["printf", r"%s\n", &output.to_string()],
        )]);
        let agent = AgentTestBuilder::new(".")
            .turns([
                tool_call_turn("c1", "echo_tool", json!({ "msg": "auto" })),
                text_turn("finished"),
            ])
            .tools(echo_tool_registry("echo_tool"))
            .build()
            .with_hooks(hooks)
            .with_permission_handler(handler);

        let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
        let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
        let recorded_cb = Arc::clone(&recorded);
        let saw_dialog = Arc::new(Mutex::new(false));
        let saw_dialog_render = Arc::clone(&saw_dialog);

        let backend = QuitOnRenderBackend::new(80, 16, tx.clone(), move |text| {
            if text.contains("Permission Required") {
                *saw_dialog_render.lock().expect("lock saw_dialog") = true;
            }
            text.contains("finished") && !text.contains("Thinking...")
        });
        let mut terminal = Terminal::new(backend).expect("create test terminal");

        tx.send(Ok(Event::Key(key('a')))).expect("send key");
        tx.send(Ok(Event::Key(key(KeyCode::Enter))))
            .expect("send enter");

        let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
        let mut signals = stream::pending();
        let host = TestHost {
            start_turn: Box::new(move |messages, steering, cancel| {
                agent.run(
                    messages,
                    RunOptions::default()
                        .with_steering(steering)
                        .with_cancel(cancel),
                )
            }),
            on_prompt_wait: Box::new(move |input| {
                recorded_cb.lock().expect("lock recorded").push(input);
            }),
            ..TestHost::default()
        };

        tokio::time::timeout(
            RUN_LOOP_TEST_TIMEOUT,
            run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
        )
        .await
        .expect("run_loop timed out")
        .expect("run_loop failed");

        assert!(
            !*saw_dialog.lock().expect("lock saw_dialog"),
            "auto-{decision} must not open permission dialog"
        );
        let tool_ok = app.entries().iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::ToolCall {
                    name,
                    status: ToolCallStatus::Ok(_),
                    ..
                } if name == "echo_tool"
            )
        });
        assert_eq!(tool_ok, expected_ok, "decision={decision}");

        let fired = recorded.lock().expect("lock recorded");
        assert!(
            !fired
                .iter()
                .any(|item| item.wait_kind == Some(PromptWaitKind::PermissionConfirm)),
            "auto-{decision} must not fire PermissionConfirm PromptWait: {fired:?}"
        );
        assert_eq!(
            fired.len(),
            1,
            "expected only IdlePrompt for auto-{decision}"
        );
        assert_eq!(fired[0].wait_kind, Some(PromptWaitKind::IdlePrompt));
    }
}

struct ProcessGroupGuard {
    pid_file: std::path::PathBuf,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(&self.pid_file)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        }
    }
}

#[tokio::test]
async fn slow_prompt_wait_hook_does_not_block_or_delay_loop_exit() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("hook.pid");
    let done_file = dir.path().join("hook.done");
    let pid_arg = pid_file.display().to_string();
    let done_arg = done_file.display().to_string();
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_clone = Arc::clone(&hook_calls);

    let _pgid_guard = ProcessGroupGuard {
        pid_file: pid_file.clone(),
    };
    let mut app = test_app().with_cwd(dir.path().to_str().expect("utf8 path"));
    let agent = AgentTestBuilder::new(".")
        .turns([text_turn("fast")])
        .build();
    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::PromptWait,
        None,
        &[
            "sh",
            "-c",
            r#"echo "$$" > "$1"; sleep 30; touch "$2""#,
            "_",
            &pid_arg,
            &done_arg,
        ],
    )]);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let backend = QuitOnRenderBackend::new(80, 12, tx.clone(), |text| {
        text.contains("fast") && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('f')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let host = TestHost {
        start_turn: Box::new(move |messages, steering, cancel| {
            agent.run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        on_prompt_wait: Box::new(move |input| {
            hook_calls_clone.fetch_add(1, Ordering::SeqCst);
            spawn_prompt_wait_hooks(&hooks, input);
        }),
        ..TestHost::default()
    };

    let started = Instant::now();
    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop timed out")
    .expect("run_loop failed");

    assert!(
        hook_calls.load(Ordering::SeqCst) >= 1,
        "on_prompt_wait must run before run_loop exits"
    );
    assert!(
        !done_file.exists(),
        "run_loop must exit before the slow PromptWait hook finishes"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "slow PromptWait hook must not delay run_loop exit (elapsed: {:?})",
        started.elapsed()
    );

    _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = raw.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("PromptWait hook process must actually start in the background");
}

#[tokio::test]
async fn run_loop_exit_denies_pending_permission_request() {
    let (handler, permission_rx) = permission_channel();
    let mut app = test_app().with_permission_receiver(permission_rx);
    let check_handle = tokio::spawn(async move {
        let args = json!({ "command": "ls" });
        let req = ox_core::agent::PermissionRequest::new("bash", &args);
        ox_core::agent::PermissionHandler::check(handler.as_ref(), &req).await
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("create test terminal");
    let mut events = Box::pin(stream::iter(vec![
        Ok(Event::Key(ctrl('c'))),
        Ok(Event::Key(ctrl('c'))),
    ]));
    let mut signals = stream::pending();
    run_loop(
        &mut terminal,
        &mut app,
        &mut events,
        &mut signals,
        TestHost::default(),
    )
    .await
    .expect("run_loop exit");
    let decision = tokio::time::timeout(Duration::from_secs(1), check_handle)
        .await
        .expect("permission check should resolve on exit")
        .expect("join permission check");
    assert_eq!(decision, ox_core::hooks::PermissionDecision::Deny);
}

#[tokio::test]
async fn unmatched_tool_runs_without_prompt_when_matcher_scoped_permission_hook_installed() {
    let (handler, permission_rx) = permission_channel();
    let mut app = test_app().with_permission_receiver(permission_rx);

    let hooks = HookRunner::new(vec![command_hook(
        HookEvent::PermissionRequest,
        Some("bash"),
        &[
            "printf",
            r"%s\n",
            r#"{"hookSpecificOutput":{"permissionDecision":"ask"}}"#,
        ],
    )]);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("echo_tool").read_only()));
    let agent = AgentTestBuilder::new(".")
        .turns([
            tool_call_turn("c1", "echo_tool", json!({ "msg": "unmatched" })),
            text_turn("done unmatched"),
        ])
        .tools(tools)
        .session_mode(ox_core::permissions::SessionMode::Auto)
        .build()
        .with_hooks(hooks)
        .with_permission_handler(handler);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);
    let saw_dialog = Arc::new(Mutex::new(false));
    let saw_dialog_render = Arc::clone(&saw_dialog);

    let backend = QuitOnRenderBackend::new(80, 16, tx.clone(), move |text| {
        if text.contains("Permission Required") {
            *saw_dialog_render.lock().expect("lock saw_dialog") = true;
        }
        text.contains("done unmatched") && !text.contains("Thinking...")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    tx.send(Ok(Event::Key(key('u')))).expect("send key");
    tx.send(Ok(Event::Key(key(KeyCode::Enter))))
        .expect("send enter");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let host = TestHost {
        start_turn: Box::new(move |messages, steering, cancel| {
            agent.run(
                messages,
                RunOptions::default()
                    .with_steering(steering)
                    .with_cancel(cancel),
            )
        }),
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock recorded").push(input);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop timed out")
    .expect("run_loop failed");

    assert!(!*saw_dialog.lock().expect("lock saw_dialog"));
    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            name,
            status: ToolCallStatus::Ok(_),
            ..
        } if name == "echo_tool"
    )));
    let fired = recorded.lock().expect("lock recorded");
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].wait_kind, Some(PromptWaitKind::IdlePrompt));
}

#[tokio::test]
async fn permission_request_queues_behind_open_overlay_and_promotes_on_dismiss() {
    let (handler, mut permission_rx) = permission_channel();
    let mut app = test_app();
    app.open_palette();

    let check_handle = tokio::spawn(async move {
        let args = json!({ "command": "echo hi" });
        let req = ox_core::agent::PermissionRequest::new("bash", &args).with_reason(Some("check"));
        ox_core::agent::PermissionHandler::check(handler.as_ref(), &req).await
    });
    let req = tokio::time::timeout(Duration::from_secs(1), permission_rx.recv())
        .await
        .expect("recv permission request")
        .expect("permission request");

    app.enqueue_permission_request(req);
    assert!(app.active_permission_prompt().is_none());
    assert!(matches!(
        app.overlay(),
        Some(crate::input::overlay::Overlay::Select { .. })
    ));

    _ = app.handle_key(key(KeyCode::Esc));
    let (_, tool_name, _, reason) = app
        .active_permission_prompt()
        .expect("queued permission should promote after palette dismiss");
    assert_eq!(tool_name, "bash");
    assert_eq!(reason, Some("check"));

    _ = app.handle_key(key('y'));
    let decision = tokio::time::timeout(Duration::from_secs(1), check_handle)
        .await
        .expect("permission check should resolve")
        .expect("join permission check");
    assert_eq!(decision, ox_core::hooks::PermissionDecision::Allow);
}

#[tokio::test]
async fn queued_permission_requests_fire_prompt_wait_once_each() {
    let (handler, permission_rx) = permission_channel();

    let h1 = Arc::clone(&handler);
    let check1 = tokio::spawn(async move {
        let args = json!({ "command": "first" });
        let req =
            ox_core::agent::PermissionRequest::new("bash", &args).with_reason(Some("first reason"));
        ox_core::agent::PermissionHandler::check(h1.as_ref(), &req).await
    });
    wait_for_queued_permissions(&permission_rx, 1, "queued-prompt-wait").await;

    let check2 = tokio::spawn(async move {
        let args = json!({ "path": "second.txt" });
        let req = ox_core::agent::PermissionRequest::new("write", &args)
            .with_reason(Some("second reason"));
        ox_core::agent::PermissionHandler::check(handler.as_ref(), &req).await
    });
    wait_for_queued_permissions(&permission_rx, 2, "queued-prompt-wait").await;

    let mut app = test_app().with_permission_receiver(permission_rx);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);
    let stage = Arc::new(Mutex::new(0u8));
    let tx_render = tx.clone();

    let backend = QuitOnRenderBackend::new(80, 16, tx.clone(), move |text| {
        let mut s = stage.lock().expect("lock stage");
        if *s == 0 && text.contains("first reason") {
            *s = 1;
            _ = tx_render.send(Ok(Event::Key(key('y'))));
            return false;
        }
        if *s == 1 && text.contains("second reason") {
            *s = 2;
            _ = tx_render.send(Ok(Event::Key(key('n'))));
            return false;
        }
        *s == 2 && !text.contains("Permission Required")
    });
    let mut terminal = Terminal::new(backend).expect("create test terminal");

    let mut events = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    let mut signals = stream::pending();
    let host = TestHost {
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock recorded").push(input);
        }),
        ..TestHost::default()
    };

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .expect("run_loop timed out")
    .expect("run_loop failed");

    assert_eq!(
        check1.await.expect("join check1"),
        ox_core::hooks::PermissionDecision::Allow
    );
    assert_eq!(
        check2.await.expect("join check2"),
        ox_core::hooks::PermissionDecision::Deny
    );

    let fired = recorded.lock().expect("lock recorded");
    assert_eq!(
        fired.len(),
        2,
        "expected one PromptWait per queued request: {fired:?}"
    );
    assert_eq!(fired[0].wait_kind, Some(PromptWaitKind::PermissionConfirm));
    assert_eq!(fired[0].tool_name.as_deref(), Some("bash"));
    assert_eq!(fired[1].wait_kind, Some(PromptWaitKind::PermissionConfirm));
    assert_eq!(fired[1].tool_name.as_deref(), Some("write"));
}

#[tokio::test]
async fn denying_queued_subagent_permission_never_stalls_sibling_prompts_or_execution() {
    for case in [
        DenyCase {
            label: "deny-once",
            key: key('n'),
        },
        DenyCase {
            label: "deny-session",
            key: key('d'),
        },
        DenyCase {
            label: "dismiss-esc",
            key: key(KeyCode::Esc),
        },
        DenyCase {
            label: "dismiss-ctrl-c",
            key: ctrl('c'),
        },
    ] {
        Box::pin(assert_denying_queued_subagent_permission(case)).await;
    }
}

#[test]
fn prompt_wait_tracker_ignores_subagent_focus_switches_and_reports_root_session_id() {
    let mut app = test_app()
        .with_cwd("/workspace")
        .with_session_id("root-session");
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-1".into(),
        description: "audit".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: Usage::default(),
        lifecycle: ox_core::subagent::SpawnLifecycle::Persistent,
        state: TeammateState::Running,
        turns: 1,
        session_id: Some("sub-session".into()),
    }));
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-idle".into(),
        description: "idle".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: Usage::default(),
        lifecycle: ox_core::subagent::SpawnLifecycle::Persistent,
        state: TeammateState::Waiting,
        turns: 0,
        session_id: Some("idle-sub-session".into()),
    }));

    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);
    let mut host = TestHost::<TestBackend> {
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock").push(input);
        }),
        ..TestHost::default()
    };

    // Constructing while focused on a busy subagent with an idle root must not fire IdlePrompt.
    assert!(app.focus_subagent("worker-1"));
    assert!(app.is_busy());
    assert!(!app.root_is_busy());
    let mut tracker = PromptWaitTracker::new(&app);
    tracker.sync(&app, &mut host);

    assert!(app.focus_session(SessionTarget::Root));
    assert!(!app.is_busy());
    tracker.sync(&app, &mut host);
    assert!(
        recorded.lock().expect("lock").is_empty(),
        "constructing on a busy subagent and returning to idle root must not fire IdlePrompt"
    );

    // Constructing while root is busy and an idle subagent is focused must still seed was_busy.
    _ = app.submit_user_message("hello".into(), Vec::new());
    assert!(app.focus_subagent("worker-idle"));
    assert!(!app.is_busy());
    assert!(app.root_is_busy());
    assert_eq!(app.session_id(), Some("idle-sub-session"));
    let mut busy_tracker = PromptWaitTracker::new(&app);

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    busy_tracker.sync(&app, &mut host);

    let hooks = recorded.lock().expect("lock");
    assert_eq!(hooks.len(), 1, "root turn completion must fire IdlePrompt");
    assert_eq!(hooks[0].wait_kind, Some(PromptWaitKind::IdlePrompt));
    assert_eq!(hooks[0].session_id.as_deref(), Some("root-session"));
}

#[derive(Clone, Copy)]
struct DenyCase {
    label: &'static str,
    key: KeyEvent,
}

async fn assert_denying_queued_subagent_permission(case: DenyCase) {
    let case_label = case.label;
    let fixture = SiblingPermissionFixture::new();
    let SiblingPermissionFixture {
        permission_handler,
        permission_rx,
        wire,
        team,
        mut team_rx,
        runs,
    } = fixture;

    spawn_worker(&team, "denied-worker", case_label).await;
    wait_for_queued_permissions(&permission_rx, 1, case_label).await;

    spawn_worker(&team, "denied-worker-2", case_label).await;
    wait_for_queued_permissions(&permission_rx, 2, case_label).await;

    spawn_worker(&team, "allowed-worker", case_label).await;
    wait_for_queued_permissions(&permission_rx, 3, case_label).await;

    spawn_worker(&team, "readonly-worker", case_label).await;

    let mut app = test_app()
        .with_cwd("/workspace")
        .with_session_id("session-subagent-perm")
        .with_permission_cache(permission_handler.session_cache())
        .with_permission_receiver(permission_rx);
    for worker in ["denied-worker", "denied-worker-2", "allowed-worker"] {
        _ = app.ensure_session(
            crate::app::SessionTarget::Subagent(worker.to_owned()),
            crate::app::SessionViewState::new(ox_core::test_support::TEST_MODEL),
        );
    }

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let mut terminal =
        Terminal::new(SnapshotBackend::new(100, 20, frames_tx)).expect("create test terminal");

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let mut events = Box::pin(stream::poll_fn(move |cx| event_rx.poll_recv(cx)));
    let mut signals = stream::pending();

    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);
    let host = TestHost {
        on_prompt_wait: Box::new(move |input| {
            recorded_cb.lock().expect("lock recorded").push(input);
        }),
        ..TestHost::default()
    };

    let driver = tokio::spawn(async move {
        drive_sibling_permission_resolutions(
            &mut team_rx,
            &mut frames_rx,
            &event_tx,
            case.key,
            case_label,
        )
        .await;
        drop(event_tx);
    });

    tokio::time::timeout(
        RUN_LOOP_TEST_TIMEOUT,
        run_loop(&mut terminal, &mut app, &mut events, &mut signals, host),
    )
    .await
    .unwrap_or_else(|_| panic!("{case_label}: run_loop timed out"))
    .unwrap_or_else(|err| panic!("{case_label}: run_loop failed: {err:#}"));
    driver.await.expect("driver task");

    let snapshots = team.shutdown_all().await;
    assert_sibling_permission_outcomes(&app, &wire, &recorded, &runs, &snapshots, case);
}

async fn drive_sibling_permission_resolutions(
    team_rx: &mut mpsc::UnboundedReceiver<TeamEvent>,
    frames_rx: &mut mpsc::UnboundedReceiver<String>,
    event_tx: &mpsc::UnboundedSender<io::Result<Event>>,
    deny_key: KeyEvent,
    case_label: &str,
) {
    wait_for_workers_completed(team_rx, &["readonly-worker"], case_label).await;

    let frame = wait_for_frame(
        frames_rx,
        |frame| frame.contains("3 permissions pending"),
        &format!("{case_label}: unfocused permission badge (3)"),
    )
    .await;
    send_click_on_text(event_tx, &frame, "3 permissions pending", case_label);

    wait_for_permission_prompt_frame(frames_rx, "tool_denied", "denied-1", case_label).await;
    event_tx
        .send(Ok(Event::Key(deny_key)))
        .expect("send deny key");

    let frame = wait_for_frame(
        frames_rx,
        |frame| !frame.contains("Permission Required") && frame.contains("2 permissions pending"),
        &format!("{case_label}: unfocused permission badge (2)"),
    )
    .await;
    send_click_on_text(event_tx, &frame, "2 permissions pending", case_label);

    wait_for_permission_prompt_frame(frames_rx, "tool_denied", "denied-2", case_label).await;
    event_tx
        .send(Ok(Event::Key(deny_key)))
        .expect("send second deny key");

    let frame = wait_for_frame(
        frames_rx,
        |frame| {
            !frame.contains("Permission Required")
                && frame.contains("allowed-worker needs permission")
        },
        &format!("{case_label}: unfocused permission badge (allowed-worker)"),
    )
    .await;
    send_click_on_text(
        event_tx,
        &frame,
        "allowed-worker needs permission",
        case_label,
    );

    wait_for_permission_prompt_frame(frames_rx, "tool_allowed", "allowed", case_label).await;
    event_tx
        .send(Ok(Event::Key(key('y'))))
        .expect("send allow key");

    wait_for_workers_completed(
        team_rx,
        &["denied-worker", "denied-worker-2", "allowed-worker"],
        case_label,
    )
    .await;
}

fn send_click_on_text(
    event_tx: &mpsc::UnboundedSender<io::Result<Event>>,
    frame: &str,
    needle: &str,
    case_label: &str,
) {
    let (row, line) = frame
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(needle))
        .unwrap_or_else(|| panic!("{case_label}: missing `{needle}` in frame:\n{frame}"));
    let col = unicode_width::UnicodeWidthStr::width(line.split(needle).next().expect("prefix"));
    let col = u16::try_from(col).expect("col u16");
    let row = u16::try_from(row).expect("row u16");
    for kind in [
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
    ] {
        event_tx
            .send(Ok(Event::Mouse(crossterm::event::MouseEvent {
                kind,
                column: col,
                row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            })))
            .expect("send click event");
    }
}

struct SiblingToolRuns {
    denied: Arc<StubTool>,
    allowed: Arc<StubTool>,
    readonly: Arc<StubTool>,
}

struct SiblingPermissionFixture {
    permission_handler: Arc<TuiPermissionHandler>,
    permission_rx: PermissionRequestReceiver,
    wire: Arc<RoutingWire>,
    team: TeamHandle,
    team_rx: mpsc::UnboundedReceiver<TeamEvent>,
    runs: SiblingToolRuns,
}

impl SiblingPermissionFixture {
    fn new() -> Self {
        let (permission_handler, permission_rx) = permission_channel();
        let runs = SiblingToolRuns {
            denied: Arc::new(StubTool::new("tool_denied").with_output("denied ran")),
            allowed: Arc::new(StubTool::new("tool_allowed").with_output("allowed ok")),
            readonly: Arc::new(
                StubTool::new("tool_readonly")
                    .with_output("readonly ok")
                    .read_only(),
            ),
        };

        let mut tools = ToolRegistry::new();
        tools.register(Arc::clone(&runs.denied) as Arc<dyn Tool>);
        tools.register(Arc::clone(&runs.allowed) as Arc<dyn Tool>);
        tools.register(Arc::clone(&runs.readonly) as Arc<dyn Tool>);

        let wire = Arc::new(RoutingWire::new(BTreeMap::from([
            (
                "denied-worker".to_owned(),
                vec![
                    tool_call_turn(
                        "call-denied-1",
                        "tool_denied",
                        json!({ "target": "denied-1" }),
                    ),
                    text_turn("denied worker 1 done"),
                ],
            ),
            (
                "denied-worker-2".to_owned(),
                vec![
                    tool_call_turn(
                        "call-denied-2",
                        "tool_denied",
                        json!({ "target": "denied-2" }),
                    ),
                    text_turn("denied worker 2 done"),
                ],
            ),
            (
                "allowed-worker".to_owned(),
                vec![
                    tool_call_turn(
                        "call-allowed",
                        "tool_allowed",
                        json!({ "target": "allowed" }),
                    ),
                    text_turn("allowed worker done"),
                ],
            ),
            (
                "readonly-worker".to_owned(),
                vec![
                    tool_call_turn(
                        "call-readonly",
                        "tool_readonly",
                        json!({ "target": "readonly" }),
                    ),
                    text_turn("readonly worker done"),
                ],
            ),
        ])));

        let spawner = AgentSpawner::new(
            Arc::clone(&wire) as Arc<dyn Wire>,
            Arc::new(tools),
            TEST_MODEL,
        )
        .with_permission_handler(Arc::clone(&permission_handler) as Arc<dyn PermissionHandler>);
        let (team_tx, team_rx) = mpsc::unbounded_channel();
        let team = TeamHandle::new(spawner).with_event_sender(team_tx);

        Self {
            permission_handler,
            permission_rx,
            wire,
            team,
            team_rx,
            runs,
        }
    }
}

async fn spawn_worker(team: &TeamHandle, name: &str, case_label: &str) {
    let spec = SpawnSpec {
        system_prompt: Some(name.to_owned()),
        ..SpawnSpec::new(format!("run {name}"), "/workspace")
    };
    _ = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some(name.to_owned()),
                ..TeamSpawnOptions::default()
            },
            spec,
        )
        .await
        .unwrap_or_else(|err| panic!("{case_label}: failed to spawn `{name}`: {err}"));
}

async fn wait_for_queued_permissions(
    permission_rx: &PermissionRequestReceiver,
    expected: usize,
    case_label: &str,
) {
    tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        while permission_rx.len() < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let got = permission_rx.len();
        panic!(
            "{case_label}: timed out waiting for {expected} queued permission requests (got {got})"
        );
    });
    assert_eq!(
        permission_rx.len(),
        expected,
        "{case_label}: expected exactly {expected} queued permission requests"
    );
}

async fn wait_for_workers_completed(
    team_rx: &mut mpsc::UnboundedReceiver<TeamEvent>,
    expected_workers: &[&str],
    case_label: &str,
) {
    let mut completed = HashSet::new();
    let wait = tokio::time::timeout(RUN_LOOP_TEST_TIMEOUT, async {
        while completed.len() < expected_workers.len() {
            let event = team_rx.recv().await.unwrap_or_else(|| {
                panic!(
                    "{case_label}: team event channel closed before all workers completed (completed={completed:?})"
                )
            });
            if let TeamEvent::StateChanged { name, state, .. } = event {
                match state {
                    TeammateState::Completed => {
                        if expected_workers.contains(&name.as_str()) {
                            _ = completed.insert(name);
                        }
                    }
                    TeammateState::Failed(err) => {
                        panic!("{case_label}: worker `{name}` failed unexpectedly: {err}");
                    }
                    TeammateState::Cancelled => {
                        panic!("{case_label}: worker `{name}` was cancelled unexpectedly");
                    }
                    TeammateState::Running | TeammateState::Waiting => {}
                }
            }
        }
    })
    .await;
    assert!(
        wait.is_ok(),
        "{case_label}: timed out waiting for workers {expected_workers:?} to complete (completed={completed:?})"
    );
}

async fn wait_for_permission_prompt_frame(
    frames_rx: &mut mpsc::UnboundedReceiver<String>,
    tool_name: &str,
    target: &str,
    case_label: &str,
) {
    let context = format!("{case_label}: permission prompt for `{tool_name}` ({target})");
    _ = wait_for_frame(
        frames_rx,
        |frame| {
            frame.contains("Permission Required")
                && frame.contains(tool_name)
                && frame.contains(target)
        },
        &context,
    )
    .await;
}

fn assert_sibling_permission_outcomes(
    app: &App,
    wire: &RoutingWire,
    recorded: &Mutex<Vec<HookInput>>,
    runs: &SiblingToolRuns,
    snapshots: &[TeammateSnapshot],
    case: DenyCase,
) {
    let case_label = case.label;
    assert_eq!(
        runs.denied.call_count(),
        0,
        "{case_label}: denied tool must not execute"
    );
    assert_eq!(
        runs.allowed.call_count(),
        1,
        "{case_label}: allowed sibling tool must execute once"
    );
    assert_eq!(
        runs.readonly.call_count(),
        1,
        "{case_label}: read-only sibling tool must execute once"
    );
    assert!(
        app.active_permission_prompt().is_none(),
        "{case_label}: expected no active permission prompt after sibling resolution"
    );

    let fired = recorded.lock().expect("lock recorded");
    assert_sibling_prompt_wait_hooks(&fired, case);

    assert_worker_tool_result(
        wire,
        "denied-worker",
        "call-denied-1",
        true,
        "Permission denied",
        case_label,
    );
    assert_worker_tool_result(
        wire,
        "denied-worker-2",
        "call-denied-2",
        true,
        "Permission denied",
        case_label,
    );
    assert_worker_tool_result(
        wire,
        "allowed-worker",
        "call-allowed",
        false,
        "allowed ok",
        case_label,
    );
    assert_worker_tool_result(
        wire,
        "readonly-worker",
        "call-readonly",
        false,
        "readonly ok",
        case_label,
    );

    for worker in [
        "denied-worker",
        "denied-worker-2",
        "allowed-worker",
        "readonly-worker",
    ] {
        let state = snapshots
            .iter()
            .find(|snap| snap.name == worker)
            .map(|snap| &snap.state);
        assert_eq!(
            state,
            Some(&TeammateState::Completed),
            "{case_label}: worker `{worker}` final snapshot state"
        );
    }
}

fn assert_sibling_prompt_wait_hooks(fired: &[HookInput], case: DenyCase) {
    let case_label = case.label;
    let expected_tools: &[&str] = &["tool_denied", "tool_denied", "tool_allowed"];
    let expected_len = expected_tools.len();
    assert_eq!(
        fired.len(),
        expected_len,
        "{case_label}: expected {expected_len} PermissionConfirm PromptWait hooks: {fired:?}"
    );
    for (idx, expected_tool) in expected_tools.iter().copied().enumerate() {
        assert_eq!(
            fired[idx].event,
            HookEvent::PromptWait,
            "{case_label}: hook[{idx}] event"
        );
        assert_eq!(
            fired[idx].wait_kind,
            Some(PromptWaitKind::PermissionConfirm),
            "{case_label}: hook[{idx}] wait_kind"
        );
        assert_eq!(
            fired[idx].tool_name.as_deref(),
            Some(expected_tool),
            "{case_label}: hook[{idx}] tool_name"
        );
    }
}

fn assert_worker_tool_result(
    wire: &RoutingWire,
    worker: &str,
    expected_call_id: &str,
    expected_is_error: bool,
    expected_content: &str,
    case_label: &str,
) {
    let requests = wire.recorded_for(worker);
    assert_eq!(
        requests.len(),
        2,
        "{case_label}: worker `{worker}` should complete two wire turns (tool call + final turn)"
    );
    let messages = &requests[1].messages;
    let (content, is_error) = find_tool_result(&requests[1], expected_call_id).unwrap_or_else(|| {
        panic!(
            "{case_label}: worker `{worker}` missing ToolResult for `{expected_call_id}` in {messages:?}"
        )
    });
    assert_eq!(
        is_error, expected_is_error,
        "{case_label}: worker `{worker}` ToolResult is_error mismatch (content={content:?})"
    );
    if expected_is_error {
        assert!(
            content.contains(expected_content),
            "{case_label}: worker `{worker}` expected error containing {expected_content:?}, got {content:?}"
        );
    } else {
        assert_eq!(
            content, expected_content,
            "{case_label}: worker `{worker}` ToolResult content mismatch"
        );
    }
}
