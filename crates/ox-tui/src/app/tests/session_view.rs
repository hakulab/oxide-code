use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ox_core::agent::{AgentEvent, AgentStopReason, SteeringMode, SteeringOrigin};
use ox_core::client::{ReasoningEffort, StopReason, Usage};
use ox_core::hooks::PermissionDecision;
use ox_core::message::Message;
use ox_core::session::SessionStore;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::super::{
    App, AppAction, AppStatus, FullscreenMode, SessionTarget, SessionViewState, TaskId,
    TranscriptEntry,
};
use super::{ctrl, key, test_app, type_text};
use crate::input::overlay::Overlay;
use crate::notices::NoticeSeverity;
use crate::permissions::PendingPermissionRequest;
use crate::render::hit_map::HitTarget;
use crate::style::config::{LayoutSlot, load_builtin_tui_preset, resolve_tui_config};
use crate::test_support::{buffer_text, plugin_task_started};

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
    app.apply_agent_event_for(&worker, AgentEvent::TextDelta("worker output".to_owned()));
    app.apply_agent_event_for(
        &worker,
        AgentEvent::TurnUsage(Usage {
            input_tokens: 30,
            output_tokens: 10,
            ..Usage::default()
        }),
    );
    app.apply_agent_event_for(
        &worker,
        AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        },
    );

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

#[test]
fn apply_agent_event_for_isolates_root_and_subagent_streams() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Running,
        None,
    )));
    assert!(app.focus_subagent("worker"));

    app.apply_agent_event(AgentEvent::TextDelta("root chunk".to_owned()));
    assert_eq!(app.entries(), &[]);
    assert_eq!(
        app.session(&SessionTarget::Root).expect("root").entries(),
        &[TranscriptEntry::Assistant("root chunk".to_owned())]
    );

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".to_owned(),
        event: AgentEvent::TextDelta("worker chunk".to_owned()),
    });
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::Assistant("worker chunk".to_owned())]
    );
    assert_eq!(
        app.session(&SessionTarget::Root).expect("root").entries(),
        &[TranscriptEntry::Assistant("root chunk".to_owned())]
    );

    app.apply_team_event(TeamEvent::TurnCost {
        name: "worker".to_owned(),
        cost_micros: 500,
    });
    assert_eq!(
        app.session(&SessionTarget::Root)
            .expect("root")
            .usage
            .session_cost_micros,
        Some(500)
    );
    assert_eq!(app.active_session().usage.session_cost_micros, Some(500));

    app.apply_agent_event_for(
        &SessionTarget::Subagent("missing".to_owned()),
        AgentEvent::TextDelta("ignored".to_owned()),
    );
    assert_eq!(app.entries().len(), 1);
}

#[test]
fn focus_subagent_hydrates_idle_running_and_fresh_sessions_without_duplicates() {
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    let (s_idle, s_run, s_fresh) = {
        let s = store.lock().expect("lock store");
        let idle = s
            .create_session("s-idle", "idle", TEST_MODEL_ALT, "/work")
            .expect("create s-idle");
        s.append_message(&idle.id, &Message::user("persisted q1"))
            .expect("append q1");
        s.append_message(&idle.id, &Message::assistant("persisted a1"))
            .expect("append a1");

        let run = s
            .create_session("s-run", "run", TEST_MODEL_ALT, "/work")
            .expect("create s-run");
        s.append_message(&run.id, &Message::user("turn 1 q"))
            .expect("append t1 q");
        s.append_message(&run.id, &Message::assistant("turn 1 a"))
            .expect("append t1 a");

        let fresh = s
            .create_session("s-fresh", "fresh", TEST_MODEL_ALT, "/work")
            .expect("create s-fresh");
        (idle.id, run.id, fresh.id)
    };

    let mut app = test_app().with_session_store(Arc::clone(&store));

    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "idle-worker",
        TeammateState::Waiting,
        Some(&s_idle),
    )));
    assert!(app.focus_subagent("idle-worker"));
    assert_eq!(app.entries().len(), 2);
    assert!(matches!(app.entries()[0], TranscriptEntry::User(_)));
    assert_eq!(
        app.entries()[1],
        TranscriptEntry::Assistant("persisted a1".to_owned())
    );

    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "run-worker",
        TeammateState::Running,
        Some(&s_run),
    )));
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "run-worker".to_owned(),
        event: AgentEvent::TextDelta("turn 1 a".to_owned()),
    });
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "run-worker".to_owned(),
        event: AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: Vec::new(),
        },
    });
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "run-worker".to_owned(),
        event: AgentEvent::ThinkingDelta("turn 2 thinking".to_owned()),
    });
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "run-worker".to_owned(),
        event: AgentEvent::TextDelta("turn 2 live".to_owned()),
    });
    assert!(app.focus_subagent("run-worker"));
    assert_eq!(app.entries().len(), 4);
    assert_eq!(
        app.entries()[1],
        TranscriptEntry::Assistant("turn 1 a".to_owned())
    );
    assert_eq!(
        app.entries()[2],
        TranscriptEntry::Thinking("turn 2 thinking".to_owned())
    );
    assert_eq!(
        app.entries()[3],
        TranscriptEntry::Assistant("turn 2 live".to_owned())
    );

    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "fresh-worker",
        TeammateState::Running,
        Some(&s_fresh),
    )));
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "fresh-worker".to_owned(),
        event: AgentEvent::TextDelta("first live token".to_owned()),
    });
    assert!(app.focus_subagent("fresh-worker"));
    assert_eq!(
        app.entries(),
        &[TranscriptEntry::Assistant("first live token".to_owned())]
    );
}

#[test]
fn hydrating_failed_subagent_preserves_trailing_failure_entry() {
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    let s_failed = {
        let s = store.lock().expect("lock store");
        let failed = s
            .create_session("s-failed", "failed", TEST_MODEL_ALT, "/work")
            .expect("create s-failed");
        s.append_message(&failed.id, &Message::user("before crash"))
            .expect("append failed q");
        s.append_message(&failed.id, &Message::assistant("partial reply"))
            .expect("append failed a");
        failed.id
    };

    let mut app = test_app().with_session_store(store);
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "failed-worker",
        TeammateState::Running,
        Some(&s_failed),
    )));
    app.apply_team_event(TeamEvent::StateChanged {
        name: "failed-worker".to_owned(),
        model: TEST_MODEL_ALT.to_owned(),
        state: TeammateState::Failed("crash".to_owned()),
        turns: 1,
        session_id: Some(s_failed),
    });
    assert!(app.focus_subagent("failed-worker"));
    assert_eq!(app.entries().len(), 3);
    assert_eq!(
        app.entries()[1],
        TranscriptEntry::Assistant("partial reply".to_owned())
    );
    assert_eq!(
        app.entries()[2],
        TranscriptEntry::System("error: crash".to_owned())
    );
}

#[test]
fn task_strip_enter_focuses_subagent_and_opens_preview_only_for_plugin_tasks() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Running,
        None,
    )));
    app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-1", "shell", "build", None,
    ));

    assert!(!app.open_task_preview(0));
    assert!(app.fullscreen().is_none());

    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(app.fullscreen().is_none());
    assert_eq!(
        app.focused_target(),
        &SessionTarget::Subagent("worker".to_owned())
    );

    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Down)), None);
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::TaskPreview(state)) if state.task_id == TaskId::Plugin {
            plugin_name: "tools".into(),
            task_id: "job-1".into(),
        }
    ));
}

#[test]
fn subagent_composer_submit_steering_and_attachments() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Waiting,
        None,
    )));
    assert!(app.focus_subagent("worker"));

    let waiting_frame = render_frame_text(&app, 90, 14);
    assert!(waiting_frame.contains("← Root › subagent: worker (waiting)"));
    assert!(waiting_frame.contains("[Esc back]"));
    assert!(waiting_frame.contains("Message worker..."));

    type_text(&mut app, "hello waiting");
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(
        app.focused_target(),
        &SessionTarget::Subagent("worker".to_owned())
    );
    assert_eq!(app.input(), "hello waiting");

    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SendSubagentMessage {
            to: "worker".to_owned(),
            body: "hello waiting".to_owned(),
        })
    );
    assert_eq!(app.entries(), []);
    app.record_sent_subagent_message("worker", "hello waiting");
    assert_eq!(app.entries().len(), 1);
    assert!(matches!(app.entries()[0], TranscriptEntry::User(_)));

    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.focused_target(), &SessionTarget::Root);

    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker".to_owned(),
        model: TEST_MODEL_ALT.to_owned(),
        state: TeammateState::Running,
        turns: 1,
        session_id: None,
    });
    assert!(app.focus_subagent("worker"));
    let running_frame = render_frame_text(&app, 90, 14);
    assert!(running_frame.contains("Steer worker..."));

    type_text(&mut app, "steer now");
    assert_eq!(
        app.handle_key(ctrl(KeyCode::Enter)),
        Some(AppAction::SendSubagentMessage {
            to: "worker".to_owned(),
            body: "steer now".to_owned(),
        })
    );
    app.record_sent_subagent_message("worker", "steer now");
    assert_eq!(app.entries().len(), 1);
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".to_owned(),
        event: AgentEvent::SteeringInjected {
            message: Message::user("steer now"),
            mode: SteeringMode::Queue,
            origin: SteeringOrigin::User,
        },
    });
    assert_eq!(app.entries().len(), 2);

    app.attach_bytes(b"\x89PNG", "image/png", Some("shot.png".to_owned()));
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(
        app.notices().primary().map(|n| n.severity),
        Some(NoticeSeverity::Warn)
    );
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(app.input(), "");
}

#[test]
fn subagent_ctrl_c_esc_and_slash_commands() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Running,
        None,
    )));
    assert!(app.focus_subagent("worker"));

    assert_eq!(
        app.handle_key(ctrl('c')),
        Some(AppAction::CancelTask(TaskId::Subagent("worker".to_owned())))
    );

    for blocked in [
        "/clear", "/compact", "/rewind", "/model", "/diff", "!echo hi",
    ] {
        app.remove_notice("session.root_only");
        app.set_input(blocked.to_owned());
        assert_eq!(
            app.handle_key(key(KeyCode::Enter)),
            None,
            "expected `{blocked}` to be blocked on subagent"
        );
        assert!(app.fullscreen().is_none());
        assert!(app.overlay().is_none());
        assert_eq!(
            app.notices().primary().map(|n| n.severity),
            Some(NoticeSeverity::Info),
            "expected info notice for `{blocked}`"
        );
    }
    app.set_input("!!echo local".to_owned());
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::RunShell {
            command: "echo local".to_owned(),
            inject: false,
        })
    );
    app.set_input("/help".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(matches!(app.overlay(), Some(Overlay::Help { .. })));
    _ = app.handle_key(key(KeyCode::Esc));

    app.set_input("!".to_owned());
    assert_eq!(app.handle_key(key(KeyCode::Esc)), None);
    assert_eq!(app.input(), "");
    assert_eq!(
        app.focused_target(),
        &SessionTarget::Subagent("worker".to_owned())
    );

    let (perm_tx, mut perm_rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "rm -rf /tmp/x" }), None, perm_tx)
            .with_target(SessionTarget::Subagent("worker".to_owned())),
    );
    assert!(app.has_active_permission_overlay());

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker".to_owned(),
        event: AgentEvent::Error("boom".to_owned()),
    });
    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker".to_owned(),
        model: TEST_MODEL_ALT.to_owned(),
        state: TeammateState::Failed("boom".to_owned()),
        turns: 2,
        session_id: None,
    });
    assert!(app.active_session().is_read_only());
    assert_eq!(perm_rx.try_recv(), Ok(PermissionDecision::Deny));
    let error_count = app
        .entries()
        .iter()
        .filter(|e| matches!(e, TranscriptEntry::System(msg) if msg == "error: boom"))
        .count();
    assert_eq!(error_count, 1);

    type_text(&mut app, "blocked after fail");
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    app.set_input(String::new());
    assert_eq!(app.handle_key(ctrl('c')), None);
    assert_eq!(app.handle_key(ctrl('c')), Some(AppAction::Quit));
}

#[test]
fn root_only_keybindings_and_mouse_actions_are_blocked_on_focused_subagent() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Waiting,
        None,
    )));
    assert!(app.focus_subagent("worker"));

    let frame = render_frame_text(&app, 90, 14);
    assert!(!frame.contains("Recent sessions"));

    let blocked_sequences: &[(&str, &[KeyEvent])] = &[
        (
            "Shift+Tab",
            &[KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)],
        ),
        (
            "Alt+M",
            &[KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT)],
        ),
        (
            "Alt+T",
            &[KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT)],
        ),
        (
            "Alt+S",
            &[KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT)],
        ),
        ("Ctrl+B Ctrl+B", &[ctrl('b'), ctrl('b')]),
        ("Ctrl+X Ctrl+D", &[ctrl('x'), ctrl('d')]),
    ];
    for &(label, events) in blocked_sequences {
        app.remove_notice("session.root_only");
        for &event in events {
            assert_eq!(
                app.handle_key(event),
                None,
                "{label} must not emit an action on subagent"
            );
        }
        assert!(app.overlay().is_none(), "{label} must not open overlay");
        assert!(
            app.fullscreen().is_none(),
            "{label} must not open fullscreen"
        );
        assert_eq!(
            app.notices().primary().map(|n| n.severity),
            Some(NoticeSeverity::Info),
            "{label} must show root-only info notice"
        );
    }

    app.remove_notice("session.root_only");
    assert_eq!(app.cycle_session_mode(), None);
    assert_eq!(
        app.notices().primary().map(|n| n.severity),
        Some(NoticeSeverity::Info)
    );
}

#[test]
fn unknown_subagent_permission_routes_to_root_and_uses_root_cache() {
    let mut app = test_app();
    let (tx, mut rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "ls" }), None, tx)
            .with_target(SessionTarget::Subagent("foreground-worker".to_owned())),
    );
    assert!(app.has_active_permission_overlay());
    assert_eq!(
        app.active_permission_prompt().map(|(_, tool, ..)| tool),
        Some("bash")
    );
    _ = app.handle_key(key('a'));
    assert_eq!(rx.try_recv(), Ok(PermissionDecision::Allow));

    let (tx2, mut rx2) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "ls" }), None, tx2)
            .with_target(SessionTarget::Subagent("foreground-worker".to_owned())),
    );
    assert!(!app.has_active_permission_overlay());
    assert_eq!(rx2.try_recv(), Ok(PermissionDecision::Allow));
}

#[test]
fn clicking_unfocused_permission_badge_hydrates_subagent_and_focuses_composer() {
    let store = Arc::new(Mutex::new(SessionStore::open_in_memory().expect("store")));
    let child_id = {
        let s = store.lock().expect("lock store");
        let child = s
            .create_session("s-badge", "badge", TEST_MODEL_ALT, "/work")
            .expect("create s-badge");
        s.append_message(&child.id, &Message::user("persisted prompt"))
            .expect("append user");
        s.append_message(&child.id, &Message::assistant("persisted reply"))
            .expect("append assistant");
        child.id
    };

    let mut app = test_app().with_session_store(store);
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "worker",
        TeammateState::Running,
        Some(&child_id),
    )));
    let (tx, mut rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "pwd" }), None, tx)
            .with_target(SessionTarget::Subagent("worker".to_owned())),
    );

    _ = render_frame_text(&app, 90, 14);
    let expected_hit = HitTarget::FocusPendingPermission(SessionTarget::Subagent("worker".into()));
    let (col, row) = (0u16..14)
        .find_map(|r| {
            (0u16..90).find_map(|c| {
                (app.hit_map().borrow().hit_test(c, r).as_ref() == Some(&expected_hit))
                    .then_some((c, r))
            })
        })
        .expect("unfocused permission badge hit cell");
    let click_down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let click_up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        ..click_down
    };
    _ = app.handle_mouse(click_down);
    _ = app.handle_mouse(click_up);

    assert_eq!(
        app.focused_target(),
        &SessionTarget::Subagent("worker".to_owned())
    );
    assert_eq!(app.entries().len(), 2);
    assert!(app.has_active_permission_overlay());
    _ = app.handle_key(key('y'));
    assert_eq!(rx.try_recv(), Ok(PermissionDecision::Allow));
}

#[test]
fn daemon_subagent_is_read_only_and_ascii_breadcrumb_and_badges_render() {
    let ascii_preset = load_builtin_tui_preset("ascii").expect("ascii preset");
    let mut ascii_cfg = resolve_tui_config(None, Some(&ascii_preset), &toml::Table::new())
        .expect("resolve ascii preset");
    ascii_cfg.layout.slots = vec![
        LayoutSlot::Header,
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ];
    let mut app = test_app().with_tui_config(ascii_cfg).with_daemon_mode(true);
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "daemon-w",
        TeammateState::Running,
        None,
    )));

    let (tx, _rx) = oneshot::channel();
    app.enqueue_permission_request(
        PendingPermissionRequest::new("bash", json!({ "command": "ls" }), None, tx)
            .with_target(SessionTarget::Subagent("daemon-w".to_owned())),
    );
    assert_eq!(app.unfocused_pending_permission_count(), 1);
    assert_eq!(
        app.unfocused_pending_permission_targets(),
        vec![SessionTarget::Subagent("daemon-w".to_owned())]
    );
    let root_frame = render_frame_text(&app, 90, 14);
    assert!(root_frame.contains("! daemon-w needs permission"));
    assert!(root_frame.contains("[! perm]"));

    assert!(app.focus_subagent("daemon-w"));
    assert!(app.active_session().is_read_only());
    _ = app.handle_key(key('y'));

    let sub_frame = render_frame_text(&app, 90, 14);
    assert!(sub_frame.contains("<- Root > subagent: daemon-w"));
    assert!(sub_frame.contains("Read-only (daemon subagent, Esc to return to Root)"));
}

#[test]
fn deferred_eviction_keeps_focused_subagent_until_focus_switches_away() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
        "first",
        TeammateState::Completed,
        None,
    )));
    assert!(app.focus_subagent("first"));

    for idx in 1..=7 {
        app.apply_team_event(TeamEvent::Spawned(subagent_snapshot(
            &format!("later-{idx}"),
            TeammateState::Completed,
            None,
        )));
    }
    assert_eq!(
        app.focused_target(),
        &SessionTarget::Subagent("first".to_owned())
    );
    assert!(
        app.session(&SessionTarget::Subagent("first".to_owned()))
            .is_some()
    );

    assert!(app.focus_session(SessionTarget::Root));
    assert!(
        app.session(&SessionTarget::Subagent("first".to_owned()))
            .is_none()
    );
}

fn subagent_snapshot(
    name: &str,
    state: TeammateState,
    session_id: Option<&str>,
) -> TeammateSnapshot {
    TeammateSnapshot {
        name: name.to_owned(),
        description: format!("work for {name}"),
        profile: Some("worker".to_owned()),
        model: TEST_MODEL_ALT.to_owned(),
        reasoning_effort: Some(ReasoningEffort::Medium),
        context_window: Some(64_000),
        usage: Usage::default(),
        lifecycle: SpawnLifecycle::Persistent,
        state,
        turns: 1,
        session_id: session_id.map(str::to_owned),
    }
}

fn render_frame_text(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(app, frame))
        .expect("draw frame");
    buffer_text(terminal.backend().buffer())
}
