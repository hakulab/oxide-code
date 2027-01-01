//! Shared deterministic SVG frame generator for the `ox-tui` hero demo.

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentStopReason, SessionMode, SteeringMessage};
use ox_core::client::{StopReason, Usage};
use ox_core::message::Message;
use ox_core::session::{SessionStore, SessionSummary};
use ox_core::subagent::{TeamEvent, TeammateState};
use ox_daemon::DaemonSessionInfo;
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_tui::App;
use ox_tui::preview_support::{
    ActiveTrigger, DiffFile, DiffFileStatus, DiffScope, DiffSnapshot, Overlay, TriggerCandidate,
};
use ox_tui_svg::InputOverlay;
use serde_json::json;

use crate::animated::{
    AnimatedPreview, FrameRecorder, SPINNER_FRAME_MS, TeammateSeed, TeammateToolCall,
    apply_teammate_tool_call, spawn_running_teammate,
};
use crate::preview_scenes::{
    CONTEXT_TOKENS_26_PCT, PREVIEW_COLS, PREVIEW_RESUME_NOW_MS, apply_completed_turn, base_app,
    mocha_canvas, mocha_theme, open_preview_stats,
};
use crate::{
    SHOWCASE_MODEL_ANTHROPIC, SHOWCASE_MODEL_GOOGLE, SHOWCASE_MODEL_OPENAI, showcase_model,
};

const ROWS: u16 = 30;
const DEMO_ZOOM: u8 = 4;

const KEY_POST_MS: u32 = 950;
const ANIM_KEY_PRE_MS: u32 = 480;
const ANIM_KEY_POST_MS: u32 = 960;
const HUD_FADE_STEPS: u32 = 3;
const HUD_FADE_IN_OPACITIES: [f32; HUD_FADE_STEPS as usize] = [0.25, 0.55, 0.85];
const HUD_FADE_OUT_OPACITIES: [f32; HUD_FADE_STEPS as usize] = [0.85, 0.55, 0.25];
const HUD_FADE_STEP_MS: u32 = 40;
const HUD_FADE_TOTAL_MS: u32 = HUD_FADE_STEP_MS * HUD_FADE_STEPS;

const MOUSE_FRAME_MS: u32 = 17;
const MOUSE_GLIDE_FRAMES: u16 = 25;
const MOUSE_FADE_IN_FRAMES: u16 = 6;
const MOUSE_HOVER_MS: u32 = 140;
const MOUSE_PRESS_MS: u32 = 85;
const MOUSE_RIPPLE_FRAMES: u16 = 18;
const MOUSE_SETTLE_FRAMES: u16 = 12;

const SIDE_CHAT_TOKEN_MS: u32 = 40;
const SIDE_CHAT_REPLY_CHUNKS: &[&str] = &[
    "No: ",
    "`PluginError",
    "::Timeout` ",
    "surfaces ",
    "directly ",
    "so ",
    "callers ",
    "control ",
    "retries ",
    "without ",
    "polluting ",
    "the ",
    "main ",
    "transcript.",
];

const RESUMED_USER_PROMPT: &str =
    "Investigate hung plugin RPC calls in crates/ox-core/src/plugin.rs.";
const RESUMED_ASSISTANT_REPLY: &str = "`transport.request(req)` awaits without a deadline. Wrapping it in `tokio::time::timeout` and mapping `Elapsed` to `PluginError::Timeout` bounds every call.";

#[must_use]
pub fn render_demo_preview() -> AnimatedPreview {
    let mut recorder = FrameRecorder::new(PREVIEW_COLS, ROWS, "ox - oxide-code", mocha_canvas());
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
        Message::user(RESUMED_USER_PROMPT),
        Message::assistant(RESUMED_ASSISTANT_REPLY),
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

fn record_act_1_daemon_resume(app: &mut App, recorder: &mut FrameRecorder) {
    recorder.capture(app, 1_400, None);

    type_input(app, recorder, "", "/resume", Some(350));
    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Enter").with_label("Run"),
        500,
        |app| {
            app.set_input(String::new());
            app.open_resume_picker(demo_resume_summaries(PREVIEW_RESUME_NOW_MS));
            app.merge_daemon_sessions(demo_live_daemon_sessions());
        },
    );
    recorder.capture(app, 2_000, None);

    // Toggle all-projects scope to reveal live daemon sessions across repositories.
    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Tab").with_label("All projects"),
        500,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        },
    );
    recorder.capture(app, 2_500, None);

    record_key_beat(app, recorder, &InputOverlay::key("↓"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    });
    recorder.capture(app, 500, None);

    record_key_beat(app, recorder, &InputOverlay::key("↑"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    });

    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Enter").with_label("Resume"),
        500,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            apply_completed_turn(
                app,
                RESUMED_USER_PROMPT,
                RESUMED_ASSISTANT_REPLY,
                CONTEXT_TOKENS_26_PCT,
            );
        },
    );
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

fn record_act_2_prompt_and_trigger(app: &mut App, recorder: &mut FrameRecorder) {
    recorder.capture(app, 2_000, None);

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
    recorder.capture(app, 1_400, None);

    record_key_beat(app, recorder, &InputOverlay::key("↓"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    });

    let completed = "Guard @crates/ox-core/src/plugin.rs";
    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Tab").with_label("Complete"),
        450,
        |app| {
            app.set_active_trigger(None);
            app.set_input(completed.to_owned());
        },
    );

    type_input(app, recorder, completed, " timeout + run tests", Some(400));
}

fn record_act_3_tools_diff_and_permission(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    let enter_send = InputOverlay::key("Enter").with_label("Send");
    capture_overlay_fade_in_and_hold(app, recorder, &enter_send, 500);

    app.set_input(String::new());
    _ = app.submit_user_message(
        "Guard @crates/ox-core/src/plugin.rs timeout + run tests".to_owned(),
        Vec::new(),
    );
    recorder.capture_animated(
        app,
        ANIM_KEY_POST_MS - HUD_FADE_TOTAL_MS,
        elapsed_ms,
        Some(&enter_send),
    );
    capture_animated_overlay_steps(
        app,
        recorder,
        elapsed_ms,
        &enter_send,
        &HUD_FADE_OUT_OPACITIES,
    );

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Loading rust skill, patching plugin.rs.".to_owned(),
    ));
    recorder.capture_animated(app, 1_200, elapsed_ms, None);

    for call in act_3_tool_calls() {
        record_demo_tool_call(app, recorder, elapsed_ms, call);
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
    expand_result: bool,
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
            running_ms: 480,
            result_ms: 1_200,
            expand_result: false,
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
            running_ms: 480,
            result_ms: 1_200,
            expand_result: false,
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
            running_ms: 600,
            result_ms: 600,
            expand_result: true,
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
        running_ms: 600,
        result_ms: 1_440,
        expand_result: false,
        permission_session_rule: Some("bash: cargo test"),
    }
}

fn record_demo_tool_call(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
    call: DemoToolCall<'_>,
) {
    let args_json = call.arguments.to_string();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: call.id.to_owned(),
        name: call.name.to_owned(),
        arguments: call.arguments,
        summary: Some(call.summary.to_owned()),
    });

    if let Some(session_rule) = call.permission_session_rule {
        recorder.capture_animated(app, 480, elapsed_ms, None);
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
        recorder.capture_animated(app, 1_920, elapsed_ms, None);

        // Move from default `[y] Allow once` to `[a] Allow in this session`.
        record_animated_key_beat(app, recorder, elapsed_ms, &InputOverlay::key("→"), |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        });
        recorder.capture_animated(app, 1_440, elapsed_ms, None);

        record_animated_key_beat(
            app,
            recorder,
            elapsed_ms,
            &InputOverlay::key("Enter").with_label("Allow"),
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            },
        );
    } else {
        recorder.capture_animated(app, call.running_ms, elapsed_ms, None);
    }

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: call.id.to_owned(),
        name: call.name.to_owned(),
        content: call.content.to_owned(),
        is_error: false,
        display: serde_json::to_value(call.display).ok(),
    });
    recorder.capture_animated(app, call.result_ms, elapsed_ms, None);
    if call.expand_result {
        record_animated_key_beat(
            app,
            recorder,
            elapsed_ms,
            &InputOverlay::chord(["Ctrl", "O"]).with_label("Expand diff"),
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
            },
        );
        recorder.capture_animated(app, 3_000, elapsed_ms, None);

        record_animated_key_beat(
            app,
            recorder,
            elapsed_ms,
            &InputOverlay::chord(["Ctrl", "O"]).with_label("Collapse"),
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
            },
        );
    }
}

fn record_act_4_steering_and_subagents(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    let steering_text = "Also audit diff & run clippy in parallel";
    type_input_animated(app, recorder, steering_text, elapsed_ms);
    record_animated_key_beat(
        app,
        recorder,
        elapsed_ms,
        &InputOverlay::key("Enter").with_label("Queue"),
        |app| {
            app.set_input(String::new());
            app.set_daemon_pending_steering(vec![SteeringMessage::text(steering_text)]);
        },
    );
    recorder.capture_animated(app, 1_440, elapsed_ms, None);

    let origin = Instant::now();
    let now = origin + Duration::from_secs(18);
    app.set_task_clock_override(Some(now));
    let reviewer_model = showcase_model(SHOWCASE_MODEL_ANTHROPIC).display_name();
    let tester_model = showcase_model(SHOWCASE_MODEL_OPENAI).display_name();

    seed_demo_reviewer(app, reviewer_model, origin + Duration::from_secs(4));
    seed_demo_tester(app, tester_model, origin + Duration::from_secs(7));
    recorder.capture_animated(app, 2_640, elapsed_ms, None);
    recorder.mark_poster();

    app.set_daemon_pending_steering(Vec::new());
    record_animated_key_beat(
        app,
        recorder,
        elapsed_ms,
        &InputOverlay::key("↓").with_label("Tasks"),
        |app| {
            _ = app.focus_task_strip();
        },
    );

    record_animated_key_beat(
        app,
        recorder,
        elapsed_ms,
        &InputOverlay::key("Enter").with_label("Inspect"),
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        },
    );
    recorder.capture_animated(app, 2_640, elapsed_ms, None);

    record_animated_key_beat(
        app,
        recorder,
        elapsed_ms,
        &InputOverlay::key("Esc").with_label("Back"),
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        },
    );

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
    recorder.capture_animated(app, 1_680, elapsed_ms, None);
}

fn seed_demo_reviewer(app: &mut App, model: &str, started_at: Instant) {
    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "reviewer",
            description: "Audit plugin.rs timeout diff",
            profile: Some("reviewer"),
            model,
            turns: 2,
            session_id: "s-sub-reviewer",
        },
        started_at,
    );
    apply_teammate_tool_call(
        app,
        "reviewer",
        TeammateToolCall {
            call_id: "demo_rev_read",
            tool_name: "read",
            arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
            summary: "crates/ox-core/src/plugin.rs",
            content: "Checked PluginError::Timeout mapping and cancellation safety.",
            display: ToolDisplay::default()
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
    spawn_running_teammate(
        app,
        TeammateSeed {
            name: "tester",
            description: "Run cargo clippy -p ox-core --all-targets",
            profile: Some("tester"),
            model,
            turns: 1,
            session_id: "s-sub-tester",
        },
        started_at,
    );
    apply_teammate_tool_call(
        app,
        "tester",
        TeammateToolCall {
            call_id: "demo_test_clippy",
            tool_name: "bash",
            arguments: json!({
                "command": "cargo clippy -p ox-core --all-targets -- -D warnings"
            }),
            summary: "cargo clippy -p ox-core --all-targets -- -D warnings",
            content: "Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.42s",
            display: ToolDisplay::default()
                .with_summary("cargo clippy -p ox-core --all-targets -- -D warnings")
                .with_preview("0 warnings")
                .with_block(DisplayBlock::Text {
                    title: None,
                    content: "Finished `dev` profile: 0 warnings".to_owned(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }),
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
    recorder.capture_animated(app, 480, elapsed_ms, None);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- `plugin::tests::timeout_returns_error` ok · `reviewer` & `tester` green\n".to_owned(),
    ));
    recorder.capture_animated(app, 480, elapsed_ms, None);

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
    recorder.capture(app, 3_200, None);

    type_input(app, recorder, "", "/diff", Some(350));
    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Enter").with_label("Diff"),
        500,
        |app| {
            app.set_input(String::new());
            _ = app.open_diff_pane(true);
            app.set_diff_snapshot(demo_diff_snapshot());
        },
    );
    recorder.capture(app, 3_400, None);

    let esc_close = InputOverlay::key("Esc").with_label("Close");
    record_key_beat(app, recorder, &esc_close, 450, App::close_diff_pane);

    type_input(app, recorder, "", "/side", Some(350));
    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Enter").with_label("Side chat"),
        500,
        |app| {
            app.set_input(String::new());
            app.open_side_chat(
                Some("side-timeout-check".to_owned()),
                "Timeout".to_owned(),
                app.messages().to_vec(),
                app.messages().len(),
            );
        },
    );

    type_side_chat_input(
        app,
        recorder,
        "Does Timeout retry on the next call?",
        Some(350),
    );
    let ask_enter = InputOverlay::key("Enter").with_label("Ask");
    capture_overlay_fade_in_and_hold(app, recorder, &ask_enter, 500);
    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    recorder.capture_spinner_ticks(app, 2, SPINNER_FRAME_MS, Some(&ask_enter));
    capture_spinner_overlay_steps(app, recorder, &ask_enter, &HUD_FADE_OUT_OPACITIES);
    recorder.capture_spinner_ticks(app, 2, SPINNER_FRAME_MS, None);

    for (idx, chunk) in SIDE_CHAT_REPLY_CHUNKS.iter().enumerate() {
        app.apply_side_chat_event(AgentEvent::TextDelta((*chunk).to_owned()));
        recorder.capture(app, SIDE_CHAT_TOKEN_MS, None);
        if (idx + 1) % 3 == 0 {
            app.tick_spinner();
        }
    }
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    recorder.capture(app, 3_200, None);

    record_key_beat(app, recorder, &esc_close, 450, |app| {
        _ = app.close_side_chat();
    });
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
    type_input(app, recorder, "", "/s", None);
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 1_400, None);

    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Tab").with_label("Complete"),
        450,
        |app| {
            app.set_active_trigger(None);
            app.set_input("/stats:stats".to_owned());
        },
    );

    record_key_beat(
        app,
        recorder,
        &InputOverlay::key("Enter").with_label("Run"),
        500,
        |app| {
            app.set_input(String::new());
            open_preview_stats(app, (PREVIEW_COLS, ROWS));
        },
    );
    recorder.capture(app, 3_400, None);

    let (col, row) = recorder
        .find_text_center("Context")
        .expect("/stats view must render Context tab");
    record_mouse_click_sequence(
        app,
        recorder,
        (74.0, 16.0),
        (f64::from(col), f64::from(row)),
        |app| {
            _ = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            });
            _ = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            });
        },
    );
    recorder.capture(app, 4_400, None);
}

fn type_input(
    app: &mut App,
    recorder: &mut FrameRecorder,
    prefix: &str,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    let mut current = prefix.to_owned();
    type_chars(
        app,
        recorder,
        prefix.chars().last(),
        text,
        final_delay_ms,
        |app, ch| {
            current.push(ch);
            app.set_input(current.clone());
        },
    );
}

fn type_input_animated(
    app: &mut App,
    recorder: &mut FrameRecorder,
    text: &str,
    elapsed_ms: &mut u32,
) {
    const CHUNK_CHARS: usize = 3;
    let mut current = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() {
        for _ in 0..CHUNK_CHARS {
            let Some(ch) = chars.next() else {
                break;
            };
            current.push(ch);
        }
        app.set_input(current.clone());
        recorder.capture_animated(app, 120, elapsed_ms, None);
    }
}

fn type_side_chat_input(
    app: &mut App,
    recorder: &mut FrameRecorder,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    type_chars(app, recorder, None, text, final_delay_ms, |app, ch| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    });
}

fn type_chars(
    app: &mut App,
    recorder: &mut FrameRecorder,
    initial_prev: Option<char>,
    text: &str,
    final_delay_ms: Option<u32>,
    mut apply_char: impl FnMut(&mut App, char),
) {
    let mut prev = initial_prev;
    let mut chars = text.chars().enumerate().peekable();
    while let Some((index, ch)) = chars.next() {
        apply_char(app, ch);
        let delay_ms = final_delay_ms
            .filter(|_| chars.peek().is_none())
            .unwrap_or_else(|| keystroke_delay_ms(index, prev, ch));
        recorder.capture(app, delay_ms, None);
        prev = Some(ch);
    }
}

fn keystroke_delay_ms(index: usize, prev: Option<char>, ch: char) -> u32 {
    // Deterministic rhythm offsets avoid metronomic pacing while keeping frames reproducible.
    const RHYTHM_MS: [i32; 12] = [-8, 6, -5, 9, -6, 4, 8, -9, 5, -4, 7, -6];

    let base: i32 = match ch {
        ' ' => 84,
        '/' | '@' => 92,
        '.' | '-' | '_' => 74,
        _ if ch.is_ascii_uppercase() => 76,
        _ => 64,
    };
    let word_onset = if matches!(prev, Some(' ' | '/' | '@')) {
        12
    } else {
        0
    };
    let jitter = RHYTHM_MS[index % RHYTHM_MS.len()];
    u32::try_from((base + word_onset + jitter).max(46)).expect("clamped delay is positive")
}

fn record_key_beat(
    app: &mut App,
    recorder: &mut FrameRecorder,
    overlay: &InputOverlay,
    pre_ms: u32,
    action: impl FnOnce(&mut App),
) {
    capture_overlay_fade_in_and_hold(app, recorder, overlay, pre_ms);
    action(app);
    let hold_post_ms = KEY_POST_MS.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_post_ms > 0 {
        recorder.capture(app, hold_post_ms, Some(overlay));
    }
    capture_overlay_fade(app, recorder, overlay, &HUD_FADE_OUT_OPACITIES);
}

fn capture_overlay_fade_in_and_hold(
    app: &mut App,
    recorder: &mut FrameRecorder,
    overlay: &InputOverlay,
    total_ms: u32,
) {
    capture_overlay_fade(app, recorder, overlay, &HUD_FADE_IN_OPACITIES);
    let hold_ms = total_ms.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_ms > 0 {
        recorder.capture(app, hold_ms, Some(overlay));
    }
}

fn capture_overlay_fade(
    app: &mut App,
    recorder: &mut FrameRecorder,
    overlay: &InputOverlay,
    opacities: &[f32],
) {
    for &opacity in opacities {
        let faded = overlay.clone().with_opacity(opacity);
        recorder.capture(app, HUD_FADE_STEP_MS, Some(&faded));
    }
}

fn record_animated_key_beat(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
    overlay: &InputOverlay,
    action: impl FnOnce(&mut App),
) {
    capture_animated_overlay_steps(app, recorder, elapsed_ms, overlay, &HUD_FADE_IN_OPACITIES);
    let hold_pre_ms = ANIM_KEY_PRE_MS.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_pre_ms > 0 {
        recorder.capture_animated(app, hold_pre_ms, elapsed_ms, Some(overlay));
    }
    action(app);
    let hold_post_ms = ANIM_KEY_POST_MS.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_post_ms > 0 {
        recorder.capture_animated(app, hold_post_ms, elapsed_ms, Some(overlay));
    }
    capture_animated_overlay_steps(app, recorder, elapsed_ms, overlay, &HUD_FADE_OUT_OPACITIES);
}

fn capture_animated_overlay_steps(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
    overlay: &InputOverlay,
    opacities: &[f32],
) {
    app.set_elapsed_turn_secs_override(Some(u64::from(*elapsed_ms / 1000)));
    capture_spinner_overlay_steps(app, recorder, overlay, opacities);
    *elapsed_ms += SPINNER_FRAME_MS;
}

fn capture_spinner_overlay_steps(
    app: &mut App,
    recorder: &mut FrameRecorder,
    overlay: &InputOverlay,
    opacities: &[f32],
) {
    let step_count = u32::try_from(opacities.len()).expect("fade step count fits in u32");
    assert!(
        step_count > 0 && SPINNER_FRAME_MS.is_multiple_of(step_count),
        "fade step count {step_count} must evenly divide {SPINNER_FRAME_MS}ms"
    );
    let step_ms = SPINNER_FRAME_MS / step_count;
    for &opacity in opacities {
        let faded = overlay.clone().with_opacity(opacity);
        recorder.capture(app, step_ms, Some(&faded));
    }
    app.tick_spinner();
}

fn record_mouse_click_sequence(
    app: &mut App,
    recorder: &mut FrameRecorder,
    start: (f64, f64),
    target: (f64, f64),
    click_action: impl FnOnce(&mut App),
) {
    let control = (
        f64::midpoint(start.0, target.0) + 4.0,
        f64::midpoint(start.1, target.1) + 3.5,
    );

    for step in 1..=MOUSE_GLIDE_FRAMES {
        let t = f64::from(step) / f64::from(MOUSE_GLIDE_FRAMES);
        let (x, y) = quadratic_bezier(start, control, target, ease_in_out_cubic(t));
        let opacity = (f32::from(step) / f32::from(MOUSE_FADE_IN_FRAMES)).min(1.0);
        let overlay = InputOverlay::pointer(x, y).with_opacity(opacity);
        recorder.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }

    let hover = InputOverlay::pointer(target.0, target.1);
    recorder.capture(app, MOUSE_HOVER_MS, Some(&hover));

    let pressed = hover.with_pressed(true);
    recorder.capture(app, MOUSE_PRESS_MS, Some(&pressed));
    click_action(app);

    for step in 0..MOUSE_RIPPLE_FRAMES {
        let p = f32::from(step) / f32::from(MOUSE_RIPPLE_FRAMES - 1);
        let progress = 1.0 - (1.0 - p).powi(2);
        let overlay = InputOverlay::pointer(target.0, target.1).with_ripple(progress);
        recorder.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }

    for step in 1..=MOUSE_SETTLE_FRAMES {
        let t = f64::from(step) / f64::from(MOUSE_SETTLE_FRAMES);
        let drift = 1.0 - (1.0 - t).powi(2);
        let x = drift.mul_add(2.5, target.0);
        let y = drift.mul_add(1.5, target.1);
        let opacity = 1.0 - f32::from(step) / f32::from(MOUSE_SETTLE_FRAMES + 1);
        let overlay = InputOverlay::pointer(x, y).with_opacity(opacity);
        recorder.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }
}

fn quadratic_bezier(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), t: f64) -> (f64, f64) {
    let inv = 1.0 - t;
    let w0 = inv * inv;
    let w1 = 2.0 * inv * t;
    let w2 = t * t;
    (
        w2.mul_add(p2.0, w1.mul_add(p1.0, w0 * p0.0)),
        w2.mul_add(p2.1, w1.mul_add(p1.1, w0 * p0.1)),
    )
}

fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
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
