//! Shared deterministic SVG frame generator for the `ox-tui` hero demo.

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentStopReason, SessionMode, SteeringMessage};
use ox_core::client::{StopReason, Usage};
use ox_core::message::Message;
use ox_core::session::{SessionStore, SessionSummary};
use ox_core::subagent::{SpawnLifecycle, TeamEvent, TeammateSnapshot, TeammateState};
use ox_daemon::DaemonSessionInfo;
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_tui::App;
use ox_tui::preview_support::{
    ActiveTrigger, DiffFile, DiffFileStatus, DiffScope, DiffSnapshot, Overlay, TriggerCandidate,
};
use serde_json::json;

use crate::animated::{AnimatedPreview, FrameRecorder};
use crate::preview_scenes::{
    CONTEXT_TOKENS_26_PCT, PREVIEW_RESUME_NOW_MS, base_app, mocha_canvas, mocha_theme,
    open_preview_stats,
};
use crate::{
    SHOWCASE_MODEL_ANTHROPIC, SHOWCASE_MODEL_GOOGLE, SHOWCASE_MODEL_OPENAI, showcase_model,
};

const COLS: u16 = 104;
const ROWS: u16 = 30;
const DEMO_ZOOM: u8 = 4;

#[must_use]
pub fn render_demo_preview() -> AnimatedPreview {
    let mut recorder = FrameRecorder::new(COLS, ROWS, "ox - oxide-code", mocha_canvas());
    let store = build_demo_session_store();
    let mut app = base_app(mocha_theme(), false)
        .with_permission_classifier(true)
        .with_session_id("s-rpc-timeout")
        .with_session_store(store);
    app.set_session_mode_silent(SessionMode::Auto);
    app.set_wall_clock_ms_override(Some(PREVIEW_RESUME_NOW_MS));
    app.set_plugin_count_override(Some(3));
    app.set_elapsed_turn_secs_override(Some(0));

    record_act_1_daemon_resume(&mut app, &mut recorder);
    record_act_2_prompt_and_trigger(&mut app, &mut recorder);
    let mut elapsed_ms = 0;
    record_act_3_tools_diff_and_permission(&mut app, &mut recorder, &mut elapsed_ms);
    record_act_4_steering_and_subagents(&mut app, &mut recorder, &mut elapsed_ms);
    record_act_5_completion_and_diff_pane(&mut app, &mut recorder, &mut elapsed_ms);
    record_act_6_stats_view(&mut app, &mut recorder);

    recorder.finish("demo/ox-demo", DEMO_ZOOM)
}

fn build_demo_session_store() -> Arc<Mutex<SessionStore>> {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store must open"),
    ));
    let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
    let anthropic_id = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    let openai_id = &showcase_model(SHOWCASE_MODEL_OPENAI).id;
    let guard = store.lock().expect("session store lock must succeed");

    guard
        .create_session(
            "s-rpc-timeout",
            "Fix plugin RPC timeout handling",
            google_id,
            "oxide-code",
        )
        .expect("create rpc timeout session");
    for msg in [
        Message::user("Investigate hung plugin RPC calls in crates/ox-core/src/plugin.rs."),
        Message::assistant(
            "`transport.request(req)` awaits without a deadline; wrapping it in `tokio::time::timeout` and mapping `Elapsed` to `PluginError::Timeout` bounds every call.",
        ),
    ] {
        guard
            .append_message("s-rpc-timeout", &msg)
            .expect("append rpc timeout message");
    }

    guard
        .create_session(
            "s-devkit-flake",
            "Update Nix flake inputs",
            anthropic_id,
            "/repo/devkit",
        )
        .expect("create devkit session");
    for msg in [
        Message::user("Bump nixpkgs and check flake outputs across darwin and linux."),
        Message::assistant("Updated `flake.lock` and verified `nix flake check` passes cleanly."),
    ] {
        guard
            .append_message("s-devkit-flake", &msg)
            .expect("append devkit message");
    }

    guard
        .create_session(
            "s-mem-dream",
            "Consolidate auto-dream transcripts",
            openai_id,
            "/repo/agent-memory",
        )
        .expect("create agent-memory session");
    for msg in [
        Message::user("Run memory-dream preflight and prune stale session notes."),
        Message::assistant("Merged 4 duplicate entries and updated the memory index."),
    ] {
        guard
            .append_message("s-mem-dream", &msg)
            .expect("append agent-memory message");
    }

    drop(guard);
    store
}

fn demo_resume_summaries(now: i64) -> Vec<SessionSummary> {
    let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
    let anthropic_id = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    let openai_id = &showcase_model(SHOWCASE_MODEL_OPENAI).id;
    vec![
        SessionSummary {
            id: "s-rpc-timeout".to_owned(),
            title: "Fix plugin RPC timeout handling".to_owned(),
            model: google_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 30 * 60_000,
            updated_at: now - 2 * 60_000,
            archived_at: None,
            message_count: 8,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-devkit-flake".to_owned(),
            title: "Update Nix flake inputs".to_owned(),
            model: anthropic_id.clone(),
            working_dir: "/repo/devkit".to_owned(),
            parent_session_id: None,
            created_at: now - 3 * 3_600_000,
            updated_at: now - 18 * 60_000,
            archived_at: None,
            message_count: 6,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-mem-dream".to_owned(),
            title: "Consolidate auto-dream transcripts".to_owned(),
            model: openai_id.clone(),
            working_dir: "/repo/agent-memory".to_owned(),
            parent_session_id: None,
            created_at: now - 6 * 3_600_000,
            updated_at: now - 42 * 60_000,
            archived_at: None,
            message_count: 10,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-overlay-polish".to_owned(),
            title: "Unify overlay search and confirm UI".to_owned(),
            model: google_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 86_400_000,
            updated_at: now - 4 * 3_600_000,
            archived_at: None,
            message_count: 14,
            compaction_count: 0,
        },
    ]
}

fn demo_live_daemon_sessions() -> Vec<DaemonSessionInfo> {
    let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
    let anthropic_id = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    let openai_id = &showcase_model(SHOWCASE_MODEL_OPENAI).id;
    vec![
        DaemonSessionInfo {
            session_id: "s-rpc-timeout".to_owned(),
            cwd: "oxide-code".to_owned(),
            title: Some("Fix plugin RPC timeout handling".to_owned()),
            model: google_id.clone(),
            mode: "auto".to_owned(),
            state: "running".to_owned(),
            attached_clients: 1,
            latest_seq: 8,
            created_at: None,
            updated_at: None,
        },
        DaemonSessionInfo {
            session_id: "s-devkit-flake".to_owned(),
            cwd: "/repo/devkit".to_owned(),
            title: Some("Update Nix flake inputs".to_owned()),
            model: anthropic_id.clone(),
            mode: "manual".to_owned(),
            state: "idle".to_owned(),
            attached_clients: 0,
            latest_seq: 6,
            created_at: None,
            updated_at: None,
        },
        DaemonSessionInfo {
            session_id: "s-mem-dream".to_owned(),
            cwd: "/repo/agent-memory".to_owned(),
            title: Some("Consolidate auto-dream transcripts".to_owned()),
            model: openai_id.clone(),
            mode: "auto".to_owned(),
            state: "idle".to_owned(),
            attached_clients: 1,
            latest_seq: 10,
            created_at: None,
            updated_at: None,
        },
    ]
}

fn record_act_1_daemon_resume(app: &mut App, recorder: &mut FrameRecorder) {
    app.open_resume_picker(demo_resume_summaries(PREVIEW_RESUME_NOW_MS));
    app.merge_daemon_sessions(demo_live_daemon_sessions());
    recorder.capture(app, 1_000);

    // Toggle all-projects scope to reveal live daemon sessions across repositories.
    _ = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    recorder.capture(app, 1_150);

    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    recorder.capture(app, 800);

    _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    recorder.capture(app, 800);

    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
}

fn record_act_2_prompt_and_trigger(app: &mut App, recorder: &mut FrameRecorder) {
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: CONTEXT_TOKENS_26_PCT,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    recorder.capture(app, 500);

    type_input(app, recorder, "", "Guard @crates/ox-core/", None);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 6,
        end_byte: 22,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 0,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 600);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 6,
        end_byte: 22,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 650);

    let completed = "Guard @crates/ox-core/src/plugin.rs";
    app.set_active_trigger(None);
    app.set_input(completed.to_owned());
    recorder.capture(app, 300);

    type_input(app, recorder, completed, " timeout + run tests", Some(240));
}

fn record_act_3_tools_diff_and_permission(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    app.set_input(String::new());
    _ = app.submit_user_message(
        "Guard @crates/ox-core/src/plugin.rs timeout + run tests".to_owned(),
        Vec::new(),
    );
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Loading rust skill, patching plugin.rs.".to_owned(),
    ));
    recorder.capture_animated(app, 600, elapsed_ms);

    for call in act_3_tool_calls() {
        let expand_result = call.name == "edit";
        record_demo_tool_call(app, recorder, elapsed_ms, call, expand_result);
    }
}

struct DemoToolCall<'a> {
    id: &'a str,
    name: &'a str,
    arguments: serde_json::Value,
    summary: &'a str,
    content: &'a str,
    display: ToolDisplay,
    running_ms: u32,
    result_ms: u32,
    permission_session_rule: Option<&'a str>,
}

fn act_3_tool_calls() -> [DemoToolCall<'static>; 4] {
    [
        DemoToolCall {
            id: "call_1",
            name: "load_skill",
            arguments: json!({ "name": "rust" }),
            summary: "rust",
            content: r#"<skill name="rust">Rust style, error handling, and cargo test rules loaded.</skill>"#,
            display: ToolDisplay::default()
                .with_summary("rust")
                .with_preview("48 lines")
                .with_block(DisplayBlock::Markdown {
                    title: None,
                    content: "Rust style, error handling, and cargo test rules loaded.".to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
            running_ms: 360,
            result_ms: 480,
            permission_session_rule: None,
        },
        DemoToolCall {
            id: "call_2",
            name: "read",
            arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
            summary: "crates/ox-core/src/plugin.rs",
            content: "84: let resp = transport.request(req).await?;",
            display: ToolDisplay::default()
                .with_summary("crates/ox-core/src/plugin.rs")
                .with_preview("128 lines")
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".to_owned()),
                    title: None,
                    start_line: Some(84),
                    content: "let resp = transport.request(req).await?;".to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
            running_ms: 360,
            result_ms: 480,
            permission_session_rule: None,
        },
        DemoToolCall {
            id: "call_3",
            name: "edit",
            arguments: json!({
                "path": "crates/ox-core/src/plugin.rs",
                "edits": [{
                    "old_text": "let resp = transport.request(req).await?;",
                    "new_text": indoc! {"
                        let resp = tokio::time::timeout(self.timeout, transport.request(req))
                            .await
                            .map_err(|_| PluginError::Timeout(self.timeout))??;"
                    },
                }],
            }),
            summary: "crates/ox-core/src/plugin.rs",
            content: "Updated crates/ox-core/src/plugin.rs (+3 -1)",
            display: ToolDisplay::default()
                .with_summary("crates/ox-core/src/plugin.rs")
                .with_preview("+3 -1")
                .with_block(DisplayBlock::Diff {
                    path: Some("crates/ox-core/src/plugin.rs".to_owned()),
                    lang: Some("rs".to_owned()),
                    start_line: Some(82),
                    additions: Some(3),
                    deletions: Some(1),
                    old_text: None,
                    new_text: None,
                    content: indoc! {"
                        @@ -82,3 +82,5 @@
                        -let resp = transport.request(req).await?;
                        +let resp = tokio::time::timeout(self.timeout, transport.request(req))
                        +    .await
                        +    .map_err(|_| PluginError::Timeout(self.timeout))??;
                    "}
                    .to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
            running_ms: 480,
            result_ms: 1_080,
            permission_session_rule: None,
        },
        demo_bash_tool_call(),
    ]
}

fn demo_bash_tool_call() -> DemoToolCall<'static> {
    let output = indoc! {"
        test plugin::tests::timeout_returns_error ... ok
        test result: ok. 1 passed; 0 failed"
    };
    DemoToolCall {
        id: "call_4",
        name: "bash",
        arguments: json!({ "command": "cargo test -p ox-core plugin::timeout" }),
        summary: "cargo test -p ox-core plugin::timeout",
        content: output,
        display: ToolDisplay::default()
            .with_summary("cargo test -p ox-core plugin::timeout")
            .with_preview("2 lines")
            .with_block(DisplayBlock::Text {
                title: None,
                content: output.to_owned(),
                is_error: false,
                truncated: false,
                omitted_lines: None,
            }),
        running_ms: 360,
        result_ms: 360,
        permission_session_rule: Some("bash: cargo test"),
    }
}

fn record_demo_tool_call(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
    call: DemoToolCall<'_>,
    expand_result: bool,
) {
    let args_json = call.arguments.to_string();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: call.id.to_owned(),
        name: call.name.to_owned(),
        arguments: call.arguments,
        summary: Some(call.summary.to_owned()),
    });

    if let Some(session_rule) = call.permission_session_rule {
        recorder.capture_animated(app, 240, elapsed_ms);
        let name = call.name;
        app.open_overlay(Overlay::permission(
            "Permission Required",
            formatdoc! {"
                Allow tool `{name}` to run?

                `{args_json}`"
            },
            true,
            Some(session_rule.to_owned()),
        ));
        recorder.capture_animated(app, 840, elapsed_ms);

        // Move from default `[y] Allow once` to `[a] Allow in this session`.
        _ = app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        recorder.capture_animated(app, 600, elapsed_ms);

        _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    recorder.capture_animated(app, call.running_ms, elapsed_ms);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: call.id.to_owned(),
        name: call.name.to_owned(),
        content: call.content.to_owned(),
        is_error: false,
        display: serde_json::to_value(call.display).ok(),
    });
    if expand_result {
        app.set_expanded(true);
    }
    recorder.capture_animated(app, call.result_ms, elapsed_ms);
    if expand_result {
        app.set_expanded(false);
    }
}

fn record_act_4_steering_and_subagents(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    app.set_daemon_pending_steering(vec![SteeringMessage::text(
        "Also audit diff & run clippy in parallel",
    )]);
    recorder.capture_animated(app, 960, elapsed_ms);

    let origin = Instant::now();
    let now = origin + Duration::from_secs(18);
    app.set_task_clock_override(Some(now));
    let reviewer_model = showcase_model(SHOWCASE_MODEL_ANTHROPIC).display_name();
    let tester_model = showcase_model(SHOWCASE_MODEL_OPENAI).display_name();

    seed_demo_reviewer(app, reviewer_model, origin + Duration::from_secs(4));
    seed_demo_tester(app, tester_model, origin + Duration::from_secs(7));
    recorder.capture_animated(app, 1_200, elapsed_ms);

    app.set_daemon_pending_steering(Vec::new());
    _ = app.focus_task_strip();
    recorder.capture_animated(app, 480, elapsed_ms);

    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture_animated(app, 1_440, elapsed_ms);

    _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    recorder.capture_animated(app, 600, elapsed_ms);

    app.apply_team_event_at(
        TeamEvent::StateChanged {
            name: "reviewer".to_owned(),
            model: reviewer_model.to_owned(),
            state: TeammateState::Completed,
            turns: 2,
            session_id: Some("s-sub-reviewer".to_owned()),
        },
        now,
    );
    app.apply_team_event_at(
        TeamEvent::StateChanged {
            name: "tester".to_owned(),
            model: tester_model.to_owned(),
            state: TeammateState::Completed,
            turns: 1,
            session_id: Some("s-sub-tester".to_owned()),
        },
        now,
    );
    recorder.capture_animated(app, 840, elapsed_ms);
}

fn seed_demo_reviewer(app: &mut App, model: &str, started_at: Instant) {
    app.apply_team_event_at(
        TeamEvent::Spawned(TeammateSnapshot {
            name: "reviewer".to_owned(),
            description: "Audit plugin.rs timeout diff".to_owned(),
            profile: Some("reviewer".to_owned()),
            model: model.to_owned(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 2,
            session_id: Some("s-sub-reviewer".to_owned()),
        }),
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "reviewer".to_owned(),
            event: AgentEvent::ToolCallStart {
                id: "demo_rev_read".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
                summary: Some("crates/ox-core/src/plugin.rs".to_owned()),
            },
        },
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "reviewer".to_owned(),
            event: AgentEvent::ToolResult {
                call_id: "demo_rev_read".to_owned(),
                name: "read".to_owned(),
                content: "Checked PluginError::Timeout mapping and cancellation safety.".to_owned(),
                is_error: false,
                display: serde_json::to_value(
                    ToolDisplay::default()
                        .with_summary("crates/ox-core/src/plugin.rs")
                        .with_preview("128 lines")
                        .with_block(DisplayBlock::Code {
                            lang: Some("rs".to_owned()),
                            title: None,
                            start_line: Some(82),
                            content: indoc! {"
                                let resp = tokio::time::timeout(self.timeout, transport.request(req))
                                    .await
                                    .map_err(|_| PluginError::Timeout(self.timeout))??;"
                            }
                            .to_owned(),
                            truncated: false,
                            omitted_lines: None,
                        }),
                )
                .ok(),
            },
        },
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "reviewer".to_owned(),
            event: AgentEvent::TextDelta(
                "No findings: timeout propagates cleanly and preserves transport errors."
                    .to_owned(),
            ),
        },
        started_at,
    );
}

fn seed_demo_tester(app: &mut App, model: &str, started_at: Instant) {
    app.apply_team_event_at(
        TeamEvent::Spawned(TeammateSnapshot {
            name: "tester".to_owned(),
            description: "Run cargo clippy -p ox-core --all-targets".to_owned(),
            profile: Some("tester".to_owned()),
            model: model.to_owned(),
            reasoning_effort: None,
            context_window: None,
            usage: Usage::default(),
            lifecycle: SpawnLifecycle::OneShot,
            state: TeammateState::Running,
            turns: 1,
            session_id: Some("s-sub-tester".to_owned()),
        }),
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "tester".to_owned(),
            event: AgentEvent::ToolCallStart {
                id: "demo_test_clippy".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({
                    "command": "cargo clippy -p ox-core --all-targets -- -D warnings"
                }),
                summary: Some("cargo clippy -p ox-core --all-targets -- -D warnings".to_owned()),
            },
        },
        started_at,
    );
    app.apply_team_event_at(
        TeamEvent::AgentEvent {
            name: "tester".to_owned(),
            event: AgentEvent::ToolResult {
                call_id: "demo_test_clippy".to_owned(),
                name: "bash".to_owned(),
                content: "Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.42s"
                    .to_owned(),
                is_error: false,
                display: serde_json::to_value(
                    ToolDisplay::default()
                        .with_summary("cargo clippy -p ox-core --all-targets -- -D warnings")
                        .with_preview("0 warnings")
                        .with_block(DisplayBlock::Text {
                            title: None,
                            content: "Finished `dev` profile: 0 warnings".to_owned(),
                            is_error: false,
                            truncated: false,
                            omitted_lines: None,
                        }),
                )
                .ok(),
            },
        },
        started_at,
    );
}

fn record_act_5_completion_and_diff_pane(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    app.apply_agent_event(AgentEvent::TextDelta(
        "- Wrapped `transport.request` in `tokio::time::timeout` → `PluginError::Timeout`\n"
            .to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- `plugin::tests::timeout_returns_error` ok · `reviewer` & `tester` green\n".to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 64_000,
        output_tokens: 380,
        reasoning_tokens: 160,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    let messages = app.messages().to_vec();
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });
    recorder.capture(app, 600);

    _ = app.open_diff_pane(true);
    app.set_diff_snapshot(demo_diff_snapshot());
    recorder.capture(app, 1_650);

    app.close_diff_pane();

    app.open_side_chat(
        Some("side-timeout-check".to_owned()),
        "Timeout".to_owned(),
        app.messages().to_vec(),
        app.messages().len(),
    );
    for ch in "Does Timeout retry on the next call?".chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture(app, 450);

    app.apply_side_chat_event(AgentEvent::TextDelta(
        "No: `PluginError::Timeout` surfaces directly so callers control retries without polluting the main transcript."
            .to_owned(),
    ));
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    recorder.capture(app, 1_500);

    _ = app.close_side_chat();
    recorder.capture(app, 200);
}

fn demo_diff_snapshot() -> DiffSnapshot {
    let files = vec![
        DiffFile {
            path: "crates/ox-core/src/plugin.rs".to_owned(),
            status: DiffFileStatus::Modified,
            additions: 3,
            deletions: 1,
            patch: indoc! {"
                @@ -82,3 +82,5 @@
                 async fn send(&self, req: Req)
                -  let resp = transport.request(req).await?;
                +  let resp = tokio::time::timeout(
                +    self.timeout, transport.request(req),
                +  ).await.map_err(|_| PluginError::Timeout(self.timeout))??;
                   Ok(resp.into_result()?)
            "}
            .to_owned(),
        },
        DiffFile {
            path: "crates/ox-core/src/plugin/tests.rs".to_owned(),
            status: DiffFileStatus::Modified,
            additions: 10,
            deletions: 0,
            patch: indoc! {"
                @@ -210,2 +210,12 @@
                +#[tokio::test]
                +async fn timeout_returns_error() {
                +    let err = slow_request().await;
                +    assert!(err.is_timeout());
                +}
            "}
            .to_owned(),
        },
    ];
    DiffSnapshot::from_files(
        "fix/rpc-timeout".to_owned(),
        Some("main".to_owned()),
        DiffScope::WorkingTree,
        files,
        false,
    )
}

fn record_act_6_stats_view(app: &mut App, recorder: &mut FrameRecorder) {
    app.set_input("/s".to_owned());
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 450);

    app.set_active_trigger(None);
    app.set_input("/stats:stats".to_owned());
    recorder.capture(app, 300);

    app.set_input(String::new());
    open_preview_stats(app, (COLS, ROWS));
    recorder.capture(app, 1_600);

    _ = app.handle_key(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE));
    recorder.capture(app, 1_600);
}

fn type_input(
    app: &mut App,
    recorder: &mut FrameRecorder,
    prefix: &str,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    let mut current = prefix.to_owned();
    let mut prev = prefix.chars().last();
    let mut chars = text.chars().enumerate().peekable();
    while let Some((index, ch)) = chars.next() {
        current.push(ch);
        app.set_input(current.clone());
        let delay_ms = if chars.peek().is_none() {
            final_delay_ms.unwrap_or_else(|| keystroke_delay_ms(index, prev, ch))
        } else {
            keystroke_delay_ms(index, prev, ch)
        };
        recorder.capture(app, delay_ms);
        prev = Some(ch);
    }
}

fn keystroke_delay_ms(index: usize, prev: Option<char>, ch: char) -> u32 {
    // Deterministic rhythm offsets avoid metronomic pacing while keeping frames reproducible.
    const RHYTHM_MS: [i32; 12] = [-4, 3, -2, 5, -3, 2, 4, -5, 2, -2, 4, -3];

    let base: i32 = match ch {
        ' ' => 34,
        '/' | '@' => 42,
        '.' | '-' | '_' => 28,
        _ if ch.is_ascii_uppercase() => 28,
        _ => 22,
    };
    let word_onset = if matches!(prev, Some(' ' | '/' | '@')) {
        6
    } else {
        0
    };
    let jitter = RHYTHM_MS[index % RHYTHM_MS.len()];
    u32::try_from((base + word_onset + jitter).max(18)).expect("clamped delay is positive")
}

fn file_trigger_candidates() -> Vec<TriggerCandidate> {
    vec![
        TriggerCandidate {
            label: "crates/ox-core/src/agent.rs".to_owned(),
            insert_text: "@crates/ox-core/src/agent.rs".to_owned(),
            description: "Agent loop and tool execution".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-core/src/plugin.rs".to_owned(),
            insert_text: "@crates/ox-core/src/plugin.rs".to_owned(),
            description: "JSON-RPC plugin host and timeouts".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-core/src/skills.rs".to_owned(),
            insert_text: "@crates/ox-core/src/skills.rs".to_owned(),
            description: "Skill discovery and on-demand loading".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-core/src/tools.rs".to_owned(),
            insert_text: "@crates/ox-core/src/tools.rs".to_owned(),
            description: "Built-in tool registry".to_owned(),
            source_tag: "[file]",
        },
    ]
}

fn command_trigger_candidates() -> Vec<TriggerCandidate> {
    vec![
        TriggerCandidate {
            label: "side".to_owned(),
            insert_text: "/side".to_owned(),
            description: "Open, list, or close the concurrent side-chat pane".to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "stats:stats".to_owned(),
            insert_text: "/stats:stats".to_owned(),
            description: "Show usage analytics, model and tool breakdowns, and session context"
                .to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "clear-screen".to_owned(),
            insert_text: "/clear-screen".to_owned(),
            description: "Hide earlier turns while keeping history".to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "resume".to_owned(),
            insert_text: "/resume".to_owned(),
            description: "Resume a session or open the session picker".to_owned(),
            source_tag: "[cmd]",
        },
    ]
}
