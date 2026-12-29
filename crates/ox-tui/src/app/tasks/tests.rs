use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::message::{AttachmentSource, ContentBlock};
use ox_core::plugin::{PluginTaskEvent, TaskStartedParams};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_core::test_support::TEST_MODEL;

use super::super::{ToolCallStatus, UserMessage, UserMessagePart};
use super::record::{transcript_entry_bytes, truncate_entry_to_bytes, truncate_head_utf8};
use super::{App, BackgroundTaskRecord, FullscreenMode, TaskKind, TranscriptEntry};

#[test]
fn from_plugin_started_falls_back_from_blank_label_to_kind_then_task_id() {
    let now = Instant::now();
    let with_kind = BackgroundTaskRecord::from_plugin_started_at(
        "demo".into(),
        TaskStartedParams {
            task_id: "task-1".into(),
            kind: "build".into(),
            label: "   ".into(),
            description: None,
            agent_id: None,
            output_path: None,
            session_id: None,
        },
        now,
    );
    assert_eq!(with_kind.name, "build");

    let with_id_fallback = BackgroundTaskRecord::from_plugin_started_at(
        "demo".into(),
        TaskStartedParams {
            task_id: "task-2".into(),
            kind: " \t ".into(),
            label: String::new(),
            description: None,
            agent_id: None,
            output_path: None,
            session_id: None,
        },
        now,
    );
    assert_eq!(with_id_fallback.name, "task-2");
}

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
        app.session(&super::SessionTarget::Subagent("worker-2".into()))
            .expect("worker-2 session")
            .entries()
            .last(),
        Some(TranscriptEntry::System(msg)) if msg == "max turns (3) reached"
    ));
}

#[test]
fn handle_task_preview_page_up_and_page_down_scroll_viewport() {
    let mut app = App::new(TEST_MODEL);
    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "demo".into(),
        params: TaskStartedParams {
            task_id: "t-scroll".into(),
            kind: "shell".into(),
            label: "scroll-demo".into(),
            description: None,
            agent_id: None,
            output_path: None,
            session_id: None,
        },
    });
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
    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "demo".into(),
        params: TaskStartedParams {
            task_id: "t-reuse".into(),
            kind: "shell".into(),
            label: "run-1".into(),
            description: None,
            session_id: None,
            agent_id: None,
            output_path: None,
        },
    });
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
    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::TaskPreview, 0));

    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "demo".into(),
        params: TaskStartedParams {
            task_id: "t-reuse".into(),
            kind: "shell".into(),
            label: "run-2".into(),
            description: None,
            session_id: None,
            agent_id: None,
            output_path: None,
        },
    });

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
        app.apply_plugin_task_event(PluginTaskEvent::Started {
            plugin_name: "demo".into(),
            params: TaskStartedParams {
                task_id: id.into(),
                kind: "shell".into(),
                label: id.into(),
                description: None,
                session_id: None,
                agent_id: None,
                output_path: None,
            },
        });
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
    assert!(app.open_entry_viewer(crate::app::EntryViewerSource::TaskPreview, 0));

    for idx in 1..=super::MAX_FINISHED_TASKS {
        start_and_finish(&mut app, &format!("t-{idx}"));
    }

    app.close_entry_viewer();
    let Some(FullscreenMode::TaskPreview(state)) = app.fullscreen() else {
        panic!("expected TaskPreview after closing EntryViewer");
    };
    assert_ne!(
        state.task_id,
        super::TaskId::Plugin {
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
fn truncate_entry_to_bytes_and_head_utf8_preserve_multibyte_char_boundaries() {
    let mut head = "é🦀abc".to_owned();
    truncate_head_utf8(&mut head, 5);
    assert_eq!(head, "é");

    let mut assistant = TranscriptEntry::Assistant("aé🦀z".into());
    truncate_entry_to_bytes(&mut assistant, 5);
    assert_eq!(assistant, TranscriptEntry::Assistant("🦀z".into()));

    let mut tool = TranscriptEntry::ToolCall {
        id: "1".into(),
        name: "t".into(),
        arguments: "é🦀".into(),
        summary: None,
        status: ToolCallStatus::Ok("🦀ok".into()),
        display: None,
        started_at: None,
        duration: None,
    };
    truncate_entry_to_bytes(&mut tool, 8);
    match tool {
        TranscriptEntry::ToolCall {
            arguments,
            status: ToolCallStatus::Ok(out),
            ..
        } => {
            assert_eq!(arguments, "é🦀");
            assert_eq!(out, "");
        }
        other => panic!("unexpected tool entry: {other:?}"),
    }

    let mut running_tool = TranscriptEntry::ToolCall {
        id: "1".into(),
        name: "t".into(),
        arguments: "ab".into(),
        summary: None,
        status: ToolCallStatus::Running(Some("é🦀".into())),
        display: None,
        started_at: None,
        duration: None,
    };
    assert_eq!(transcript_entry_bytes(&running_tool), 10);
    truncate_entry_to_bytes(&mut running_tool, 8);
    assert_eq!(transcript_entry_bytes(&running_tool), 6);
    assert!(matches!(
        &running_tool,
        TranscriptEntry::ToolCall {
            status: ToolCallStatus::Running(Some(progress)),
            ..
        } if progress == "é"
    ));

    let mut shell = TranscriptEntry::Shell {
        command: "cmd".into(),
        output: "x🦀y".into(),
        exit_code: None,
        injected: false,
    };
    truncate_entry_to_bytes(&mut shell, 8);
    assert_eq!(
        shell,
        TranscriptEntry::Shell {
            command: "cmd".into(),
            output: "🦀y".into(),
            exit_code: None,
            injected: false,
        }
    );
}

#[test]
fn user_message_truncate_to_bytes_handles_attachments_and_multibyte_boundaries() {
    let img = ContentBlock::Attachment {
        media_type: "image/png".into(),
        filename: Some("a.png".into()),
        source: AttachmentSource::Base64 {
            data: "AAAA".into(),
        },
    };

    let mut user = TranscriptEntry::User(UserMessage::from_blocks(&[
        img.clone(),
        ContentBlock::Text {
            text: "aé🦀z".into(),
        },
    ]));
    assert!(transcript_entry_bytes(&user) > 5);
    truncate_entry_to_bytes(&mut user, 5);
    assert!(transcript_entry_bytes(&user) <= 5);
    assert_eq!(user, TranscriptEntry::User("🦀z".into()));

    // Partial-excess attachment drop preserves trailing text intact.
    let mut att_drop =
        UserMessage::from_blocks(&[img.clone(), ContentBlock::Text { text: " ok".into() }]);
    assert_eq!(att_drop.byte_len(), 17);
    att_drop.truncate_to_bytes(10);
    assert_eq!(att_drop, UserMessage::from_text(" ok".into()));

    // Mid-multibyte excess rounds up via `ceil_char_boundary`, and full drain leaves empty.
    let mut multibyte = UserMessage::from_text("é🦀".into());
    multibyte.truncate_to_bytes(5);
    assert_eq!(multibyte, UserMessage::from_text("🦀".into()));
    multibyte.truncate_to_bytes(3);
    assert!(multibyte.is_empty());

    // Partial leading-text truncation keeps a surviving trailing attachment.
    let mut keep_att = UserMessage::from_blocks(&[
        ContentBlock::Text {
            text: "prefix ".into(),
        },
        img,
    ]);
    keep_att.truncate_to_bytes(17);
    assert_eq!(
        keep_att.parts(),
        &[
            UserMessagePart::Text("ix ".into()),
            UserMessagePart::Attachment {
                media_type: "image/png".into(),
                filename: Some("a.png".into()),
            },
        ]
    );
}
