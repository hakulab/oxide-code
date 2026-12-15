use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentEventStream, CancellationToken, SteeringReceiver};
use ox_core::client::Usage;
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::message::Message;
use ox_core::plugin::{
    NoopHostCallback, PluginClient, PluginCommand, PluginCommandOutput, PluginCommandOutputMode,
    PluginConfig, PluginError, PluginManifest,
};
use ox_core::state::StateStore;
use ox_core::test_support::{
    TEST_MODEL, TEST_PROVIDER, fixture_script, read_tool_events, read_usage_events,
};
use ratatui::backend::TestBackend;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::super::{
    ActiveTurn, MAX_SHELL_OUTPUT_BYTES, PluginCommandOutcome, PluginReloadOutcome,
    apply_clipboard_paste_outcome, apply_compact_result, apply_plugin_command_outcome,
    apply_plugin_reload_outcome, copy_and_report_to, format_shell_output, handle_agent_event,
    record_turn_usage, reload_plugins_in_place, run_local_shell_command,
    run_local_shell_command_with_cancel, spawn_clipboard_paste_with, spawn_plugin_command,
    write_file_and_report,
};
use super::TestHost;
use crate::app::{App, AppAction, TranscriptEntry};
use crate::clipboard::ClipboardContent;

#[test]
fn apply_compact_result_replaces_messages_and_resets_context_tokens() {
    let mut app = App::new("test-model").with_messages(vec![
        Message::user("first"),
        Message::assistant("reply"),
        Message::user("second"),
    ]);
    app.apply_agent_event(ox_core::agent::AgentEvent::TurnUsage(Usage {
        input_tokens: 9_000,
        ..Usage::default()
    }));
    assert_eq!(app.latest_context_tokens(), 9_000);

    let summary = indoc! {"
        <compaction-summary>
        Summary body
        </compaction-summary>"
    };
    let compacted_messages = vec![Message::user(summary), Message::user("second")];
    let outcome = CompactionOutcome {
        before_messages: 3,
        after_messages: 2,
        summary: summary.into(),
        trigger: CompactionTrigger::Manual,
        compacted_prefix_len: 2,
    };
    apply_compact_result(&mut app, Ok((compacted_messages.clone(), outcome)));
    assert_eq!(app.messages(), compacted_messages.as_slice());
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Compacted context (manual): 3 -> 2 messages (55 chars summary)".into()
        ))
    );
}

#[test]
fn apply_compact_result_reports_errors() {
    let cases = [
        (
            "nothing to compact",
            CompactionError::NothingToCompact,
            "Nothing to compact yet.",
        ),
        (
            "empty summary",
            CompactionError::EmptySummary,
            "compaction failed:",
        ),
    ];

    for (name, err, expected_substr) in cases {
        let mut app = App::new("test-model");
        apply_compact_result(&mut app, Err(err));
        assert!(
            matches!(
                app.entries().last(),
                Some(TranscriptEntry::System(msg)) if msg.contains(expected_substr)
            ),
            "{name}: expected {expected_substr:?}, got {:?}",
            app.entries().last()
        );
    }
}

#[tokio::test]
async fn run_local_shell_command_merges_stderr_and_preserves_exit_code() {
    let (output, code) =
        run_local_shell_command("printf 'out'; printf 'err' >&2; exit 7", None).await;
    assert_eq!(code, Some(7));
    assert_eq!(output, "out\nerr");
}

#[tokio::test]
async fn run_local_shell_command_with_cancel_kills_grandchild_on_cancel_and_drop() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    let fixture = fixture_script("spawn_grandchild.sh");

    // Cancellation kills grandchild.
    let cancel_pid_file = dir.path().join("shell-cancel.pid");
    let cancel_cmd = format!("sh '{}' '{}'", fixture.display(), cancel_pid_file.display());
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let pid_file_for_trigger = cancel_pid_file.clone();
    let trigger = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if std::fs::read_to_string(&pid_file_for_trigger)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .is_some()
            {
                cancel_trigger.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel_trigger.cancel();
    });

    let (output, code) = run_local_shell_command_with_cancel(&cancel_cmd, None, cancel).await;
    trigger.await.expect("trigger task");
    assert_eq!(output, "[cancelled]");
    assert_eq!(code, None);

    let cancel_raw: i32 = std::fs::read_to_string(&cancel_pid_file)
        .expect("cancel pid file written")
        .trim()
        .parse()
        .expect("valid pid");
    let cancel_grandchild = Pid::from_raw(cancel_raw).expect("non-zero pid");
    let mut exited = false;
    for _ in 0..40 {
        if matches!(test_kill_process(cancel_grandchild), Err(Errno::SRCH)) {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        exited,
        "cancelling local shell command should kill grandchild {cancel_raw}"
    );

    // Dropping the future mid-flight kills grandchild.
    let drop_pid_file = dir.path().join("shell-drop.pid");
    let drop_cmd = format!("sh '{}' '{}'", fixture.display(), drop_pid_file.display());
    let mut fut = Box::pin(run_local_shell_command_with_cancel(
        &drop_cmd,
        None,
        CancellationToken::new(),
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(&drop_pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for drop pid file"
        );
        tokio::select! {
            _ = &mut fut => panic!("command finished before drop"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    let drop_raw: i32 = std::fs::read_to_string(&drop_pid_file)
        .expect("drop pid file written")
        .trim()
        .parse()
        .expect("valid pid");
    let drop_grandchild = Pid::from_raw(drop_raw).expect("non-zero pid");

    drop(fut);

    let mut drop_exited = false;
    for _ in 0..40 {
        if matches!(test_kill_process(drop_grandchild), Err(Errno::SRCH)) {
            drop_exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        drop_exited,
        "dropping local shell command future should kill grandchild {drop_raw}"
    );
}

#[test]
fn format_shell_output_truncates_on_utf8_char_boundary() {
    // Multi-byte UTF-8 char ('é' = 2 bytes) straddling the 64 KiB boundary must not emit Unicode
    // replacement characters.
    let mut payload = vec![b'a'; MAX_SHELL_OUTPUT_BYTES - 1];
    payload.extend_from_slice("é tail".as_bytes());
    let formatted = format_shell_output(&payload, b"");
    assert!(!formatted.contains(char::REPLACEMENT_CHARACTER));
    assert!(formatted.ends_with("\n... [output truncated at 64 KiB]"));
}

#[test]
fn record_turn_usage_persists_usage_when_state_store_is_attached() {
    let app_without_store = App::new(TEST_MODEL);
    record_turn_usage(
        &app_without_store,
        Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        },
        None,
        None,
        false,
    );

    let store = Arc::new(Mutex::new(
        StateStore::open_in_memory().expect("open in-memory state store"),
    ));
    let app = App::new(TEST_MODEL)
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-1")
        .with_state_store(Arc::clone(&store));
    record_turn_usage(
        &app,
        Usage {
            input_tokens: 120,
            output_tokens: 45,
            reasoning_tokens: 30,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
        },
        Some(250),
        Some(12),
        false,
    );

    let events = read_usage_events(&store.lock().expect("lock state store"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].input_tokens, 120);
    assert_eq!(events[0].output_tokens, 45);
    assert_eq!(events[0].reasoning_tokens, 30);
    assert_eq!(events[0].cache_read_tokens, 10);
    assert_eq!(events[0].cache_write_tokens, 5);
    assert_eq!(events[0].duration_ms, Some(250));
    assert_eq!(events[0].ttft_ms, Some(12));
    assert_eq!(events[0].cost_micros, None);
    assert!(!events[0].is_error);

    let priced_app = App::new(TEST_MODEL)
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-priced")
        .with_model_pricing(ox_core::catalog::ModelPricing {
            input: 2.0,
            output: 10.0,
            cache_read: 0.5,
            cache_write: 4.0,
        })
        .with_state_store(Arc::clone(&store));
    record_turn_usage(
        &priced_app,
        Usage {
            input_tokens: 1_000,
            output_tokens: 500,
            reasoning_tokens: 100,
            cache_read_tokens: 200,
            cache_write_tokens: 50,
        },
        Some(500),
        Some(20),
        false,
    );
    record_turn_usage(&priced_app, Usage::default(), Some(100), None, true);

    let all_events = read_usage_events(&store.lock().expect("lock state store"));
    assert_eq!(all_events.len(), 3);
    assert_eq!(all_events[1].cost_micros, Some(7_300));
    assert!(!all_events[1].is_error);
    assert_eq!(all_events[2].cost_micros, None);
    assert!(all_events[2].is_error);
}

#[test]
fn handle_agent_event_records_tool_event_and_context_snapshot() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let db_path = dir.path().join("state.db");
    let store = Arc::new(Mutex::new(
        StateStore::open(&db_path).expect("open state store"),
    ));
    let mut app = App::new(TEST_MODEL)
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-42")
        .with_context_window(200_000)
        .with_auto_compact_threshold_pct(85)
        .with_state_store(Arc::clone(&store));
    app.set_context_metadata(1_000, 2_000, 8);
    let mut active_turn = ActiveTurn::default();

    handle_agent_event(
        Some(AgentEvent::ToolCallStart {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
            summary: Some("ls".into()),
        }),
        &mut app,
        &mut active_turn,
    );
    handle_agent_event(
        Some(AgentEvent::ToolResult {
            call_id: "call_1".into(),
            name: "bash".into(),
            content: "Cargo.toml\nsrc".into(),
            is_error: true,
            display: None,
        }),
        &mut app,
        &mut active_turn,
    );

    let tool_events = read_tool_events(&store.lock().expect("lock state store"));
    assert_eq!(tool_events.len(), 1);
    assert_eq!(tool_events[0].session_id.as_deref(), Some("session-42"));
    assert_eq!(tool_events[0].tool_name, "bash");
    assert!(tool_events[0].is_error);
    assert!(tool_events[0].duration_ms.is_some());
    assert_eq!(tool_events[0].output_bytes, Some(14));

    let ctx = app.plugin_command_context(Some((104, 25)));
    assert!(ctx.render.is_some());
    let snapshot = ctx
        .session_context
        .expect("session_context should be populated");
    assert_eq!(snapshot.model, TEST_MODEL);
    assert_eq!(snapshot.provider.as_deref(), Some(TEST_PROVIDER));
    assert_eq!(snapshot.session_id.as_deref(), Some("session-42"));
    assert_eq!(snapshot.context_window, Some(200_000));
    assert_eq!(snapshot.auto_compact_threshold_pct, Some(85));
    assert_eq!(snapshot.system_tokens, 1_000);
    assert_eq!(snapshot.tool_schema_tokens, 2_000);
    assert_eq!(snapshot.tool_count, 8);
}

#[test]
fn handle_agent_event_records_multi_turn_ttft_duration_and_error_usage() {
    let store = Arc::new(Mutex::new(
        StateStore::open_in_memory().expect("open in-memory state store"),
    ));
    let mut app = App::new(TEST_MODEL)
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-7")
        .with_state_store(Arc::clone(&store));
    let mut active_turn = ActiveTurn::default();
    active_turn.reset_model_turn();

    handle_agent_event(
        Some(AgentEvent::TextDelta(String::new())),
        &mut app,
        &mut active_turn,
    );
    assert_eq!(active_turn.ttft_ms, None);

    handle_agent_event(
        Some(AgentEvent::TextDelta("calling tool".into())),
        &mut app,
        &mut active_turn,
    );
    assert!(active_turn.ttft_ms.is_some());

    handle_agent_event(
        Some(AgentEvent::TurnUsage(Usage {
            input_tokens: 100,
            output_tokens: 25,
            reasoning_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        &mut app,
        &mut active_turn,
    );
    handle_agent_event(
        Some(AgentEvent::ToolCallStart {
            id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            summary: None,
        }),
        &mut app,
        &mut active_turn,
    );
    handle_agent_event(
        Some(AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "ok".into(),
            is_error: false,
            display: None,
        }),
        &mut app,
        &mut active_turn,
    );
    assert!(active_turn.model_turn_started_at.is_some());
    assert_eq!(active_turn.ttft_ms, None);

    handle_agent_event(
        Some(AgentEvent::ThinkingDelta("thinking".into())),
        &mut app,
        &mut active_turn,
    );
    handle_agent_event(
        Some(AgentEvent::TurnUsage(Usage {
            input_tokens: 150,
            output_tokens: 40,
            reasoning_tokens: 15,
            cache_read_tokens: 50,
            cache_write_tokens: 0,
        })),
        &mut app,
        &mut active_turn,
    );
    handle_agent_event(
        Some(AgentEvent::Error("rate limit".into())),
        &mut app,
        &mut active_turn,
    );

    let events = read_usage_events(&store.lock().expect("lock state store"));
    assert_eq!(events.len(), 3);
    assert!(!events[0].is_error);
    assert!(events[0].ttft_ms.is_some());
    assert!(events[0].duration_ms.is_some());
    assert_eq!(events[0].reasoning_tokens, 10);

    assert!(!events[1].is_error);
    assert!(events[1].ttft_ms.is_some());
    assert!(events[1].duration_ms.is_some());
    assert_eq!(events[1].reasoning_tokens, 15);

    assert!(events[2].is_error);
    assert_eq!(events[2].input_tokens, 0);
    assert_eq!(events[2].output_tokens, 0);
    assert!(events[2].duration_ms.is_some());
}

#[test]
fn copy_and_report_to_formats_singular_and_plural_line_counts() {
    let mut app = App::new("test-model");
    let mut buf = Vec::new();
    copy_and_report_to(&mut app, &mut buf, "one line");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 1 line (8 bytes) to clipboard".into()
        ))
    );

    buf.clear();
    copy_and_report_to(&mut app, &mut buf, "first\nsecond");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 2 lines (12 bytes) to clipboard".into()
        ))
    );
}

#[test]
fn copy_and_report_to_warns_on_large_payload() {
    let mut app = App::new("test-model");
    let mut buf = Vec::new();
    let large = "x".repeat(crate::clipboard::OSC52_LARGE_PAYLOAD_BYTES + 1);
    copy_and_report_to(&mut app, &mut buf, &large);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Copied 1 line ({} bytes) to clipboard (large payload may be truncated by terminal)",
            large.len()
        )))
    );
}

#[test]
fn copy_and_report_to_reports_writer_error() {
    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut app = App::new("test-model");
    let mut failing = FailingWriter;
    copy_and_report_to(&mut app, &mut failing, "hello");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "failed to copy to clipboard: broken pipe".into()
        ))
    );
}

#[test]
fn write_file_and_report_creates_parents_and_reports_counts() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let path = dir.path().join("nested").join("export.md");
    let mut app = App::new("test-model");

    write_file_and_report(&mut app, &path, "line 1\nline 2\n");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read exported file"),
        "line 1\nline 2\n"
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Exported 2 lines (14 bytes) to {}",
            path.display()
        )))
    );
}

#[test]
fn write_file_and_report_formats_singular_line_and_reports_errors() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut app = App::new("test-model");

    let single = dir.path().join("single.md");
    write_file_and_report(&mut app, &single, "only one line");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Exported 1 line (13 bytes) to {}",
            single.display()
        )))
    );

    let blocked_parent = single.join("child.md");
    write_file_and_report(&mut app, &blocked_parent, "blocked");
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to write")
    ));

    write_file_and_report(&mut app, dir.path(), "cannot overwrite dir");
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("failed to write")
    ));
}

#[tokio::test]
async fn spawn_plugin_command_invokes_plugin_and_forwards_outcome() {
    let expected = PluginCommandOutput {
        content: "## Ping OK".into(),
        description: None,
        mode: PluginCommandOutputMode::Markdown,
        view: None,
    };
    let client = mock_command_plugin("ox-demo", "ping", expected.clone()).await;
    let mut app = App::new("test-model").with_plugins(vec![client]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    spawn_plugin_command(
        &mut app,
        &tx,
        "ox-demo".into(),
        "ping".into(),
        "arg1".into(),
        (104, 25),
    );
    let outcome = rx.recv().await.expect("plugin command outcome");
    assert_eq!(outcome.plugin, "ox-demo");
    assert_eq!(outcome.command, "ping");
    assert_eq!(outcome.result.expect("command output"), expected);
}

#[test]
fn spawn_plugin_command_reports_missing_plugin() {
    let mut app = App::new("test-model");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_plugin_command(
        &mut app,
        &tx,
        "ox-missing".into(),
        "ping".into(),
        String::new(),
        (104, 25),
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "plugin `ox-missing` is not available".into()
        ))
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn apply_plugin_command_outcome_appends_transcript_entries_and_reports_errors() {
    let cases = [
        (
            "markdown output",
            Ok(PluginCommandOutput {
                content: "## Custom Stats".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
            }),
            Some(TranscriptEntry::Markdown("## Custom Stats".into())),
            None,
        ),
        (
            "system output",
            Ok(PluginCommandOutput {
                content: "done".into(),
                description: None,
                mode: PluginCommandOutputMode::System,
                view: None,
            }),
            Some(TranscriptEntry::System("done".into())),
            None,
        ),
        (
            "plugin error",
            Err(PluginError::Closed),
            None,
            Some("plugin `ox-stats` command `/stats` failed"),
        ),
    ];

    for (name, result, exact_entry, err_substr) in cases {
        let mut app = App::new("test-model");
        let mut active_turn = ActiveTurn::default();
        let mut handlers = TestHost::<TestBackend>::default();

        apply_plugin_command_outcome(
            PluginCommandOutcome {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: String::new(),
                viewport: (104, 25),
                resize_generation: None,
                parsed_view: None,
                result,
            },
            &mut app,
            &mut active_turn,
            &mut handlers,
        );

        if let Some(expected) = exact_entry {
            assert_eq!(app.entries().last(), Some(&expected), "{name}");
        }
        if let Some(substr) = err_substr {
            assert!(
                matches!(
                    app.entries().last(),
                    Some(TranscriptEntry::System(msg)) if msg.contains(substr)
                ),
                "{name}: expected {substr:?}, got {:?}",
                app.entries().last()
            );
        }
    }
}

#[test]
fn apply_plugin_command_outcome_starts_prompt_turn() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn::default();
    let mut started = Vec::new();
    let mut host = TestHost::<TestBackend> {
        start_turn: Box::new(
            |messages: Vec<Message>, _rx: SteeringReceiver, _cancel: CancellationToken| {
                started.push(messages);
                Box::pin(futures_util::stream::empty()) as AgentEventStream
            },
        ),
        ..TestHost::default()
    };

    apply_plugin_command_outcome(
        PluginCommandOutcome {
            plugin: "ox-prompts".into(),
            command: "review".into(),
            args: String::new(),
            viewport: (104, 25),
            resize_generation: None,
            parsed_view: None,
            result: Ok(PluginCommandOutput {
                content: "Review this PR".into(),
                description: None,
                mode: PluginCommandOutputMode::Prompt,
                view: None,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut host,
    );
    drop(host);
    assert_eq!(started.len(), 1);
    assert!(active_turn.stream.is_some());
}

#[test]
fn apply_plugin_command_outcome_opens_and_updates_plugin_view_without_appending_transcript() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn::default();
    let mut handlers = TestHost::<TestBackend>::default();

    let make_view = |filter: &str| {
        crate::render::plugin_view_types::CachedPluginView::from_value(serde_json::json!({
            "title": "Stats",
            "active_filter": filter,
            "tabs": [
                { "id": "overview", "label": "Overview", "filterable": true, "lines": ["row 1"] },
                { "id": "models", "label": "Models", "filterable": true, "lines": ["row 2"] },
            ],
        }))
        .expect("valid view")
    };

    apply_plugin_command_outcome(
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
            viewport: (104, 25),
            resize_generation: None,
            parsed_view: Some(make_view("week")),
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );

    assert_eq!(app.entries(), []);
    assert!(matches!(
        app.fullscreen(),
        Some(crate::app::FullscreenMode::PluginView(state))
            if state.plugin_name == "ox-stats"
                && state.command_name == "stats"
                && state.active_tab == 0
                && state.view.active_filter.as_deref() == Some("week")
    ));

    app.handle_key(crate::test_support::key('2'));
    apply_plugin_command_outcome(
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "all".into(),
            viewport: (104, 25),
            resize_generation: None,
            parsed_view: Some(make_view("all")),
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );

    assert_eq!(app.entries(), []);
    assert!(matches!(
        app.fullscreen(),
        Some(crate::app::FullscreenMode::PluginView(state))
            if state.active_tab == 1
                && state.scroll_offset == 0
                && state.view.active_filter.as_deref() == Some("all")
    ));
}

#[test]
fn apply_plugin_command_outcome_falls_back_to_markdown_when_view_has_no_tabs() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn::default();
    let mut handlers = TestHost::<TestBackend>::default();

    apply_plugin_command_outcome(
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: String::new(),
            viewport: (104, 25),
            resize_generation: None,
            parsed_view: Some(crate::render::plugin_view_types::CachedPluginView::default()),
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );

    assert!(app.fullscreen().is_none());
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Markdown("## Fallback Markdown".into()))
    );
}

#[test]
fn apply_clipboard_paste_outcome_attaches_image() {
    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(
        &mut app,
        Ok(ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\nclip".to_vec(),
        }),
    );
    assert_eq!(app.pending_attachments().len(), 1);
    assert!(app.pending_attachments()[0].label.contains("clipboard.png"));
}

#[test]
fn apply_clipboard_paste_outcome_inserts_text() {
    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(
        &mut app,
        Ok(ClipboardContent::Text("pasted from clip".into())),
    );
    assert_eq!(app.input(), "pasted from clip");
}

#[test]
fn apply_clipboard_paste_outcome_reports_error() {
    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(&mut app, Err("socket unavailable".into()));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("socket unavailable")
    ));
}

#[test]
fn apply_clipboard_paste_outcome_rejects_image_in_focused_side_chat() {
    let mut app = App::new("test-model");
    app.open_side_chat(None, "Image test".into(), Vec::new(), 0);
    let main_entries_before = app.entries().len();

    apply_clipboard_paste_outcome(
        &mut app,
        Ok(ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\nclip".to_vec(),
        }),
    );

    assert_eq!(app.pending_attachments(), []);
    assert_eq!(app.entries().len(), main_entries_before);
    assert!(matches!(
        app.side_chat().expect("side").entries.last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("image attachments")
    ));
}

#[test]
fn apply_clipboard_paste_outcome_reports_error_in_focused_side_chat() {
    let mut app = App::new("test-model");
    app.open_side_chat(None, "Error test".into(), Vec::new(), 0);
    let main_entries_before = app.entries().len();

    apply_clipboard_paste_outcome(&mut app, Err("socket unavailable".into()));

    assert_eq!(app.entries().len(), main_entries_before);
    assert!(matches!(
        app.side_chat().expect("side").entries.last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("socket unavailable")
    ));
}

#[tokio::test]
async fn spawn_clipboard_paste_with_forwards_content() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_clipboard_paste_with(&tx, || Ok(ClipboardContent::Text("clipboard text".into())));
    assert_eq!(
        rx.recv().await,
        Some(Ok(ClipboardContent::Text("clipboard text".into())))
    );
}

#[tokio::test]
async fn spawn_clipboard_paste_with_forwards_reader_error() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_clipboard_paste_with(&tx, || Err(anyhow::anyhow!("clipboard unavailable")));
    let err = rx
        .recv()
        .await
        .expect("error outcome")
        .expect_err("expected error");
    assert!(err.contains("clipboard unavailable"));
}

#[tokio::test]
async fn spawn_clipboard_paste_with_reports_reader_panic() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_clipboard_paste_with(&tx, || -> anyhow::Result<_> {
        panic!("simulated clipboard panic");
    });
    let panic_err = rx
        .recv()
        .await
        .expect("panic outcome")
        .expect_err("expected join error");
    assert!(panic_err.contains("panicked"));
}

#[tokio::test]
async fn apply_plugin_reload_outcome_handles_empty_success_partial_failure_and_busy_guard() {
    let mut app = App::new(TEST_MODEL);
    apply_plugin_reload_outcome(&mut app, PluginReloadOutcome::default());
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "No plugins configured to reload.".into()
        ))
    );

    let alpha = mock_command_plugin(
        "alpha",
        "hello",
        PluginCommandOutput {
            content: "hi".into(),
            description: None,
            mode: PluginCommandOutputMode::System,
            view: None,
        },
    )
    .await;
    apply_plugin_reload_outcome(
        &mut app,
        PluginReloadOutcome {
            plugins: vec![Arc::clone(&alpha)],
            failed: Vec::new(),
        },
    );
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Reloaded 1 plugin.".into()))
    );

    apply_plugin_reload_outcome(
        &mut app,
        PluginReloadOutcome {
            plugins: vec![alpha],
            failed: vec![("broken".into(), "spawn failed".into())],
        },
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Reloaded 1 plugin, 1 failed (broken: spawn failed).".into()
        ))
    );

    app.set_input("/plugin reload".into());
    let idle_action = app.handle_key(crossterm::event::KeyEvent::from(
        crossterm::event::KeyCode::Enter,
    ));
    assert_eq!(idle_action, Some(AppAction::ReloadPlugins));

    app.submit_user_message("working".into(), Vec::new());
    app.set_input("/plugin reload".into());
    let action = app.handle_key(crossterm::event::KeyEvent::from(
        crossterm::event::KeyCode::Enter,
    ));
    assert_eq!(action, None);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Cannot reload plugins while the agent is busy.".into()
        ))
    );
}

#[tokio::test]
async fn reload_plugins_in_place_retains_failed_plugin_for_subsequent_retry() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let count_path = count_file.display();
    let script_path = dir.path().join("fail_second_spawn.sh");
    std::fs::write(
        &script_path,
        formatdoc! {r#"
            #!/bin/sh
            count=0
            if [ -f "{count_path}" ]; then
                count=$(cat "{count_path}")
            fi
            count=$((count + 1))
            printf '%s' "$count" > "{count_path}"

            if [ "$count" -eq 2 ]; then
                exit 1
            fi

            while IFS= read -r line; do
                id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"name":"retryable","version":"0.1.0"}}}}\n' "$id"
                        ;;
                    *'"method":"shutdown"'*)
                        printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
                        exit 0
                        ;;
                esac
            done
        "#},
    )
    .expect("write retryable plugin script");
    let mut perms = std::fs::metadata(&script_path)
        .expect("script metadata")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).expect("chmod script");

    let cfg = PluginConfig {
        name: "retryable".into(),
        command: vec!["sh".into(), script_path.to_string_lossy().into_owned()],
        enabled: None,
        timeout_ms: Some(5_000),
        env: BTreeMap::new(),
        config: serde_json::Value::Null,
    };
    let client = Arc::new(
        PluginClient::spawn(&cfg, Arc::new(NoopHostCallback), None)
            .await
            .expect("initial spawn"),
    );

    let mut app = App::new(TEST_MODEL).with_plugins(vec![Arc::clone(&client)]);

    let first = reload_plugins_in_place(app.plugins().to_vec()).await;
    assert_eq!(first.plugins.len(), 1);
    assert_eq!(first.failed.len(), 1);
    assert!(client.is_unavailable());
    apply_plugin_reload_outcome(&mut app, first);
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.unavailable_plugin_count(), 1);
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.starts_with("Reloaded 0 plugins, 1 failed (retryable:")
    ));

    let second = reload_plugins_in_place(app.plugins().to_vec()).await;
    assert_eq!(second.plugins.len(), 1);
    assert_eq!(second.failed, Vec::<(String, String)>::new());
    assert!(!client.is_unavailable());
    apply_plugin_reload_outcome(&mut app, second);
    assert_eq!(app.plugins().len(), 1);
    assert_eq!(app.unavailable_plugin_count(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Reloaded 1 plugin.".into()))
    );

    client.shutdown().await.expect("shutdown");
}

async fn mock_command_plugin(
    name: &str,
    command: &str,
    response: PluginCommandOutput,
) -> Arc<PluginClient> {
    let (client_write, server_read) = tokio::io::duplex(4096);
    let (server_write, client_read) = tokio::io::duplex(4096);
    let manifest = PluginManifest {
        name: name.into(),
        version: "0.1.0".into(),
        protocol_version: None,
        supported_protocol_versions: Vec::new(),
        capabilities: ox_core::plugin::PluginCapabilities::default(),
        tools: Vec::new(),
        commands: vec![PluginCommand {
            name: command.into(),
            description: "Mock command".into(),
            default_keybinding: None,
            arguments: Vec::new(),
        }],
        hooks: Vec::new(),
        prompt_sections: Vec::new(),
        attachment_converters: Vec::new(),
        hints: Vec::new(),
        compaction: false,
        services: Vec::new(),
    };
    tokio::spawn(async move {
        let mut reader = BufReader::new(server_read);
        let mut server_write = server_write;
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let init_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": manifest,
            });
            let mut raw = serde_json::to_string(&init_resp).expect("serialize init response");
            raw.push('\n');
            _ = server_write.write_all(raw.as_bytes()).await;
            _ = server_write.flush().await;
        }
        line.clear();
        if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let invoke_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": response,
            });
            let mut raw = serde_json::to_string(&invoke_resp).expect("serialize invoke response");
            raw.push('\n');
            _ = server_write.write_all(raw.as_bytes()).await;
            _ = server_write.flush().await;
        }
    });
    Arc::new(
        PluginClient::from_io(
            client_read,
            client_write,
            serde_json::Value::Null,
            Duration::from_secs(2),
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("connect mock command plugin"),
    )
}
