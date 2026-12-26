use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::hooks::PermissionDecision;
use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::{key, test_app, type_text};
use crate::app::{App, AppStatus, SessionTarget, SessionViewState, TranscriptEntry};
use crate::permissions::PendingPermissionRequest;
use crate::test_support::buffer_text;

fn render_frame_text(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(app, frame))
        .expect("draw frame");
    buffer_text(terminal.backend().buffer())
}

#[test]
fn root_session_is_always_present_and_cannot_be_removed() {
    let mut app = test_app();

    assert_eq!(app.focused_target(), &SessionTarget::Root);
    assert!(app.session(&SessionTarget::Root).is_some());
    assert_eq!(app.active_session().model(), TEST_MODEL);
    assert!(app.remove_session(&SessionTarget::Root).is_none());
    assert!(app.session(&SessionTarget::Root).is_some());

    let missing = SessionTarget::Subagent("missing".to_owned());
    assert!(!app.focus_session(missing));
    assert_eq!(app.focused_target(), &SessionTarget::Root);

    let worker = SessionTarget::Subagent("worker".to_owned());
    _ = app.ensure_session(worker.clone(), SessionViewState::new(TEST_MODEL_ALT));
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

        let (tx, mut rx) = oneshot::channel();
        let req = PendingPermissionRequest::new(
            "bash",
            json!({ "command": "cargo test" }),
            Some("run tests".to_owned()),
            tx,
        )
        .with_target(target.clone());
        app.enqueue_permission_request(req);

        assert!(!app.has_active_permission_overlay());
        assert!(app.active_permission_prompt().is_none());
        assert!(app.has_unfocused_pending_permission());
        assert!(app.pending_permission_for(&target).is_some());
        assert!(app.pending_permission_for(&SessionTarget::Root).is_none());

        let root_frame = render_frame_text(&app, 90, 24);
        assert!(
            !root_frame.contains("Permission Required"),
            "unfocused permission must not render over Root: {target:?}"
        );

        // Keystrokes in Root must go to Root's composer and never resolve the unfocused prompt.
        _ = app.handle_key(key('y'));
        _ = app.handle_key(key('n'));
        assert_eq!(app.input(), "yn");
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

        // Focusing the target activates its pending permission overlay.
        assert!(app.focus_session(target.clone()));
        assert!(app.has_active_permission_overlay());
        assert!(app.active_permission_prompt().is_some());
        assert!(!app.has_unfocused_pending_permission());

        let target_frame = render_frame_text(&app, 90, 24);
        assert!(
            target_frame.contains("Permission Required"),
            "focused target permission should render as active: {target:?}"
        );

        // Switching back to Root before resolution re-parks the permission without resolving it.
        assert!(app.focus_session(SessionTarget::Root));
        assert!(!app.has_active_permission_overlay());
        assert!(app.active_permission_prompt().is_none());
        assert!(app.has_unfocused_pending_permission());
        assert!(app.pending_permission_for(&target).is_some());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));

        // Re-focusing the target allows keystrokes to resolve it.
        assert!(app.focus_session(target.clone()));
        assert!(app.has_active_permission_overlay());
        _ = app.handle_key(key('y'));
        assert_eq!(rx.try_recv(), Ok(PermissionDecision::Allow));
        assert!(!app.has_active_permission_overlay());
        assert!(app.pending_permission_for(&target).is_none());
        assert!(!app.has_unfocused_pending_permission());
    }
}
