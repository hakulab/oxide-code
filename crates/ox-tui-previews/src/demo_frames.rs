//! Shared deterministic SVG frame generator for the `ox-tui` animated WebP hero demo.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_tui::App;
use ox_tui::preview_support::{ActiveTrigger, Overlay, TriggerCandidate};
use serde_json::json;

use crate::animated::{AnimatedPreview, FrameRecorder};
use crate::preview_scenes::{base_app, mocha_canvas, mocha_theme, open_preview_stats};

const COLS: u16 = 104;
const ROWS: u16 = 30;
const DEMO_ZOOM: u8 = 4;

#[must_use]
pub fn render_demo_preview() -> AnimatedPreview {
    let mut recorder = FrameRecorder::new(COLS, ROWS, "ox - oxide-code", mocha_canvas());
    let mut app = base_app(mocha_theme(), false);
    app.set_elapsed_turn_secs_override(Some(0));

    record_scene_1_initial(&mut app, &mut recorder);
    record_scene_2_prompt_and_trigger(&mut app, &mut recorder);
    let mut elapsed_ms = 0;
    record_scene_3_skill_and_tools(&mut app, &mut recorder, &mut elapsed_ms);
    record_scene_4_summary_and_command(&mut app, &mut recorder, &mut elapsed_ms);

    recorder.finish("demo/ox-demo", DEMO_ZOOM)
}

fn record_scene_1_initial(app: &mut App, recorder: &mut FrameRecorder) {
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 52_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    recorder.capture(app, 1_200);
}

fn record_scene_2_prompt_and_trigger(app: &mut App, recorder: &mut FrameRecorder) {
    type_input(
        app,
        recorder,
        "",
        "Fix timeout handling in @crates/ox-core/",
        None,
    );

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 0,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 1_100);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 950);

    let completed = "Fix timeout handling in @crates/ox-core/src/plugin.rs";
    app.set_active_trigger(None);
    app.set_input(completed.to_owned());
    recorder.capture(app, 600);

    type_input(app, recorder, completed, " and add a test", Some(950));
}

fn record_scene_3_skill_and_tools(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    app.set_input(String::new());
    _ = app.submit_user_message(
        "Fix timeout handling in @crates/ox-core/src/plugin.rs and add a test".to_owned(),
        Vec::new(),
    );
    recorder.capture_animated(app, 600, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Touching a Rust source file, ".to_owned(),
    ));
    recorder.capture_animated(app, 360, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "loading the `rust` skill first, ".to_owned(),
    ));
    recorder.capture_animated(app, 360, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "then inspecting plugin.rs.".to_owned(),
    ));
    recorder.capture_animated(app, 960, elapsed_ms);

    for call in scene_3_tool_calls() {
        record_demo_tool_call(app, recorder, elapsed_ms, call);
    }
}

fn scene_3_tool_calls() -> [DemoToolCall<'static>; 4] {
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
            running_ms: 720,
            result_ms: 720,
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
            running_ms: 720,
            result_ms: 840,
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
            running_ms: 840,
            result_ms: 1_440,
            permission_session_rule: None,
        },
        demo_bash_tool_call(),
    ]
}

fn demo_bash_tool_call() -> DemoToolCall<'static> {
    DemoToolCall {
        id: "call_4",
        name: "bash",
        arguments: json!({ "command": "cargo test -p ox-core plugin::timeout" }),
        summary: "cargo test -p ox-core plugin::timeout",
        content: "test plugin::tests::timeout_returns_error ... ok\ntest result: ok. 1 passed; 0 failed",
        display: ToolDisplay::default()
            .with_summary("cargo test -p ox-core plugin::timeout")
            .with_preview("2 lines")
            .with_block(DisplayBlock::Text {
                title: None,
                content: "test plugin::tests::timeout_returns_error ... ok\ntest result: ok. 1 passed; 0 failed"
                    .to_owned(),
                is_error: false,
                truncated: false,
                omitted_lines: None,
            }),
        running_ms: 960,
        result_ms: 1_440,
        permission_session_rule: Some("bash: cargo test"),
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
        recorder.capture_animated(app, 360, elapsed_ms);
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
        recorder.capture_animated(app, 1_200, elapsed_ms);

        // Move from default `[y] Allow once` to `[a] Allow in this session`.
        _ = app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        recorder.capture_animated(app, 840, elapsed_ms);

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
    recorder.capture_animated(app, call.result_ms, elapsed_ms);
}

fn record_scene_4_summary_and_command(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    app.apply_agent_event(AgentEvent::TextDelta(
        "## Timeout Handling Fix\n\n".to_owned(),
    ));
    recorder.capture_animated(app, 360, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Wrapped plugin RPC requests in `tokio::time::timeout` and mapped `Elapsed` to `PluginError::Timeout`.\n\n"
            .to_owned(),
    ));
    recorder.capture_animated(app, 360, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            ```rust
            let resp = tokio::time::timeout(self.timeout, transport.request(req))
                .await
                .map_err(|_| PluginError::Timeout(self.timeout))??;
            ```

        "}
        .to_owned(),
    ));
    recorder.capture_animated(app, 480, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Added `plugin::tests::timeout_returns_error`, and `cargo test -p ox-core` passes.\n"
            .to_owned(),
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
    recorder.capture(app, 2_800);

    app.set_input("/".to_owned());
    recorder.capture(app, 180);

    app.set_input("/s".to_owned());
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 0,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 950);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 1,
        scroll_offset: Cell::new(0),
    }));
    recorder.capture(app, 1_100);

    app.set_active_trigger(None);
    app.set_input("/stats:stats".to_owned());
    recorder.capture(app, 700);

    app.set_input(String::new());
    open_preview_stats(app, (COLS, ROWS));
    recorder.capture(app, 3_600);

    _ = app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    recorder.capture(app, 3_800);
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
    // Deterministic rhythm offsets avoid metronomic keystroke pacing while keeping frames
    // reproducible.
    const RHYTHM_MS: [i32; 12] = [-6, 4, -3, 7, -4, 2, 6, -7, 3, -2, 5, -4];

    let base: i32 = match ch {
        ' ' => 52,
        '/' | '@' => 64,
        '.' | '-' | '_' => 44,
        _ if ch.is_ascii_uppercase() => 42,
        _ => 34,
    };
    let word_onset = if matches!(prev, Some(' ' | '/' | '@')) {
        8
    } else {
        0
    };
    let jitter = RHYTHM_MS[index % RHYTHM_MS.len()];
    u32::try_from((base + word_onset + jitter).max(22)).expect("clamped delay is positive")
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
            description: "Redraw screen and hide earlier turns (keeps history)".to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "resume".to_owned(),
            insert_text: "/resume".to_owned(),
            description: "Resume another session (or open searchable session picker)".to_owned(),
            source_tag: "[cmd]",
        },
    ]
}
