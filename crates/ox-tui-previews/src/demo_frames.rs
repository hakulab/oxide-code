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

const KEY_PRE_MS: u32 = 480;
const KEY_POST_MS: u32 = 960;
const HUD_FADE_STEPS: u32 = 3;
const HUD_FADE_IN_OPACITIES: [f32; HUD_FADE_STEPS as usize] = [0.25, 0.55, 0.85];
const HUD_FADE_OUT_OPACITIES: [f32; HUD_FADE_STEPS as usize] = [0.85, 0.55, 0.25];
const HUD_FADE_STEP_MS: u32 = 40;
const HUD_FADE_TOTAL_MS: u32 = HUD_FADE_STEP_MS * HUD_FADE_STEPS;

const MOUSE_FRAME_MS: u32 = 17;
const MOUSE_GLIDE_FRAMES: u16 = 25;
const MOUSE_DRAG_FRAMES: u16 = 24;
const MOUSE_FADE_IN_FRAMES: u16 = 6;
const MOUSE_HOVER_MS: u32 = 140;
const MOUSE_PRESS_MS: u32 = 85;
const MOUSE_RELEASE_HOLD_MS: u32 = 100;
const MOUSE_RIPPLE_FRAMES: u16 = 18;
const MOUSE_SETTLE_FRAMES: u16 = 12;

const DIFF_DIVIDER_DRAG_COLS: u16 = 7;
const DIFF_DIVIDER_DRAG_ROW: u16 = 12;

const STREAM_TOKEN_MS: u32 = 40;
const MAIN_REPLY_CHUNKS: &[&str] = &[
    "- Wrapped ",
    "`transport",
    ".request` ",
    "in ",
    "`tokio::time",
    "::timeout` ",
    "→ ",
    "`PluginError",
    "::Timeout`\n",
    "- `plugin::tests",
    "::timeout_returns_error` ",
    "ok · ",
    "`reviewer` ",
    "& `tester` ",
    "green\n",
];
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

enum ClockMode {
    Idle,
    Turn {
        elapsed_ms: u32,
        spinner_elapsed_ms: u32,
    },
    SpinnerOnly {
        spinner_elapsed_ms: u32,
    },
}

struct DemoPacer {
    recorder: FrameRecorder,
    mode: ClockMode,
}

impl DemoPacer {
    const fn new(recorder: FrameRecorder) -> Self {
        Self {
            recorder,
            mode: ClockMode::Idle,
        }
    }

    const fn set_idle(&mut self) {
        self.mode = ClockMode::Idle;
    }

    const fn start_turn(&mut self) {
        self.mode = ClockMode::Turn {
            elapsed_ms: 0,
            spinner_elapsed_ms: 0,
        };
    }

    const fn start_spinner_only(&mut self) {
        self.mode = ClockMode::SpinnerOnly {
            spinner_elapsed_ms: 0,
        };
    }

    fn capture(&mut self, app: &mut App, duration_ms: u32, overlay: Option<&InputOverlay>) {
        if duration_ms == 0 {
            return;
        }
        let (mut elapsed_ms, spinner_elapsed_ms) = match &mut self.mode {
            ClockMode::Idle => {
                self.recorder.capture(app, duration_ms, overlay);
                return;
            }
            ClockMode::Turn {
                elapsed_ms,
                spinner_elapsed_ms,
            } => (Some(elapsed_ms), spinner_elapsed_ms),
            ClockMode::SpinnerOnly { spinner_elapsed_ms } => (None, spinner_elapsed_ms),
        };

        let mut remaining = duration_ms;
        while remaining > 0 {
            let until_tick = SPINNER_FRAME_MS - *spinner_elapsed_ms;
            let step = remaining.min(until_tick);
            if let Some(elapsed) = elapsed_ms.as_deref() {
                app.set_elapsed_turn_secs_override(Some(u64::from(*elapsed / 1000)));
            }
            self.recorder.capture(app, step, overlay);
            if let Some(elapsed) = elapsed_ms.as_deref_mut() {
                *elapsed += step;
            }
            *spinner_elapsed_ms += step;
            if *spinner_elapsed_ms >= SPINNER_FRAME_MS {
                *spinner_elapsed_ms -= SPINNER_FRAME_MS;
                app.tick_spinner();
            }
            remaining -= step;
        }
    }

    fn find_text_center(&self, needle: &str) -> Option<(u16, u16)> {
        self.recorder.find_text_center(needle)
    }

    fn find_vertical_divider_col(&self) -> Option<u16> {
        self.recorder.find_vertical_divider_col()
    }

    fn mark_poster(&mut self) {
        self.recorder.mark_poster();
    }

    fn finish(self, rel_stem: impl Into<String>, zoom: u8) -> AnimatedPreview {
        self.recorder.finish(rel_stem, zoom)
    }
}

#[must_use]
pub fn render_demo_preview() -> AnimatedPreview {
    let recorder = FrameRecorder::new(PREVIEW_COLS, ROWS, "ox - oxide-code", mocha_canvas());
    let mut pacer = DemoPacer::new(recorder);
    let store = build_demo_session_store();
    let mut app = base_app(mocha_theme(), false)
        .with_permission_classifier(true)
        .with_session_id("s-rpc-timeout")
        .with_session_store(store);
    app.set_session_mode_silent(SessionMode::Auto);
    app.set_wall_clock_ms_override(Some(PREVIEW_RESUME_NOW_MS));
    app.set_plugin_count_override(Some(3));
    app.set_elapsed_turn_secs_override(Some(0));

    record_act_1_daemon_resume(&mut app, &mut pacer);
    record_act_2_prompt_and_trigger(&mut app, &mut pacer);
    record_act_3_tools_diff_and_permission(&mut app, &mut pacer);
    record_act_4_steering_and_subagents(&mut app, &mut pacer);
    record_act_5_completion_and_diff_pane(&mut app, &mut pacer);
    record_act_6_stats_view(&mut app, &mut pacer);

    pacer.finish("demo/ox-demo", DEMO_ZOOM)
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

fn record_act_1_daemon_resume(app: &mut App, pacer: &mut DemoPacer) {
    pacer.capture(app, 1_400, None);

    type_input(app, pacer, "", "/resume", Some(350));
    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Run"),
        500,
        |app| {
            app.set_input(String::new());
            app.open_resume_picker(demo_resume_summaries(PREVIEW_RESUME_NOW_MS));
            app.merge_daemon_sessions(demo_live_daemon_sessions());
        },
    );
    pacer.capture(app, 2_000, None);

    // Toggle all-projects scope to reveal live daemon sessions across repositories.
    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Tab").with_label("All projects"),
        500,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        },
    );
    pacer.capture(app, 2_500, None);

    record_key_beat(app, pacer, &InputOverlay::key("↓"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    });
    pacer.capture(app, 500, None);

    record_key_beat(app, pacer, &InputOverlay::key("↑"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    });

    record_key_beat(
        app,
        pacer,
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

fn record_act_2_prompt_and_trigger(app: &mut App, pacer: &mut DemoPacer) {
    pacer.capture(app, 2_000, None);

    type_input(app, pacer, "", "Guard @crates/ox-core/", None);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 6,
        end_byte: 22,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 0,
        scroll_offset: Cell::new(0),
    }));
    pacer.capture(app, 1_400, None);

    record_key_beat(app, pacer, &InputOverlay::key("↓"), 450, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    });

    let completed = "Guard @crates/ox-core/src/plugin.rs";
    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Tab").with_label("Complete"),
        450,
        |app| {
            app.set_active_trigger(None);
            app.set_input(completed.to_owned());
        },
    );

    type_input(app, pacer, completed, " timeout + run tests", Some(400));
}

fn record_act_3_tools_diff_and_permission(app: &mut App, pacer: &mut DemoPacer) {
    record_key_beat_transition(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Send"),
        500,
        |app, pacer| {
            app.set_input(String::new());
            _ = app.submit_user_message(
                "Guard @crates/ox-core/src/plugin.rs timeout + run tests".to_owned(),
                Vec::new(),
            );
            pacer.start_turn();
        },
    );

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Loading rust skill, patching plugin.rs.".to_owned(),
    ));
    pacer.capture(app, 1_200, None);

    for call in act_3_tool_calls() {
        record_demo_tool_call(app, pacer, call);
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

fn record_demo_tool_call(app: &mut App, pacer: &mut DemoPacer, call: DemoToolCall<'_>) {
    let args_json = call.arguments.to_string();
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: call.id.to_owned(),
        name: call.name.to_owned(),
        arguments: call.arguments,
        summary: Some(call.summary.to_owned()),
    });

    if let Some(session_rule) = call.permission_session_rule {
        pacer.capture(app, 480, None);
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
        pacer.capture(app, 1_920, None);

        // Move from default `[y] Allow once` to `[a] Allow in this session`.
        record_key_beat(app, pacer, &InputOverlay::key("→"), KEY_PRE_MS, |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        });
        pacer.capture(app, 1_440, None);

        record_key_beat(
            app,
            pacer,
            &InputOverlay::key("Enter").with_label("Allow"),
            KEY_PRE_MS,
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            },
        );
    } else {
        pacer.capture(app, call.running_ms, None);
    }

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: call.id.to_owned(),
        name: call.name.to_owned(),
        content: call.content.to_owned(),
        is_error: false,
        display: serde_json::to_value(call.display).ok(),
    });
    pacer.capture(app, call.result_ms, None);
    if call.expand_result {
        record_key_beat(
            app,
            pacer,
            &InputOverlay::chord(["Ctrl", "O"]).with_label("Expand diff"),
            KEY_PRE_MS,
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
            },
        );
        pacer.capture(app, 3_000, None);

        record_key_beat(
            app,
            pacer,
            &InputOverlay::chord(["Ctrl", "O"]).with_label("Collapse"),
            KEY_PRE_MS,
            |app| {
                _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
            },
        );
    }
}

fn record_act_4_steering_and_subagents(app: &mut App, pacer: &mut DemoPacer) {
    let steering_text = "Also audit diff & run clippy in parallel";
    type_input(app, pacer, "", steering_text, Some(350));
    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Queue"),
        KEY_PRE_MS,
        |app| {
            app.set_input(String::new());
            app.set_daemon_pending_steering(vec![SteeringMessage::text(steering_text)]);
        },
    );
    pacer.capture(app, 1_440, None);

    let origin = Instant::now();
    let now = origin + Duration::from_secs(18);
    app.set_task_clock_override(Some(now));
    let reviewer_model = showcase_model(SHOWCASE_MODEL_ANTHROPIC).display_name();
    let tester_model = showcase_model(SHOWCASE_MODEL_OPENAI).display_name();

    seed_demo_reviewer(app, reviewer_model, origin + Duration::from_secs(4));
    seed_demo_tester(app, tester_model, origin + Duration::from_secs(7));
    pacer.capture(app, 1_440, None);

    app.set_daemon_pending_steering(Vec::new());
    record_key_beat(
        app,
        pacer,
        &InputOverlay::chord(["Alt", "A"]).with_label("Agents"),
        KEY_PRE_MS,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        },
    );
    pacer.capture(app, 1_440, None);
    pacer.mark_poster();

    record_key_beat(app, pacer, &InputOverlay::key("↓"), KEY_PRE_MS, |app| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    });

    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Inspect"),
        KEY_PRE_MS,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        },
    );
    pacer.capture(app, 2_640, None);

    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Esc").with_label("Back"),
        KEY_PRE_MS,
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
    pacer.capture(app, 1_680, None);

    record_key_beat(
        app,
        pacer,
        &InputOverlay::chord(["Alt", "A"]).with_label("Close"),
        KEY_PRE_MS,
        |app| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        },
    );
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

fn record_act_5_completion_and_diff_pane(app: &mut App, pacer: &mut DemoPacer) {
    stream_text_chunks(app, pacer, MAIN_REPLY_CHUNKS, |app, chunk| {
        app.apply_agent_event(AgentEvent::TextDelta(chunk));
    });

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
    pacer.set_idle();
    pacer.capture(app, 3_200, None);

    type_input(app, pacer, "", "/diff", Some(350));
    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Diff"),
        500,
        |app| {
            app.set_input(String::new());
            _ = app.open_diff_pane(true);
            app.set_diff_snapshot(demo_diff_snapshot());
        },
    );
    pacer.capture(app, 1_400, None);

    let divider_col = pacer
        .find_vertical_divider_col()
        .expect("/diff right dock must render a vertical divider");
    let drag_target_col = divider_col.saturating_sub(DIFF_DIVIDER_DRAG_COLS);
    record_mouse_drag_sequence(
        app,
        pacer,
        (f64::from(divider_col) + 18.0, 18.0),
        (divider_col, DIFF_DIVIDER_DRAG_ROW),
        (drag_target_col, DIFF_DIVIDER_DRAG_ROW),
    );
    pacer.capture(app, 2_600, None);

    let esc_close = InputOverlay::key("Esc").with_label("Close");
    record_key_beat(app, pacer, &esc_close, 450, App::close_diff_pane);

    type_input(app, pacer, "", "/side", Some(350));
    record_key_beat(
        app,
        pacer,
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
        pacer,
        "Does Timeout retry on the next call?",
        Some(350),
    );
    record_key_beat_transition(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Ask"),
        500,
        |app, pacer| {
            _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            pacer.start_spinner_only();
        },
    );
    pacer.capture(app, 2 * SPINNER_FRAME_MS, None);

    stream_text_chunks(app, pacer, SIDE_CHAT_REPLY_CHUNKS, |app, chunk| {
        app.apply_side_chat_event(AgentEvent::TextDelta(chunk));
    });
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    pacer.set_idle();
    pacer.capture(app, 3_200, None);

    record_key_beat(app, pacer, &esc_close, 450, |app| {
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

fn record_act_6_stats_view(app: &mut App, pacer: &mut DemoPacer) {
    type_input(app, pacer, "", "/s", None);
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    pacer.capture(app, 1_400, None);

    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Tab").with_label("Complete"),
        450,
        |app| {
            app.set_active_trigger(None);
            app.set_input("/stats:stats".to_owned());
        },
    );

    record_key_beat(
        app,
        pacer,
        &InputOverlay::key("Enter").with_label("Run"),
        500,
        |app| {
            app.set_input(String::new());
            open_preview_stats(app, (PREVIEW_COLS, ROWS));
        },
    );
    pacer.capture(app, 3_400, None);

    let (col, row) = pacer
        .find_text_center("Context")
        .expect("/stats view must render Context tab");
    record_mouse_click_sequence(
        app,
        pacer,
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
    pacer.capture(app, 4_400, None);
}

fn type_input(
    app: &mut App,
    pacer: &mut DemoPacer,
    prefix: &str,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    let mut current = prefix.to_owned();
    type_chars(
        app,
        pacer,
        prefix.chars().last(),
        text,
        final_delay_ms,
        |app, ch| {
            current.push(ch);
            app.set_input(current.clone());
        },
    );
}

fn type_side_chat_input(
    app: &mut App,
    pacer: &mut DemoPacer,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    type_chars(app, pacer, None, text, final_delay_ms, |app, ch| {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    });
}

fn type_chars(
    app: &mut App,
    pacer: &mut DemoPacer,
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
        pacer.capture(app, delay_ms, None);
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

fn stream_text_chunks(
    app: &mut App,
    pacer: &mut DemoPacer,
    chunks: &[&str],
    mut apply_chunk: impl FnMut(&mut App, String),
) {
    for &chunk in chunks {
        apply_chunk(app, chunk.to_owned());
        pacer.capture(app, STREAM_TOKEN_MS, None);
    }
}

fn record_key_beat(
    app: &mut App,
    pacer: &mut DemoPacer,
    overlay: &InputOverlay,
    pre_ms: u32,
    action: impl FnOnce(&mut App),
) {
    record_key_beat_transition(app, pacer, overlay, pre_ms, |app, _| action(app));
}

fn record_key_beat_transition(
    app: &mut App,
    pacer: &mut DemoPacer,
    overlay: &InputOverlay,
    pre_ms: u32,
    action: impl FnOnce(&mut App, &mut DemoPacer),
) {
    capture_overlay_fade(app, pacer, overlay, &HUD_FADE_IN_OPACITIES);
    let hold_pre_ms = pre_ms.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_pre_ms > 0 {
        pacer.capture(app, hold_pre_ms, Some(overlay));
    }
    action(app, pacer);
    let hold_post_ms = KEY_POST_MS.saturating_sub(HUD_FADE_TOTAL_MS);
    if hold_post_ms > 0 {
        pacer.capture(app, hold_post_ms, Some(overlay));
    }
    capture_overlay_fade(app, pacer, overlay, &HUD_FADE_OUT_OPACITIES);
}

fn capture_overlay_fade(
    app: &mut App,
    pacer: &mut DemoPacer,
    overlay: &InputOverlay,
    opacities: &[f32],
) {
    for &opacity in opacities {
        let faded = overlay.clone().with_opacity(opacity);
        pacer.capture(app, HUD_FADE_STEP_MS, Some(&faded));
    }
}

fn record_mouse_click_sequence(
    app: &mut App,
    pacer: &mut DemoPacer,
    start: (f64, f64),
    target: (f64, f64),
    click_action: impl FnOnce(&mut App),
) {
    record_mouse_glide(app, pacer, start, target);

    let hover = InputOverlay::pointer(target.0, target.1);
    pacer.capture(app, MOUSE_HOVER_MS, Some(&hover));

    let pressed = hover.with_pressed(true);
    pacer.capture(app, MOUSE_PRESS_MS, Some(&pressed));
    click_action(app);

    for step in 0..MOUSE_RIPPLE_FRAMES {
        let p = f32::from(step) / f32::from(MOUSE_RIPPLE_FRAMES - 1);
        let progress = 1.0 - (1.0 - p).powi(2);
        let overlay = InputOverlay::pointer(target.0, target.1).with_ripple(progress);
        pacer.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }

    record_mouse_settle(app, pacer, target);
}

fn record_mouse_drag_sequence(
    app: &mut App,
    pacer: &mut DemoPacer,
    approach_start: (f64, f64),
    drag_start: (u16, u16),
    drag_end: (u16, u16),
) {
    let start_pos = (f64::from(drag_start.0), f64::from(drag_start.1));
    let end_pos = (f64::from(drag_end.0), f64::from(drag_end.1));

    record_mouse_glide(app, pacer, approach_start, start_pos);

    let hover = InputOverlay::pointer(start_pos.0, start_pos.1);
    pacer.capture(app, MOUSE_HOVER_MS, Some(&hover));

    _ = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: drag_start.0,
        row: drag_start.1,
        modifiers: KeyModifiers::NONE,
    });
    let pressed = hover.with_pressed(true);
    pacer.capture(app, MOUSE_PRESS_MS, Some(&pressed));

    let mut last_cell = drag_start;
    for step in 1..=MOUSE_DRAG_FRAMES {
        let t = ease_in_out_cubic(f64::from(step) / f64::from(MOUSE_DRAG_FRAMES));
        let x = (end_pos.0 - start_pos.0).mul_add(t, start_pos.0);
        let y = (end_pos.1 - start_pos.1).mul_add(t, start_pos.1);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "interpolated coordinates lie between non-negative u16 cell endpoints"
        )]
        let cell = (x.round() as u16, y.round() as u16);
        if cell != last_cell {
            _ = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: cell.0,
                row: cell.1,
                modifiers: KeyModifiers::NONE,
            });
            last_cell = cell;
        }
        let overlay = InputOverlay::pointer(x, y).with_pressed(true);
        pacer.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }

    if last_cell != drag_end {
        _ = app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: drag_end.0,
            row: drag_end.1,
            modifiers: KeyModifiers::NONE,
        });
    }
    _ = app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: drag_end.0,
        row: drag_end.1,
        modifiers: KeyModifiers::NONE,
    });
    pacer.capture(
        app,
        MOUSE_RELEASE_HOLD_MS,
        Some(&InputOverlay::pointer(end_pos.0, end_pos.1)),
    );

    record_mouse_settle(app, pacer, end_pos);
}

fn record_mouse_glide(app: &mut App, pacer: &mut DemoPacer, start: (f64, f64), target: (f64, f64)) {
    let control = (
        f64::midpoint(start.0, target.0) + 4.0,
        f64::midpoint(start.1, target.1) + 3.5,
    );

    for step in 1..=MOUSE_GLIDE_FRAMES {
        let t = f64::from(step) / f64::from(MOUSE_GLIDE_FRAMES);
        let (x, y) = quadratic_bezier(start, control, target, ease_in_out_cubic(t));
        let opacity = (f32::from(step) / f32::from(MOUSE_FADE_IN_FRAMES)).min(1.0);
        let overlay = InputOverlay::pointer(x, y).with_opacity(opacity);
        pacer.capture(app, MOUSE_FRAME_MS, Some(&overlay));
    }
}

fn record_mouse_settle(app: &mut App, pacer: &mut DemoPacer, pos: (f64, f64)) {
    for step in 1..=MOUSE_SETTLE_FRAMES {
        let t = f64::from(step) / f64::from(MOUSE_SETTLE_FRAMES);
        let drift = 1.0 - (1.0 - t).powi(2);
        let x = drift.mul_add(2.5, pos.0);
        let y = drift.mul_add(1.5, pos.1);
        let opacity = 1.0 - f32::from(step) / f32::from(MOUSE_SETTLE_FRAMES + 1);
        let overlay = InputOverlay::pointer(x, y).with_opacity(opacity);
        pacer.capture(app, MOUSE_FRAME_MS, Some(&overlay));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_pacer_splits_irregular_durations_at_spinner_boundaries() {
        let mut app = base_app(mocha_theme(), false);
        let recorder = FrameRecorder::new(PREVIEW_COLS, ROWS, "test", mocha_canvas());
        let mut pacer = DemoPacer::new(recorder);

        pacer.start_turn();
        pacer.capture(&mut app, 70, None);
        pacer.capture(&mut app, 70, None);
        pacer.capture(&mut app, 100, None);

        assert!(matches!(
            pacer.mode,
            ClockMode::Turn {
                elapsed_ms: 240,
                spinner_elapsed_ms: 0,
            }
        ));
        let preview = pacer.finish("demo/test", 2);
        let durations: Vec<u32> = preview
            .manifest
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .nth(1)
                    .expect("duration column")
                    .parse::<u32>()
                    .expect("u32 duration")
            })
            .collect();
        assert_eq!(durations, vec![70, 50, 20, 100]);
    }
}
