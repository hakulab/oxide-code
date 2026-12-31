use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::plugin::PluginTaskEvent;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::TEST_MODEL;

use super::{
    App, MAX_FINISHED_TASKS, SessionTarget, SubagentActivity, TaskId, TaskKind, TranscriptEntry,
};
use crate::app::{AppStatus, EntryViewerSource, FullscreenMode, TaskState};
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

#[test]
fn subagent_concurrent_tool_results_preserve_remaining_running_tool_until_last_finishes() {
    struct Case<'a> {
        label: &'a str,
        first_result: (&'a str, &'a str),
        expected_remaining: &'a str,
        second_result: (&'a str, &'a str),
    }

    let cases = [
        Case {
            label: "latest tool finishes first",
            first_result: ("c2", "grep"),
            expected_remaining: "read",
            second_result: ("c1", "read"),
        },
        Case {
            label: "earliest tool finishes first",
            first_result: ("c1", "read"),
            expected_remaining: "grep",
            second_result: ("c2", "grep"),
        },
    ];

    for Case {
        label,
        first_result,
        expected_remaining,
        second_result,
    } in cases
    {
        let mut app = spawn_running_subagent_with_tools(
            "worker-1",
            "audit crate",
            &[("c1", "read"), ("c2", "grep")],
        );

        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-1".into(),
            event: AgentEvent::ToolResult {
                call_id: first_result.0.into(),
                name: first_result.1.into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
        });
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-1".into(),
            event: AgentEvent::TextDelta(String::new()),
        });

        let target = SessionTarget::Subagent("worker-1".into());
        assert_eq!(
            app.tasks.records()[0].state,
            TaskState::Running(expected_remaining.into()),
            "case `{label}` record state after first ToolResult"
        );
        assert_eq!(
            app.tasks.records()[0].live_summary().as_deref(),
            Some(format!("audit crate ({expected_remaining})").as_str()),
            "case `{label}` live_summary after first ToolResult"
        );
        assert_eq!(
            app.session(&target).expect("worker-1 session").status(),
            &AppStatus::RunningTool(expected_remaining.into()),
            "case `{label}` subagent session status after first ToolResult"
        );

        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-1".into(),
            event: AgentEvent::ToolResult {
                call_id: second_result.0.into(),
                name: second_result.1.into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
        });

        assert_eq!(
            app.tasks.records()[0].state,
            TaskState::Running(String::new()),
            "case `{label}` record state after final ToolResult"
        );
        assert_eq!(
            app.tasks.records()[0].live_summary().as_deref(),
            Some("audit crate (Thinking...)"),
            "case `{label}` live_summary shows Thinking after final ToolResult"
        );
        assert_eq!(
            app.session(&target).expect("worker-1 session").status(),
            &AppStatus::Thinking,
            "case `{label}` subagent session status after final ToolResult"
        );
    }
}

#[test]
fn subagent_sessions_resolve_model_display_name_on_spawn_and_state_change() {
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    app.set_daemon_model_options(vec![
        crate::app::DaemonModelOption {
            value: "alias-a".to_owned(),
            name: "alias-a".to_owned(),
            description: None,
            display_name: Some("Model Alpha".to_owned()),
        },
        crate::app::DaemonModelOption {
            value: "alias-b".to_owned(),
            name: "alias-b".to_owned(),
            description: None,
            display_name: Some("Model Beta".to_owned()),
        },
    ]);

    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: "worker-display".into(),
        profile: None,
        model: "alias-a".into(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        description: "inspect".into(),
        lifecycle: SpawnLifecycle::OneShot,
        state: TeammateState::Running,
        turns: 0,
        session_id: None,
    }));

    let target = SessionTarget::Subagent("worker-display".into());
    assert_eq!(
        app.session(&target)
            .expect("worker session")
            .meta
            .model_display_name
            .as_deref(),
        Some("Model Alpha")
    );

    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker-display".into(),
        model: "alias-b".into(),
        state: TeammateState::Running,
        turns: 1,
        session_id: None,
    });
    assert_eq!(
        app.session(&target)
            .expect("worker session")
            .meta
            .model_display_name
            .as_deref(),
        Some("Model Beta")
    );

    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker-display".into(),
        model: "uncataloged-raw".into(),
        state: TeammateState::Completed,
        turns: 2,
        session_id: None,
    });
    assert_eq!(
        app.session(&target)
            .expect("worker session")
            .meta
            .model_display_name
            .as_deref(),
        Some("uncataloged-raw")
    );
}

#[test]
fn subagent_activity_lifecycle_tracks_phase_detail_and_turns() {
    let mut app = spawn_running_subagent_with_tools("worker-life", "audit crate", &[]);
    assert_eq!(
        app.tasks.records()[0].live_summary().as_deref(),
        Some("audit crate")
    );

    let steps: Vec<(AgentEvent, &str)> = vec![
        (
            AgentEvent::ToolCallStart {
                id: "c1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
                summary: Some("src/lib.rs".into()),
            },
            "audit crate (read: src/lib.rs)",
        ),
        (
            AgentEvent::ToolProgress {
                call_id: "c1".into(),
                name: "read".into(),
                detail: "reading lines 1-50".into(),
            },
            "audit crate (read: reading lines 1-50)",
        ),
        (
            AgentEvent::ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            },
            "audit crate (Thinking...)",
        ),
        (
            AgentEvent::Compacting {
                attempt: 1,
                max_attempts: 3,
            },
            "audit crate (Compacting...)",
        ),
        (
            AgentEvent::TextDelta("findings".into()),
            "audit crate (Writing response...)",
        ),
        (
            AgentEvent::TurnUsage(ox_core::client::Usage::default()),
            "audit crate (Writing response..., 1 turn)",
        ),
        (
            AgentEvent::TurnUsage(ox_core::client::Usage::default()),
            "audit crate (Writing response..., 2 turns)",
        ),
    ];

    for (event, expected) in steps {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "worker-life".into(),
            event,
        });
        assert_eq!(
            app.tasks.records()[0].live_summary().as_deref(),
            Some(expected)
        );
    }

    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker-life".into(),
        model: TEST_MODEL.into(),
        state: TeammateState::Running,
        turns: 2,
        session_id: None,
    });
    assert!(matches!(
        app.tasks.records()[0].kind,
        TaskKind::Subagent {
            turns: 2,
            activity: SubagentActivity::Idle,
            ..
        }
    ));
    assert_eq!(
        app.tasks.records()[0].live_summary().as_deref(),
        Some("audit crate (2 turns)")
    );
}

#[test]
fn subagent_live_summary_formats_empty_description_fallbacks() {
    let mut app = spawn_running_subagent_with_tools("worker-empty", "   ", &[]);
    assert_eq!(app.tasks.records()[0].live_summary(), None);

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-empty".into(),
        event: AgentEvent::ToolCallStart {
            id: "e1".into(),
            name: "grep".into(),
            arguments: serde_json::json!({}),
            summary: None,
        },
    });
    assert_eq!(
        app.tasks.records()[0].live_summary().as_deref(),
        Some("grep")
    );

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "worker-empty".into(),
        event: AgentEvent::TurnUsage(ox_core::client::Usage::default()),
    });
    assert_eq!(
        app.tasks.records()[0].live_summary().as_deref(),
        Some("grep (1 turn)")
    );

    app.apply_team_event(TeamEvent::StateChanged {
        name: "worker-empty".into(),
        model: TEST_MODEL.into(),
        state: TeammateState::Running,
        turns: 1,
        session_id: None,
    });
    assert_eq!(
        app.tasks.records()[0].live_summary().as_deref(),
        Some("1 turn")
    );
}

fn spawn_running_subagent_with_tools(name: &str, description: &str, tools: &[(&str, &str)]) -> App {
    let mut app = App::new(TEST_MODEL);
    app.apply_team_event(TeamEvent::Spawned(TeammateSnapshot {
        name: name.into(),
        profile: None,
        model: TEST_MODEL.into(),
        reasoning_effort: None,
        context_window: None,
        usage: ox_core::client::Usage::default(),
        description: description.into(),
        lifecycle: SpawnLifecycle::OneShot,
        state: TeammateState::Running,
        turns: 0,
        session_id: None,
    }));
    for &(id, tool_name) in tools {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: name.into(),
            event: AgentEvent::ToolCallStart {
                id: id.into(),
                name: tool_name.into(),
                arguments: serde_json::json!({}),
                summary: None,
            },
        });
    }
    app
}
