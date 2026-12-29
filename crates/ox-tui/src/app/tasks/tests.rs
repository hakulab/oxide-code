use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::TEST_MODEL;

use super::{App, MAX_FINISHED_TASKS, SessionTarget, TaskId, TaskKind, TranscriptEntry};
use crate::app::{EntryViewerSource, FullscreenMode};
use crate::test_support::plugin_task_started;

#[test]
fn team_event_max_turns_reached_surfaces_in_app_task_record() {
    let mut app = App::new(TEST_MODEL);
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-2".into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        description: "run".into(),
        lifecycle: SpawnLifecycle::OneShot,
        state: TeammateState::Running,
        turns: 0,
        session_id: None,
    }));
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-2".into(),
        event: AgentEvent::Done {
            reason: AgentStopReason::MaxTurnsReached,
            turns: 3,
            messages: Vec::new(),
        },
    });
    assert!(matches!(
        app.tasks.records()[0].kind,
        TaskKind::Subagent { turns: 3, .. }
    ));
    assert!(matches!(
        app.session(&SessionTarget::Subagent("worker-2".into()))
            .expect("worker-2 session")
            .entries()
            .last(),
        Some(TranscriptEntry::System(msg)) if msg == "max turns (3) reached"
    ));
}

#[test]
fn handle_task_preview_page_up_and_page_down_scroll_viewport() {
    let mut app = App::new(TEST_MODEL);
    app.apply_plugin_task_event(plugin_task_started(
        "demo",
        "t-scroll",
        "shell",
        "scroll-demo",
        None,
    ));
    assert!(app.open_task_preview(0));

    if let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() {
        state.scroll.set_viewport_height(10);
    }

    _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    let after_up = match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
        other => panic!("expected TaskPreview, got {other:?}"),
    };
    assert!(after_up > 0, "PageUp should scroll upward from bottom");

    _ = app.handle_task_preview_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    let after_down = match app.fullscreen() {
        Some(FullscreenMode::TaskPreview(state)) => state.scroll.offset(),
        other => panic!("expected TaskPreview, got {other:?}"),
    };
    assert_eq!(after_down, 0, "PageDown should scroll back toward bottom");
}

#[test]
fn entry_viewer_propagates_same_id_task_replacement_to_return_preview() {
    let mut app = crate::test_support::test_app();
    app.apply_plugin_task_event(plugin_task_started(
        "demo", "t-reuse", "shell", "run-1", None,
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Output {
        plugin_name: "demo".into(),
        params: ox_protocol::plugin::TaskOutputParams {
            task_id: "t-reuse".into(),
            stream: ox_protocol::plugin::TaskOutputStream::Stdout,
            chunk: "first run output".into(),
            session_id: None,
        },
    });
    assert!(app.open_task_preview(0));

    if let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen_mut() {
        state.scroll.set_viewport_height(10);
        state.scroll.scroll_by(5, true);
        state.expand.toggle_entry(0);
    }
    assert!(app.open_entry_viewer(EntryViewerSource::TaskPreview, 0));

    app.apply_plugin_task_event(plugin_task_started(
        "demo", "t-reuse", "shell", "run-2", None,
    ));

    app.close_entry_viewer();
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected TaskPreview after closing EntryViewer");
    };
    assert_eq!(
        state.scroll.offset(),
        0,
        "scroll must reset on same-ID replacement"
    );
    assert!(
        state.expand.is_expanded(0),
        "expand state must reset to default on same-ID replacement"
    );
}

#[test]
fn entry_viewer_switches_return_preview_when_finished_task_is_evicted() {
    let mut app = crate::test_support::test_app();
    let start_and_finish = |app: &mut App, id: &str| {
        app.apply_plugin_task_event(plugin_task_started("demo", id, "shell", id, None));
        app.apply_plugin_task_event(PluginTaskEvent::Output {
            plugin_name: "demo".into(),
            params: ox_protocol::plugin::TaskOutputParams {
                task_id: id.into(),
                stream: ox_protocol::plugin::TaskOutputStream::Stdout,
                chunk: format!("output for {id}"),
                session_id: None,
            },
        });
        app.apply_plugin_task_event(PluginTaskEvent::Finished {
            plugin_name: "demo".into(),
            params: ox_protocol::plugin::TaskFinishedParams {
                task_id: id.into(),
                state: ox_protocol::plugin::TaskFinalState::Completed,
                exit_code: Some(0),
                summary: None,
                session_id: None,
            },
        });
    };

    start_and_finish(&mut app, "t-0");
    assert!(app.open_task_preview(0));
    assert!(app.open_entry_viewer(EntryViewerSource::TaskPreview, 0));

    for idx in 1..=MAX_FINISHED_TASKS {
        start_and_finish(&mut app, &format!("t-{idx}"));
    }

    app.close_entry_viewer();
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected TaskPreview after closing EntryViewer");
    };
    assert_ne!(
        state.task_id,
        TaskId::Plugin {
            plugin_name: "demo".into(),
            task_id: "t-0".into(),
        },
        "evicted task must switch return_to preview to a remaining task"
    );
    assert!(
        app.tasks
            .records()
            .iter()
            .any(|record| record.id == state.task_id),
        "switched return_to preview must point to an existing task record"
    );
}
