//! Shared deterministic SVG frame generator for the `ox-tui` animated WebP demo.

use std::fmt::Write as _;

use indoc::{formatdoc, indoc};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::tools::{DisplayBlock, ToolDisplay};
use ox_tui::{
    ActiveTrigger, App, Theme, TriggerCandidate, TuiConfigPatch, load_builtin_tui_preset, render,
    resolve_tui_config,
};
use ox_tui_svg::{SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::cursor_backend::CursorTrackingBackend;
use crate::preview_scenes::mocha_canvas;
use crate::statusline_helper::StatuslineHelper;
use crate::{SHOWCASE_MODEL_ANTHROPIC, showcase_model};

const COLS: u16 = 104;
const ROWS: u16 = 30;
const SPINNER_FRAME_MS: u32 = 120;

/// Rendered demo frames and timing manifest.
pub struct DemoFrames {
    /// `(filename, svg_content)` pairs in playback order.
    pub frames: Vec<(String, String)>,
    /// Line-delimited `<filename> <duration_ms>` manifest for WebP assembly.
    pub manifest: String,
}

impl DemoFrames {
    /// Computes a deterministic SHA-256 hex digest over the manifest and all SVG frames.
    #[must_use]
    pub fn sha256(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"manifest.txt\0");
        hasher.update(self.manifest.as_bytes());
        hasher.update(b"\0");
        for (filename, svg) in &self.frames {
            hasher.update(filename.as_bytes());
            hasher.update(b"\0");
            hasher.update(svg.as_bytes());
            hasher.update(b"\0");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2 + 1);
        for byte in digest {
            write!(hex, "{byte:02x}").expect("hex formatting into String cannot fail");
        }
        hex.push('\n');
        hex
    }
}

/// Renders all deterministic demo frames in memory.
#[must_use]
pub fn render_demo_frames() -> DemoFrames {
    let mut recorder = FrameRecorder::new();
    let mut app = base_app();

    record_scene_1_initial(&mut app, &mut recorder);
    record_scene_2_prompt_and_trigger(&mut app, &mut recorder);
    let mut elapsed_ms = 0;
    record_scene_3_skill_and_tools(&mut app, &mut recorder, &mut elapsed_ms);
    record_scene_4_summary_and_command(&mut app, &mut recorder, &mut elapsed_ms);

    recorder.finish()
}

struct FrameRecorder {
    frames: Vec<(String, String)>,
    manifest: String,
    statusline: StatuslineHelper,
}

impl FrameRecorder {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            manifest: String::new(),
            statusline: StatuslineHelper::spawn(),
        }
    }

    fn capture(&mut self, app: &mut App, duration_ms: u32) {
        self.statusline.populate(app, COLS);
        let index = self.frames.len() + 1;
        let filename = format!("frame_{index:03}.svg");
        let backend = CursorTrackingBackend::new(COLS, ROWS);
        let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
        _ = terminal
            .draw(|frame| render(app, frame))
            .expect("demo frame must render");

        let options = SvgOptions {
            title: "ox - oxide-code".to_owned(),
            canvas: mocha_canvas(),
            cursor: terminal.backend().visible_cursor(),
        };
        let svg = render_buffer_to_svg(terminal.backend().buffer(), &options);
        writeln!(self.manifest, "{filename} {duration_ms}").expect("manifest write must succeed");
        self.frames.push((filename, svg));
    }

    fn capture_animated(&mut self, app: &mut App, total_ms: u32, elapsed_ms: &mut u32) {
        assert_eq!(
            total_ms % SPINNER_FRAME_MS,
            0,
            "animated duration {total_ms}ms must be an exact multiple of {SPINNER_FRAME_MS}ms"
        );
        let mut remaining = total_ms;
        while remaining > 0 {
            let step = remaining.min(SPINNER_FRAME_MS);
            app.set_elapsed_turn_secs_override(Some(u64::from(*elapsed_ms / 1000)));
            self.capture(app, step);
            app.tick_spinner();
            *elapsed_ms += step;
            remaining -= step;
        }
    }

    fn finish(self) -> DemoFrames {
        DemoFrames {
            frames: self.frames,
            manifest: self.manifest,
        }
    }
}

fn base_app() -> App {
    let nerd = load_builtin_tui_preset("nerd").expect("nerd TUI preset must load");
    let mut tui_config = resolve_tui_config(None, Some(&nerd), &TuiConfigPatch::default());
    tui_config.hints.enabled = false;
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve");
    let anthropic = showcase_model(SHOWCASE_MODEL_ANTHROPIC);
    let mut app = App::new(&anthropic.id)
        .with_model_display_name(anthropic.display_name())
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code");
    app.set_elapsed_turn_secs_override(Some(0));
    app
}

fn record_scene_1_initial(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 1: Initial composer with rounded pill statusline (26% context).
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 52_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    recorder.capture(app, 1100);
}

fn record_scene_2_prompt_and_trigger(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 2: Character-by-character typing with `@` file completion.
    type_input(
        app,
        recorder,
        "",
        "Fix timeout handling in @crates/ox-core/",
        None,
    );

    // Open the `@` file trigger popup on the first match.
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 0,
    }));
    recorder.capture(app, 1100);

    // Move selection to `crates/ox-core/src/plugin.rs`.
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 1,
    }));
    recorder.capture(app, 650);

    // Accept the file path, finish typing the prompt, and hold before submit.
    let completed = "Fix timeout handling in @crates/ox-core/src/plugin.rs";
    app.set_active_trigger(None);
    app.set_input(completed.to_owned());
    recorder.capture(app, 240);

    type_input(app, recorder, completed, " and add a test", Some(650));
}

fn record_scene_3_skill_and_tools(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    // Scene 3: Submit prompt, stream thinking, load `rust` skill, edit `plugin.rs`, and test.
    app.set_input(String::new());
    _ = app.submit_user_message(
        "Fix timeout handling in @crates/ox-core/src/plugin.rs and add a test".to_owned(),
        Vec::new(),
    );
    recorder.capture_animated(app, 600, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Touching a Rust source file, ".to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "loading the `rust` skill first, ".to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "then inspecting plugin.rs.".to_owned(),
    ));
    recorder.capture_animated(app, 720, elapsed_ms);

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
                .with_preview("loaded")
                .with_block(DisplayBlock::Markdown {
                    title: Some("skill: rust".to_owned()),
                    content: "Rust style, error handling, and cargo test rules loaded.".to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
            running_ms: 960,
            result_ms: 360,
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
            running_ms: 960,
            result_ms: 480,
        },
        DemoToolCall {
            id: "call_3",
            name: "edit",
            arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
            summary: "crates/ox-core/src/plugin.rs",
            content: "Updated crates/ox-core/src/plugin.rs (+12 -3)",
            display: ToolDisplay::default()
                .with_summary("crates/ox-core/src/plugin.rs")
                .with_preview("+12 -3")
                .with_block(DisplayBlock::Diff {
                    path: Some("crates/ox-core/src/plugin.rs".to_owned()),
                    lang: Some("rs".to_owned()),
                    additions: Some(12),
                    deletions: Some(3),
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
            running_ms: 1080,
            result_ms: 480,
        },
        DemoToolCall {
            id: "call_4",
            name: "bash",
            arguments: json!({ "command": "cargo test -p ox-core plugin::timeout" }),
            summary: "cargo test -p ox-core plugin::timeout",
            content: "test plugin::tests::timeout_returns_error ... ok\ntest result: ok. 1 passed; 0 failed",
            display: ToolDisplay::default()
                .with_summary("cargo test -p ox-core plugin::timeout")
                .with_preview("exit 0")
                .with_block(DisplayBlock::Text {
                    title: Some("stdout".to_owned()),
                    content: "test plugin::tests::timeout_returns_error ... ok\ntest result: ok. 1 passed; 0 failed"
                        .to_owned(),
                    is_error: false,
                    truncated: false,
                    omitted_lines: None,
                }),
            running_ms: 1440,
            result_ms: 1200,
        },
    ]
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
}

fn record_demo_tool_call(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
    call: DemoToolCall<'_>,
) {
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: call.id.to_owned(),
        name: call.name.to_owned(),
        arguments: call.arguments,
        summary: Some(call.summary.to_owned()),
    });
    recorder.capture_animated(app, call.running_ms, elapsed_ms);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: call.id.to_owned(),
        name: call.name.to_owned(),
        content: call.content.to_owned(),
        is_error: false,
        display: Some(call.display),
    });
    recorder.capture_animated(app, call.result_ms, elapsed_ms);
}

fn record_scene_4_summary_and_command(
    app: &mut App,
    recorder: &mut FrameRecorder,
    elapsed_ms: &mut u32,
) {
    // Scene 4: Stream Markdown summary and update context usage (26% -> 32%).
    app.apply_agent_event(AgentEvent::TextDelta(
        "## Timeout Handling Fix\n\n".to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Wrapped plugin RPC requests in `tokio::time::timeout` and mapped `Elapsed` to `PluginError::Timeout`.\n\n"
            .to_owned(),
    ));
    recorder.capture_animated(app, 240, elapsed_ms);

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
    recorder.capture_animated(app, 360, elapsed_ms);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Added `plugin::tests::timeout_returns_error`, and `cargo test -p ox-core` passes.\n"
            .to_owned(),
    ));
    recorder.capture_animated(app, 120, elapsed_ms);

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
    recorder.capture(app, 2600);

    // Type `/s` and open slash-command completion.
    app.set_input("/".to_owned());
    recorder.capture(app, 80);

    app.set_input("/s".to_owned());
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 0,
    }));
    recorder.capture(app, 1100);

    // Accept `/stats` from the completion popup.
    app.set_active_trigger(None);
    app.set_input("/stats".to_owned());
    recorder.capture(app, 450);

    // Execute `/stats` to render the session usage table.
    app.set_input(String::new());
    let anthropic_model = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    app.push_markdown_message(formatdoc! {"
        ## Usage Statistics (All time)

        | Metric | Value |
        | --- | --- |
        | Turns | 4 |
        | Input tokens | 64,000 |
        | Output tokens | 1,420 |
        | Cache read | 38,200 |
        | Cache write | 6,400 |

        ### By Model

        | Model | Turns | Input | Output | Cache Read | Cache Write |
        | --- | --- | --- | --- | --- | --- |
        | `{anthropic_model}` | 4 | 64,000 | 1,420 | 38,200 | 6,400 |
    "});
    recorder.capture(app, 3600);
}

fn type_input(
    app: &mut App,
    recorder: &mut FrameRecorder,
    prefix: &str,
    text: &str,
    final_delay_ms: Option<u32>,
) {
    let mut current = prefix.to_owned();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        current.push(ch);
        app.set_input(current.clone());
        let delay_ms = if chars.peek().is_none() {
            final_delay_ms.unwrap_or_else(|| keystroke_delay_ms(ch))
        } else {
            keystroke_delay_ms(ch)
        };
        recorder.capture(app, delay_ms);
    }
}

fn keystroke_delay_ms(ch: char) -> u32 {
    match ch {
        ' ' => 75,
        '/' | '@' => 80,
        '.' | '-' | '_' => 60,
        _ => 50,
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
            label: "/stats".to_owned(),
            insert_text: "/stats".to_owned(),
            description: "Show token usage and session metrics".to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "/skills".to_owned(),
            insert_text: "/skills".to_owned(),
            description: "List loaded and available skills".to_owned(),
            source_tag: "[cmd]",
        },
        TriggerCandidate {
            label: "/diff".to_owned(),
            insert_text: "/diff".to_owned(),
            description: "Inspect uncommitted workspace changes".to_owned(),
            source_tag: "[cmd]",
        },
    ]
}
