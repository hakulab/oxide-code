use crossterm::event::KeyCode;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::compaction::CompactionTrigger;
use ox_core::message::Message;
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::TEST_MODEL;
use ox_protocol::display::{DisplayBlock, ToolDisplay};

use super::super::{
    AppAction, AppStatus, MAX_FINISHED_SUBAGENTS, MAX_SUBAGENT_PREVIEW_BYTES,
    MAX_SUBAGENT_PREVIEW_ENTRIES, SubagentState, SubagentStatus, ToolCallStatus, TranscriptEntry,
};
use super::{ctrl, key, test_app, type_text};

#[test]
fn new_initializes_idle_state() {
    let app = test_app();
    assert_eq!(app.model(), TEST_MODEL);
    assert_eq!(app.entries(), []);
    assert_eq!(app.messages(), []);
    assert_eq!(app.input(), "");
    assert_eq!(app.cursor(), 0);
    assert_eq!(app.scroll(), 0);
    assert_eq!(app.status(), &AppStatus::Idle);
    assert_eq!(app.usage(), Usage::default());
    assert!(!app.expanded());
    assert!(app.overlay().is_none());
    assert!(app.last_overlay_outcome().is_none());
    assert!(!app.should_quit());
    assert!(!app.is_busy());
}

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

    // Scroll up, then trigger Ctrl+L.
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

    // /clear-screen 1 keeps only the latest turn.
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

    // /clear-screen 0 hides all turns while keeping history intact.
    type_text(&mut app, "/clear-screen 0");
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::ClearScreen)
    );
    assert_eq!(app.hidden_turns(), 4);
    assert_eq!(app.visible_entries(), []);
    assert_eq!(app.messages().len(), 8);

    // Keeping more turns than exist shows everything.
    app.clear_screen(Some(10));
    assert_eq!(app.hidden_turns(), 0);
    assert_eq!(app.visible_entries().len(), 8);
}

#[test]
fn subagent_status_upsert_remove_and_clear() {
    let mut app = test_app();
    assert_eq!(app.subagents(), []);

    app.upsert_subagent(SubagentStatus {
        id: "a1".into(),
        role: "reviewer".into(),
        state: SubagentState::Running("checking diff".into()),
    });
    app.upsert_subagent(SubagentStatus {
        id: "a2".into(),
        role: "tester".into(),
        state: SubagentState::Waiting,
    });
    assert_eq!(app.subagents().len(), 2);

    // Upsert updates existing entry in place without duplicating.
    app.upsert_subagent(SubagentStatus {
        id: "a1".into(),
        role: "reviewer".into(),
        state: SubagentState::Waiting,
    });
    assert_eq!(app.subagents().len(), 2);
    assert_eq!(app.subagents()[0].state, SubagentState::Waiting);

    assert!(app.remove_subagent("a1"));
    assert!(!app.remove_subagent("missing"));
    assert_eq!(app.subagents().len(), 1);
    assert_eq!(app.subagents()[0].name, "a2");

    app.clear_subagents();
    assert_eq!(app.subagents(), []);
}

#[test]
fn team_events_enforce_preview_bounds_finished_retention_and_active_statusline_count() {
    let mut app = test_app();

    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "agent-1",
        "audit crate",
        TeammateState::Running,
    )));
    assert_eq!(app.subagents().len(), 1);
    assert_eq!(app.active_subagent_count(), 1);
    assert_eq!(app.statusline_input(80).active_subagents, Some(1));
    assert!(app.needs_spinner());

    app.apply_team_event(TeamEvent::AgentEvent {
        name: "agent-1".into(),
        event: AgentEvent::ToolCallStart {
            id: "call-0".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "lib.rs"}),
            summary: None,
        },
    });
    assert_eq!(
        app.subagents()[0].state,
        SubagentState::Running("read_file".into())
    );

    for idx in 1..=(MAX_SUBAGENT_PREVIEW_ENTRIES + 20) {
        app.apply_team_event(TeamEvent::AgentEvent {
            name: "agent-1".into(),
            event: AgentEvent::ToolCallStart {
                id: format!("call-{idx}"),
                name: "grep".into(),
                arguments: serde_json::json!({}),
                summary: None,
            },
        });
    }
    assert_eq!(
        app.subagents()[0].entries.len(),
        MAX_SUBAGENT_PREVIEW_ENTRIES
    );

    let huge = "é".repeat(MAX_SUBAGENT_PREVIEW_BYTES);
    app.apply_team_event(TeamEvent::AgentEvent {
        name: "agent-1".into(),
        event: AgentEvent::TextDelta(huge),
    });
    assert!(app.subagents()[0].preview_bytes() <= MAX_SUBAGENT_PREVIEW_BYTES);
    assert_eq!(
        app.subagents()[0].state,
        SubagentState::Running(String::new())
    );

    app.apply_team_event(TeamEvent::StateChanged {
        name: "agent-1".into(),
        state: TeammateState::Completed,
        turns: 2,
        session_id: Some("session-1".into()),
    });
    assert!(!app.needs_spinner());
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "active-peer",
        "watching",
        TeammateState::Waiting,
    )));
    assert!(!app.needs_spinner());
    for idx in 2..=(MAX_FINISHED_SUBAGENTS + 1) {
        let name = format!("agent-{idx}");
        app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
            &name,
            "task",
            TeammateState::Running,
        )));
        app.apply_team_event(TeamEvent::StateChanged {
            name,
            state: if idx % 2 == 0 {
                TeammateState::Completed
            } else {
                TeammateState::Failed("boom".into())
            },
            turns: 1,
            session_id: None,
        });
    }

    let names: Vec<&str> = app.subagents().iter().map(|r| r.name.as_str()).collect();
    assert!(!names.contains(&"agent-1"));
    assert!(names.contains(&"active-peer"));
    assert_eq!(
        app.subagents().iter().filter(|r| r.is_finished()).count(),
        MAX_FINISHED_SUBAGENTS
    );
    assert_eq!(app.active_subagent_count(), 1);
    assert_eq!(app.statusline_input(80).active_subagents, Some(1));
    assert!(!app.needs_spinner());

    app.apply_team_event(TeamEvent::StateChanged {
        name: "active-peer".into(),
        state: TeammateState::Cancelled,
        turns: 1,
        session_id: None,
    });
    assert_eq!(app.active_subagent_count(), 0);
    assert_eq!(app.statusline_input(80).active_subagents, None);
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
    for idx in 1..=MAX_FINISHED_SUBAGENTS {
        let name = format!("short-{idx}");
        app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
            &name,
            "quick job",
            TeammateState::Running,
        )));
        app.apply_team_event(TeamEvent::StateChanged {
            name,
            state: TeammateState::Completed,
            turns: 1,
            session_id: None,
        });
    }

    app.apply_team_event(TeamEvent::StateChanged {
        name: "agent-long".into(),
        state: TeammateState::Completed,
        turns: 3,
        session_id: None,
    });

    let names: Vec<&str> = app.subagents().iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names.len(), MAX_FINISHED_SUBAGENTS);
    assert!(names.contains(&"agent-long"));
    assert!(!names.contains(&"short-1"));
    assert!(names.contains(&"short-2"));
}

#[test]
fn subagent_strip_keyboard_focus_navigation_dismiss_and_cancel() {
    let mut app = test_app();

    app.handle_key(key(KeyCode::Down));
    assert!(!app.is_subagent_strip_focused());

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
    assert!(!app.is_subagent_strip_focused());

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_subagent_strip_focused());
    assert_eq!(app.selected_subagent_index(), Some(0));

    app.handle_key(key(KeyCode::Char('a')));
    assert!(app.is_subagent_strip_focused());
    assert_eq!(app.input(), "line1\nline2");

    assert_eq!(
        app.handle_key(key(KeyCode::Char('k'))),
        Some(AppAction::CancelSubagent("worker-1".into()))
    );
    assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
    assert_eq!(app.subagents().len(), 2);

    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.selected_subagent_index(), Some(1));
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.selected_subagent_index(), Some(0));
    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.selected_subagent_index(), Some(1));

    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    assert_eq!(app.handle_key(key(KeyCode::Char('x'))), None);
    assert_eq!(app.subagents().len(), 1);
    assert_eq!(app.selected_subagent_index(), Some(0));

    app.handle_key(key(KeyCode::Up));
    assert!(!app.is_subagent_strip_focused());

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_subagent_strip_focused());
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.is_subagent_strip_focused());
}

fn expect_subagent_preview(app: &super::super::App) -> &super::super::SubagentPreviewState {
    match app.fullscreen() {
        Some(super::super::FullscreenMode::SubagentPreview(state)) => state,
        other => panic!("expected FullscreenMode::SubagentPreview, got {other:?}"),
    }
}

#[test]
fn subagent_preview_open_switch_scroll_expand_kill_message_and_permission_auto_exit() {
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
    assert_eq!(app.subagents()[0].model, TEST_MODEL);

    app.handle_key(key(KeyCode::Down));
    assert!(app.is_subagent_strip_focused());
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert!(!app.is_subagent_strip_focused());
    let state = expect_subagent_preview(&app);
    assert_eq!(state.agent_name, "worker-1");
    assert!(!state.expanded);
    assert_eq!(state.scroll.get(), 0);

    state.viewport_height.set(10);
    app.handle_key(key(KeyCode::Up));
    app.handle_key(key(KeyCode::PageUp));
    app.handle_key(key(KeyCode::Down));
    assert_eq!(expect_subagent_preview(&app).scroll.get(), 8);
    app.handle_key(key(KeyCode::Home));
    assert_eq!(expect_subagent_preview(&app).scroll.get(), u16::MAX);
    app.handle_key(key(KeyCode::End));
    assert_eq!(expect_subagent_preview(&app).scroll.get(), 0);

    app.handle_key(ctrl('o'));
    assert!(expect_subagent_preview(&app).expanded);

    assert_eq!(
        app.handle_key(key(KeyCode::Char('k'))),
        Some(AppAction::CancelSubagent("worker-1".into()))
    );

    assert_eq!(app.handle_key(key(KeyCode::Char('m'))), None);
    type_text(&mut app, "draft");
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(expect_subagent_preview(&app).message_draft, None);

    assert_eq!(app.handle_key(key(KeyCode::Char('m'))), None);
    type_text(&mut app, "check ");
    app.handle_paste("line1\r\nline2\nline3!".into());
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(AppAction::SendSubagentMessage {
            to: "worker-1".into(),
            body: "check line1 line2 line3".into(),
        })
    );

    app.handle_key(key(KeyCode::Right));
    assert_eq!(expect_subagent_preview(&app).agent_name, "worker-2");
    assert_eq!(app.handle_key(key(KeyCode::Char('k'))), None);
    assert_eq!(app.handle_key(key(KeyCode::Char('m'))), None);
    assert_eq!(expect_subagent_preview(&app).message_draft, None);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(expect_subagent_preview(&app).agent_name, "worker-1");

    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.fullscreen().is_none());

    assert!(app.open_subagent_preview(0));
    app.handle_key(key(KeyCode::Esc));
    assert!(app.fullscreen().is_none());

    assert!(app.open_subagent_preview(0));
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
fn subagent_preview_syncs_target_on_removal_and_closes_when_empty() {
    let mut app = test_app();
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-1",
        "first",
        TeammateState::Running,
    )));
    app.apply_team_event(TeamEvent::Spawned(spawn_snapshot(
        "worker-2",
        "second",
        TeammateState::Running,
    )));
    assert!(app.open_subagent_preview(0));
    expect_subagent_preview(&app).scroll.set(5);
    app.set_subagent_preview_notice("temporary notice");
    app.handle_key(key(KeyCode::Char('m')));
    type_text(&mut app, "pending");

    assert!(app.remove_subagent("worker-1"));
    let state = expect_subagent_preview(&app);
    assert_eq!(state.agent_name, "worker-2");
    assert_eq!(state.scroll.get(), 0);
    assert_eq!(state.message_draft, None);
    assert_eq!(state.notice, None);

    assert!(app.remove_subagent("worker-2"));
    assert!(app.fullscreen().is_none());
}

fn spawn_snapshot(name: &str, description: &str, state: TeammateState) -> TeammateSnapshot {
    TeammateSnapshot {
        name: name.to_owned(),
        description: description.to_owned(),
        profile: Some("reviewer".to_owned()),
        model: TEST_MODEL.to_owned(),
        lifecycle: SpawnLifecycle::OneShot,
        state,
        turns: 0,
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
    assert_eq!(app.handle_key(key(KeyCode::Enter)), None);
    assert_eq!(app.latest_context_tokens(), 0);
}

#[test]
fn apply_agent_event_compaction_spinner_failure_and_warning() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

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
        }
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");
    terminal
        .draw(|frame| crate::render(&app, frame))
        .expect("draw attempt 1");
    let first_frame = crate::test_support::buffer_text(terminal.backend().buffer());
    assert!(first_frame.contains("Compacting context..."));
    assert!(!first_frame.contains("attempt 1/3"));

    app.apply_agent_event(AgentEvent::Compacting {
        attempt: 2,
        max_attempts: 3,
    });
    terminal
        .draw(|frame| crate::render(&app, frame))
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
fn apply_agent_event_preserves_tool_summary_and_normalizes_display() {
    let mut app = test_app();

    // ToolCallStart records summary. ToolResult attaches non-empty display while keeping it.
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

    // Empty ToolDisplay is normalized to None, preserving start summary.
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

    // Orphan ToolResult carries non-empty display and None start summary.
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
