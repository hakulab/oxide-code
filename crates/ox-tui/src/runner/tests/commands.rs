use std::io;
use std::sync::{Arc, Mutex};

use indoc::indoc;
use ox_core::agent::{AgentEventStream, SteeringReceiver};
use ox_core::client::Usage;
use ox_core::compaction::{CompactionError, CompactionOutcome, CompactionTrigger};
use ox_core::message::Message;
use ox_core::plugin::{PluginCommandOutput, PluginCommandOutputMode, PluginError};
use ox_core::state::StateStore;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::super::{
    ActiveTurn, EditorOutcome, LoopHandlers, MAX_SHELL_OUTPUT_BYTES, format_shell_output,
    handle_show_stats, record_turn_usage, run_local_shell_command,
};
use crate::app::{App, TranscriptEntry};
use crate::input::command::StatsRange;

#[test]
fn apply_compact_result_replaces_messages_and_handles_errors() {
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
    super::super::apply_compact_result(&mut app, Ok((compacted_messages.clone(), outcome)));
    assert_eq!(app.messages(), compacted_messages.as_slice());
    assert_eq!(app.latest_context_tokens(), 0);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Compacted context (manual): 3 -> 2 messages (55 chars summary)".into()
        ))
    );

    super::super::apply_compact_result(&mut app, Err(CompactionError::NothingToCompact));
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("Nothing to compact yet.".into()))
    );

    super::super::apply_compact_result(&mut app, Err(CompactionError::EmptySummary));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("compaction failed:")
    ));
}

#[tokio::test]
async fn run_local_shell_command_merges_stderr_preserves_exit_code_and_truncates_utf8() {
    let (output, code) =
        run_local_shell_command("printf 'out'; printf 'err' >&2; exit 7", None).await;
    assert_eq!(code, Some(7));
    assert_eq!(output, "out\nerr");

    // Multi-byte UTF-8 char ('é' = 2 bytes) straddling the 64 KiB boundary must not emit Unicode
    // replacement characters.
    let mut payload = vec![b'a'; MAX_SHELL_OUTPUT_BYTES - 1];
    payload.extend_from_slice("é tail".as_bytes());
    let formatted = format_shell_output(&payload, b"");
    assert!(!formatted.contains(char::REPLACEMENT_CHARACTER));
    assert!(formatted.ends_with("\n... [output truncated at 64 KiB]"));
}

#[test]
fn record_turn_usage_and_handle_show_stats_cover_store_and_fallback() {
    let mut no_store_app = App::new("gemini-4-hydrogen");
    record_turn_usage(
        &no_store_app,
        Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        },
    );
    handle_show_stats(&mut no_store_app, StatsRange::All);
    assert!(matches!(
        no_store_app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("no state store configured")
    ));

    let store = Arc::new(Mutex::new(
        StateStore::open_in_memory().expect("open in-memory state store"),
    ));
    let mut app = App::new("gemini-4-hydrogen")
        .with_provider("google")
        .with_session_id("session-1")
        .with_state_store(Arc::clone(&store));
    record_turn_usage(
        &app,
        Usage {
            input_tokens: 120,
            output_tokens: 45,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            ..Usage::default()
        },
    );
    handle_show_stats(&mut app, StatsRange::Day);
    let Some(TranscriptEntry::Markdown(rendered)) = app.entries().last() else {
        panic!("expected markdown stats summary entry");
    };
    assert!(rendered.contains("## Usage Statistics (Last 24 hours)"));
    assert!(rendered.contains("| Turns | 1 |"));
    assert!(rendered.contains("| `gemini-4-hydrogen` | 1 | 120 | 45 | 10 | 5 |"));
}

#[test]
fn copy_and_report_to_formats_singular_plural_large_and_error() {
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
    let mut buf = Vec::new();
    super::super::copy_and_report_to(&mut app, &mut buf, "one line");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 1 line (8 bytes) to clipboard".into()
        ))
    );

    buf.clear();
    super::super::copy_and_report_to(&mut app, &mut buf, "first\nsecond");
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(
            "Copied 2 lines (12 bytes) to clipboard".into()
        ))
    );

    buf.clear();
    let large = "x".repeat(crate::clipboard::OSC52_LARGE_PAYLOAD_BYTES + 1);
    super::super::copy_and_report_to(&mut app, &mut buf, &large);
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System(format!(
            "Copied 1 line ({} bytes) to clipboard (large payload may be truncated by terminal)",
            large.len()
        )))
    );

    let mut failing = FailingWriter;
    super::super::copy_and_report_to(&mut app, &mut failing, "hello");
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

    super::super::write_file_and_report(&mut app, &path, "line 1\nline 2\n");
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
fn apply_plugin_command_outcome_handles_markdown_system_prompt_and_error() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn {
        stream: None,
        steering: None,
    };
    let mut started = Vec::new();
    let mut handlers = LoopHandlers {
        start_turn: |messages: Vec<Message>, _rx: SteeringReceiver| {
            started.push(messages);
            Box::pin(futures_util::stream::empty()) as AgentEventStream
        },
        on_rewind: |_: usize, _: &[Message]| Ok::<(), String>(()),
        open_editor: |_: &mut Terminal<TestBackend>, _: &str| {
            Ok::<_, anyhow::Error>(EditorOutcome::Updated(String::new()))
        },
        fork_session: |_: Option<usize>| {
            Ok::<Option<(String, Option<Vec<Message>>)>, anyhow::Error>(None)
        },
        switch_session: |_: &str| -> anyhow::Result<Vec<Message>> {
            anyhow::bail!("no session store configured")
        },
        on_compact: |_: Option<String>, _: Vec<Message>| {
            Box::pin(async { Err(ox_core::compaction::CompactionError::NothingToCompact) })
                as super::super::CompactFuture<'_>
        },
    };

    super::super::apply_plugin_command_outcome(
        super::super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Ok(PluginCommandOutput {
                content: "## Custom Stats".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::Markdown("## Custom Stats".into()))
    );

    super::super::apply_plugin_command_outcome(
        super::super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Ok(PluginCommandOutput {
                content: "done".into(),
                description: None,
                mode: PluginCommandOutputMode::System,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(
        app.entries().last(),
        Some(&TranscriptEntry::System("done".into()))
    );

    super::super::apply_plugin_command_outcome(
        super::super::PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            result: Err(PluginError::Closed),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("plugin `ox-stats` command `/stats` failed")
    ));

    super::super::apply_plugin_command_outcome(
        super::super::PluginCommandOutcome {
            plugin: "ox-prompts".into(),
            command: "review".into(),
            result: Ok(PluginCommandOutput {
                content: "Review this PR".into(),
                description: None,
                mode: PluginCommandOutputMode::Prompt,
            }),
        },
        &mut app,
        &mut active_turn,
        &mut handlers,
    );
    assert_eq!(started.len(), 1);
    assert!(active_turn.stream.is_some());
}

#[test]
fn apply_clipboard_paste_outcome_handles_image_text_and_error() {
    let mut app = App::new("test-model");

    super::super::apply_clipboard_paste_outcome(
        &mut app,
        Ok(crate::clipboard::ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\nclip".to_vec(),
        }),
    );
    assert_eq!(app.pending_attachments().len(), 1);
    assert!(app.pending_attachments()[0].label.contains("clipboard.png"));

    super::super::apply_clipboard_paste_outcome(
        &mut app,
        Ok(crate::clipboard::ClipboardContent::Text(
            "pasted from clip".into(),
        )),
    );
    assert_eq!(app.input(), "pasted from clip");

    super::super::apply_clipboard_paste_outcome(&mut app, Err("socket unavailable".into()));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("socket unavailable")
    ));
}

#[tokio::test]
async fn spawn_clipboard_paste_with_forwards_content_errors_and_panics() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    super::super::spawn_clipboard_paste_with(&tx, || {
        Ok(crate::clipboard::ClipboardContent::Text(
            "clipboard text".into(),
        ))
    });
    assert_eq!(
        rx.recv().await,
        Some(Ok(crate::clipboard::ClipboardContent::Text(
            "clipboard text".into()
        )))
    );

    super::super::spawn_clipboard_paste_with(&tx, || Err(anyhow::anyhow!("clipboard unavailable")));
    let err = rx
        .recv()
        .await
        .expect("error outcome")
        .expect_err("expected error");
    assert!(err.contains("clipboard unavailable"));

    super::super::spawn_clipboard_paste_with(&tx, || -> anyhow::Result<_> {
        panic!("simulated clipboard panic");
    });
    let panic_err = rx
        .recv()
        .await
        .expect("panic outcome")
        .expect_err("expected join error");
    assert!(panic_err.contains("panicked"));
}
