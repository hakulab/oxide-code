use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode};
use futures_util::stream;
use ox_core::agent::RunOptions;
use ox_core::hooks::{
    HookConfig, HookErrorPolicy, HookEvent, HookInput, HookRunner, PromptWaitKind,
};
use ox_core::message::ToolSpec;
use ox_core::test_support::{AgentTestBuilder, text_turn, tool_call_turn};
use ox_core::tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::{run_loop, spawn_prompt_wait_hooks};
use super::{QuitOnRenderBackend, RUN_LOOP_TEST_TIMEOUT, TestHost};
use crate::app::{ToolCallStatus, TranscriptEntry};
use crate::permissions::permission_channel;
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

fn sh_hook(event: HookEvent, matcher: Option<&str>, script: &str) -> HookConfig {
    HookConfig {
        event,
        matchers: matcher.map(str::to_owned).into_iter().collect(),
        command: vec!["sh".into(), "-c".into(), script.into()],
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
    let (handler, permission_rx) = permission_channel();
    let mut app = test_app()
        .with_cwd("/workspace")
        .with_session_id("session-perm")
        .with_permission_receiver(permission_rx);

    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some("echo_tool"),
        r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask","permissionDecisionReason":"needs approval"}}\n'"#,
    )]);
    let agent = AgentTestBuilder::new(".")
        .turns([
            tool_call_turn("c1", "echo_tool", json!({ "msg": "hello" })),
            text_turn("all good"),
        ])
        .tools(echo_tool_registry("echo_tool"))
        .build()
        .with_hooks(hooks)
        .with_permission_handler(handler);

    let (tx, mut rx) = mpsc::unbounded_channel::<io::Result<Event>>();
    let recorded = Arc::new(Mutex::new(Vec::<HookInput>::new()));
    let recorded_cb = Arc::clone(&recorded);

    let tx_render = tx.clone();
    let sent_approval = Arc::new(Mutex::new(false));
    let backend = QuitOnRenderBackend::new(80, 16, tx.clone(), move |text| {
        if text.contains("Permission Required") {
            let mut flag = sent_approval.lock().expect("lock approval flag");
            if !*flag {
                *flag = true;
                _ = tx_render.send(Ok(Event::Key(key(KeyCode::Tab))));
                _ = tx_render.send(Ok(Event::Resize(82, 16)));
                _ = tx_render.send(Ok(Event::Key(key('y'))));
            }
            return false;
        }
        text.contains("all good") && !text.contains("Thinking...")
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

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            name,
            status: ToolCallStatus::Ok(_),
            ..
        } if name == "echo_tool"
    )));

    let fired = recorded.lock().expect("lock recorded");
    assert_eq!(
        fired.len(),
        2,
        "expected PermissionConfirm then IdlePrompt: {fired:?}"
    );
    assert_eq!(fired[0].wait_kind, Some(PromptWaitKind::PermissionConfirm));
    assert_eq!(fired[0].tool_name.as_deref(), Some("echo_tool"));
    assert_eq!(fired[0].tool_input, Some(json!({ "msg": "hello" })));
    assert_eq!(fired[0].reason.as_deref(), Some("needs approval"));
    assert_eq!(fired[1].wait_kind, Some(PromptWaitKind::IdlePrompt));
}

#[tokio::test]
async fn permission_confirm_allows_tool_on_default_enter_and_fires_prompt_wait_once() {
    let (handler, permission_rx) = permission_channel();
    let mut app = test_app().with_permission_receiver(permission_rx);

    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some("echo_tool"),
        r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask"}}\n'"#,
    )]);
    let agent = AgentTestBuilder::new(".")
        .turns([
            tool_call_turn("c1", "echo_tool", json!({ "msg": "allow me" })),
            text_turn("allowed"),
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
                _ = tx_render.send(Ok(Event::Key(key(KeyCode::Enter))));
            }
            return false;
        }
        text.contains("allowed") && !text.contains("Thinking...")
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

    assert!(app.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::ToolCall {
            name,
            status: ToolCallStatus::Ok(msg),
            ..
        } if name == "echo_tool" && msg.contains("allow me")
    )));

    let fired = recorded.lock().expect("lock recorded");
    assert_eq!(
        fired.len(),
        2,
        "expected PermissionConfirm then IdlePrompt: {fired:?}"
    );
    assert_eq!(fired[0].wait_kind, Some(PromptWaitKind::PermissionConfirm));
    assert_eq!(fired[1].wait_kind, Some(PromptWaitKind::IdlePrompt));
}

#[tokio::test]
async fn auto_resolved_permissions_never_open_dialog_or_fire_permission_prompt_wait() {
    for (decision, expected_ok) in [("allow", true), ("deny", false)] {
        let (handler, permission_rx) = permission_channel();
        let mut app = test_app().with_permission_receiver(permission_rx);

        let script =
            format!(r#"printf '{{"hookSpecificOutput":{{"permissionDecision":"{decision}"}}}}\n'"#);
        let hooks = HookRunner::new(vec![sh_hook(
            HookEvent::PermissionRequest,
            Some("echo_tool"),
            &script,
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

#[tokio::test]
async fn slow_prompt_wait_hook_does_not_block_or_delay_loop_exit() {
    let mut app = test_app().with_cwd("/workspace");
    let agent = AgentTestBuilder::new(".")
        .turns([text_turn("fast")])
        .build();
    let hooks = HookRunner::new(vec![sh_hook(HookEvent::PromptWait, None, "sleep 2")]);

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
        started.elapsed() < Duration::from_secs(1),
        "slow PromptWait hook must not delay run_loop exit (elapsed: {:?})",
        started.elapsed()
    );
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

    let hooks = HookRunner::new(vec![sh_hook(
        HookEvent::PermissionRequest,
        Some("bash"),
        r#"printf '{"hookSpecificOutput":{"permissionDecision":"ask"}}\n'"#,
    )]);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(
        ox_core::test_support::StubTool::new("echo_tool").read_only(),
    ));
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
        Some(crate::input::overlay::Overlay::Palette { .. })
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
    while permission_rx.is_empty() {
        tokio::task::yield_now().await;
    }

    let check2 = tokio::spawn(async move {
        let args = json!({ "path": "second.txt" });
        let req = ox_core::agent::PermissionRequest::new("write", &args)
            .with_reason(Some("second reason"));
        ox_core::agent::PermissionHandler::check(handler.as_ref(), &req).await
    });
    while permission_rx.len() < 2 {
        tokio::task::yield_now().await;
    }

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
