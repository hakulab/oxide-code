use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::catalog::ModelPricing;
use ox_core::client::{StopReason, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::message::{AttachmentSource, ContentBlock, Message, Role};
use ox_core::plugin::{
    HostNoticeParams, PluginLifecycleEvent, PluginNoticeEvent, PluginNoticeSeverity,
    PluginTaskEvent, TaskFinalState, TaskFinishedParams, TaskOutputParams, TaskOutputStream,
};
use ox_core::session::SessionStore;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::{TEST_MODEL, TEST_MODEL_ALT};
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use super::super::tasks::{MAX_FINISHED_TASKS, MAX_TASK_PREVIEW_BYTES, MAX_TASK_PREVIEW_ENTRIES};
use super::super::{
    AppAction, AppStatus, FinishedTaskCounts, FullscreenMode, TaskId, TaskKind, TaskState,
    TaskStripItem, ToolCallStatus, TranscriptEntry, format_elapsed_compact,
};
use super::{ctrl, key, super_key, test_app, type_text};
use crate::notices::NoticeSeverity;
use crate::test_support::plugin_task_started;

#[test]
fn submit_user_message_records_entry_and_sets_thinking() {
    let mut app = test_app();
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    let messages = app.submit_user_message("hello".into(), Vec::new());
    assert_eq!(messages.len(), 1);
    assert_eq!(app.entries(), &[TranscriptEntry::User("hello".into())]);
    assert_eq!(app.status(), &AppStatus::Thinking);
    assert_eq!(app.scroll(), 0);
    assert!(app.is_busy());
}

#[test]
fn apply_agent_event_handles_streaming_tools_usage_and_done() {
    let mut app = test_app();

    app.apply_agent_event(AgentEvent::ThinkingDelta(String::new()));
    app.apply_agent_event(AgentEvent::ThinkingDelta("plan ".into()));
    app.apply_agent_event(AgentEvent::ThinkingDelta("steps".into()));
    assert_eq!(app.status(), &AppStatus::Thinking);
    let started_at = app
        .turn_started_at()
        .expect("turn_started_at should be recorded when thinking starts");

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.txt"}),
        summary: None,
    });
    assert_eq!(app.status(), &AppStatus::RunningTool("read".into()));
    assert_eq!(app.turn_started_at(), Some(started_at));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "contents".into(),
        is_error: false,
        display: None,
    });
    assert_eq!(app.status(), &AppStatus::Thinking);
    assert_eq!(app.turn_started_at(), Some(started_at));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "orphan".into(),
        name: "bash".into(),
        content: "boom".into(),
        is_error: true,
        display: None,
    });

    app.apply_agent_event(AgentEvent::TextDelta(String::new()));
    app.apply_agent_event(AgentEvent::TextDelta("Hello ".into()));
    app.apply_agent_event(AgentEvent::TextDelta("world".into()));
    assert_eq!(app.status(), &AppStatus::Streaming);
    assert_eq!(app.turn_started_at(), Some(started_at));

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 100,
        output_tokens: 40,
        reasoning_tokens: 10,
        cache_read_tokens: 5,
        cache_write_tokens: 2,
    }));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 50,
        output_tokens: 20,
        ..Usage::default()
    }));

    let history = vec![Message::user("hi"), Message::assistant("Hello world")];
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: history.clone(),
    });

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.turn_started_at().is_none());
    assert_eq!(app.spinner_tick(), 0);
    assert_eq!(app.messages(), history.as_slice());
    assert_eq!(
        app.usage(),
        Usage {
            input_tokens: 150,
            output_tokens: 60,
            reasoning_tokens: 10,
            cache_read_tokens: 5,
            cache_write_tokens: 2,
        }
    );
    assert_eq!(app.entries().len(), 4);
    assert_eq!(
        app.entries()[0],
        TranscriptEntry::Thinking("plan steps".into())
    );
    assert!(matches!(
        &app.entries()[1],
        TranscriptEntry::ToolCall {
            id, name, arguments, summary: None, status: ToolCallStatus::Ok(out),
            display: None, started_at: Some(_), duration: Some(_),
        } if id == "c1" && name == "read" && arguments == r#"{"path":"a.txt"}"# && out == "contents"
    ));
    assert_eq!(
        app.entries()[2],
        TranscriptEntry::ToolCall {
            id: "orphan".into(),
            name: "bash".into(),
            arguments: String::new(),
            summary: None,
            status: ToolCallStatus::Error("boom".into()),
            display: None,
            started_at: None,
            duration: None,
        }
    );
    assert_eq!(
        app.entries()[3],
        TranscriptEntry::Assistant("Hello world".into())
    );
}

#[test]
fn apply_agent_event_handles_max_turns_and_error() {
    let mut app = test_app();

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::MaxTurnsReached,
        turns: 3,
        messages: Vec::new(),
    });
    app.apply_agent_event(AgentEvent::ThinkingDelta("trying".into()));
    app.tick_spinner();
    assert!(app.turn_started_at().is_some());
    assert_eq!(app.spinner_tick(), 1);

    app.apply_agent_event(AgentEvent::Error("wire timeout".into()));

    assert_eq!(app.status(), &AppStatus::Idle);
    assert!(app.turn_started_at().is_none());
    assert_eq!(app.spinner_tick(), 0);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::System("max turns (3) reached".into()),
            TranscriptEntry::Thinking("trying".into()),
            TranscriptEntry::System("error: wire timeout".into()),
        ]
    );
}

#[test]
fn clear_screen_hides_earlier_turns_without_mutating_history() {
    let mut app = test_app().with_clear_keep_turns(2);
    assert_eq!(app.clear_keep_turns(), 2);

    let mut history = Vec::new();
    for i in 1..=4 {
        let prompt = format!("turn-{i}");
        let reply = format!("reply-{i}");
        app.submit_user_message(prompt.clone(), Vec::new());
        app.apply_agent_event(AgentEvent::TextDelta(reply.clone()));
        history.push(Message::user(prompt));
        history.push(Message::assistant(reply));
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages: history.clone(),
        });
    }

    app.handle_key(key(KeyCode::PageUp));
    assert!(app.scroll() > 0);

    assert_eq!(app.handle_key(ctrl('l')), Some(AppAction::ClearScreen));
    assert_eq!(app.scroll(), 0);
    assert_eq!(app.hidden_turns(), 2);
    assert_eq!(app.entries().len(), 8);
    assert_eq!(app.messages().len(), 8);
    assert_eq!(
        app.visible_entries(),
        &[
            TranscriptEntry::User("turn-3".into()),
            TranscriptEntry::Assistant("reply-3".into()),
            TranscriptEntry::User("turn-4".into()),
            TranscriptEntry::Assistant("reply-4".into()),
        ]
    );

    type_text(&mut app, "/clear-screen 1");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.hidden_turns(), 3);
    assert_eq!(
        app.visible_entries(),
        &[
            TranscriptEntry::User("turn-4".into()),
            TranscriptEntry::Assistant("reply-4".into()),
        ]
    );

    type_text(&mut app, "/clear-screen 0");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.hidden_turns(), 4);
    assert_eq!(app.visible_entries(), []);
    assert_eq!(app.messages().len(), 8);

    app.clear_screen(Some(10));
    assert_eq!(app.hidden_turns(), 0);
    assert_eq!(app.visible_entries().len(), 8);
}

#[test]
fn team_events_enforce_preview_bounds() {
    let mut app = test_app();

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "agent-1",
        "audit crate",
        TeammateState::Running,
    )));
    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.active_task_count(), 1);
    assert_eq!(app.statusline_input(80).active_tasks, Some(1));
    assert!(app.needs_spinner());

    for idx in 0..5 {
        let name = if idx == 0 { "read_file" } else { "grep" };
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "agent-1".into(),
            event: AgentEvent::ToolCallStart {
                id: format!("call-{idx}"),
                name: name.into(),
                arguments: serde_json::json!({}),
                summary: None,
            },
        });
        if idx == 0 {
            assert_eq!(
                app.background_tasks()[0].state,
                TaskState::Running("read_file".into())
            );
        }
    }
    assert!(app.background_tasks()[0].entries.is_empty());
    assert_eq!(
        app.session(&crate::app::SessionTarget::Subagent("agent-1".into()))
            .expect("agent-1 session")
            .entries()
            .len(),
        5
    );

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "agent-1".into(),
        event: AgentEvent::TextDelta("streaming update".into()),
    });
    assert_eq!(
        app.background_tasks()[0].state,
        TaskState::Running(String::new())
    );
    assert_eq!(
        app.background_tasks()[0].live_summary().as_deref(),
        Some("audit crate (Writing response...)")
    );

    app.apply_plugin_task_event(plugin_task_started("runner", "p1", "shell", "build", None));
    let huge = "é".repeat(MAX_TASK_PREVIEW_BYTES);
    app.apply_plugin_task_event(PluginTaskEvent::Output {
        plugin_name: "runner".into(),
        params: TaskOutputParams {
            task_id: "p1".into(),
            chunk: huge,
            stream: TaskOutputStream::Stdout,
            session_id: None,
        },
    });
    let plugin_record = app
        .background_tasks()
        .iter()
        .find(|r| r.name == "build")
        .expect("plugin task record");
    assert!(plugin_record.preview_bytes() <= MAX_TASK_PREVIEW_BYTES);
    assert!(plugin_record.entries.len() <= MAX_TASK_PREVIEW_ENTRIES);
}

#[test]
fn team_events_enforce_finished_retention_and_active_statusline_count() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "agent-1",
        "audit crate",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::StateChanged {
        name: "agent-1".into(),
        model: TEST_MODEL_ALT.to_owned(),
        state: TeammateState::Completed,
        turns: 2,
        session_id: Some("session-1".into()),
    });
    assert_eq!(app.background_tasks()[0].model(), Some(TEST_MODEL_ALT));
    assert!(!app.needs_spinner());
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "active-peer",
        "watching",
        TeammateState::Waiting,
    )));
    assert!(!app.needs_spinner());
    for idx in 2..=(MAX_FINISHED_TASKS + 1) {
        let name = format!("agent-{idx}");
        app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
            &name,
            "task",
            TeammateState::Running,
        )));
        app.apply_team_event(state_change(
            name,
            if idx % 2 == 0 {
                TeammateState::Completed
            } else {
                TeammateState::Failed("boom".into())
            },
            1,
        ));
    }

    let names: Vec<&str> = app
        .background_tasks()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert!(!names.contains(&"agent-1") && names.contains(&"active-peer"));
    let finished = app
        .background_tasks()
        .iter()
        .filter(|r| r.is_finished())
        .count();
    assert_eq!(finished, MAX_FINISHED_TASKS);
    assert_eq!(app.active_task_count(), 1);
    assert_eq!(app.statusline_input(80).active_tasks, Some(1));
    assert!(!app.needs_spinner());

    app.apply_team_event(state_change("active-peer", TeammateState::Cancelled, 1));
    assert_eq!(app.active_task_count(), 0);
    assert_eq!(app.statusline_input(80).active_tasks, None);
    assert!(!app.needs_spinner());
}

#[test]
fn finished_retention_evicts_oldest_finished_rather_than_oldest_spawned() {
    let mut app = test_app();

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "agent-long",
        "long job",
        TeammateState::Running,
    )));
    for idx in 1..=MAX_FINISHED_TASKS {
        let name = format!("short-{idx}");
        app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
            &name,
            "quick job",
            TeammateState::Running,
        )));
        app.apply_team_event(state_change(name, TeammateState::Completed, 1));
    }

    app.apply_team_event(state_change("agent-long", TeammateState::Completed, 3));

    let names: Vec<&str> = app
        .background_tasks()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names.len(), MAX_FINISHED_TASKS);
    assert!(names.contains(&"agent-long"));
    assert!(!names.contains(&"short-1"));
    assert!(names.contains(&"short-2"));
}

#[test]
fn task_strip_keyboard_focus_navigation_dismiss_and_cancel() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Down));
    assert!(!app.is_task_strip_focused());

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-1",
        "running task",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-2",
        "done task",
        TeammateState::Completed,
    )));

    app.set_input("line1\nline2".into());
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::Down));
    assert!(!app.is_task_strip_focused());

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_task_strip_focused());
    assert_eq!(app.selected_task_index(), Some(0));

    app.handle_key(key(KeyCode::Char('a')));
    assert!(app.is_task_strip_focused());
    assert_eq!(app.input(), "line1\nline2");

    for modifier in [KeyModifiers::SUPER, KeyModifiers::META, KeyModifiers::HYPER] {
        let event = KeyEvent::new(KeyCode::Char('k'), modifier);
        assert_eq!(app.handle_key(event), None, "{event:?}");
    }
    assert_eq!(
        app.handle_key(key(KeyCode::Char('k'))),
        Some(AppAction::CancelTask(TaskId::Subagent("worker-1".into())))
    );
    assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
    assert_eq!(app.background_tasks().len(), 2);

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_task_strip_index(), Some(1));
    assert_eq!(app.selected_task_index(), None);
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_task_strip_index(), Some(1));
    app.handle_key(key(KeyCode::Up));
    assert!(app.is_task_strip_focused());
    assert_eq!(app.selected_task_index(), Some(0));
    app.handle_key(key(KeyCode::Up));
    assert!(!app.is_task_strip_focused());

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_task_strip_focused());
    assert_eq!(app.selected_task_index(), Some(0));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_task_strip_index(), Some(1));

    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.selected_task_index(), Some(0));

    app.handle_key(key(KeyCode::Up));
    assert!(!app.is_task_strip_focused());

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_task_strip_focused());
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.is_task_strip_focused());
}

#[test]
fn task_strip_orders_active_before_finished_and_preserves_selection() {
    let mut app = test_app();

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "done-1",
        "first done",
        TeammateState::Completed,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "wait-1",
        "waiting",
        TeammateState::Waiting,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "run-1",
        "first running",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "run-2",
        "second running",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "done-2",
        "second done",
        TeammateState::Failed("boom".into()),
    )));

    let names: Vec<&str> = app
        .background_tasks()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, vec!["run-1", "run-2", "wait-1", "done-2", "done-1"]);

    assert!(app.focus_task_strip());
    app.handle_key(key('q'));
    assert!(!app.is_task_strip_focused(), "q exits task strip focus");
    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_task_index(), Some(1));
    assert_eq!(app.background_tasks()[1].name, "run-2");

    app.apply_team_event(state_change("run-1", TeammateState::Completed, 2));
    let names_after: Vec<&str> = app
        .background_tasks()
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(
        names_after,
        vec!["run-2", "wait-1", "run-1", "done-2", "done-1"]
    );
    assert_eq!(app.selected_task_index(), Some(0));
    assert_eq!(app.background_tasks()[0].name, "run-2");

    app.apply_team_event(state_change("run-2", TeammateState::Completed, 2));
    assert_eq!(app.selected_task_strip_index(), Some(1));
    assert!(matches!(
        app.task_strip_items().get(1),
        Some(TaskStripItem::FinishedGroup {
            expanded: false,
            ..
        })
    ));

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "run-3",
        "new active task",
        TeammateState::Running,
    )));
    assert_eq!(app.selected_task_strip_index(), Some(2));
    assert!(matches!(
        app.task_strip_items().get(2),
        Some(TaskStripItem::FinishedGroup {
            expanded: false,
            ..
        })
    ));
}

#[test]
fn task_strip_collapses_finished_group_and_toggles_with_left_right_enter() {
    let mut app = test_app();

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "solo-done",
        "only finished",
        TeammateState::Completed,
    )));
    assert_eq!(app.task_strip_items(), vec![TaskStripItem::Task(0)]);

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "second-failed",
        "failed task",
        TeammateState::Failed("err".into()),
    )));
    assert_eq!(
        app.task_strip_items(),
        vec![TaskStripItem::FinishedGroup {
            expanded: false,
            counts: FinishedTaskCounts {
                completed: 1,
                failed: 1,
                cancelled: 0,
            },
        }]
    );

    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Right));
    assert_eq!(
        app.task_strip_items(),
        vec![
            TaskStripItem::FinishedGroup {
                expanded: true,
                counts: FinishedTaskCounts {
                    completed: 1,
                    failed: 1,
                    cancelled: 0,
                },
            },
            TaskStripItem::Task(0),
            TaskStripItem::Task(1),
        ]
    );

    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.selected_task_strip_index(), Some(0));
    assert!(matches!(
        app.task_strip_items()[0],
        TaskStripItem::FinishedGroup {
            expanded: false,
            ..
        }
    ));

    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected_task_strip_index(), Some(1));
    assert_eq!(app.selected_task_index(), Some(0));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.selected_task_strip_index(), Some(0));
    assert!(matches!(
        app.task_strip_items()[0],
        TaskStripItem::FinishedGroup {
            expanded: false,
            ..
        }
    ));
}

#[test]
fn task_strip_dismisses_single_or_all_finished_and_collapses_on_esc() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "solo-done",
        "only finished",
        TeammateState::Completed,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "second-failed",
        "failed task",
        TeammateState::Failed("err".into()),
    )));

    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.task_strip_items().len(), 3);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char('x')));
    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.background_tasks()[0].name, "solo-done");
    assert_eq!(app.task_strip_items(), vec![TaskStripItem::Task(0)]);

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "active-1",
        "running",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "cancelled-1",
        "cancelled",
        TeammateState::Cancelled,
    )));
    let collapsed_items = vec![
        TaskStripItem::Task(0),
        TaskStripItem::FinishedGroup {
            expanded: false,
            counts: FinishedTaskCounts {
                completed: 1,
                failed: 0,
                cancelled: 1,
            },
        },
    ];
    assert_eq!(app.task_strip_items(), collapsed_items);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.task_strip_items().len(), 4);
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.is_task_strip_focused());
    assert_eq!(app.task_strip_items(), collapsed_items);

    assert!(app.focus_task_strip());
    app.handle_key(key('q'));
    assert!(!app.is_task_strip_focused(), "q exits task strip focus");
    assert!(app.focus_task_strip());
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char('x')));
    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.background_tasks()[0].name, "active-1");
    assert_eq!(app.task_strip_items(), vec![TaskStripItem::Task(0)]);
}

fn expect_task_preview(app: &super::super::App) -> &super::super::TaskPreviewState {
    match app.fullscreen() {
        Some(super::super::FullscreenMode::TaskPreview(state)) => state,
        other => panic!("expected FullscreenMode::TaskPreview, got {other:?}"),
    }
}

#[test]
fn task_preview_open_switch_scroll_expand_kill_message_and_permission_auto_exit() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-1",
        "audit diff",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-2",
        "finished task",
        TeammateState::Completed,
    )));
    assert_eq!(app.background_tasks()[0].model(), Some(TEST_MODEL));

    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-1",
        "shell",
        "build-1",
        Some("first build"),
    ));
    app.apply_plugin_task_event(plugin_task_started(
        "tools",
        "job-2",
        "shell",
        "build-2",
        Some("second build"),
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: ox_core::plugin::TaskFinishedParams {
            task_id: "job-2".into(),
            state: ox_core::plugin::TaskFinalState::Completed,
            exit_code: Some(0),
            summary: Some("done".into()),
            session_id: None,
        },
    });

    let job1_id = TaskId::Plugin {
        plugin_name: "tools".into(),
        task_id: "job-1".into(),
    };
    let job2_id = TaskId::Plugin {
        plugin_name: "tools".into(),
        task_id: "job-2".into(),
    };
    let job1_idx = app
        .background_tasks()
        .iter()
        .position(|r| r.id == job1_id)
        .expect("job-1 present");
    assert!(app.open_task_preview(job1_idx));
    assert!(!app.is_task_strip_focused());
    let state = expect_task_preview(&app);
    assert_eq!(state.task_id, job1_id);
    assert!(state.expand.default_expanded());
    assert_eq!(state.scroll.offset(), 0);

    state.scroll.set_viewport_height(10);
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::PageUp));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(expect_task_preview(&app).scroll.offset(), 8);
    app.handle_key(key(KeyCode::Home));
    assert_eq!(expect_task_preview(&app).scroll.offset(), u16::MAX);
    app.handle_key(key(KeyCode::End));
    assert_eq!(expect_task_preview(&app).scroll.offset(), 0);

    app.handle_key(ctrl('o'));
    assert!(!expect_task_preview(&app).expand.default_expanded());

    assert_eq!(app.handle_key(super_key('k')), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('k'))),
        Some(AppAction::CancelTask(job1_id))
    );

    app.handle_key(key(KeyCode::Right));
    assert_eq!(expect_task_preview(&app).task_id, job2_id);
    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.fullscreen().is_none());

    assert!(app.open_task_preview(job1_idx));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());

    assert!(app.open_task_preview(job1_idx));
    let (tx, _rx) = tokio::sync::oneshot::channel();
    app.enqueue_permission_request(crate::permissions::PendingPermissionRequest::new(
        "bash",
        serde_json::json!({"command": "rm -rf /tmp/x"}),
        Some("dangerous".into()),
        tx,
    ));
    assert!(app.fullscreen().is_none());
    assert!(app.active_permission_prompt().is_some());
}

#[test]
fn task_preview_syncs_target_on_eviction() {
    let mut app = test_app();
    app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-1", "shell", "first", None,
    ));
    app.apply_plugin_task_event(PluginTaskEvent::Finished {
        plugin_name: "tools".into(),
        params: ox_core::plugin::TaskFinishedParams {
            task_id: "job-1".into(),
            state: ox_core::plugin::TaskFinalState::Completed,
            exit_code: Some(0),
            summary: None,
            session_id: None,
        },
    });
    assert!(app.open_task_preview(0));
    expect_task_preview(&app).scroll.set_offset(5);
    app.set_task_preview_notice(crate::notices::NoticeSeverity::Info, "temporary notice");

    for idx in 2..=(MAX_FINISHED_TASKS + 1) {
        let task_id = format!("job-{idx}");
        app.apply_plugin_task_event(plugin_task_started(
            "tools",
            &task_id,
            "shell",
            &format!("job-{idx}"),
            None,
        ));
        app.apply_plugin_task_event(PluginTaskEvent::Finished {
            plugin_name: "tools".into(),
            params: ox_core::plugin::TaskFinishedParams {
                task_id,
                state: ox_core::plugin::TaskFinalState::Completed,
                exit_code: Some(0),
                summary: None,
                session_id: None,
            },
        });
    }
    let state = expect_task_preview(&app);
    assert_ne!(
        state.task_id,
        TaskId::Plugin {
            plugin_name: "tools".into(),
            task_id: "job-1".into(),
        }
    );
    assert_eq!(state.scroll.offset(), 0);
    assert_eq!(state.notice, None);
}

#[test]
fn format_elapsed_compact_formats_seconds_minutes_and_hours() {
    for (duration, expected) in [
        (Duration::ZERO, "0s"),
        (Duration::from_secs(14), "14s"),
        (Duration::from_mins(2), "2m"),
        (Duration::from_secs(135), "2m15s"),
        (Duration::from_hours(1), "1h"),
        (Duration::from_mins(65), "1h05m"),
    ] {
        assert_eq!(format_elapsed_compact(duration), expected);
    }
}

#[test]
fn plugin_task_events_track_elapsed_live_summary_shell_preview_and_disable_message() {
    let mut app = test_app();
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(14);
    let t2 = t0 + Duration::from_secs(135);

    app.apply_plugin_task_event_at(
        plugin_task_started(
            "tools",
            "bg-1",
            "bash",
            "cargo test",
            Some("Run test suite"),
        ),
        t0,
    );
    assert_eq!(app.background_tasks().len(), 1);
    assert_eq!(app.active_task_count(), 1);
    assert!(app.needs_spinner());
    let task = &app.background_tasks()[0];
    assert_eq!(task.model(), None);
    assert_eq!(task.live_summary().as_deref(), Some("Run test suite"));
    assert_eq!(task.elapsed(t1), Duration::from_secs(14));

    let push_output = |app: &mut crate::App, stream, chunk: String| {
        app.apply_plugin_task_event_at(
            PluginTaskEvent::Output {
                plugin_name: "tools".into(),
                params: TaskOutputParams {
                    task_id: "bg-1".into(),
                    stream,
                    chunk,
                    session_id: None,
                },
            },
            t1,
        );
    };

    let osc_chunk = concat!(
        "compiling...\n\x1b]0;build title\x07\x1b[32m",
        "running 42 tests \x1b]8;;https://example.com\x1b\\docs\x1b]8;;\x1b\\\x1b[0m\n\n"
    );
    push_output(&mut app, TaskOutputStream::Stdout, osc_chunk.into());
    assert_eq!(
        app.background_tasks()[0].live_summary().as_deref(),
        Some("running 42 tests docs")
    );
    assert!(matches!(
        app.background_tasks()[0].entries.as_slice(),
        [TranscriptEntry::Shell { command, output, exit_code: None, .. }]
            if command == "cargo test" && output.contains("running 42 tests")
    ));

    assert!(app.open_task_preview(0));
    assert!(expect_task_preview(&app).expand.default_expanded());
    assert_eq!(app.handle_key(key(KeyCode::Char('m'))), None);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('k'))),
        Some(AppAction::CancelTask(TaskId::Plugin {
            plugin_name: "tools".into(),
            task_id: "bg-1".into(),
        }))
    );

    push_output(
        &mut app,
        TaskOutputStream::Stderr,
        "x".repeat(MAX_TASK_PREVIEW_BYTES + 4096),
    );
    assert!(app.background_tasks()[0].preview_bytes() <= MAX_TASK_PREVIEW_BYTES);

    app.apply_plugin_task_event_at(
        PluginTaskEvent::Finished {
            plugin_name: "tools".into(),
            params: TaskFinishedParams {
                task_id: "bg-1".into(),
                state: TaskFinalState::Completed,
                exit_code: Some(0),
                summary: Some("42 passed".into()),
                session_id: None,
            },
        },
        t1,
    );
    assert!(!app.needs_spinner());
    assert_eq!(app.active_task_count(), 0);
    assert_eq!(app.background_tasks()[0].state, TaskState::Completed);
    assert_eq!(
        app.background_tasks()[0].elapsed(t2),
        Duration::from_secs(14)
    );
    assert!(matches!(
        &app.background_tasks()[0].kind,
        TaskKind::PluginTask { exit_code: Some(0), summary: Some(s), .. } if s == "42 passed"
    ));
    assert!(matches!(
        app.background_tasks()[0].entries.as_slice(),
        [TranscriptEntry::Shell {
            exit_code: Some(0),
            ..
        }]
    ));
}

fn spawn_snapshot(name: &str, description: &str, state: TeammateState) -> TeammateSnapshot {
    TeammateSnapshot {
        name: name.to_owned(),
        description: description.to_owned(),
        profile: Some("reviewer".to_owned()),
        model: TEST_MODEL.to_owned(),
        reasoning_effort: None,
        context_window: None,
        usage: Usage::default(),
        lifecycle: SpawnLifecycle::OneShot,
        state,
        turns: 0,
        session_id: None,
    }
}

fn state_change(name: impl Into<String>, state: TeammateState, turns: usize) -> TeamEvent {
    TeamEvent::StateChanged {
        name: name.into(),
        model: TEST_MODEL.to_owned(),
        state,
        turns,
        session_id: None,
    }
}

#[test]
fn compacted_event_and_clear_transcript_reset_latest_context_tokens() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 12_000,
        output_tokens: 500,
        cache_read_tokens: 3_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 15_500);

    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 12,
        after_messages: 4,
        summary_chars: 256,
        trigger: CompactionTrigger::Auto,
        messages: Vec::new(),
    });
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Compacted context (auto): 12 -> 4 messages (256 chars summary)".into()
        ))
    );

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 4_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 4_000);

    app.set_input("/clear".into());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), Some(AppAction::Clear));
    app.clear_transcript();
    assert_eq!(app.latest_context_tokens(), 0);
}

#[test]
fn apply_agent_event_compaction_spinner_failure_and_warning() {
    let mut app = test_app();
    app.submit_user_message("long task".into(), Vec::new());

    app.apply_agent_event(AgentEvent::Compacting {
        attempt: 1,
        max_attempts: 3,
    });
    assert_eq!(
        app.status(),
        &AppStatus::Compacting {
            attempt: 1,
            max_attempts: 3,
            manual: false,
        }
    );
    assert!(
        !app.is_manual_compacting(),
        "mid-turn auto-compaction must not be treated as standalone manual compaction"
    );
    assert_eq!(
        app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Esc)),
        None,
        "Esc during mid-turn auto-compaction must not interrupt the active agent turn"
    );
    assert!(
        app.is_busy(),
        "active turn must remain busy after Esc during mid-turn auto-compaction"
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw attempt 1");
    let first_frame = crate::test_support::buffer_text(terminal.backend().buffer());
    assert!(first_frame.contains("Compacting context..."));
    assert!(!first_frame.contains("attempt 1/3"));

    app.apply_agent_event(AgentEvent::Compacting {
        attempt: 2,
        max_attempts: 3,
    });
    terminal
        .draw(|frame| crate::render::ui::render(&app, frame))
        .expect("draw attempt 2");
    let retry_frame = crate::test_support::buffer_text(terminal.backend().buffer());
    assert!(retry_frame.contains("Compacting context (attempt 2/3)..."));

    app.apply_agent_event(AgentEvent::CompactionFailed {
        error: "upstream timeout".into(),
        attempts: 3,
    });
    assert_eq!(app.status(), &AppStatus::Thinking);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg))
            if msg.contains("failed after 3 attempts: upstream timeout")
                && msg.contains("/compact")
    ));

    app.apply_agent_event(AgentEvent::CompactionWarning(
        "Post-compaction context usage remains high.".into(),
    ));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg == "Post-compaction context usage remains high."
    ));
}

#[test]
fn finish_plugin_load_preserves_pending_submit_during_manual_compaction() {
    let mut app = test_app();
    app.begin_plugin_load(crate::app::PluginLoadKind::Startup);
    app.begin_manual_compaction();
    app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "after both".into(),
            citations: Vec::new(),
        }],
        Vec::new(),
        None,
    );

    assert!(
        app.finish_plugin_load().is_none(),
        "finish_plugin_load must not consume pending_submit while manual compaction is active"
    );

    let drained = app
        .finish_manual_compaction()
        .expect("finish_manual_compaction must yield preserved pending_submit");
    assert_eq!(
        drained.content,
        vec![ContentBlock::Text {
            text: "after both".into(),
            citations: Vec::new(),
        }]
    );
}

#[test]
fn pending_submit_operates_on_root_when_subagent_focused() {
    let mut app = test_app();
    app.apply_team_event(ox_core::subagent::TeamEvent::Spawned(
        ox_core::subagent::TeammateSnapshot {
            name: "worker-1".into(),
            description: "audit".into(),
            profile: None,
            model: TEST_MODEL.into(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: ox_core::subagent::SpawnLifecycle::Persistent,
            state: ox_core::subagent::TeammateState::Waiting,
            turns: 0,
            session_id: Some("sub-1".into()),
        },
    ));
    app.begin_plugin_load(crate::app::PluginLoadKind::Startup);
    app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "queued for root".into(),
            citations: Vec::new(),
        }],
        Vec::new(),
        None,
    );

    assert!(app.focus_subagent("worker-1"));
    assert!(app.pending_submit().is_some());
    assert!(
        app.unfinished_work_summary()
            .is_some_and(|summary| summary.contains("1 queued message"))
    );
    assert!(
        app.notices()
            .get("plugins.loading")
            .is_some_and(|n| n.message.contains("message queued"))
    );

    // Cancelling while focused on a subagent restores the draft into root's composer.
    assert!(app.cancel_pending_submit());
    assert!(app.pending_submit().is_none());
    assert_eq!(app.input(), "");
    assert_eq!(
        app.root_session().composer.input.as_str(),
        "queued for root"
    );

    // Re-queue and verify finish_plugin_load gates on root_is_busy() even when subagent is focused.
    app.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "second queued".into(),
            citations: Vec::new(),
        }],
        Vec::new(),
        None,
    );
    app.apply_agent_event(AgentEvent::TextDelta("working".into()));
    assert!(app.root_is_busy());
    assert!(app.finish_plugin_load().is_none());
    assert!(app.pending_submit().is_some());

    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    let drained = app
        .finish_plugin_load()
        .expect("idle root should drain pending_submit");
    assert_eq!(
        drained.content,
        vec![ContentBlock::Text {
            text: "second queued".into(),
            citations: Vec::new(),
        }]
    );
}

#[test]
fn pending_submit_merges_text_and_attachment_boundaries_and_cancel_restores_tokens() {
    let img = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("shot.png".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };
    let pdf = ContentBlock::Attachment {
        media_type: "application/pdf".into(),
        filename: Some("spec.pdf".into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };

    let mut text_merge = test_app();
    text_merge.begin_plugin_load(crate::app::PluginLoadKind::Startup);
    text_merge.queue_pending_submit(
        vec![ContentBlock::Text {
            text: "first".into(),
            citations: Vec::new(),
        }],
        vec!["review".into()],
        None,
    );
    text_merge.queue_pending_submit(
        vec![
            ContentBlock::Text {
                text: "second".into(),
                citations: Vec::new(),
            },
            img.clone(),
        ],
        vec!["review".into(), "lint".into()],
        None,
    );
    let merged = text_merge.finish_plugin_load().expect("merged submit");
    assert_eq!(
        merged.content,
        vec![
            ContentBlock::Text {
                text: "first\n\nsecond".into(),
                citations: Vec::new(),
            },
            img.clone(),
        ]
    );
    assert_eq!(merged.context_tags, vec!["review", "lint"]);

    let mut att_boundary = test_app();
    att_boundary.begin_plugin_load(crate::app::PluginLoadKind::Startup);
    att_boundary.queue_pending_submit(vec![img.clone()], Vec::new(), None);
    att_boundary.queue_pending_submit(vec![pdf.clone()], Vec::new(), None);
    assert!(att_boundary.cancel_pending_submit());
    assert_eq!(
        att_boundary.input(),
        "[◫ Image #1: shot.png]\n\n[◫ PDF #2: spec.pdf]"
    );

    let Some(AppAction::Submit { content, .. }) = att_boundary.handle_key(key(KeyCode::Enter))
    else {
        panic!("expected Submit action after cancelling queued attachment submit");
    };
    assert_eq!(content, vec![img, pdf]);
}

#[test]
fn empty_compacted_history_keeps_the_next_prompt_rewindable() {
    let mut app = test_app();
    app.replace_transcript_from_messages_with_compaction(Vec::new(), true);
    app.submit_user_message("first prompt".into(), Vec::new());

    assert_eq!(app.apply_rewind(0, false).as_deref(), Some("first prompt"));
    assert_eq!(app.messages(), []);
}

#[test]
fn rewind_preserves_plain_compaction_summary_card_before_first_prompt() {
    let mut app = test_app();
    app.replace_transcript_from_messages_with_compaction(
        vec![
            Message::user("Plain summary"),
            Message::user("first prompt"),
        ],
        true,
    );

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 1_000,
        ..Usage::default()
    }));
    assert_eq!(app.session_context_snapshot().user_turns, 1);

    assert_eq!(app.apply_rewind(0, false).as_deref(), Some("first prompt"));
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(app.messages(), &[Message::user("Plain summary")]);
    assert_eq!(
        app.entries().first(),
        Some(&TranscriptEntry::CompactionSummary {
            summary: "Plain summary".into(),
            archived_session_id: None,
            archived_seq_range: None,
        })
    );
}

#[test]
fn replace_transcript_from_messages_projects_compaction_summary_across_reset_paths() {
    let summary_meta = ox_core::compaction::CompactionMetadata {
        summary: "Earlier turns summarized.".into(),
        archived_session_id: Some("session-9".into()),
        archived_seq_range: Some((1, 6)),
        ..ox_core::compaction::CompactionMetadata::default()
    };
    let summary_msg = Message::user(ox_core::compaction::render_compaction_summary(
        &summary_meta,
    ))
    .with_compaction(summary_meta);
    let expected_entries = vec![
        TranscriptEntry::CompactionSummary {
            summary: "Earlier turns summarized.".into(),
            archived_session_id: Some("session-9".into()),
            archived_seq_range: Some((1, 6)),
        },
        TranscriptEntry::User("kept turn 1".into()),
        TranscriptEntry::Assistant("kept reply 1".into()),
    ];
    let compacted_messages = vec![
        summary_msg.clone(),
        Message::user("kept turn 1"),
        Message::assistant("kept reply 1"),
    ];

    let mut live_app = test_app();
    live_app.submit_user_message("old turn 1".into(), Vec::new());
    live_app.apply_agent_event(AgentEvent::TextDelta("old reply 1".into()));
    live_app.submit_user_message("old turn 2".into(), Vec::new());
    live_app.clear_screen(Some(1));
    assert!(live_app.hidden_turns() > 0);

    live_app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 8,
        after_messages: compacted_messages.len(),
        summary_chars: 120,
        trigger: CompactionTrigger::Auto,
        messages: compacted_messages.clone(),
    });

    assert_eq!(live_app.hidden_turns(), 0);
    assert_eq!(live_app.messages(), compacted_messages.as_slice());
    assert_eq!(&live_app.entries()[..3], expected_entries.as_slice());
    assert!(matches!(
        live_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("Compacted context (auto)")
    ));

    let cli_app = test_app().with_messages(compacted_messages.clone());

    assert_eq!(cli_app.entries(), expected_entries.as_slice());
    assert_eq!(cli_app.messages(), compacted_messages.as_slice());

    let quoted_summary = "<compaction-summary>literal quote</compaction-summary>";
    let mut rewind_app = test_app().with_messages(vec![
        summary_msg,
        Message::user("kept turn 1"),
        Message::assistant("kept reply 1"),
        Message::user(quoted_summary),
        Message::assistant("kept reply 2"),
    ]);

    assert_eq!(
        rewind_app.entries()[3],
        TranscriptEntry::User(quoted_summary.into())
    );

    type_text(&mut rewind_app, "/rewind");
    assert_eq!(rewind_app.handle_key(key(KeyCode::Enter)), None);

    match rewind_app.fullscreen() {
        Some(FullscreenMode::Rewind(state)) => {
            assert_eq!(state.turn_count, 2);
            assert_eq!(state.selected_turn, 1);
        }
        other => panic!("expected fullscreen rewind, got {other:?}"),
    }

    assert_eq!(
        rewind_app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::Rewind {
            turn_index: 1,
            prefill: true,
        })
    );
    rewind_app.apply_rewind(1, true);
    assert_eq!(rewind_app.input(), quoted_summary);
    assert_eq!(rewind_app.messages(), compacted_messages.as_slice());
    assert_eq!(&rewind_app.entries()[..3], expected_entries.as_slice());
}

#[test]
fn apply_agent_event_preserves_tool_summary_and_normalizes_display() {
    let mut app = test_app();

    let display = ToolDisplay::default()
        .with_preview("42 lines")
        .with_block(DisplayBlock::Text {
            title: None,
            content: "hello".into(),
            is_error: false,
            truncated: false,
            omitted_lines: None,
        });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "fetch".into(),
        arguments: serde_json::json!({"target": "src/lib.rs"}),
        summary: Some("src/lib.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c1".into(),
        name: "fetch".into(),
        content: "hello".into(),
        is_error: false,
        display: serde_json::to_value(&display).ok(),
    });

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "check".into(),
        arguments: serde_json::json!({"path": "Cargo.toml"}),
        summary: Some("Cargo.toml".into()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "c2".into(),
        name: "check".into(),
        content: "ok".into(),
        is_error: false,
        display: serde_json::to_value(ToolDisplay::default()).ok(),
    });

    let orphan_display = ToolDisplay::default().with_summary("orphan.rs");
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "orphan".into(),
        name: "inspect".into(),
        content: "failed".into(),
        is_error: true,
        display: serde_json::to_value(&orphan_display).ok(),
    });

    assert_eq!(app.entries().len(), 3);
    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            name,
            arguments,
            summary: Some(s),
            status: ToolCallStatus::Ok(out),
            display: Some(d),
            started_at: Some(_),
            duration: Some(_),
        } if id == "c1"
            && name == "fetch"
            && arguments == r#"{"target":"src/lib.rs"}"#
            && s == "src/lib.rs"
            && out == "hello"
            && d == &display
    ));
    assert!(matches!(
        &app.entries()[1],
        TranscriptEntry::ToolCall {
            id,
            name,
            arguments,
            summary: Some(s),
            status: ToolCallStatus::Ok(out),
            display: None,
            started_at: Some(_),
            duration: Some(_),
        } if id == "c2"
            && name == "check"
            && arguments == r#"{"path":"Cargo.toml"}"#
            && s == "Cargo.toml"
            && out == "ok"
    ));
    assert_eq!(
        app.entries()[2],
        TranscriptEntry::ToolCall {
            id: "orphan".into(),
            name: "inspect".into(),
            arguments: String::new(),
            summary: None,
            status: ToolCallStatus::Error("failed".into()),
            display: Some(orphan_display),
            started_at: None,
            duration: None,
        }
    );
}

#[test]
fn apply_agent_event_ignores_invalid_tool_display_payload() {
    let mut app = test_app();
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "invalid".into(),
        name: "broken".into(),
        content: "raw".into(),
        is_error: false,
        display: Some(serde_json::json!("not-an-object")),
    });
    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            display: None,
            ..
        } if id == "invalid"
    ));
}

#[test]
fn report_task_cancel_error_surfaces_in_notice_center_or_task_preview() {
    let mut app = test_app();
    app.report_task_cancel_error("team unavailable");
    let primary = app
        .notices()
        .primary()
        .expect("expected transient error notice when TaskPreview is closed");
    assert_eq!(primary.severity, NoticeSeverity::Error);
    assert_eq!(primary.message, "team unavailable");

    app.apply_plugin_task_event(plugin_task_started(
        "tools", "job-1", "shell", "working", None,
    ));
    assert!(app.open_task_preview(0));
    app.report_task_cancel_error("cancel failed");
    assert_eq!(
        expect_task_preview(&app).notice,
        Some(crate::app::LocalNotice::new(
            crate::notices::NoticeSeverity::Error,
            "cancel failed",
        ))
    );
}

#[test]
fn prompt_rejected_discards_user_prompt_even_after_interleaved_shell_injection() {
    let mut app = test_app();
    _ = app.submit_user_message("blocked prompt".into(), Vec::new());
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);

    app.apply_agent_event(AgentEvent::PromptRejected {
        reason: "policy violation".into(),
    });

    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(app.messages(), &[Message::user("$ echo hi\n(exit 0)\nhi")]);
    assert_eq!(
        app.entries(),
        &[
            TranscriptEntry::Shell {
                command: "echo hi".into(),
                output: "hi".into(),
                exit_code: Some(0),
                injected: true,
            },
            TranscriptEntry::System("Blocked by hook: policy violation".into()),
        ]
    );
}

#[test]
fn side_chat_prompt_rejected_removes_user_entry_and_cache_and_steering_rejected_keeps_streaming() {
    let mut app = test_app();
    app.open_side_chat(None, "Side".into(), Vec::new(), 0);
    type_text(&mut app, "blocked");
    app.handle_key(key(KeyCode::Enter));
    let side = app.side_chat.as_mut().expect("side chat");
    side.markdown_caches()
        .borrow_mut()
        .resize_with(side.entries.len(), Default::default);

    side.apply_agent_event(AgentEvent::SteeringRejected {
        reason: "steer blocked".into(),
    });
    assert!(side.is_streaming());
    assert_eq!(
        side.entries.last(),
        Some(&TranscriptEntry::System(
            "Blocked by hook: steer blocked".into()
        ))
    );

    side.apply_agent_event(AgentEvent::PromptRejected {
        reason: "prompt blocked".into(),
    });
    assert!(!side.is_streaming());
    assert!(
        !side
            .entries
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::User(_)))
    );
    assert_eq!(side.markdown_caches().borrow().len(), 1);
    assert_eq!(
        side.entries.last(),
        Some(&TranscriptEntry::System(
            "Blocked by hook: prompt blocked".into()
        ))
    );
}

#[test]
fn apply_agent_event_tool_progress_updates_running_call_and_clears_on_result_or_cancel() {
    let mut app = test_app();

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "sub_1".into(),
        name: "invoke_subagent".into(),
        arguments: serde_json::json!({"prompt": "audit crate"}),
        summary: Some("audit crate".into()),
    });
    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(None),
            ..
        } if id == "sub_1"
    ));

    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "sub_1".into(),
        name: "invoke_subagent".into(),
        detail: "  turn 1\n·\tgrep  ".into(),
    });
    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(Some(progress)),
            ..
        } if id == "sub_1" && progress == "turn 1 · grep"
    ));

    for (call_id, detail) in [
        ("sub_1", concat!("\x1b[31m", "turn 1 · read\x1b[0m")),
        ("sub_1", "\x1b[31m   \x1b[0m"),
        ("sub_1", "   \n\t "),
        ("unknown", "turn 1 · ignored"),
    ] {
        app.apply_agent_event(AgentEvent::ToolProgress {
            call_id: call_id.into(),
            name: "invoke_subagent".into(),
            detail: detail.into(),
        });
    }

    assert_eq!(
        app.status(),
        &AppStatus::RunningTool("invoke_subagent".into())
    );
    assert_eq!(app.entries().len(), 1);
    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(Some(progress)),
            ..
        } if id == "sub_1" && progress == "turn 1 · read"
    ));

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "sub_1".into(),
        name: "invoke_subagent".into(),
        content: "done".into(),
        is_error: false,
        display: None,
    });
    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "sub_1".into(),
        name: "invoke_subagent".into(),
        detail: "turn 2 · late".into(),
    });

    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Ok(out),
            ..
        } if id == "sub_1" && out == "done"
    ));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "sub_2".into(),
        name: "invoke_subagent".into(),
        arguments: serde_json::json!({"prompt": "long task"}),
        summary: Some("long task".into()),
    });
    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "sub_2".into(),
        name: "invoke_subagent".into(),
        detail: "turn 1 · thinking".into(),
    });
    app.interrupt_active_turn();

    assert!(matches!(
        &app.entries()[1],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Error(err),
            ..
        } if id == "sub_2" && err == ox_core::CANCELLED_BY_USER_MESSAGE
    ));
}

#[test]
fn done_and_error_finalize_orphaned_running_tools_and_cancel_permissions() {
    let start = Instant::now();
    let mut app = test_app();
    app.set_task_clock_override(Some(start));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_done".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.rs"}),
        summary: Some("a.rs".into()),
    });
    let mut done_perm_rx = crate::test_support::enqueue_bash_permission(&mut app, "echo done");
    assert!(
        app.overlay().is_some(),
        "permission overlay should be active"
    );
    app.set_task_clock_override(Some(start + Duration::from_secs(4)));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: vec![Message::assistant("done")],
    });

    assert!(matches!(
        &app.entries()[0],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Error(msg),
            duration: Some(elapsed),
            ..
        } if id == "call_done" && !msg.is_empty() && *elapsed == Duration::from_secs(4)
    ));
    assert!(
        app.overlay().is_none(),
        "Apply Done must cancel active permission overlay"
    );
    assert_eq!(
        done_perm_rx.try_recv(),
        Ok(ox_core::hooks::PermissionDecision::Deny)
    );

    let err_start = start + Duration::from_secs(10);
    app.set_task_clock_override(Some(err_start));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_err".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "sleep 5"}),
        summary: Some("sleep 5".into()),
    });
    let mut perm_rx = crate::test_support::enqueue_bash_permission(&mut app, "sleep 5");
    assert!(
        app.overlay().is_some(),
        "permission overlay should be active"
    );

    app.set_task_clock_override(Some(err_start + Duration::from_secs(2)));
    app.apply_agent_event(AgentEvent::Error("provider timeout".into()));

    assert!(matches!(
        app.entries().iter().find(|entry| matches!(
            entry,
            TranscriptEntry::ToolCall { id, .. } if id == "call_err"
        )),
        Some(TranscriptEntry::ToolCall {
            status: ToolCallStatus::Error(msg),
            duration: Some(elapsed),
            ..
        }) if msg == "provider timeout" && *elapsed == Duration::from_secs(2)
    ));
    assert!(
        app.overlay().is_none(),
        "Apply Error must cancel active permission overlay"
    );
    assert_eq!(
        perm_rx.try_recv(),
        Ok(ox_core::hooks::PermissionDecision::Deny)
    );

    let blank_err_start = start + Duration::from_secs(20);
    app.set_task_clock_override(Some(blank_err_start));
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_blank_err".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "echo blank"}),
        summary: Some("echo blank".into()),
    });
    app.set_task_clock_override(Some(blank_err_start + Duration::from_secs(1)));
    app.apply_agent_event(AgentEvent::Error("   \t\n ".into()));

    assert!(matches!(
        app.entries().iter().find(|entry| matches!(
            entry,
            TranscriptEntry::ToolCall { id, .. } if id == "call_blank_err"
        )),
        Some(TranscriptEntry::ToolCall {
            status: ToolCallStatus::Error(msg),
            duration: Some(elapsed),
            ..
        }) if msg == "Turn failed before tool completed" && *elapsed == Duration::from_secs(1)
    ));
}

#[test]
fn transcript_formats_interleaved_text_and_attachments_inline_with_natural_spacing() {
    let mut app = test_app();
    let img_a = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("a.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };
    let img_b = ContentBlock::Attachment {
        media_type: "application/pdf".into(),
        filename: Some("b.pdf".into()),
        source: AttachmentSource::Base64 {
            data: "BBBB".into(),
        },
    };

    app.submit_user_blocks(vec![
        ContentBlock::Text {
            text: "Compare ".into(),
            citations: Vec::new(),
        },
        img_a.clone(),
        ContentBlock::Text {
            text: " with ".into(),
            citations: Vec::new(),
        },
        img_b.clone(),
        ContentBlock::Text {
            text: "please".into(),
            citations: Vec::new(),
        },
    ]);
    match app.entries().last() {
        Some(TranscriptEntry::User(msg)) => {
            assert_eq!(
                msg.plain_text(),
                "Compare [Image #1: a.png] with [PDF #2: b.pdf] please"
            );
            assert_eq!(msg.parts().len(), 5);
        }
        other => panic!("expected user entry, got {other:?}"),
    }

    app.submit_user_blocks(vec![img_a, img_b]);
    match app.entries().last() {
        Some(TranscriptEntry::User(msg)) => {
            assert_eq!(msg.plain_text(), "[Image #3: a.png] [PDF #4: b.pdf]");
            assert_eq!(msg.parts().len(), 3);
        }
        other => panic!("expected user entry, got {other:?}"),
    }

    app.submit_user_blocks(vec![
        ContentBlock::Text {
            text: "line one".into(),
            citations: Vec::new(),
        },
        ContentBlock::Text {
            text: "line two".into(),
            citations: Vec::new(),
        },
    ]);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::User("line one\nline two".into()))
    );
}

#[test]
fn subagent_spend_and_session_cost_persist_across_compaction_and_reset_on_clear() {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("s-cost-1", "Cost session", TEST_MODEL, "/work")
        .expect("create session");

    let pricing = ModelPricing {
        input: 1.0,
        output: 2.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    let mut app = test_app()
        .with_session_store(Arc::clone(&store))
        .with_session_id("s-cost-1")
        .with_model_pricing(pricing);

    // 1_000 input ($1/M = 1_000 micros) + 500 output ($2/M = 1_000 micros) = 2_000 micros.
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 1_000,
        output_tokens: 500,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 1_500);
    assert_eq!(app.session_cost_micros(), Some(2_000));

    let now = Instant::now();
    app.apply_team_event_at(
        TeamEvent::Spawned(TeammateSnapshot {
            name: "researcher".into(),
            description: "Inspect code".into(),
            profile: None,
            model: "other-model".into(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 0,
            session_id: None,
        }),
        now,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "researcher".into(),
            event: AgentEvent::TurnUsage(Usage {
                input_tokens: 2_000,
                output_tokens: 1_000,
                ..Usage::default()
            }),
        },
        now,
    );
    app.apply_team_event_at(
        TeamEvent::TurnCost {
            name: "researcher".into(),
            cost_micros: 15_000,
        },
        now,
    );
    assert_eq!(
        app.latest_context_tokens(),
        1_500,
        "subagent turn must not overwrite root context fill"
    );
    assert_eq!(app.session_cost_micros(), Some(17_000));

    app.apply_agent_event(AgentEvent::Compacted {
        before_messages: 4,
        after_messages: 1,
        summary_chars: 20,
        trigger: CompactionTrigger::Manual,
        messages: vec![Message::user("summary")],
    });
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(app.session_cost_micros(), Some(17_000));

    app.clear_transcript();
    assert_eq!(app.session_cost_micros(), None);
}

#[test]
fn plugin_notice_event_updates_clears_and_prunes_on_lifecycle_and_reload() {
    let notice = |plugin: &str,
                  key: &str,
                  message: Option<&str>,
                  started_at_ms: Option<i64>,
                  severity: PluginNoticeSeverity| PluginNoticeEvent {
        plugin_name: plugin.to_owned(),
        params: HostNoticeParams {
            key: key.to_owned(),
            message: message.map(str::to_owned),
            started_at_ms,
            severity,
            session_id: None,
        },
    };

    let mut app = test_app();
    let wall_now_ms = app.wall_clock_now_ms();

    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        Some("Goal loop active"),
        Some(wall_now_ms - 12_000),
        PluginNoticeSeverity::Accent,
    ));
    app.apply_plugin_notice_event(&notice(
        "schedule",
        "timer",
        Some("1 timer armed"),
        None,
        PluginNoticeSeverity::Info,
    ));

    let goal_notice = app
        .notices()
        .get("plugin.notice.goal.loop")
        .expect("goal notice present");
    assert_eq!(goal_notice.severity, NoticeSeverity::Accent);
    assert_eq!(goal_notice.message, "Goal loop active");
    assert!(goal_notice.started_at.is_some());

    // Blank message clears the keyed notice without disturbing sibling plugins.
    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        Some("   "),
        None,
        PluginNoticeSeverity::Accent,
    ));
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);
    assert!(app.notices().get("plugin.notice.schedule.timer").is_some());

    // Re-upsert and clear via None.
    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        Some("Back"),
        None,
        PluginNoticeSeverity::Warn,
    ));
    assert_eq!(
        app.notices()
            .get("plugin.notice.goal.loop")
            .map(|n| n.severity),
        Some(NoticeSeverity::Warn)
    );
    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        None,
        None,
        PluginNoticeSeverity::Warn,
    ));
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);

    // Restarting and Unavailable clear only the affected plugin's notices.
    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        Some("Active"),
        None,
        PluginNoticeSeverity::Error,
    ));
    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Restarting {
        plugin: "goal".to_owned(),
        attempt: 1,
        max_attempts: 3,
    });
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);
    assert!(app.notices().get("plugin.notice.schedule.timer").is_some());

    app.apply_plugin_notice_event(&notice(
        "goal",
        "loop",
        Some("Active again"),
        None,
        PluginNoticeSeverity::Error,
    ));
    app.apply_plugin_lifecycle_event(PluginLifecycleEvent::Unavailable {
        plugin: "goal".to_owned(),
        reason: "crashed".to_owned(),
    });
    assert_eq!(app.notices().get("plugin.notice.goal.loop"), None);
    assert!(app.notices().get("plugin.notice.schedule.timer").is_some());

    // Full plugin reload clears all remaining plugin notices.
    app.replace_plugins(Vec::new());
    assert_eq!(app.notices().get("plugin.notice.schedule.timer"), None);
}

#[test]
fn concurrent_tool_results_preserve_running_status_until_last_tool_finishes() {
    struct Case<'a> {
        label: &'a str,
        starts: &'a [(&'a str, &'a str)],
        results: &'a [(&'a str, &'a str, Option<&'a str>)],
    }

    let cases = [
        Case {
            label: "first finishes before second",
            starts: &[("c1", "read"), ("c2", "grep")],
            results: &[("c1", "read", Some("grep")), ("c2", "grep", None)],
        },
        Case {
            label: "second finishes before first",
            starts: &[("c1", "read"), ("c2", "grep")],
            results: &[("c2", "grep", Some("read")), ("c1", "read", None)],
        },
        Case {
            label: "three concurrent tools finish middle then last then first",
            starts: &[("c1", "read"), ("c2", "grep"), ("c3", "bash")],
            results: &[
                ("c2", "grep", Some("bash")),
                ("c3", "bash", Some("read")),
                ("c1", "read", None),
            ],
        },
    ];

    for Case {
        label,
        starts,
        results,
    } in cases
    {
        let mut app = test_app();
        app.submit_user_message("run tools".into(), Vec::new());
        for &(id, name) in starts {
            app.apply_agent_event(AgentEvent::ToolCallStart {
                id: id.into(),
                name: name.into(),
                arguments: serde_json::json!({}),
                summary: None,
            });
        }

        for &(id, name, expected_remaining) in results {
            app.apply_agent_event(AgentEvent::ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: "ok".into(),
                is_error: false,
                display: None,
            });

            let expected_status = match expected_remaining {
                Some(tool) => AppStatus::RunningTool(tool.into()),
                None => AppStatus::Thinking,
            };
            assert_eq!(
                app.status(),
                &expected_status,
                "case `{label}` after result `{id}`"
            );
        }
    }

    // A stale running tool from a prior turn must not keep the current turn in RunningTool.
    let mut app = test_app();
    app.submit_user_message("turn 1".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "stale_1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });
    app.submit_user_message("turn 2".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "cur_1".into(),
        name: "read".into(),
        arguments: serde_json::json!({}),
        summary: None,
    });

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "cur_1".into(),
        name: "read".into(),
        content: "done".into(),
        is_error: false,
        display: None,
    });

    assert_eq!(app.status(), &AppStatus::Thinking);
}

#[test]
fn concurrent_tool_progress_updates_distinct_cards_independently() {
    let mut app = test_app();
    app.submit_user_message("inspect workspace".into(), Vec::new());
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.rs"}),
        summary: Some("a.rs".into()),
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "c2".into(),
        name: "grep".into(),
        arguments: serde_json::json!({"pattern": "foo"}),
        summary: Some("foo".into()),
    });

    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "c1".into(),
        name: "read".into(),
        detail: "reading a.rs".into(),
    });
    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "c2".into(),
        name: "grep".into(),
        detail: "scanning src/".into(),
    });
    app.apply_agent_event(AgentEvent::ToolProgress {
        call_id: "c1".into(),
        name: "read".into(),
        detail: "reading b.rs".into(),
    });

    assert_eq!(app.status(), &AppStatus::RunningTool("grep".into()));
    assert!(matches!(
        &app.entries()[1],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(Some(progress)),
            ..
        } if id == "c1" && progress == "reading b.rs"
    ));
    assert!(matches!(
        &app.entries()[2],
        TranscriptEntry::ToolCall {
            id,
            status: ToolCallStatus::Running(Some(progress)),
            ..
        } if id == "c2" && progress == "scanning src/"
    ));
}

#[test]
fn clear_transcript_and_session_switch_reset_and_seed_attachment_counters() {
    let img = |name: &str| ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some(name.into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };
    let long_paste = (1..=10)
        .map(|i| format!("pasted line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut app = test_app();
    app.submit_user_blocks(vec![img("a.png"), img("b.png")]);
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: app.messages().to_vec(),
    });
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "[◫ File #3: pasted-1.txt]");
    let Some(AppAction::Submit { content, .. }) = app.handle_key(key(KeyCode::Enter)) else {
        panic!("expected Submit action");
    };
    app.submit_user_blocks(content);

    // `/clear` resets both attachment and pasted-text counters.
    app.clear_transcript();
    app.handle_paste(long_paste.clone());
    assert_eq!(app.input(), "[◫ File #1: pasted-1.txt]");
    app.set_input(String::new());

    // Resuming or switching to a session with 2 existing attachments seeds next composer chip to #3
    // while resetting `pasted-N.txt` numbering for the switched session.
    let switched_messages = vec![
        Message::user_blocks(vec![img("old1.png")]),
        Message::assistant("ok"),
        Message::user_blocks(vec![img("old2.png")]),
    ];
    app.replace_transcript_from_messages_with_compaction(switched_messages, false);
    app.reset_composer_attachment_counters();

    let user_plain: Vec<String> = app
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            TranscriptEntry::User(msg) => Some(msg.plain_text()),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_plain,
        vec!["[Image #1: old1.png]", "[Image #2: old2.png]"]
    );

    app.handle_paste(long_paste);
    assert_eq!(app.input(), "[◫ File #3: pasted-1.txt]");
}

#[test]
fn append_replayed_user_chunk_coalescing_preserves_monotonic_attachment_indices() {
    let img = |name: &str| ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some(name.into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };

    let mut app = test_app();
    app.append_replayed_user_chunk(img("a.png"), None, false);
    app.append_replayed_user_chunk(img("b.png"), None, true);
    app.append_replayed_user_chunk(img("c.png"), None, false);
    app.append_replayed_user_chunk(img("d.png"), None, true);

    assert_eq!(app.entries().len(), 2);
    assert_eq!(
        match &app.entries()[0] {
            TranscriptEntry::User(msg) => msg.plain_text(),
            other => panic!("expected user entry 0, got {other:?}"),
        },
        "[Image #1: a.png] [Image #2: b.png]"
    );
    assert_eq!(
        match &app.entries()[1] {
            TranscriptEntry::User(msg) => msg.plain_text(),
            other => panic!("expected user entry 1, got {other:?}"),
        },
        "[Image #3: c.png] [Image #4: d.png]"
    );

    app.attach_bytes(b"\x89PNG\r\n\x1a\nfake", "image/png", Some("e.png".into()));
    assert_eq!(app.input(), "[◫ Image #5: e.png]");
}

#[test]
fn reset_transcript_for_snapshot_reseeds_attachment_counter_when_replay_shrinks_history() {
    let img = |name: &str| ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some(name.into()),
        source: AttachmentSource::Base64 {
            data: "aGVsbG8=".into(),
        },
    };

    let mut app = test_app();
    app.append_replayed_user_chunk(img("a.png"), None, false);
    app.append_replayed_user_chunk(img("b.png"), None, false);
    app.append_replayed_user_chunk(img("c.png"), None, false);

    app.reset_transcript_for_snapshot();
    app.append_replayed_user_chunk(img("a.png"), None, false);

    app.attach_bytes(b"\x89PNG\r\n\x1a\nfake", "image/png", Some("d.png".into()));
    assert_eq!(app.input(), "[◫ Image #2: d.png]");
}

#[test]
fn buffered_citations_flush_at_turn_end_without_corrupting_midstream_text_and_match_replay() {
    let mut app = test_app();
    let cite_a = json!({
        "type": "web_search_result_location",
        "url": "https://example.test/a",
        "title": "Doc A",
    });
    let cite_b = json!({
        "type": "web_search_result_location",
        "url": "https://example.test/b",
        "title": "Doc B",
    });

    app.apply_agent_event(AgentEvent::ServerToolUse {
        id: "srv_1".into(),
        name: "web_search".into(),
        input: json!({ "query": "rust" }),
    });
    app.apply_agent_event(AgentEvent::ServerToolResult {
        tool_use_id: "srv_1".into(),
        content: json!([{ "url": "https://example.test/a", "title": "Doc A" }]),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::TextDelta("First part. ".into()));
    app.apply_agent_event(AgentEvent::Citation(cite_a.clone()));
    app.apply_agent_event(AgentEvent::Citation(cite_a.clone()));
    app.apply_agent_event(AgentEvent::TextDelta("Second part.".into()));
    app.apply_agent_event(AgentEvent::Citation(cite_b.clone()));

    // Mid-stream, citations are buffered so subsequent TextDelta never appends onto "Sources:".
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Assistant(
            "First part. Second part.".into()
        ))
    );

    let final_messages = vec![
        Message::user("search"),
        Message::new(
            Role::Assistant,
            vec![
                ContentBlock::ServerToolUse {
                    id: "srv_1".into(),
                    name: "web_search".into(),
                    input: json!({ "query": "rust" }),
                    wire: None,
                    extra: serde_json::Map::new(),
                },
                ContentBlock::ServerToolResult {
                    tool_use_id: "srv_1".into(),
                    content: json!([{ "url": "https://example.test/a", "title": "Doc A" }]),
                    is_error: false,
                    wire: None,
                    extra: serde_json::Map::new(),
                },
                ContentBlock::Text {
                    text: "First part. Second part.".into(),
                    citations: vec![cite_a.clone(), cite_a, cite_b],
                },
            ],
        ),
    ];
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: final_messages.clone(),
    });

    let expected_assistant = indoc! {"
        First part. Second part.

        Sources:
        - [Doc A](https://example.test/a)
        - [Doc B](https://example.test/b)"
    };
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Assistant(expected_assistant.into()))
    );

    // Replaying the persisted messages produces the exact same assistant entry.
    let mut replayed = test_app();
    replayed.replace_transcript_from_messages(final_messages);
    assert_eq!(
        replayed.entries().last(),
        Some(&TranscriptEntry::Assistant(expected_assistant.into()))
    );
}
