use crossterm::event::KeyCode;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::hooks::PermissionDecision;
use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::super::{App, AppAction, AppStatus, SessionTarget, SessionViewState, TranscriptEntry};
use super::{key, test_app, type_text};
use crate::input::overlay::Overlay;
use crate::permissions::PendingPermissionRequest;
use crate::test_support::buffer_text;

#[test]
fn root_session_is_always_present_and_cannot_be_removed() {
    let mut app = test_app();

    assert_eq!(app.focused_target(), &SessionTarget::Root);
    assert!(app.session(&SessionTarget::Root).is_some());
    assert_eq!(app.active_session().model(), TEST_MODEL);
    assert!(app.remove_session(&SessionTarget::Root).is_none());
    assert!(
        app.insert_session(SessionTarget::Root, SessionViewState::new(TEST_MODEL_ALT))
            .is_none()
    );
    assert_eq!(app.active_session().model(), TEST_MODEL);

    let missing = SessionTarget::Subagent("missing".to_owned());
    assert!(!app.focus_session(missing));
    assert_eq!(app.focused_target(), &SessionTarget::Root);

    let worker = SessionTarget::Subagent("worker".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));
    _ = app.ensure_session(worker.clone(), SessionViewState::new("ignored-model"));
    assert_eq!(
        app.session(&worker).expect("worker exists").model(),
        TEST_MODEL_ALT
    );

    let replaced = app.insert_session(worker.clone(), SessionViewState::new("replaced-model"));
    assert_eq!(replaced.expect("previous worker").model(), TEST_MODEL_ALT);
    assert_eq!(
        app.session(&worker).expect("replaced worker").model(),
        "replaced-model"
    );

    assert!(app.focus_session(worker.clone()));
    assert_eq!(app.focused_target(), &worker);

    let removed = app.remove_session(&worker);
    assert!(removed.is_some());
    assert_eq!(app.focused_target(), &SessionTarget::Root);
    assert!(app.session(&worker).is_none());
}

#[test]
fn focusing_secondary_session_isolates_transcript_composer_usage_and_activity() {
    let mut app = test_app();

    _ = app.submit_user_message("root prompt".to_owned(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta("root answer".to_owned()));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 120,
        output_tokens: 45,
        ..Usage::default()
    }));
    type_text(&mut app, "root draft");

    assert_eq!(app.entries().len(), 2);
    assert_eq!(app.input(), "root draft");
    assert_eq!(app.usage().input_tokens, 120);
    assert_eq!(app.status(), &AppStatus::Streaming);
    assert!(app.is_busy());

    let worker = SessionTarget::Subagent("worker".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));
    let attached = SessionTarget::Attached("s2".to_owned());
    _ = app.insert_session(
        attached.clone(),
        SessionViewState::new(TEST_MODEL_ALT).with_read_only(true),
    );

    assert!(app.focus_session(worker.clone()));
    assert_eq!(app.entries(), []);
    assert_eq!(app.input(), "");
    assert_eq!(app.usage(), Usage::default());
    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(!app.is_busy());
    assert!(!app.active_session().is_read_only());

    type_text(&mut app, "worker draft");
    app.apply_agent_event(AgentEvent::TextDelta("worker output".to_owned()));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 30,
        output_tokens: 10,
        ..Usage::default()
    }));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    assert_eq!(app.input(), "worker draft");
    assert_eq!(app.usage().input_tokens, 30);
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::Assistant("worker output".to_owned())]
    );

    assert!(app.focus_session(attached.clone()));
    assert!(app.active_session().is_read_only());
    assert_eq!(app.entries(), []);
    assert_eq!(app.input(), "");
    assert_eq!(app.usage(), Usage::default());

    type_text(&mut app, "blocked prompt");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.input(), "blocked prompt");

    app.set_input("!echo hi".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.input(), "!echo hi");

    app.set_input("!!echo hi".to_owned());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo hi".to_owned(),
            inject: false,
        })
    );

    assert!(app.focus_session(SessionTarget::Root));
    assert_eq!(app.entries().len(), 2);
    assert_eq!(app.input(), "root draft");
    assert_eq!(app.usage().input_tokens, 120);
    assert_eq!(app.usage().output_tokens, 45);
    assert_eq!(app.status(), &AppStatus::Streaming);
    assert!(app.is_busy());

    let worker_view = app.session(&worker).expect("worker session preserved");
    assert_eq!(worker_view.input(), "worker draft");
    assert_eq!(worker_view.usage().input_tokens, 30);
    assert_eq!(worker_view.entries().len(), 1);
}

#[test]
fn unfocused_permission_request_stays_inactive_until_target_focused() {
    for target in [
        SessionTarget::Subagent("worker".to_owned()),
        SessionTarget::Attached("s2".to_owned()),
    ] {
        let mut app = test_app();
        _ = app.ensure_session(target.clone(), SessionViewState::new(TEST_MODEL_ALT));

        let args = json!({ "command": "cargo test" });
        let (tx, mut rx) = oneshot::channel();
        let req =
            PendingPermissionRequest::new("bash", args.clone(), Some("run tests".to_owned()), tx)
                .with_target(target.clone());
        app.enqueue_permission_request(req);

        assert!(!app.has_active_permission_overlay());
        assert!(app.active_permission_prompt().is_none());
        assert!(app.has_unfocused_pending_permission());
        let pending = app
            .pending_permission_for(&target)
            .expect("pending permission for target");
        assert_eq!(pending.tool_name, "bash");
        assert_eq!(pending.arguments, args);
        assert_eq!(pending.reason.as_deref(), Some("run tests"));
        assert!(app.pending_permission_for(&SessionTarget::Root).is_none());

        let root_frame = render_frame_text(&app, 90, 24);
        assert!(
            !root_frame.contains("Permission Required"),
            "unfocused permission must not render over Root: {target:?}"
        );

        _ = app.handle_key(key('y'));
        _ = app.handle_key(key('n'));
        assert_eq!(app.input(), "yn");
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

        assert!(app.focus_session(target.clone()));
        assert!(app.has_active_permission_overlay());
        let (first_id, tool_name, active_args, reason) = app
            .active_permission_prompt()
            .expect("active prompt on focused target");
        assert_eq!(tool_name, "bash");
        assert_eq!(active_args, &args);
        assert_eq!(reason, Some("run tests"));
        assert!(!app.has_unfocused_pending_permission());

        assert!(app.focus_session(target.clone()));
        assert_eq!(
            app.active_permission_prompt().map(|(id, ..)| id),
            Some(first_id)
        );

        let target_frame = render_frame_text(&app, 90, 24);
        assert!(
            target_frame.contains("Permission Required"),
            "focused target permission should render as active: {target:?}"
        );

        assert!(app.focus_session(SessionTarget::Root));
        assert!(!app.has_active_permission_overlay());
        assert!(app.active_permission_prompt().is_none());
        assert!(app.has_unfocused_pending_permission());
        assert!(app.pending_permission_for(&target).is_some());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

        assert!(app.focus_session(target.clone()));
        assert!(app.has_active_permission_overlay());
        _ = app.handle_key(key('y'));
        assert_eq!(rx.try_recv(), Ok(PermissionDecision::Allow));
        assert!(!app.has_active_permission_overlay());
        assert!(app.pending_permission_for(&target).is_none());
        assert!(!app.has_unfocused_pending_permission());
    }
}

#[test]
fn multi_target_queue_scans_past_unfocused_and_isolates_session_permission_caches() {
    let mut app = test_app();
    let worker = SessionTarget::Subagent("worker".to_owned());
    let attached = SessionTarget::Attached("s2".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));
    _ = app.ensure_session(attached.clone(), SessionViewState::new(TEST_MODEL_ALT));

    let args = json!({ "command": "cargo check" });
    let (worker_tx, mut worker_rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", args.clone(), None, worker_tx)
            .with_target(worker.clone()),
    );

    let (first_root_tx, mut first_root_rx) = oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        args.clone(),
        None,
        first_root_tx,
    ));
    let (second_root_tx, mut second_root_rx) = oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        args.clone(),
        None,
        second_root_tx,
    ));

    assert!(app.has_active_permission_overlay());
    assert!(app.has_unfocused_pending_permission());

    _ = app.handle_key(key('a'));
    assert_eq!(first_root_rx.try_recv(), Ok(PermissionDecision::Allow));
    assert_eq!(second_root_rx.try_recv(), Ok(PermissionDecision::Allow));
    assert_eq!(worker_rx.try_recv(), Err(TryRecvError::Empty));

    let (attached_tx, mut attached_rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", args.clone(), None, attached_tx)
            .with_target(attached.clone()),
    );
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));

    assert!(app.focus_session(attached));
    assert!(app.has_active_permission_overlay());
    assert_eq!(
        app.active_permission_prompt().map(|(_, tool, ..)| tool),
        Some("bash")
    );
    assert_eq!(worker_rx.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));

    _ = app.handle_key(key('n'));
    assert_eq!(attached_rx.try_recv(), Ok(PermissionDecision::Deny));

    assert!(app.focus_session(worker));
    assert!(app.has_active_permission_overlay());
    _ = app.handle_key(key('y'));
    assert_eq!(worker_rx.try_recv(), Ok(PermissionDecision::Allow));
}

#[test]
fn remove_session_and_turn_completion_cancel_only_target_permissions() {
    let mut app = test_app();
    let worker = SessionTarget::Subagent("worker".to_owned());
    let attached = SessionTarget::Attached("s2".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));
    _ = app.ensure_session(attached.clone(), SessionViewState::new(TEST_MODEL_ALT));

    let (worker_active_tx, mut worker_active_rx) = oneshot::channel();
    let (worker_queued_tx, mut worker_queued_rx) = oneshot::channel();
    let (attached_tx, mut attached_rx) = oneshot::channel();
    let (root_tx, mut root_rx) = oneshot::channel();

    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "ls" }),
        None,
        root_tx,
    ));
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "pwd" }), None, attached_tx)
            .with_target(attached.clone()),
    );

    assert!(app.focus_session(worker.clone()));
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "w1" }), None, worker_active_tx)
            .with_target(worker.clone()),
    );
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "w2" }), None, worker_queued_tx)
            .with_target(worker.clone()),
    );
    assert!(app.has_active_permission_overlay());

    assert!(app.remove_session(&worker).is_some());
    assert_eq!(worker_active_rx.try_recv(), Ok(PermissionDecision::Deny));
    assert_eq!(worker_queued_rx.try_recv(), Ok(PermissionDecision::Deny));
    assert_eq!(app.focused_target(), &SessionTarget::Root);
    assert!(app.has_active_permission_overlay());
    assert_eq!(root_rx.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    assert_eq!(root_rx.try_recv(), Ok(PermissionDecision::Deny));
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));
    assert!(app.pending_permission_for(&attached).is_some());

    let (root_err_tx, mut root_err_rx) = oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "err" }),
        None,
        root_err_tx,
    ));
    app.apply_agent_event(AgentEvent::Error("boom".to_owned()));
    assert_eq!(root_err_rx.try_recv(), Ok(PermissionDecision::Deny));
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));

    let (root_int_tx, mut root_int_rx) = oneshot::channel();
    app.enqueue_permission_request(PendingPermissionRequest::new(
        "bash",
        json!({ "command": "int" }),
        None,
        root_int_tx,
    ));
    app.interrupt_active_turn();
    assert_eq!(root_int_rx.try_recv(), Ok(PermissionDecision::Deny));
    assert_eq!(attached_rx.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn focus_switch_behind_non_permission_overlay_and_cancelled_receiver_filtering() {
    let mut app = test_app();
    let worker = SessionTarget::Subagent("worker".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));

    let (dropped_tx, dropped_rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "stale" }), None, dropped_tx)
            .with_target(worker.clone()),
    );
    drop(dropped_rx);
    assert!(app.pending_permission_for(&worker).is_none());
    assert!(!app.has_unfocused_pending_permission());

    let (live_tx, mut live_rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "live" }), None, live_tx)
            .with_target(worker.clone()),
    );
    assert!(app.has_unfocused_pending_permission());

    app.open_overlay(Overlay::info("Help", "body", false));
    assert!(app.focus_session(worker.clone()));
    assert!(!app.has_active_permission_overlay());
    assert!(matches!(app.overlay(), Some(Overlay::Info { .. })));

    _ = app.handle_key(key(KeyCode::Esc));
    assert!(app.has_active_permission_overlay());
    assert_eq!(
        app.active_permission_prompt().map(|(_, tool, ..)| tool),
        Some("bash")
    );
    _ = app.handle_key(key('y'));
    assert_eq!(live_rx.try_recv(), Ok(PermissionDecision::Allow));
}

fn render_frame_text(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(app, frame))
        .expect("draw frame");
    buffer_text(terminal.backend().buffer())
}
