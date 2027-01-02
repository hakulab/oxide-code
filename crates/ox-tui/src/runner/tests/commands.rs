use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use crossterm::event::KeyCode;
use indoc::{formatdoc, indoc};
use ox_core::agent::{
    Agent, AgentConfig, AgentEvent, AgentEventStream, CancellationToken, DetachHandle,
    SteeringReceiver,
};
use ox_core::catalog::{ModelCatalog, ModelPricing};
use ox_core::client::{
    ClientError, EventStream, ReasoningEffort, Request, ResolvedAuthProvider, Usage, Wire,
};
use ox_core::compaction::{
    CompactionError, CompactionMetadata, CompactionOutcome, CompactionTrigger,
};
use ox_core::config::ProviderWire;
use ox_core::mailbox::{PeerMessage, ROOT_PEER_ID};
use ox_core::message::Message;
use ox_core::plugin::{
    AUTH_CHALLENGE_NOTICE_KEY, AuthLoginResult, HostNoticeParams, NoopHostCallback, PluginClient,
    PluginCommand, PluginCommandOutput, PluginCommandOutputMode, PluginError, PluginManifest,
    PluginNoticeEvent, PluginNoticeSeverity, PluginTaskEvent, TaskStartedParams,
};
use ox_core::session::{SessionArchiveFilter, SessionStore};
use ox_core::subagent::{
    AgentSpawner, ConfigModelResolver, ResolvedModelTarget, SpawnPersistence, SpawnSpec, TeamEvent,
    TeamHandle, TeamSpawnOptions, TeammateState,
};
use ox_core::test_support::{
    GrandchildMode, RestartPluginFixture, ScriptedWire, SessionSeed, TEST_MODEL, TEST_MODEL_ALT,
    TEST_PROVIDER, assert_process_exits, grandchild_command, wait_for_pid_file,
};
use ox_core::tools::{ToolContext, ToolRegistry};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::super::actions::{
    PluginCommandInvocation, apply_auth_login_outcome, handle_auth_login, handle_cancel_auth_login,
    spawn_plugin_view_resize_refresh,
};
use super::super::host::{AuthLoginExecutor, AuthLoginRequest};
use super::super::state::AuthLoginOutcome;
use super::super::{
    ActiveBackgroundOp, ActiveTurn, BackgroundEvent, LoopState, MAX_SHELL_OUTPUT_BYTES,
    PluginCommandOutcome, PluginReloadOutcome, TurnPersistence, apply_clipboard_paste_outcome,
    apply_compact_result, apply_plugin_command_outcome, apply_plugin_reload_outcome,
    copy_and_report_to, format_shell_output, handle_agent_event, handle_app_action,
    reload_plugins_in_place, run_local_shell_command, run_local_shell_command_with_cancel,
    spawn_clipboard_paste_with, spawn_plugin_command, start_mailbox_turn, write_file_and_report,
};
use super::{TestHost, test_forked_session};
use crate::app::{
    AUTH_LOGIN_NOTICE_KEY, App, AppAction, BUSY_COMMAND_NOTICE_KEY, FullscreenMode, PluginLoadKind,
    SESSION_ARCHIVE_NOTICE_KEY, TranscriptEntry,
};
use crate::clipboard::ClipboardContent;
use crate::input::overlay::Overlay;
use crate::notices::NoticeSeverity;
use crate::render::plugin_view_types::CachedPluginView;
use crate::test_support::{ctrl, key, test_app_with_sessions};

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
    let metadata = CompactionMetadata {
        summary: "Summary body".into(),
        ..CompactionMetadata::default()
    };
    let compacted_messages = vec![
        Message::user(summary).with_compaction(metadata.clone()),
        Message::user("second"),
    ];
    let outcome = CompactionOutcome {
        before_messages: 3,
        after_messages: 2,
        summary: summary.into(),
        metadata,
        trigger: CompactionTrigger::Manual,
        compacted_prefix_len: 2,
        preserved_context_tags: Vec::new(),
    };
    apply_compact_result(&mut app, Ok((compacted_messages.clone(), outcome)), 0);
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
            "nothing to compact without retention window",
            CompactionError::NothingToCompact,
            0,
            "Nothing to compact yet.",
        ),
        (
            "nothing to compact with retention window",
            CompactionError::NothingToCompact,
            20_000,
            "Nothing to compact yet (conversation is within the 20000-token retention window).",
        ),
        (
            "empty summary",
            CompactionError::EmptySummary,
            0,
            "compaction failed:",
        ),
    ];

    for (name, err, keep_recent_tokens, expected_substr) in cases {
        let mut app = App::new("test-model");
        apply_compact_result(&mut app, Err(err), keep_recent_tokens);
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
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/shell_output.sh");
    let cmd = format!("sh '{}'", fixture.display());
    let (output, code) = run_local_shell_command(&cmd, None).await;
    assert_eq!(code, Some(7));
    assert_eq!(output, "out\nerr");
}

#[tokio::test]
async fn run_local_shell_command_with_cancel_kills_grandchild_on_cancel_and_drop() {
    let dir = tempfile::TempDir::new().expect("tempdir");

    let cancel_pid_file = dir.path().join("child's cancel.pid");
    let cancel_cmd = grandchild_command(&cancel_pid_file, GrandchildMode::Normal);
    let cancel = CancellationToken::new();
    let ((output, code), cancel_pid) = tokio::join!(
        run_local_shell_command_with_cancel(&cancel_cmd, None, cancel.clone()),
        async {
            let pid = wait_for_pid_file(&cancel_pid_file).await;
            cancel.cancel();
            pid
        },
    );
    assert_eq!(output, "[cancelled]");
    assert_eq!(code, None);
    assert_process_exits(
        cancel_pid,
        "cancelling shell command should kill grandchild",
    )
    .await;

    let drop_pid_file = dir.path().join("shell-drop.pid");
    let drop_cmd = grandchild_command(&drop_pid_file, GrandchildMode::Normal);
    let mut fut = Box::pin(run_local_shell_command_with_cancel(
        &drop_cmd,
        None,
        CancellationToken::new(),
    ));
    let drop_pid = tokio::select! {
        _ = &mut fut => panic!("command finished before drop"),
        pid = wait_for_pid_file(&drop_pid_file) => pid,
    };

    drop(fut);
    assert_process_exits(
        drop_pid,
        "dropping shell command future should kill grandchild",
    )
    .await;
}

#[test]
fn format_shell_output_truncates_on_utf8_char_boundary() {
    let mut payload = vec![b'a'; MAX_SHELL_OUTPUT_BYTES - 1];
    payload.extend_from_slice("é tail".as_bytes());
    let formatted = format_shell_output(&payload, b"");
    assert!(!formatted.contains(char::REPLACEMENT_CHARACTER));
    assert!(formatted.ends_with("\n... [output truncated at 64 KiB]"));
}

#[tokio::test]
async fn run_local_shell_command_bounds_large_output_and_preserves_prefix() {
    let (output, exit_code) = run_local_shell_command(
        "printf 'PREFIX:'; head -c 262144 /dev/zero | tr '\\0' 'a'",
        None,
    )
    .await;

    assert_eq!(exit_code, Some(0));
    assert!(output.starts_with("PREFIX:aaaa"));
    let suffix = "\n... [output truncated at 64 KiB]";
    assert!(output.ends_with(suffix));
    let body = output.strip_suffix(suffix).expect("truncation suffix");
    assert_eq!(body.len(), MAX_SHELL_OUTPUT_BYTES);
}

#[tokio::test]
async fn handle_agent_event_tracks_tool_batch_and_populates_context_snapshot() {
    let mut app = App::new(TEST_MODEL)
        .with_provider(TEST_PROVIDER)
        .with_session_id("session-42")
        .with_context_window(200_000);
    let mut active_turn = ActiveTurn::default();
    let mut turn_persistence = TurnPersistence::default();
    let mut host = TestHost::<TestBackend> {
        on_sync_context_metadata: Box::new(|app| {
            app.set_context_metadata(ox_core::context::AgentContextMetadata {
                prompt_breakdown: ox_core::prompt::PromptTokenBreakdown {
                    total_tokens: 1_000,
                    instructions_tokens: 1_000,
                    ..Default::default()
                },
                tool_schema_tokens: 2_000,
                tool_count: 8,
                deferred_tools_loaded: 1,
                auto_compact_threshold_pct: Some(85),
                compaction_threshold_tokens: None,
            });
        }),
        ..TestHost::default()
    };

    handle_agent_event(
        Some(AgentEvent::ToolCallStart {
            id: "call_1".into(),
            name: ox_core::tools::LOAD_TOOL_SCHEMAS_NAME.into(),
            arguments: serde_json::json!({ "names": ["search"] }),
            summary: None,
        }),
        &mut app,
        &mut turn_persistence,
        &mut active_turn,
        &mut host,
    )
    .await;
    assert!(active_turn.active_tool_calls.contains("call_1"));

    handle_agent_event(
        Some(AgentEvent::ToolResult {
            call_id: "call_1".into(),
            name: ox_core::tools::LOAD_TOOL_SCHEMAS_NAME.into(),
            content: "Loaded search".into(),
            is_error: false,
            display: None,
        }),
        &mut app,
        &mut turn_persistence,
        &mut active_turn,
        &mut host,
    )
    .await;
    assert!(active_turn.active_tool_calls.is_empty());
    assert!(active_turn.model_turn_started_at.is_some());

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
    assert_eq!(snapshot.deferred_tools_loaded, 1);
}

#[test]
fn copy_and_report_to_formats_counts_warns_on_large_payload_and_reports_errors() {
    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let large = "x".repeat(crate::clipboard::OSC52_LARGE_PAYLOAD_BYTES + 1);
    let large_expected = format!(
        "Copied 1 line ({} bytes) to clipboard (large payload may be truncated by terminal)",
        large.len()
    );
    let cases = [
        (
            "singular line",
            "one line",
            crate::notices::NoticeSeverity::Info,
            "Copied 1 line (8 bytes) to clipboard",
        ),
        (
            "plural lines",
            "first\nsecond",
            crate::notices::NoticeSeverity::Info,
            "Copied 2 lines (12 bytes) to clipboard",
        ),
        (
            "large payload warning",
            large.as_str(),
            crate::notices::NoticeSeverity::Warn,
            large_expected.as_str(),
        ),
    ];

    let mut app = App::new("test-model");
    let mut buf = Vec::new();
    for (label, payload, expected_severity, expected) in cases {
        buf.clear();
        copy_and_report_to(&mut app, &mut buf, payload, None);
        let notice = app
            .notices()
            .get("clipboard.copy")
            .expect("clipboard copy notice");
        assert_eq!(notice.severity, expected_severity, "case `{label}`");
        assert_eq!(notice.message, expected, "case `{label}`");
        assert!(
            app.entries().is_empty(),
            "case `{label}` should not spam transcript"
        );
    }

    let mut failing = FailingWriter;
    copy_and_report_to(&mut app, &mut failing, "hello", None);
    let err_notice = app
        .notices()
        .get("clipboard.copy")
        .expect("clipboard error notice");
    assert_eq!(err_notice.severity, crate::notices::NoticeSeverity::Error);
    assert_eq!(
        err_notice.message,
        "failed to copy to clipboard: broken pipe"
    );

    let mut fs_app = App::new("test-model");
    let view = crate::render::plugin_view_types::CachedPluginView::from_value(serde_json::json!({
        "title": "Stats",
        "lines": ["hello"],
    }))
    .expect("valid view");
    fs_app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        view,
        String::new(),
        (80, 24),
    );
    buf.clear();
    copy_and_report_to(&mut fs_app, &mut buf, "hello\nworld", None);
    let fs_notice = fs_app.fullscreen_notice().expect("fullscreen copy notice");
    assert_eq!(fs_notice.severity, crate::notices::NoticeSeverity::Info);
    assert_eq!(fs_notice.message, "Copied 2 lines (11 bytes) to clipboard");
    assert!(fs_app.notices().is_empty());
    assert_eq!(fs_app.entries(), []);

    copy_and_report_to(&mut fs_app, &mut failing, "hello", None);
    let fs_err = fs_app.fullscreen_notice().expect("fullscreen error notice");
    assert_eq!(fs_err.severity, crate::notices::NoticeSeverity::Error);
    assert_eq!(fs_err.message, "failed to copy to clipboard: broken pipe");
    assert!(fs_app.notices().is_empty());
    assert_eq!(fs_app.entries(), []);
}

#[test]
fn copy_and_report_to_marks_code_block_copied_only_on_success() {
    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken pipe"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let block = crate::app::CodeBlockId {
        surface: crate::app::CodeBlockSurface::Transcript,
        entry_idx: 1,
        block_idx: 0,
    };
    let mut app = App::new("test-model");
    let mut failing = FailingWriter;
    copy_and_report_to(&mut app, &mut failing, "let x = 1;\n", Some(block));
    assert_eq!(
        app.copied_code_block(),
        None,
        "failed clipboard copy must not mark code block as copied"
    );

    let mut buf = Vec::new();
    copy_and_report_to(&mut app, &mut buf, "let x = 1;\n", Some(block));
    assert_eq!(app.copied_code_block(), Some(block));
}

#[test]
fn write_file_and_report_creates_parents_formats_counts_and_reports_errors() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let mut app = App::new("test-model");

    let success_cases = [
        (
            "nested plural lines",
            dir.path().join("nested").join("export.md"),
            "line 1\nline 2\n",
            "Exported 2 lines (14 bytes) to ",
        ),
        (
            "singular line",
            dir.path().join("single.md"),
            "only one line",
            "Exported 1 line (13 bytes) to ",
        ),
    ];
    for (label, path, content, expected_prefix) in success_cases {
        write_file_and_report(&mut app, &path, content);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read exported file"),
            content,
            "case `{label}`"
        );
        assert_eq!(
            app.entries().last(),
            Some(&TranscriptEntry::System(format!(
                "{expected_prefix}{}",
                path.display()
            ))),
            "case `{label}`"
        );
    }

    let error_cases = [
        (
            "blocked parent",
            dir.path().join("single.md").join("child.md"),
            "blocked",
        ),
        (
            "cannot overwrite directory",
            dir.path().to_path_buf(),
            "cannot overwrite dir",
        ),
    ];
    for (label, path, content) in error_cases {
        write_file_and_report(&mut app, &path, content);
        assert!(
            matches!(
                app.entries().last(),
                Some(TranscriptEntry::System(msg)) if msg.contains("failed to write")
            ),
            "case `{label}`"
        );
    }
}

#[tokio::test]
async fn spawn_plugin_command_invokes_plugin_and_forwards_outcome() {
    let expected = PluginCommandOutput {
        content: "## Ping OK".into(),
        description: None,
        mode: PluginCommandOutputMode::Markdown,
        view: None,
        manifest: None,
        context_tags: Vec::new(),
    };
    let client = mock_command_plugin("ox-demo", "ping", expected.clone()).await;
    let mut app = App::new("test-model").with_plugins(vec![client]);
    let mut host = TestHost::<TestBackend>::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    spawn_plugin_command(
        &mut app,
        &mut host,
        &tx,
        "ox-demo".into(),
        "ping".into(),
        "arg1".into(),
        (104, 25),
    );
    let BackgroundEvent::PluginCommand(outcome) = rx.recv().await.expect("plugin command outcome")
    else {
        panic!("expected BackgroundEvent::PluginCommand");
    };
    assert_eq!(outcome.plugin, "ox-demo");
    assert_eq!(outcome.command, "ping");
    assert_eq!(outcome.result.expect("command output"), expected);
}

#[test]
fn spawn_plugin_command_reports_missing_plugin() {
    let mut app = App::new("test-model");
    let mut host = TestHost::<TestBackend>::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_plugin_command(
        &mut app,
        &mut host,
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

#[tokio::test]
async fn spawn_plugin_view_resize_refresh_forwards_generation_and_ignores_missing_plugin() {
    let expected = PluginCommandOutput {
        content: "## Resized".into(),
        description: None,
        mode: PluginCommandOutputMode::Markdown,
        view: Some(serde_json::json!({
            "title": "Stats",
            "active_filter": "resized",
            "tabs": [
                { "id": "overview", "label": "Overview", "filterable": true, "lines": ["row 1"] },
            ],
        })),
        manifest: None,
        context_tags: Vec::new(),
    };
    let client = mock_command_plugin("ox-stats", "stats", expected).await;
    let mut app = App::new(TEST_MODEL).with_plugins(vec![client]);
    let mut host = TestHost::<TestBackend>::default();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    spawn_plugin_view_resize_refresh(
        &mut app,
        &mut host,
        &tx,
        PluginCommandInvocation {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
            viewport: (120, 30),
            resize_generation: Some(7),
            recursion_depth: 0,
        },
    );

    let BackgroundEvent::PluginCommand(outcome) = rx.recv().await.expect("resize outcome") else {
        panic!("expected BackgroundEvent::PluginCommand");
    };
    assert_eq!(outcome.resize_generation, Some(7));
    assert_eq!(outcome.viewport, (120, 30));
    assert!(outcome.parsed_view.is_some());

    spawn_plugin_view_resize_refresh(
        &mut app,
        &mut host,
        &tx,
        PluginCommandInvocation {
            plugin: "ox-missing".into(),
            command: "stats".into(),
            args: String::new(),
            viewport: (120, 30),
            resize_generation: Some(8),
            recursion_depth: 0,
        },
    );
    assert_eq!(app.entries(), []);
    assert!(rx.try_recv().is_err());
}

#[test]
fn spawn_plugin_command_and_resize_refresh_route_through_daemon_host() {
    let mut app = App::new(TEST_MODEL).with_daemon_mode(true);
    let captured = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let captured_cb = std::rc::Rc::clone(&captured);
    let mut host = TestHost::<TestBackend> {
        daemon_mode: true,
        on_invoke_daemon_plugin_command: Box::new(move |req, _| {
            captured_cb.borrow_mut().push((
                req.plugin,
                req.command,
                req.args,
                req.viewport,
                req.resize_generation,
                req.render.is_some(),
            ));
            true
        }),
        ..TestHost::default()
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    spawn_plugin_command(
        &mut app,
        &mut host,
        &tx,
        "ox-plugin-stats".into(),
        "stats".into(),
        "week".into(),
        (104, 25),
    );
    spawn_plugin_view_resize_refresh(
        &mut app,
        &mut host,
        &tx,
        PluginCommandInvocation {
            plugin: "ox-plugin-stats".into(),
            command: "stats".into(),
            args: "week".into(),
            viewport: (120, 32),
            resize_generation: Some(4),
            recursion_depth: 0,
        },
    );

    assert_eq!(
        *captured.borrow(),
        vec![
            (
                "ox-plugin-stats".into(),
                "stats".into(),
                "week".into(),
                (104, 25),
                None,
                true,
            ),
            (
                "ox-plugin-stats".into(),
                "stats".into(),
                "week".into(),
                (120, 32),
                Some(4),
                true,
            ),
        ]
    );
    assert_eq!(app.entries(), []);
}

#[tokio::test]
async fn apply_plugin_command_outcome_appends_transcript_entries_and_reports_errors() {
    let cases = [
        (
            "markdown output",
            Ok(PluginCommandOutput {
                content: "## Custom Stats".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
            Some(("/ox-stats:stats", "## Custom Stats")),
            None,
            None,
        ),
        (
            "system output",
            Ok(PluginCommandOutput {
                content: "done".into(),
                description: None,
                mode: PluginCommandOutputMode::System,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
            None,
            Some(TranscriptEntry::System("done".into())),
            None,
        ),
        (
            "plugin error",
            Err(PluginError::Closed),
            None,
            None,
            Some("plugin `ox-stats` command `/stats` failed"),
        ),
    ];

    for (name, result, expected_overlay, exact_entry, err_substr) in cases {
        let mut app = App::new("test-model");
        let mut active_turn = ActiveTurn::default();
        let mut handlers = TestHost::<TestBackend>::default();

        let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
        apply_plugin_command_outcome(
            &mut app,
            PluginCommandOutcome {
                plugin: "ox-stats".into(),
                command: "stats".into(),
                args: String::new(),
                viewport: (104, 25),
                resize_generation: None,
                recursion_depth: 0,
                parsed_view: None,
                refreshed_prompt_sections: None,
                result,
            },
            &mut active_turn,
            &mut ActiveBackgroundOp::default(),
            &mut handlers,
            &bg_tx,
        )
        .await;

        if let Some((expected_title, expected_body)) = expected_overlay {
            assert!(
                matches!(
                    app.overlay(),
                    Some(Overlay::Info { title, body, streaming: false, .. })
                        if title == expected_title && body == expected_body
                ),
                "{name}: expected info overlay ({expected_title:?}, {expected_body:?}), got {:?}",
                app.overlay()
            );
            assert!(app.entries().is_empty(), "{name}");
        }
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

#[tokio::test]
async fn apply_plugin_command_outcome_uses_trimmed_markdown_description_as_title() {
    for (label, description, expected_title) in [
        (
            "trimmed description",
            Some("  Goal Status  "),
            "Goal Status",
        ),
        (
            "blank description falls back",
            Some("   "),
            "/ox-plugin-goal:goal",
        ),
        (
            "absent description falls back",
            None,
            "/ox-plugin-goal:goal",
        ),
    ] {
        let mut app = App::new("test-model");
        let mut active_turn = ActiveTurn::default();
        let mut host = TestHost::<TestBackend>::default();

        let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
        apply_plugin_command_outcome(
            &mut app,
            PluginCommandOutcome {
                plugin: "ox-plugin-goal".into(),
                command: "goal".into(),
                args: "status".into(),
                viewport: (104, 25),
                resize_generation: None,
                recursion_depth: 0,
                parsed_view: None,
                refreshed_prompt_sections: None,
                result: Ok(PluginCommandOutput {
                    content: "- **Status**: `active`".into(),
                    description: description.map(str::to_owned),
                    mode: PluginCommandOutputMode::Markdown,
                    view: None,
                    manifest: None,
                    context_tags: Vec::new(),
                }),
            },
            &mut active_turn,
            &mut ActiveBackgroundOp::default(),
            &mut host,
            &bg_tx,
        )
        .await;

        assert!(
            matches!(
                app.overlay(),
                Some(Overlay::Info { title, body, streaming: false, .. })
                    if title == expected_title && body == "- **Status**: `active`"
            ),
            "{label}: expected title {expected_title:?}, got {:?}",
            app.overlay()
        );
    }
}

#[tokio::test]
async fn apply_plugin_command_outcome_starts_prompt_turn() {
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

    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    apply_plugin_command_outcome(
        &mut app,
        PluginCommandOutcome {
            plugin: "ox-prompts".into(),
            command: "review".into(),
            args: "crates/ox-tui".into(),
            viewport: (104, 25),
            resize_generation: None,
            recursion_depth: 0,
            parsed_view: None,
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: "Review this PR".into(),
                description: None,
                mode: PluginCommandOutputMode::Prompt,
                view: None,
                manifest: None,
                context_tags: vec!["skill:review".into()],
            }),
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    drop(host);
    assert_eq!(started.len(), 1);
    let submitted = &started[0][0];
    assert_eq!(submitted.context_tags, vec!["skill:review"]);
    assert_eq!(
        submitted.display_content(),
        &[ox_core::message::ContentBlock::Text {
            text: "/review crates/ox-tui".into(),
            citations: Vec::new(),
        }]
    );
    assert!(active_turn.stream.is_some());
}

#[tokio::test]
async fn apply_plugin_command_outcome_prompt_warns_when_busy_and_queues_when_loading_plugins() {
    let prompt_outcome = |content: &str| PluginCommandOutcome {
        plugin: "ox-prompts".into(),
        command: "review".into(),
        args: String::new(),
        viewport: (104, 25),
        resize_generation: None,
        recursion_depth: 0,
        parsed_view: None,
        refreshed_prompt_sections: None,
        result: Ok(PluginCommandOutput {
            content: content.into(),
            description: None,
            mode: PluginCommandOutputMode::Prompt,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
        }),
    };
    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let make_host = || {
        let count = Arc::clone(&started);
        TestHost::<TestBackend> {
            start_turn: Box::new(move |_, _, _| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(futures_util::stream::empty()) as AgentEventStream
            }),
            ..TestHost::default()
        }
    };

    let mut busy_app = App::new(TEST_MODEL);
    busy_app.submit_user_message("in flight".into(), Vec::new());
    let mut active_turn = ActiveTurn::default();
    active_turn.stream = Some(Box::pin(futures_util::stream::empty()));
    apply_plugin_command_outcome(
        &mut busy_app,
        prompt_outcome("Review this PR"),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut make_host(),
        &bg_tx,
    )
    .await;
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(active_turn.stream.is_some());
    assert!(busy_app.pending_submit().is_none());
    let notice = busy_app
        .notices()
        .get(BUSY_COMMAND_NOTICE_KEY)
        .expect("busy warning notice");
    assert_eq!(notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        notice.message,
        "Cannot submit plugin prompt while the agent is busy."
    );

    let mut loading_app = App::new(TEST_MODEL);
    loading_app.begin_plugin_load(PluginLoadKind::Startup);
    let mut idle_turn = ActiveTurn::default();
    apply_plugin_command_outcome(
        &mut loading_app,
        prompt_outcome("Queued plugin prompt"),
        &mut idle_turn,
        &mut ActiveBackgroundOp::default(),
        &mut make_host(),
        &bg_tx,
    )
    .await;
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(idle_turn.stream.is_none());
    assert_eq!(
        loading_app.pending_submit().map(|p| p.content.as_slice()),
        Some(
            [ox_core::message::ContentBlock::Text {
                text: "Queued plugin prompt".into(),
                citations: Vec::new(),
            }]
            .as_slice()
        )
    );

    let mut ro_app = App::new(TEST_MODEL).with_read_only(true);
    let mut ro_turn = ActiveTurn::default();
    apply_plugin_command_outcome(
        &mut ro_app,
        prompt_outcome("Blocked in observer mode"),
        &mut ro_turn,
        &mut ActiveBackgroundOp::default(),
        &mut make_host(),
        &bg_tx,
    )
    .await;
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(ro_turn.stream.is_none());
    assert!(ro_app.pending_submit().is_none());
    let ro_notice = ro_app
        .notices()
        .get(BUSY_COMMAND_NOTICE_KEY)
        .expect("read-only warning notice");
    assert_eq!(ro_notice.severity, NoticeSeverity::Warn);
    assert!(ro_notice.message.contains("read-only"));
}

#[tokio::test]
async fn apply_plugin_command_outcome_opens_and_updates_plugin_view_without_appending_transcript() {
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

    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    apply_plugin_command_outcome(
        &mut app,
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
            viewport: (104, 25),
            resize_generation: None,
            recursion_depth: 0,
            parsed_view: Some(make_view("week")),
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut handlers,
        &bg_tx,
    )
    .await;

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
        &mut app,
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "all".into(),
            viewport: (104, 25),
            resize_generation: None,
            recursion_depth: 0,
            parsed_view: Some(make_view("all")),
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut handlers,
        &bg_tx,
    )
    .await;

    assert_eq!(app.entries(), []);
    assert!(matches!(
        app.fullscreen(),
        Some(crate::app::FullscreenMode::PluginView(state))
            if state.active_tab == 1
                && state.scroll.offset() == 0
                && state.view.active_filter.as_deref() == Some("all")
    ));
}

#[tokio::test]
async fn apply_plugin_command_outcome_falls_back_to_markdown_when_view_has_no_tabs() {
    let mut app = App::new("test-model");
    let mut active_turn = ActiveTurn::default();
    let mut handlers = TestHost::<TestBackend>::default();

    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    apply_plugin_command_outcome(
        &mut app,
        PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: String::new(),
            viewport: (104, 25),
            resize_generation: None,
            recursion_depth: 0,
            parsed_view: Some(crate::render::plugin_view_types::CachedPluginView::default()),
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: "## Fallback Markdown".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut handlers,
        &bg_tx,
    )
    .await;

    assert!(app.fullscreen().is_none());
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Info { title, body, streaming: false, .. })
            if title == "/ox-stats:stats" && body == "## Fallback Markdown"
    ));
    assert_eq!(app.entries(), []);
}

#[tokio::test]
async fn apply_plugin_command_outcome_refreshes_host_when_output_carries_manifest() {
    let mut app = App::new(TEST_MODEL);
    let mut active_turn = ActiveTurn::default();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(
        String,
        Option<Vec<ox_core::prompt::PromptSection>>,
    )>::new()));
    let seen_hook = Arc::clone(&seen);
    let mut host = TestHost::<TestBackend> {
        on_apply_service_restart: Box::new(move |plugin, sections| {
            seen_hook
                .lock()
                .expect("lock seen")
                .push((plugin.to_owned(), sections));
        }),
        ..Default::default()
    };

    let refreshed_section = ox_core::prompt::PromptSection {
        name: "mcp_tools".into(),
        content: "## MCP Tools".into(),
    };
    let manifest = ox_core::plugin::PluginManifest::new("ox-plugin-mcp", "0.2.0");

    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    apply_plugin_command_outcome(
        &mut app,
        PluginCommandOutcome {
            plugin: "ox-plugin-mcp".into(),
            command: "mcp".into(),
            args: "reconnect remote".into(),
            viewport: (104, 25),
            resize_generation: None,
            recursion_depth: 0,
            parsed_view: None,
            refreshed_prompt_sections: Some(vec![refreshed_section.clone()]),
            result: Ok(PluginCommandOutput {
                content: "Reconnected MCP server `remote`: ready (1 tool).".into(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: Some(manifest),
                context_tags: Vec::new(),
            }),
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;

    let recorded = seen.lock().expect("lock seen");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, "ox-plugin-mcp");
    assert_eq!(recorded[0].1, Some(vec![refreshed_section]));
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Info { title, body, streaming: false, .. })
            if title == "/ox-plugin-mcp:mcp"
                && body == "Reconnected MCP server `remote`: ready (1 tool)."
    ));
    assert_eq!(app.entries(), []);
}

#[tokio::test]
async fn spawn_plugin_command_fetches_refreshed_prompt_sections_and_degrades_gracefully_on_error() {
    for (label, fail_prompt_sections) in [("success", false), ("prompt_sections_error", true)] {
        let mut initial = ox_core::plugin::PluginManifest::new("mcp", "0.2.0");
        initial.capabilities.dynamic_prompt_sections = true;
        let refreshed = initial.clone();
        let dynamic_section = ox_core::prompt::PromptSection {
            name: "mcp_tools".into(),
            content: "## MCP Tools".into(),
        };
        let section_for_reply = dynamic_section.clone();
        let client = Arc::new(
            ox_core::test_support::ScriptedPlugin::new(initial)
                .on_request("command/invoke", move |_| {
                    ox_core::test_support::ScriptedReply::Result(serde_json::json!({
                        "content": "Reconnected.",
                        "mode": "markdown",
                        "manifest": refreshed.clone(),
                    }))
                })
                .on_request("prompt/sections", move |_| {
                    if fail_prompt_sections {
                        ox_core::test_support::ScriptedReply::Error(
                            ox_jsonrpc::RpcError::internal_error("prompt sections failed"),
                        )
                    } else {
                        ox_core::test_support::ScriptedReply::Result(serde_json::json!({
                            "sections": [section_for_reply.clone()],
                        }))
                    }
                })
                .connect()
                .await
                .expect("connect scripted plugin"),
        );

        let mut app = App::new(TEST_MODEL);
        app.replace_plugins(vec![Arc::clone(&client)]);
        let mut host = TestHost::<TestBackend>::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        super::super::actions::spawn_plugin_command(
            &mut app,
            &mut host,
            &tx,
            "mcp".into(),
            "mcp".into(),
            "reconnect".into(),
            (104, 25),
        );

        let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("background event should arrive")
            .expect("channel open");
        let super::super::BackgroundEvent::PluginCommand(outcome) = event else {
            panic!("{label}: expected PluginCommand event");
        };
        assert!(outcome.result.is_ok(), "{label}: command should succeed");
        if fail_prompt_sections {
            assert_eq!(
                outcome.refreshed_prompt_sections, None,
                "{label}: failed prompt/sections must degrade to None"
            );
        } else {
            assert_eq!(
                outcome.refreshed_prompt_sections,
                Some(vec![dynamic_section]),
                "{label}: refreshed sections should be attached"
            );
        }

        _ = client.shutdown().await;
    }
}

#[tokio::test]
async fn apply_plugin_command_outcome_guards_plugin_view_resize_by_generation() {
    let make_view = |filter: &str| {
        CachedPluginView::from_value(serde_json::json!({
            "title": "Stats",
            "active_filter": filter,
            "tabs": [
                { "id": "overview", "label": "Overview", "filterable": true, "lines": ["row 1"] },
            ],
        }))
        .expect("valid view")
    };

    let mut app = App::new(TEST_MODEL);
    let mut active_turn = ActiveTurn::default();
    let mut host = TestHost::<TestBackend>::default();
    app.open_plugin_view(
        "ox-stats".into(),
        "stats".into(),
        make_view("initial"),
        "week".into(),
        (104, 25),
    );
    let (_, _, _, current_gen) = app
        .begin_plugin_view_resize((120, 30))
        .expect("resize should advance generation");

    let resize_outcome =
        |generation: u64, filter: &str, viewport: (u16, u16)| PluginCommandOutcome {
            plugin: "ox-stats".into(),
            command: "stats".into(),
            args: "week".into(),
            viewport,
            resize_generation: Some(generation),
            recursion_depth: 0,
            parsed_view: Some(make_view(filter)),
            refreshed_prompt_sections: None,
            result: Ok(PluginCommandOutput {
                content: String::new(),
                description: None,
                mode: PluginCommandOutputMode::Markdown,
                view: None,
                manifest: None,
                context_tags: Vec::new(),
            }),
        };

    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();
    assert!(
        !apply_plugin_command_outcome(
            &mut app,
            resize_outcome(current_gen - 1, "stale", (80, 20)),
            &mut active_turn,
            &mut ActiveBackgroundOp::default(),
            &mut host,
            &bg_tx,
        )
        .await
    );
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::PluginView(s)) if s.view.active_filter.as_deref() == Some("initial") && s.rendered_viewport == (104, 25) && s.requested_viewport == Some((120, 30))
    ));

    assert!(
        apply_plugin_command_outcome(
            &mut app,
            resize_outcome(current_gen, "resized", (120, 30)),
            &mut active_turn,
            &mut ActiveBackgroundOp::default(),
            &mut host,
            &bg_tx,
        )
        .await
    );
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::PluginView(s)) if s.view.active_filter.as_deref() == Some("resized") && s.rendered_viewport == (120, 30) && s.requested_viewport.is_none()
    ));

    let (plugin, command, args, missing_gen) = app
        .begin_plugin_view_resize((140, 36))
        .expect("resize should reserve a generation before missing-plugin spawn");
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    crate::runner::actions::spawn_plugin_view_resize_refresh(
        &mut app,
        &mut host,
        &tx,
        PluginCommandInvocation {
            plugin,
            command,
            args,
            viewport: (140, 36),
            resize_generation: Some(missing_gen),
            recursion_depth: 0,
        },
    );
    assert!(matches!(
        app.fullscreen(),
        Some(FullscreenMode::PluginView(state)) if state.requested_viewport.is_none()
    ));
    assert!(
        app.begin_plugin_view_resize((140, 36)).is_some(),
        "clearing requested_viewport on missing plugin must allow a subsequent resize retry"
    );
}

#[test]
fn apply_clipboard_paste_outcome_handles_main_and_side_chat_cases() {
    let png = || {
        Ok(ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\nclip".to_vec(),
        })
    };

    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(&mut app, png());
    assert_eq!(app.input(), "[◫ Image #1: clipboard.png]");

    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(
        &mut app,
        Ok(ClipboardContent::Text("pasted from clip".into())),
    );
    assert_eq!(app.input(), "pasted from clip");

    let mut app = App::new("test-model");
    apply_clipboard_paste_outcome(&mut app, Err("socket unavailable".into()));
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("socket unavailable")
    ));

    for (outcome, expected_notice) in [
        (png(), "image attachments"),
        (Err("socket unavailable".into()), "socket unavailable"),
    ] {
        let mut app = App::new("test-model");
        app.open_side_chat(None, "Side test".into(), Vec::new(), 0);
        let main_entries_before = app.entries().len();

        apply_clipboard_paste_outcome(&mut app, outcome);

        assert_eq!(app.input(), "", "notice {expected_notice:?}");
        assert_eq!(
            app.entries().len(),
            main_entries_before,
            "notice {expected_notice:?}"
        );
        assert!(
            matches!(
                app.side_chat().expect("side").entries.last(),
                Some(TranscriptEntry::System(msg)) if msg.contains(expected_notice)
            ),
            "notice {expected_notice:?}"
        );
    }
}

#[tokio::test]
async fn spawn_clipboard_paste_with_forwards_content_errors_and_panics() {
    async fn run_paste(
        reader: impl FnOnce() -> anyhow::Result<ClipboardContent> + Send + 'static,
    ) -> Result<ClipboardContent, String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        spawn_clipboard_paste_with(&tx, reader);
        let Some(BackgroundEvent::ClipboardPaste(outcome)) = rx.recv().await else {
            panic!("expected BackgroundEvent::ClipboardPaste");
        };
        outcome
    }

    assert_eq!(
        run_paste(|| Ok(ClipboardContent::Text("clipboard text".into()))).await,
        Ok(ClipboardContent::Text("clipboard text".into()))
    );
    assert!(
        run_paste(|| Err(anyhow!("clipboard unavailable")))
            .await
            .expect_err("expected error")
            .contains("clipboard unavailable")
    );
    assert!(
        run_paste(|| -> anyhow::Result<_> { panic!("simulated clipboard panic") })
            .await
            .expect_err("expected join error")
            .contains("panicked")
    );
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
            manifest: None,
            context_tags: Vec::new(),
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
    let entry_count = app.entries().len();
    app.set_input("/plugin reload".into());
    let action = app.handle_key(crossterm::event::KeyEvent::from(
        crossterm::event::KeyCode::Enter,
    ));
    assert_eq!(action, None);
    assert_eq!(app.entries().len(), entry_count);
    let notice = app
        .notices()
        .get("command.busy")
        .expect("busy /plugin reload should emit a notice");
    assert_eq!(notice.severity, crate::notices::NoticeSeverity::Warn);
    assert_eq!(
        notice.message,
        "Cannot reload plugins while the agent is busy."
    );
}

#[tokio::test]
async fn reload_plugins_in_place_retains_failed_plugin_for_subsequent_retry() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let count_file = dir.path().join("spawn-count");
    let cfg = RestartPluginFixture::new("retryable", &count_file)
        .fail_spawns(2, 2)
        .build();
    let client = Arc::new(
        PluginClient::spawn(&cfg, None, Arc::new(NoopHostCallback), None)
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

#[test]
fn switch_agent_model_and_effort_rebuild_wire_clamp_and_preserve_on_error() {
    let (mut agent, resolver) = test_switching_fixture();

    let outcome = super::super::actions::switch_agent_model(
        &mut agent,
        Some(&resolver),
        "alt",
        Some(ReasoningEffort::Xhigh),
    )
    .expect("cross-provider switch should succeed");
    assert_eq!(outcome.active_model_key.as_deref(), Some("alt"));
    assert_eq!(outcome.requested_effort, Some(ReasoningEffort::Xhigh));
    assert_eq!(outcome.target.model, TEST_MODEL_ALT);
    assert_eq!(outcome.target.provider.as_deref(), Some("anthropic"));
    assert_eq!(outcome.target.context_window, Some(200_000));
    assert_eq!(
        outcome.target.pricing,
        Some(ModelPricing {
            input: 3.0,
            output: 15.0,
            cache_read: 0.3,
            cache_write: 3.75,
        })
    );
    assert_eq!(
        outcome.target.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(agent.config().model, TEST_MODEL_ALT);
    assert_eq!(agent.config().provider.as_deref(), Some("anthropic"));
    assert_eq!(agent.config().context_window, Some(200_000));
    assert_eq!(
        agent.config().reasoning_effort,
        Some(ReasoningEffort::Medium)
    );

    let clamped = super::super::actions::set_agent_reasoning_effort(
        &mut agent,
        Some(&resolver),
        Some("alt"),
        ReasoningEffort::Max,
    );
    assert_eq!(clamped, Some(ReasoningEffort::Medium));
    assert_eq!(
        agent.config().reasoning_effort,
        Some(ReasoningEffort::Medium)
    );

    let plain_outcome = super::super::actions::switch_agent_model(
        &mut agent,
        Some(&resolver),
        "plain",
        Some(ReasoningEffort::Medium),
    )
    .expect("switch to plain model should succeed");
    assert_eq!(plain_outcome.target.reasoning_effort, None);
    assert_eq!(agent.config().reasoning_effort, None);

    let err =
        super::super::actions::switch_agent_model(&mut agent, Some(&resolver), "broken", None)
            .err()
            .expect("broken provider should fail");
    assert!(err.contains("missing-provider"), "unexpected error: {err}");
    assert_eq!(agent.config().model, "plain-model");
}

#[test]
fn switch_agent_model_and_effort_use_extends_catalog_entry() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let catalog = ModelCatalog::from_toml(indoc! {r#"
        [[models]]
        id = "bounded-base"
        name = "Bounded Base"
        provider_wire = "anthropic"
        context_window = 200000
        max_output_tokens = 32768
        supports_reasoning = true
        supported_efforts = ["low", "medium"]
        input_modalities = ["text", "image"]
    "#})
    .expect("parse catalog");
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let providers = BTreeMap::from([(
        "relay".to_owned(),
        test_provider_config(ProviderWire::Anthropic, "relay-key"),
    )]);
    let models = BTreeMap::from([(
        "corp".to_owned(),
        ox_core::config::ModelConfig {
            provider: "relay".to_owned(),
            model: "corp/custom-deployment".to_owned(),
            extends: Some("bounded-base".to_owned()),
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            pricing: None,
            server_tools: Vec::new(),
            extra_body: BTreeMap::new(),
        },
    )]);
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("anthropic".to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: None,
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let resolver = ConfigModelResolver::new(
        Arc::clone(&wire),
        Some("relay".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        catalog,
    );
    let mut agent = ox_core::test_support::AgentTestBuilder::new(dir.path())
        .wire(wire)
        .model(TEST_MODEL)
        .build()
        .with_attachment_resolver(Arc::new(ox_core::attachments::AttachmentResolver::new(
            ox_core::config::AttachmentsConfig::default(),
            ox_core::test_support::test_catalog_model(
                vec![ox_core::catalog::InputModality::Text],
                None,
            ),
        )));

    let outcome = super::super::actions::switch_agent_model(
        &mut agent,
        Some(&resolver),
        "corp",
        Some(ReasoningEffort::Xhigh),
    )
    .expect("switch to extends alias should succeed");
    assert_eq!(outcome.active_model_key.as_deref(), Some("corp"));
    assert_eq!(
        outcome.target.reasoning_effort,
        Some(ReasoningEffort::Medium)
    );
    assert!(
        agent
            .attachment_resolver()
            .expect("attachment resolver should remain attached")
            .model()
            .supports_media_type("image/png")
    );

    let clamped = super::super::actions::set_agent_reasoning_effort(
        &mut agent,
        Some(&resolver),
        Some("corp"),
        ReasoningEffort::Max,
    );
    assert_eq!(clamped, Some(ReasoningEffort::Medium));
}

#[tokio::test]
async fn run_loop_model_and_effort_commands_update_state_and_notice_bar() {
    let (agent, resolver) = test_switching_fixture();
    let mut app = App::new(TEST_MODEL)
        .with_provider("openai")
        .with_model_display_name("OpenAI Reasoning")
        .with_context_window(128_000)
        .with_reasoning_effort(ReasoningEffort::Xhigh)
        .with_model_resolver(Arc::clone(&resolver))
        .with_active_model_key("primary");
    let base_tools = Arc::clone(agent.tools());
    let host = SwitchingHost {
        agent,
        base_tools,
        resolver,
    };
    let backend = ratatui::backend::TestBackend::new(100, 30);
    let mut terminal = ratatui::Terminal::new(backend).expect("create test terminal");

    let mut events_vec: Vec<io::Result<crossterm::event::Event>> = Vec::new();
    for line in ["/model alt", "/effort max", "/quit"] {
        for ch in line.chars() {
            events_vec.push(Ok(crossterm::event::Event::Key(crate::test_support::key(
                crossterm::event::KeyCode::Char(ch),
            ))));
        }
        events_vec.push(Ok(crossterm::event::Event::Key(crate::test_support::key(
            crossterm::event::KeyCode::Enter,
        ))));
    }

    let mut events = futures_util::stream::iter(events_vec);
    let mut signals = futures_util::stream::pending();
    super::super::run_loop(&mut terminal, &mut app, &mut events, &mut signals, host)
        .await
        .expect("run_loop should succeed");

    assert_eq!(app.model(), TEST_MODEL_ALT);
    assert_eq!(app.model_display_name(), "Anthropic Bounded");
    assert_eq!(app.provider(), Some("anthropic"));
    assert_eq!(app.context_window(), Some(200_000));
    assert_eq!(app.reasoning_effort(), Some(ReasoningEffort::Medium));

    let model_notice = app
        .notices()
        .get("session.model")
        .expect("model switch notice should be recorded");
    assert_eq!(model_notice.severity, crate::notices::NoticeSeverity::Warn);
    assert!(model_notice.message.contains("Anthropic Bounded"));
    assert!(model_notice.message.contains("xhigh -> medium"));
    assert!(
        model_notice.message.contains("session only")
            && model_notice.message.contains(r#"default_model = "alt""#)
            && model_notice.message.contains("config.toml"),
        "{}",
        model_notice.message
    );

    let effort_notice = app
        .notices()
        .get("session.effort")
        .expect("effort clamping notice should be recorded");
    assert!(
        effort_notice.message.contains("session only")
            && effort_notice
                .message
                .contains(r#"models.alt.reasoning_effort = "medium""#)
            && effort_notice.message.contains("config.toml"),
        "{}",
        effort_notice.message
    );
    assert_eq!(effort_notice.severity, crate::notices::NoticeSeverity::Warn);
    assert!(effort_notice.message.contains("medium"));
    assert!(effort_notice.message.contains("clamped from max"));
}

#[tokio::test]
async fn picker_confirmation_rechecks_for_a_turn_started_by_peer_mail() {
    for (command, confirm) in [
        ("/resume", key(KeyCode::Enter)),
        ("/resume", ctrl('f')),
        ("/rewind", key(KeyCode::Enter)),
        ("/rewind", key('f')),
    ] {
        let (app, _store) = test_app_with_sessions([SessionSeed::new("other")]);
        let mut app = app
            .with_session_id("current")
            .with_messages(vec![Message::user("first")]);
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
        let mut host = TestHost {
            start_turn: Box::new(|_, _, _| Box::pin(futures_util::stream::pending())),
            switch_session: Box::new(|_| panic!("must not switch during a turn")),
            fork_session: Box::new(|_, _, _| panic!("must not fork during a turn")),
            on_rewind: Box::new(|_| panic!("must not rewind during a turn")),
            ..TestHost::default()
        };
        let mut state = LoopState::new((80, 16), &mut app, &host);
        assert_eq!(submit_command(&mut app, command), None);
        let mail = PeerMessage {
            id: 1,
            from: "peer".into(),
            to: ROOT_PEER_ID.into(),
            body: "check this".into(),
            timestamp_ms: 0,
            sender_meta: None,
            notification: None,
        };
        start_mailbox_turn(&mut app, &[mail], &mut state.active_turn, &mut host).await;
        let history = app.messages().to_vec();

        let action = app.handle_key(confirm).expect("picker action");
        handle_app_action(
            &mut state.context(&mut terminal, &mut app, &mut host),
            action,
        )
        .await
        .expect("handle picker confirmation");

        let notice = app
            .notices()
            .get(BUSY_COMMAND_NOTICE_KEY)
            .expect("busy notice");
        assert_eq!(notice.severity, NoticeSeverity::Warn);
        assert!(notice.message.contains("busy"), "{command} {confirm:?}");
        assert_eq!(app.session_id(), Some("current"));
        assert_eq!(app.messages(), history);
        assert!(app.is_busy());
    }
}

#[tokio::test]
async fn rewind_fork_prefills_the_prompt_only_after_switching_sessions() {
    for (failure, expected_id, expected_input) in [
        (None, "child", "original prompt"),
        (Some("fork"), "current", "draft"),
        (Some("switch"), "current", "draft"),
    ] {
        let mut app = App::new(TEST_MODEL)
            .with_session_id("current")
            .with_messages(vec![Message::user("original prompt")]);
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).expect("test terminal");
        let mut host = TestHost {
            fork_session: Box::new(|_, _, _| {
                if failure == Some("fork") {
                    return Err(anyhow!("fork failed"));
                }
                Ok(Some(test_forked_session(
                    "child",
                    vec![Message::user("original prompt")],
                )))
            }),
            switch_session: Box::new(|_| {
                if failure == Some("switch") {
                    return Err(anyhow!("switch failed"));
                }
                Ok((vec![Message::user("original prompt")], false))
            }),
            ..TestHost::default()
        };
        let mut state = LoopState::new((80, 16), &mut app, &host);
        assert_eq!(submit_command(&mut app, "/rewind"), None);
        app.set_input("draft".into());

        let action = app.handle_key(key('f')).expect("fork selected prompt");
        handle_app_action(
            &mut state.context(&mut terminal, &mut app, &mut host),
            action,
        )
        .await
        .expect("handle fork");

        assert_eq!(app.session_id(), Some(expected_id), "{failure:?}");
        assert_eq!(app.input(), expected_input, "{failure:?}");
    }
}

#[tokio::test]
async fn archive_command_archives_session_and_starts_fresh_session() {
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-initial", "Initial work", TEST_MODEL, "/work")
        .expect("create initial session");

    let mut app = App::new(TEST_MODEL)
        .with_model_display_name("Display Name")
        .with_cwd("/work")
        .with_session_id("session-initial")
        .with_session_store(Arc::clone(&store));
    app.replace_transcript_from_messages(vec![Message::user("hello")]);

    let detached = Arc::new(AtomicUsize::new(0));
    let detached_cb = Arc::clone(&detached);
    let host = TestHost::<TestBackend> {
        detach_session: Box::new(move || {
            detached_cb.fetch_add(1, Ordering::Relaxed);
        }),
        ..TestHost::default()
    };

    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).expect("test terminal");
    let mut events_vec = Vec::new();
    push_command_events(&mut events_vec, &["/archive", "/quit"]);
    let mut events = futures_util::stream::iter(events_vec);
    let mut signals = futures_util::stream::pending();
    super::super::run_loop(&mut terminal, &mut app, &mut events, &mut signals, host)
        .await
        .expect("run_loop /archive should succeed");

    assert_eq!(app.session_id(), None);
    assert_eq!(detached.load(Ordering::Relaxed), 1);
    assert_eq!(app.messages(), []);
    let archive_notice = app
        .notices()
        .get(SESSION_ARCHIVE_NOTICE_KEY)
        .expect("archive notice");
    assert_eq!(archive_notice.severity, NoticeSeverity::Info);
    assert_eq!(
        archive_notice.message,
        "Archived session and started a new session."
    );

    let guard = store.lock().expect("lock store");
    assert!(
        guard
            .get_session("session-initial")
            .expect("get old")
            .expect("old exists")
            .archived_at
            .is_some()
    );
    let all_ids: Vec<String> = guard
        .list_sessions(SessionArchiveFilter::All)
        .expect("list sessions")
        .into_iter()
        .map(|record| record.id)
        .collect();
    assert_eq!(
        all_ids,
        vec!["session-initial"],
        "/archive must defer creating the replacement session row until the first turn"
    );
}

#[tokio::test]
async fn unarchive_and_archive_edge_cases_report_notices() {
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    store
        .lock()
        .expect("lock store")
        .create_session("session-initial", "Initial work", TEST_MODEL, "/work")
        .expect("create initial session");
    store
        .lock()
        .expect("lock store")
        .archive_session("session-initial")
        .expect("archive session");

    let mut app = App::new(TEST_MODEL)
        .with_session_id("session-initial")
        .with_session_store(Arc::clone(&store));

    assert!(submit_command(&mut app, "/unarchive").is_none());
    assert!(
        store
            .lock()
            .expect("lock store")
            .get_session("session-initial")
            .expect("get unarchived")
            .expect("exists")
            .archived_at
            .is_none()
    );
    assert_eq!(
        app.notices()
            .get(SESSION_ARCHIVE_NOTICE_KEY)
            .expect("unarchive notice")
            .message,
        "Unarchived current session."
    );

    assert!(submit_command(&mut app, "/unarchive").is_none());
    assert_eq!(
        app.notices()
            .get(SESSION_ARCHIVE_NOTICE_KEY)
            .expect("already active notice")
            .message,
        "Current session is already active."
    );

    app.submit_user_message("in flight".into(), Vec::new());
    assert!(submit_command(&mut app, "/archive").is_none());
    assert_eq!(
        app.notices()
            .get(BUSY_COMMAND_NOTICE_KEY)
            .expect("busy archive notice")
            .severity,
        NoticeSeverity::Warn
    );

    let mut ephemeral_app = App::new(TEST_MODEL);
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).expect("test terminal");
    let mut events_vec = Vec::new();
    push_command_events(&mut events_vec, &["/archive", "/quit"]);
    let mut events = futures_util::stream::iter(events_vec);
    let mut signals = futures_util::stream::pending();
    super::super::run_loop(
        &mut terminal,
        &mut ephemeral_app,
        &mut events,
        &mut signals,
        TestHost::default(),
    )
    .await
    .expect("ephemeral /archive should not crash");
    let ephemeral_notice = ephemeral_app
        .notices()
        .get(SESSION_ARCHIVE_NOTICE_KEY)
        .expect("ephemeral archive notice");
    assert_eq!(ephemeral_notice.severity, NoticeSeverity::Warn);
    assert_eq!(ephemeral_notice.message, "No persisted session to archive.");
}

#[test]
fn unarchive_command_handles_busy_ephemeral_and_missing_session() {
    // Busy agent rejects /unarchive with a warning notice.
    let mut busy_app = App::new(TEST_MODEL);
    busy_app.submit_user_message("in flight".into(), Vec::new());
    assert!(submit_command(&mut busy_app, "/unarchive").is_none());
    let busy_notice = busy_app
        .notices()
        .get(BUSY_COMMAND_NOTICE_KEY)
        .expect("busy unarchive notice");
    assert_eq!(busy_notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        busy_notice.message,
        "Cannot unarchive session while the agent is busy."
    );

    // Ephemeral session without a store reports no persisted session.
    let mut ephemeral_app = App::new(TEST_MODEL);
    assert!(submit_command(&mut ephemeral_app, "/unarchive").is_none());
    let ephemeral_notice = ephemeral_app
        .notices()
        .get(SESSION_ARCHIVE_NOTICE_KEY)
        .expect("ephemeral unarchive notice");
    assert_eq!(ephemeral_notice.severity, NoticeSeverity::Warn);
    assert_eq!(
        ephemeral_notice.message,
        "No persisted session to unarchive."
    );

    // Persisted store whose current session_id no longer exists reports no persisted session.
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let mut missing_app = App::new(TEST_MODEL)
        .with_session_id("session-missing")
        .with_session_store(store);
    assert!(submit_command(&mut missing_app, "/unarchive").is_none());
    let missing_notice = missing_app
        .notices()
        .get(SESSION_ARCHIVE_NOTICE_KEY)
        .expect("missing-session unarchive notice");
    assert_eq!(missing_notice.severity, NoticeSeverity::Warn);
    assert_eq!(missing_notice.message, "No persisted session to unarchive.");
}

#[tokio::test]
async fn archive_command_handles_missing_session() {
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("open in-memory store"),
    ));
    let mut missing_app = App::new(TEST_MODEL)
        .with_cwd("/work")
        .with_session_id("session-missing")
        .with_session_store(Arc::clone(&store));
    missing_app.replace_transcript_from_messages(vec![Message::user("keep me")]);

    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).expect("test terminal");
    let mut events_vec = Vec::new();
    push_command_events(&mut events_vec, &["/archive", "/quit"]);
    let mut events = futures_util::stream::iter(events_vec);
    let mut signals = futures_util::stream::pending();
    super::super::run_loop(
        &mut terminal,
        &mut missing_app,
        &mut events,
        &mut signals,
        TestHost::default(),
    )
    .await
    .expect("run_loop /archive missing session should exit cleanly");

    let missing_notice = missing_app
        .notices()
        .get(SESSION_ARCHIVE_NOTICE_KEY)
        .expect("missing archive error notice");
    assert_eq!(missing_notice.severity, NoticeSeverity::Error);
    assert!(
        missing_notice
            .message
            .starts_with("Failed to archive session:"),
        "unexpected notice: {}",
        missing_notice.message
    );
    assert_eq!(missing_app.session_id(), Some("session-missing"));
    assert_eq!(missing_app.messages(), &[Message::user("keep me")]);
}

async fn mock_command_plugin(
    name: &str,
    command: &str,
    response: PluginCommandOutput,
) -> Arc<PluginClient> {
    let (client_write, server_read) = tokio::io::duplex(4096);
    let (server_write, client_read) = tokio::io::duplex(4096);
    let manifest = PluginManifest {
        commands: vec![PluginCommand {
            name: command.into(),
            description: "Mock command".into(),
            default_keybinding: None,
            arguments: Vec::new(),
            inline_trigger: None,
        }],
        ..PluginManifest::new(name, "0.1.0")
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

const TEST_SWITCHING_CATALOG: &str = indoc! {r#"
    [[models]]
    id = "test-model"
    name = "OpenAI Reasoning"
    provider_wire = "openai"
    context_window = 128000
    max_output_tokens = 16384
    supports_reasoning = true
    supported_efforts = ["low", "medium", "high", "xhigh"]

    [models.pricing]
    input = 2.0
    output = 8.0

    [[models]]
    id = "test-model-alt"
    name = "Anthropic Bounded"
    provider_wire = "anthropic"
    context_window = 200000
    max_output_tokens = 32768
    supports_reasoning = true
    supported_efforts = ["low", "medium"]

    [models.pricing]
    input = 3.0
    output = 15.0
    cache_read = 0.3
    cache_write = 3.75

    [[models]]
    id = "plain-model"
    name = "Plain Model"
    provider_wire = "google"
    context_window = 64000
    max_output_tokens = 8192
    supports_reasoning = false
"#};

fn test_switching_fixture() -> (Agent, Arc<ConfigModelResolver>) {
    let catalog = ModelCatalog::from_toml(TEST_SWITCHING_CATALOG).expect("parse catalog");

    let providers = BTreeMap::from([
        (
            "openai".to_owned(),
            test_provider_config(ProviderWire::OpenAi, "openai-key"),
        ),
        (
            "anthropic".to_owned(),
            test_provider_config(ProviderWire::Anthropic, "anthropic-key"),
        ),
        (
            "google".to_owned(),
            test_provider_config(ProviderWire::Google, "google-key"),
        ),
    ]);
    let models = BTreeMap::from([
        (
            "primary".to_owned(),
            test_model_config("openai", TEST_MODEL, Some(ReasoningEffort::Xhigh)),
        ),
        (
            "alt".to_owned(),
            test_model_config("anthropic", TEST_MODEL_ALT, None),
        ),
        (
            "plain".to_owned(),
            test_model_config("google", "plain-model", None),
        ),
        (
            "broken".to_owned(),
            test_model_config("missing-provider", "broken-model", None),
        ),
    ]);

    let parent_wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&parent_wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: Some(ModelPricing {
            input: 2.0,
            output: 8.0,
            cache_read: 0.0,
            cache_write: 0.0,
        }),
        display_name: Some("OpenAI Reasoning".to_owned()),
        context_window: Some(128_000),
        max_output_tokens: Some(16_384),
        reasoning_effort: Some(ReasoningEffort::Xhigh),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::Inherited,
    };
    let resolver = Arc::new(ConfigModelResolver::new(
        Arc::clone(&parent_wire),
        Some("openai".to_owned()),
        default_target,
        providers,
        models,
        BTreeMap::new(),
        catalog,
    ));

    let mut agent_cfg = AgentConfig::new(TEST_MODEL);
    agent_cfg.provider = Some("openai".to_owned());
    agent_cfg.context_window = Some(128_000);
    agent_cfg.reasoning_effort = Some(ReasoningEffort::Xhigh);
    let agent = Agent::new(
        parent_wire,
        Arc::new(ToolRegistry::new()),
        ToolContext::new(std::path::PathBuf::from(".")),
        agent_cfg,
    );
    (agent, resolver)
}

#[tokio::test]
async fn detach_running_task_action_cancels_armed_detach_handle() {
    let mut app = App::new(TEST_MODEL);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
    let mut host = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);

    let detach = DetachHandle::new();
    let token = CancellationToken::new();
    let _guard = detach.arm_for_test(token.clone());
    state.active_turn.detach = Some(detach);

    handle_app_action(
        &mut state.context(&mut terminal, &mut app, &mut host),
        AppAction::DetachRunningTask,
    )
    .await
    .expect("handle DetachRunningTask");

    assert!(token.is_cancelled());
}

#[tokio::test]
async fn quit_with_running_background_tasks_appends_cancellation_record_to_parent_session() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(std::sync::Mutex::new(
        SessionStore::open_in_memory().expect("in-memory store"),
    ));
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("parent-session", "Parent", TEST_MODEL, ".")
            .expect("create parent session");
        guard
            .append_message("parent-session", &Message::user("start background work"))
            .expect("append initial user msg");
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let wire: Arc<dyn Wire> = Arc::new(PendingSubagentWire {
        started: Arc::clone(&started),
    });
    let spawner = AgentSpawner::new(wire, Arc::new(ToolRegistry::new()), TEST_MODEL)
        .with_session_store(Arc::clone(&store));
    let team = Arc::new(TeamHandle::new(spawner));

    let mut spec = SpawnSpec::new("audit diff", dir.path());
    spec.persistence = SpawnPersistence::PersistNew {
        parent_session_id: Some("parent-session".to_owned()),
        title: Some("audit diff".to_owned()),
    };
    let teammate_name = team
        .spawn_agent(
            TeamSpawnOptions {
                name: Some("reviewer-1".to_owned()),
                description: Some("audit diff".to_owned()),
                ..TeamSpawnOptions::default()
            },
            spec,
        )
        .await
        .expect("spawn background subagent");
    started.notified().await;

    let snapshot = team
        .snapshots()
        .into_iter()
        .find(|snap| snap.name == teammate_name)
        .expect("running teammate snapshot");
    let child_session_id = snapshot.session_id.clone().expect("child session id");

    let mut app = App::new(TEST_MODEL)
        .with_session_store(Arc::clone(&store))
        .with_session_id("parent-session")
        .with_team(Arc::clone(&team));
    app.apply_team_event(TeamEvent::Spawned(snapshot));
    app.apply_plugin_task_event(PluginTaskEvent::Started {
        plugin_name: "ox-plugin-tools".to_owned(),
        params: TaskStartedParams {
            task_id: "bash-7".to_owned(),
            kind: "bash".to_owned(),
            label: "cargo test --workspace".to_owned(),
            description: None,
            output_path: Some(std::path::PathBuf::from("/tmp/ox-bash-7.log")),
            agent_id: Some("root".to_owned()),
            session_id: None,
        },
    });

    let mut events = Vec::new();
    push_command_events(&mut events, &["/quit"]);
    events.push(Ok(crossterm::event::Event::Key(crate::test_support::key(
        crossterm::event::KeyCode::Enter,
    ))));

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
    let mut ev_stream = futures_util::stream::iter(events);
    let mut sig_stream = futures_util::stream::pending();
    super::super::run_loop(
        &mut terminal,
        &mut app,
        &mut ev_stream,
        &mut sig_stream,
        TestHost::default(),
    )
    .await
    .expect("run_loop exits cleanly after confirming quit");

    let final_snap = team
        .snapshots()
        .into_iter()
        .find(|snap| snap.name == teammate_name)
        .expect("cancelled teammate snapshot");
    assert_eq!(final_snap.state, TeammateState::Cancelled);

    let saved = store
        .lock()
        .unwrap()
        .load_active_messages("parent-session")
        .expect("load parent session");
    assert_eq!(saved.len(), 2);
    let record = collect_message_text(&saved[1]);
    assert!(
        record.contains("reviewer-1")
            && record.contains(&child_session_id)
            && record.contains("bash-7")
            && record.contains("/tmp/ox-bash-7.log"),
        "expected structured cancellation record, got:\n{record}"
    );
}

fn test_provider_config(
    wire: ox_core::config::ProviderWire,
    api_key: &str,
) -> ox_core::config::ProviderConfig {
    ox_core::config::ProviderConfig {
        wire,
        base_url: Some("http://127.0.0.1:9".to_owned()),
        api_key: Some(api_key.to_owned()),
        api_key_file: None,
        auth_plugin: None,
        auth_account: None,
        auth_command: None,
        extra_headers: std::collections::BTreeMap::new(),
        wire_hints: ox_core::config::ProviderWireHints::default(),
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
        extra_ca_certs: Vec::new(),
        no_proxy: false,
        proxy_url: None,
        proxy_url_file: None,
        timeout_ms: None,
        max_retries: None,
        retry_base_delay_ms: None,
    }
}

fn test_model_config(
    provider: &str,
    model: &str,
    reasoning_effort: Option<ox_core::client::ReasoningEffort>,
) -> ox_core::config::ModelConfig {
    ox_core::config::ModelConfig {
        provider: provider.to_owned(),
        model: model.to_owned(),
        extends: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort,
        pricing: None,
        server_tools: Vec::new(),
        extra_body: std::collections::BTreeMap::new(),
    }
}

struct SwitchingHost {
    agent: ox_core::agent::Agent,
    base_tools: Arc<ToolRegistry>,
    resolver: Arc<ox_core::subagent::ConfigModelResolver>,
}

impl super::super::RunnerHost<ratatui::backend::TestBackend> for SwitchingHost {
    fn start_turn(
        &mut self,
        _messages: Vec<ox_core::message::Message>,
        _steering: ox_core::agent::SteeringReceiver,
        _cancel: ox_core::agent::CancellationToken,
        _detach: ox_core::agent::DetachHandle,
        _prompt_origin: ox_core::agent::SteeringOrigin,
    ) -> ox_core::agent::AgentEventStream {
        Box::pin(futures_util::stream::empty())
    }

    fn start_ephemeral_fork(
        &mut self,
        _history: Vec<ox_core::message::Message>,
        _prompt: String,
        _cancel: ox_core::agent::CancellationToken,
    ) -> std::result::Result<ox_core::agent::AgentEventStream, String> {
        Err("unused".into())
    }

    fn start_side_turn(
        &mut self,
        _history: Vec<ox_core::message::Message>,
        _prompt: String,
        _session_id: Option<String>,
        _cancel: ox_core::agent::CancellationToken,
    ) -> super::super::host::StartSideTurnFuture<'_> {
        Box::pin(std::future::ready(Err("unused".into())))
    }

    fn persist_turn_messages<'a>(
        &'a mut self,
        _messages: &'a [ox_core::message::Message],
        _persisted_prefix_len: usize,
        _compacted: bool,
    ) -> super::super::host::PersistMessagesFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn persist_side_messages<'a>(
        &'a mut self,
        _session_id: Option<&'a str>,
        _messages: &'a [ox_core::message::Message],
        _prefix_len: usize,
        _compacted: bool,
    ) -> super::super::host::PersistMessagesFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn on_rewind(&mut self, _turn_index: usize) -> super::super::host::RewindFuture<'_> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn copy_to_clipboard(&mut self, text: &str) -> std::io::Result<crate::clipboard::CopySummary> {
        crate::clipboard::copy_to_clipboard(&mut std::io::sink(), text)
    }

    fn open_editor(
        &mut self,
        _terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        initial: &str,
    ) -> anyhow::Result<super::super::EditorOutcome> {
        Ok(super::super::EditorOutcome::Updated(initial.to_owned()))
    }

    fn fork_session<'a>(
        &'a mut self,
        _source_id: Option<&'a str>,
        _at: ox_core::session::ForkPoint,
        _title: Option<&'a str>,
        _read_only: bool,
    ) -> super::super::host::ForkSessionFuture<'a> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn switch_session<'a>(
        &'a mut self,
        _session_id: &'a str,
    ) -> super::super::host::SwitchSessionFuture<'a> {
        Box::pin(std::future::ready(Ok((Vec::new(), false))))
    }

    fn switch_model(
        &mut self,
        target: &str,
        current_effort: Option<ox_core::client::ReasoningEffort>,
    ) -> std::result::Result<super::super::ModelSwitchOutcome, String> {
        super::super::actions::switch_agent_model(
            &mut self.agent,
            Some(&self.resolver),
            target,
            current_effort,
        )
    }

    fn switch_profile<'a>(
        &'a mut self,
        target: Option<&'a str>,
        has_history: bool,
    ) -> super::super::host::SwitchProfileFuture<'a> {
        let base_tools = Arc::clone(&self.base_tools);
        Box::pin(async move {
            super::super::actions::switch_agent_profile(
                &mut self.agent,
                &base_tools,
                Some(&self.resolver),
                None,
                target,
                has_history,
            )
            .await
        })
    }

    fn set_reasoning_effort(
        &mut self,
        requested: ox_core::client::ReasoningEffort,
        active_model_key: Option<&str>,
    ) -> Option<ox_core::client::ReasoningEffort> {
        super::super::actions::set_agent_reasoning_effort(
            &mut self.agent,
            Some(&self.resolver),
            active_model_key,
            requested,
        )
    }

    fn set_max_parallel_tool_calls(&mut self, limit: Option<usize>) {
        self.agent.set_max_parallel_tool_calls(limit);
    }

    fn sync_context_metadata(&self, app: &mut App) {
        super::super::sync_agent_context_metadata(&self.agent, app);
    }

    fn on_suspend(
        &mut self,
        _terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn on_resume(
        &mut self,
        _terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn on_prompt_wait(&mut self, _input: ox_core::hooks::HookInput) {}
}

fn submit_command(app: &mut App, cmd: &str) -> Option<AppAction> {
    crate::test_support::type_text(app, cmd);
    app.handle_key(crate::test_support::key(crossterm::event::KeyCode::Enter))
}

fn push_command_events(events: &mut Vec<io::Result<crossterm::event::Event>>, lines: &[&str]) {
    for line in lines {
        for ch in line.chars() {
            events.push(Ok(crossterm::event::Event::Key(crate::test_support::key(
                crossterm::event::KeyCode::Char(ch),
            ))));
        }
        events.push(Ok(crossterm::event::Event::Key(crate::test_support::key(
            crossterm::event::KeyCode::Enter,
        ))));
    }
}

struct PendingSubagentWire {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Wire for PendingSubagentWire {
    async fn stream(&self, _req: Request) -> Result<EventStream, ClientError> {
        self.started.notify_one();
        let pending = futures_util::stream::pending();
        Ok(Box::pin(pending))
    }
}

fn collect_message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ox_core::message::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn apply_auth_login_outcome_updates_notices_and_ignores_stale_generations() {
    let mut app = App::new(TEST_MODEL);
    let mut active = ActiveBackgroundOp::default();

    let (gen1, _cancel1) = active.start();
    app.begin_auth_login("auth-openai".to_owned());
    apply_auth_login_outcome(
        &mut app,
        AuthLoginOutcome {
            generation: gen1,
            provider_name: "openai-sub".to_owned(),
            result: Ok(AuthLoginResult {
                authenticated: true,
                account_id: Some("acct_1".to_owned()),
                account_label: Some("alice@example.test".to_owned()),
                expires_at: None,
                message: None,
            }),
        },
        &mut active,
    );
    assert!(!app.is_auth_logging_in());
    assert!(
        app.notices()
            .get(AUTH_LOGIN_NOTICE_KEY)
            .is_some_and(
                |n| n.severity == NoticeSeverity::Info && n.message.contains("alice@example.test")
            )
    );

    let (gen2, _cancel2) = active.start();
    app.begin_auth_login("auth-openai".to_owned());
    apply_auth_login_outcome(
        &mut app,
        AuthLoginOutcome {
            generation: gen2,
            provider_name: "openai-sub".to_owned(),
            result: Ok(AuthLoginResult {
                authenticated: false,
                account_id: None,
                account_label: None,
                expires_at: None,
                message: Some("user declined".to_owned()),
            }),
        },
        &mut active,
    );
    assert!(
        app.notices()
            .get(AUTH_LOGIN_NOTICE_KEY)
            .is_some_and(
                |n| n.severity == NoticeSeverity::Warn && n.message.contains("user declined")
            )
    );

    let (gen3, _cancel3) = active.start();
    app.begin_auth_login("auth-openai".to_owned());
    apply_auth_login_outcome(
        &mut app,
        AuthLoginOutcome {
            generation: gen3,
            provider_name: "openai-sub".to_owned(),
            result: Err("boom".to_owned()),
        },
        &mut active,
    );
    assert!(
        app.notices()
            .get(AUTH_LOGIN_NOTICE_KEY)
            .is_some_and(|n| n.severity == NoticeSeverity::Error && n.message.contains("boom"))
    );

    let (stale_gen, _cancel4) = active.start();
    app.begin_auth_login("auth-openai".to_owned());
    active.cancel_and_clear();
    app.finish_auth_login();
    apply_auth_login_outcome(
        &mut app,
        AuthLoginOutcome {
            generation: stale_gen,
            provider_name: "openai-sub".to_owned(),
            result: Ok(AuthLoginResult {
                authenticated: true,
                account_id: None,
                account_label: None,
                expires_at: None,
                message: Some("stale".to_owned()),
            }),
        },
        &mut active,
    );
    assert!(app.notices().get(AUTH_LOGIN_NOTICE_KEY).is_none());
}

struct RecordedAuthLoginCall {
    active_model_key: Option<String>,
    requested_provider: Option<String>,
    target: Option<ResolvedAuthProvider>,
    request: Option<AuthLoginRequest>,
}

struct ScriptedAuthLoginExecutor {
    target: std::result::Result<ResolvedAuthProvider, String>,
    notice_tx: tokio::sync::mpsc::UnboundedSender<PluginNoticeEvent>,
    wait_for_cancel: bool,
    cancelled_count: Arc<AtomicUsize>,
    recorded: Arc<std::sync::Mutex<RecordedAuthLoginCall>>,
}

impl ScriptedAuthLoginExecutor {
    fn new(
        target: std::result::Result<ResolvedAuthProvider, String>,
        notice_tx: tokio::sync::mpsc::UnboundedSender<PluginNoticeEvent>,
        wait_for_cancel: bool,
        cancelled_count: Arc<AtomicUsize>,
    ) -> (Self, Arc<std::sync::Mutex<RecordedAuthLoginCall>>) {
        let recorded = Arc::new(std::sync::Mutex::new(RecordedAuthLoginCall {
            active_model_key: None,
            requested_provider: None,
            target: None,
            request: None,
        }));
        (
            Self {
                target,
                notice_tx,
                wait_for_cancel,
                cancelled_count,
                recorded: Arc::clone(&recorded),
            },
            recorded,
        )
    }
}

#[async_trait]
impl AuthLoginExecutor for ScriptedAuthLoginExecutor {
    fn resolve_target(
        &self,
        active_model_key: Option<&str>,
        requested_provider: Option<&str>,
    ) -> std::result::Result<ResolvedAuthProvider, String> {
        let mut guard = self.recorded.lock().expect("lock recorded");
        guard.active_model_key = active_model_key.map(str::to_owned);
        guard.requested_provider = requested_provider.map(str::to_owned);
        drop(guard);
        self.target.clone()
    }

    async fn login(
        &self,
        target: ResolvedAuthProvider,
        request: AuthLoginRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<AuthLoginResult, String> {
        {
            let mut guard = self.recorded.lock().expect("lock recorded");
            guard.target = Some(target.clone());
            guard.request = Some(request);
        }
        _ = self.notice_tx.send(PluginNoticeEvent {
            plugin_name: target.plugin_name,
            params: HostNoticeParams {
                key: AUTH_CHALLENGE_NOTICE_KEY.to_owned(),
                message: Some(
                    "Open https://auth.example.test/device and enter CODE-1234".to_owned(),
                ),
                started_at_ms: None,
                severity: PluginNoticeSeverity::Accent,
                session_id: None,
            },
        });
        if self.wait_for_cancel {
            cancel.cancelled().await;
            self.cancelled_count.fetch_add(1, Ordering::SeqCst);
            return Err("cancelled".to_owned());
        }
        Ok(AuthLoginResult {
            authenticated: true,
            account_id: Some("acct_7".to_owned()),
            account_label: Some("alice@example.test".to_owned()),
            expires_at: None,
            message: None,
        })
    }
}

#[tokio::test]
async fn handle_auth_login_supports_daemon_mode_challenges_and_completion() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");

    let expected_target = ResolvedAuthProvider {
        provider_name: "openai-sub".to_owned(),
        plugin_name: "auth-openai".to_owned(),
        account: Some("work".to_owned()),
    };
    let (notice_tx, notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let (executor, recorded) = ScriptedAuthLoginExecutor::new(
        Ok(expected_target.clone()),
        notice_tx,
        false,
        Arc::new(AtomicUsize::new(0)),
    );
    let mut app_daemon = App::new(TEST_MODEL)
        .with_daemon_mode(true)
        .with_active_model_key("sub-model")
        .with_plugin_notice_receiver(notice_rx)
        .with_auth_login_executor(Arc::new(executor));
    let mut daemon_host = TestHost::<TestBackend>::default();
    let mut daemon_state = LoopState::new((80, 24), &mut app_daemon, &daemon_host);
    {
        let mut ctx = daemon_state.context(&mut terminal, &mut app_daemon, &mut daemon_host);
        handle_auth_login(&mut ctx, Some("openai-sub"), true, true);
    }
    assert!(app_daemon.is_auth_logging_in());

    let challenge = daemon_state
        .plugin_notice_rx
        .as_mut()
        .expect("plugin notice rx")
        .recv()
        .await
        .expect("challenge notice");
    app_daemon.apply_plugin_notice_event(&challenge);
    assert!(
        app_daemon
            .notices()
            .iter()
            .any(|n| n.message.contains("CODE-1234"))
    );

    let BackgroundEvent::AuthLogin(outcome) = daemon_state
        .background_rx
        .recv()
        .await
        .expect("auth login outcome")
    else {
        panic!("expected BackgroundEvent::AuthLogin");
    };
    apply_auth_login_outcome(
        &mut app_daemon,
        outcome,
        &mut daemon_state.active_auth_login,
    );
    assert!(!app_daemon.is_auth_logging_in());
    assert!(
        !app_daemon
            .notices()
            .iter()
            .any(|n| n.message.contains("CODE-1234"))
    );
    assert!(
        app_daemon
            .notices()
            .get(AUTH_LOGIN_NOTICE_KEY)
            .is_some_and(
                |n| n.severity == NoticeSeverity::Info && n.message.contains("alice@example.test")
            )
    );

    let guard = recorded.lock().expect("lock recorded");
    assert_eq!(guard.active_model_key.as_deref(), Some("sub-model"));
    assert_eq!(guard.requested_provider.as_deref(), Some("openai-sub"));
    assert_eq!(guard.target.as_ref(), Some(&expected_target));
    assert_eq!(
        guard.request,
        Some(AuthLoginRequest {
            device: true,
            no_browser: true,
        })
    );
}

#[tokio::test]
async fn handle_auth_login_cancels_daemon_mode_login_and_clears_challenge_notice() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");

    let cancelled_count = Arc::new(AtomicUsize::new(0));
    let (cancel_notice_tx, cancel_notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let (executor, _recorded) = ScriptedAuthLoginExecutor::new(
        Ok(ResolvedAuthProvider {
            provider_name: "openai-sub".to_owned(),
            plugin_name: "auth-openai".to_owned(),
            account: None,
        }),
        cancel_notice_tx,
        true,
        Arc::clone(&cancelled_count),
    );
    let mut app_cancel = App::new(TEST_MODEL)
        .with_daemon_mode(true)
        .with_plugin_notice_receiver(cancel_notice_rx)
        .with_auth_login_executor(Arc::new(executor));
    let mut cancel_host = TestHost::<TestBackend>::default();
    let mut cancel_state = LoopState::new((80, 24), &mut app_cancel, &cancel_host);
    {
        let mut ctx = cancel_state.context(&mut terminal, &mut app_cancel, &mut cancel_host);
        handle_auth_login(&mut ctx, Some("openai-sub"), true, false);
    }
    let challenge = cancel_state
        .plugin_notice_rx
        .as_mut()
        .expect("plugin notice rx")
        .recv()
        .await
        .expect("challenge notice");
    app_cancel.apply_plugin_notice_event(&challenge);
    {
        let mut ctx = cancel_state.context(&mut terminal, &mut app_cancel, &mut cancel_host);
        handle_cancel_auth_login(&mut ctx);
    }
    assert!(!app_cancel.is_auth_logging_in());
    assert!(
        !app_cancel
            .notices()
            .iter()
            .any(|n| n.message.contains("CODE-1234"))
    );
    _ = cancel_state.background_rx.recv().await;
    assert_eq!(cancelled_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handle_auth_login_reports_missing_executor_and_target_errors() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");

    let mut app_no_cfg = App::new(TEST_MODEL);
    let mut host = TestHost::<TestBackend>::default();
    let mut state = LoopState::new((80, 24), &mut app_no_cfg, &host);
    {
        let mut ctx = state.context(&mut terminal, &mut app_no_cfg, &mut host);
        handle_auth_login(&mut ctx, None, false, false);
    }
    assert!(
        app_no_cfg
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System(msg) if msg.contains("config.toml")))
    );

    let (err_notice_tx, _err_notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let (executor, _recorded) = ScriptedAuthLoginExecutor::new(
        Err("provider `unknown` not found".to_owned()),
        err_notice_tx,
        false,
        Arc::new(AtomicUsize::new(0)),
    );
    let mut app_err = App::new(TEST_MODEL)
        .with_daemon_mode(true)
        .with_auth_login_executor(Arc::new(executor));
    let mut err_host = TestHost::<TestBackend>::default();
    let mut err_state = LoopState::new((80, 24), &mut app_err, &err_host);
    {
        let mut ctx = err_state.context(&mut terminal, &mut app_err, &mut err_host);
        handle_auth_login(&mut ctx, Some("unknown"), false, false);
    }
    assert!(!app_err.is_auth_logging_in());
    assert!(
        app_err
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System(msg) if msg.contains("provider `unknown` not found")))
    );
}

#[test]
fn apply_plugin_notice_event_drops_late_auth_challenge_when_no_login_is_active() {
    let mut app = App::new(TEST_MODEL);
    let challenge = PluginNoticeEvent {
        plugin_name: "auth-openai".to_owned(),
        params: HostNoticeParams {
            key: AUTH_CHALLENGE_NOTICE_KEY.to_owned(),
            message: Some("Open https://auth.example.test/device".to_owned()),
            started_at_ms: None,
            severity: PluginNoticeSeverity::Accent,
            session_id: None,
        },
    };

    app.apply_plugin_notice_event(&challenge);
    assert!(app.notices().is_empty());

    app.begin_auth_login("other-plugin".to_owned());
    app.apply_plugin_notice_event(&challenge);
    assert!(app.notices().is_empty());

    app.begin_auth_login("auth-openai".to_owned());
    app.apply_plugin_notice_event(&challenge);
    assert!(
        app.notices()
            .iter()
            .any(|n| n.message.contains("auth.example.test"))
    );
}

#[tokio::test]
async fn handle_set_max_parallel_tool_calls_updates_app_and_emits_session_only_notice() {
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    let mut app = App::new(TEST_MODEL);
    let recorded = Arc::new(std::sync::Mutex::new(Vec::<Option<usize>>::new()));
    let recorded_ref = Arc::clone(&recorded);
    let mut host = TestHost::<TestBackend> {
        on_set_max_parallel_tool_calls: Box::new(move |limit| {
            recorded_ref.lock().expect("lock recorded").push(limit);
        }),
        ..TestHost::default()
    };
    let mut state = LoopState::new((80, 24), &mut app, &host);

    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        let control = handle_app_action(&mut ctx, AppAction::SetMaxParallelToolCalls(Some(4)))
            .await
            .expect("handle set concurrency");
        assert!(matches!(control, super::super::LoopControl::Continue));
    }
    assert_eq!(app.max_parallel_tool_calls(), Some(4));
    let notice = app
        .notices()
        .get(crate::app::CONCURRENCY_SWITCH_NOTICE_KEY)
        .expect("concurrency notice");
    assert_eq!(
        notice.message,
        "Parallel tool concurrency: 4 (session only)"
    );

    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(&mut ctx, AppAction::SetMaxParallelToolCalls(None))
            .await
            .expect("handle set unlimited concurrency");
    }
    assert_eq!(app.max_parallel_tool_calls(), None);
    let notice = app
        .notices()
        .get(crate::app::CONCURRENCY_SWITCH_NOTICE_KEY)
        .expect("unlimited notice");
    assert_eq!(
        notice.message,
        "Parallel tool concurrency: unlimited (session only)"
    );
    assert_eq!(
        *recorded.lock().expect("lock recorded"),
        vec![Some(4), None]
    );
}

#[tokio::test]
async fn switch_profile_updates_agent_falls_back_to_base_and_warns_on_cache_invalidation() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (agent, resolver) = profile_switching_fixture(dir.path());
    let base_tools = Arc::clone(agent.tools());

    let mut terminal =
        ratatui::Terminal::new(TestBackend::new(80, 24)).expect("create test terminal");
    let mut app = App::new(TEST_MODEL).with_model_resolver(Arc::clone(&resolver));
    let mut host = SwitchingHost {
        agent,
        base_tools,
        resolver,
    };
    let mut state = LoopState::new((80, 24), &mut app, &host);

    // Empty history: switching profile emits Info (no cache invalidation warning) and applies
    // read_only tool filtering.
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::SwitchProfile(Some("writer".to_owned())),
        )
        .await
        .expect("switch to writer");
    }
    assert_eq!(app.active_profile(), Some("writer"));
    assert_eq!(host.agent.config().model, TEST_MODEL_ALT);
    assert_eq!(
        host.agent.config().reasoning_effort,
        Some(ox_core::client::ReasoningEffort::Medium)
    );
    assert_eq!(host.agent.config().max_turns, Some(5));
    assert_eq!(host.agent.config().pinned_context, vec!["prose".to_owned()]);
    assert!(host.agent.tools().get("read_tool").is_some());
    assert!(host.agent.tools().get("write_tool").is_none());
    assert!(host.agent.config().system.as_deref().is_some_and(
        |s| s.contains(TEST_MODEL_ALT) && s.contains(&dir.path().display().to_string())
    ));
    let info_notice = app
        .notices()
        .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
        .expect("profile notice");
    assert_eq!(info_notice.severity, NoticeSeverity::Info);

    // Unknown profile and broken `@role` errors leave active state intact.
    for bad in ["nonexistent", "broken"] {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(&mut ctx, AppAction::SwitchProfile(Some(bad.to_owned())))
            .await
            .expect("error handled gracefully");
        assert_eq!(app.active_profile(), Some("writer"));
        assert_eq!(host.agent.config().model, TEST_MODEL_ALT);
        let err_notice = app
            .notices()
            .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
            .expect("error notice");
        assert_eq!(err_notice.severity, NoticeSeverity::Error);
    }

    // Non-empty history: switching to minimal falls back to base model / effort, restores base
    // tools, clears pinned_context, and warns on cache invalidation.
    app = app.with_messages(vec![ox_core::message::Message::user("hello")]);
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(
            &mut ctx,
            AppAction::SwitchProfile(Some("minimal".to_owned())),
        )
        .await
        .expect("switch to minimal");
    }
    assert_eq!(app.active_profile(), Some("minimal"));
    assert_eq!(host.agent.config().model, TEST_MODEL);
    assert_eq!(
        host.agent.config().reasoning_effort,
        Some(ox_core::client::ReasoningEffort::High)
    );
    assert_eq!(host.agent.config().max_turns, None);
    assert_eq!(host.agent.config().pinned_context, Vec::<String>::new());
    assert!(host.agent.tools().get("write_tool").is_some());
    let warn_notice = app
        .notices()
        .get(crate::app::PROFILE_SWITCH_NOTICE_KEY)
        .expect("cache warning notice");
    assert_eq!(warn_notice.severity, NoticeSeverity::Warn);
    assert!(warn_notice.message.contains("cache invalidated"));

    // `/profile none` clears profile, system prompt, and pinned_context back to base config.
    {
        let mut ctx = state.context(&mut terminal, &mut app, &mut host);
        _ = handle_app_action(&mut ctx, AppAction::SwitchProfile(None))
            .await
            .expect("clear profile");
    }
    assert_eq!(app.active_profile(), None);
    assert_eq!(host.agent.config().agent_profile, None);
    assert_eq!(host.agent.config().system, None);
    assert_eq!(host.agent.config().pinned_context, Vec::<String>::new());
    assert_eq!(host.agent.config().model, TEST_MODEL);
}

struct DummyTool {
    name: &'static str,
    read_only: bool,
}

#[async_trait::async_trait]
impl ox_core::tools::Tool for DummyTool {
    fn spec(&self) -> ox_core::message::ToolSpec {
        ox_core::message::ToolSpec {
            name: self.name.to_owned(),
            description: self.name.to_owned(),
            input_schema: serde_json::json!({}),
            read_only: self.read_only,
            parallel_safe: self.read_only,
            deferred: false,
            backgroundable: false,
            subagent_only: false,
            display_arg: None,
        }
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: serde_json::Value,
    ) -> Result<ox_core::tools::ToolOutput, ox_core::tools::ToolError> {
        Ok(ox_core::tools::ToolOutput::ok("ok"))
    }
}

fn profile_switching_fixture(cwd: &std::path::Path) -> (Agent, Arc<ConfigModelResolver>) {
    let wire: Arc<dyn Wire> = Arc::new(ScriptedWire::from_turns([]));
    let cfg = ox_core::config::Config::from_toml(&formatdoc! {r#"
        [providers.primary]
        wire = "openai"
        api_key = "test-key"

        [models.base]
        provider = "primary"
        model = "{TEST_MODEL}"
        reasoning_effort = "high"

        [models.mini-model]
        provider = "primary"
        model = "{TEST_MODEL_ALT}"
        reasoning_effort = "low"

        [profiles.writer]
        model = "@mini"
        reasoning_effort = "medium"
        system_prompt = "Write in {{{{cwd}}}} with {{{{model}}}}."
        skills = ["prose"]
        read_only = true
        max_turns = 5

        [profiles.writer.model_roles]
        mini = "mini-model"

        [profiles.minimal]
        system_prompt = "Minimal prompt."

        [profiles.broken]
        model = "@unknown"
    "#})
    .expect("parse profile fixture config");
    let default_target = ResolvedModelTarget {
        wire: Arc::clone(&wire),
        model: TEST_MODEL.to_owned(),
        provider: Some("openai".to_owned()),
        pricing: None,
        display_name: None,
        context_window: None,
        max_output_tokens: None,
        reasoning_effort: Some(ox_core::client::ReasoningEffort::High),
        server_tools: Vec::new(),
        extra_body: BTreeMap::new(),
        catalog_model: None,
        resolution: ox_core::subagent::ModelResolution::ConfiguredKey {
            key: "base".to_owned(),
            provider_alias: "primary".to_owned(),
        },
    };
    let resolver = Arc::new(
        ConfigModelResolver::new(
            Arc::clone(&wire),
            Some("primary".to_owned()),
            default_target,
            cfg.providers,
            cfg.models,
            cfg.profiles,
            ox_core::catalog::ModelCatalog::default(),
        )
        .with_base_model_fallback(Some("base".to_owned()), None),
    );
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(DummyTool {
        name: "read_tool",
        read_only: true,
    }));
    registry.register(Arc::new(DummyTool {
        name: "write_tool",
        read_only: false,
    }));
    let agent = Agent::new(
        wire,
        Arc::new(registry),
        ToolContext::new(cwd.to_path_buf()),
        AgentConfig::new(TEST_MODEL),
    );
    (agent, resolver)
}

#[tokio::test]
async fn apply_plugin_command_outcome_handles_none_action_and_palette_fallback() {
    let mut app = App::new(TEST_MODEL);
    let mut active_turn = ActiveTurn::default();
    let mut host = TestHost::<TestBackend>::default();
    let (bg_tx, _bg_rx) = tokio::sync::mpsc::unbounded_channel();

    // `mode: "none"` is a silent no-op.
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::None, "", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert_eq!(app.entries(), []);
    assert!(app.overlay().is_none());

    // `mode: "action"` executes allowlisted actions and enqueues returned `AppAction`s.
    assert!(!app.expanded());
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Action, "toggle-expand", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert!(app.expanded());

    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Action, "open-editor", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert_eq!(app.take_pending_action(), Some(AppAction::OpenEditor));

    for disallowed in ["quit", "open-palette", "not-a-real-action"] {
        let before = app.entries().len();
        apply_plugin_command_outcome(
            &mut app,
            palette_plugin_outcome(PluginCommandOutputMode::Action, disallowed, 0),
            &mut active_turn,
            &mut ActiveBackgroundOp::default(),
            &mut host,
            &bg_tx,
        )
        .await;
        assert!(
            !app.should_quit(),
            "disallowed action `{disallowed}` must not quit"
        );
        assert_eq!(
            app.entries().len(),
            before + 1,
            "disallowed action `{disallowed}` should emit a system error message"
        );
    }

    // Palette plugin error or timeout falls back to the built-in Command Palette.
    apply_plugin_command_outcome(
        &mut app,
        PluginCommandOutcome {
            result: Err(PluginError::Timeout(5_000)),
            ..palette_plugin_outcome(PluginCommandOutputMode::None, "", 0)
        },
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert!(matches!(
        app.overlay(),
        Some(Overlay::Select { title, .. }) if title == "Command Palette"
    ));
}

#[tokio::test]
async fn apply_plugin_command_outcome_handles_command_prefix_enqueuing_and_recursion_limit() {
    let mut manifest = ox_core::plugin::PluginManifest::new("launcher", "0.1.0");
    manifest.commands = vec![PluginCommand {
        name: "nested".into(),
        description: "Nested command".into(),
        default_keybinding: None,
        arguments: Vec::new(),
        inline_trigger: None,
    }];
    let client = Arc::new(
        ox_core::test_support::ScriptedPlugin::new(manifest)
            .on_request("command/invoke", |_| {
                ox_core::test_support::ScriptedReply::Result(serde_json::json!({
                    "content": "nested ok",
                    "mode": "system",
                }))
            })
            .connect()
            .await
            .expect("connect scripted plugin"),
    );

    let mut app = App::new(TEST_MODEL).with_plugins(vec![Arc::clone(&client)]);
    let mut active_turn = ActiveTurn::default();
    let mut host = TestHost::<TestBackend>::default();
    let (bg_tx, mut bg_rx) = tokio::sync::mpsc::unbounded_channel();

    // Missing leading `/` is rejected.
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Command, "compact", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("must start with `/`")
    ));

    // Recursion depth cap = 1 rejects nested command dispatch.
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Command, "/help", 1),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert!(app.overlay().is_none());
    assert!(matches!(
        app.entries().last(),
        Some(TranscriptEntry::System(msg)) if msg.contains("recursion limit")
    ));

    // Valid built-in command returning an `AppAction` enqueues it on `app`.
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Command, "/peers", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    assert_eq!(app.take_pending_action(), Some(AppAction::ListPeers));

    // Depth-0 `Command` targeting a plugin command spawns with `recursion_depth == 1`.
    apply_plugin_command_outcome(
        &mut app,
        palette_plugin_outcome(PluginCommandOutputMode::Command, "/launcher:nested", 0),
        &mut active_turn,
        &mut ActiveBackgroundOp::default(),
        &mut host,
        &bg_tx,
    )
    .await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), bg_rx.recv())
        .await
        .expect("nested plugin outcome should arrive")
        .expect("bg channel open");
    let BackgroundEvent::PluginCommand(nested) = event else {
        panic!("expected PluginCommand event");
    };
    assert_eq!(nested.command, "nested");
    assert_eq!(nested.recursion_depth, 1);

    _ = client.shutdown().await;
}

fn palette_plugin_outcome(
    mode: PluginCommandOutputMode,
    content: &str,
    recursion_depth: u8,
) -> PluginCommandOutcome {
    PluginCommandOutcome {
        plugin: "launcher".into(),
        command: "palette".into(),
        args: String::new(),
        viewport: (100, 24),
        resize_generation: None,
        recursion_depth,
        parsed_view: None,
        refreshed_prompt_sections: None,
        result: Ok(PluginCommandOutput {
            content: content.into(),
            description: None,
            mode,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
        }),
    }
}
