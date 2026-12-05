//! Shared deterministic SVG frame generator for the `ox-tui` 4K animated WebP demo.

use std::fmt::Write as _;

use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_tui::{
    ActiveTrigger, App, Theme, TriggerCandidate, TuiConfigPatch, load_builtin_tui_preset, render,
    resolve_tui_config,
};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;
use sha2::{Digest as _, Sha256};

const COLS: u16 = 96;
const ROWS: u16 = 30;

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

fn mocha_canvas() -> CanvasPalette {
    CanvasPalette {
        bg: "#1e1e2e",
        fg: "#cdd6f4",
        chrome_bg: "#181825",
        border: "#45475a",
        title_fg: "#a6adc8",
    }
}

fn base_app() -> App {
    let nerd = load_builtin_tui_preset("nerd").expect("nerd TUI preset must load");
    let mut tui_config = resolve_tui_config(None, Some(&nerd), &TuiConfigPatch::default());
    tui_config.hints.enabled = false;
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve");
    let mut app = App::new("claude-opus-5-5")
        .with_model_display_name("Claude Opus 5.5")
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code");
    app.set_elapsed_turn_secs_override(Some(0));
    app
}

struct FrameRecorder {
    frames: Vec<(String, String)>,
    manifest: String,
}

impl FrameRecorder {
    const fn new() -> Self {
        Self {
            frames: Vec::new(),
            manifest: String::new(),
        }
    }

    fn capture(&mut self, app: &App, duration_ms: u32) {
        let index = self.frames.len() + 1;
        let filename = format!("frame_{index:03}.svg");
        let backend = TestBackend::new(COLS, ROWS);
        let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
        _ = terminal
            .draw(|frame| render(app, frame))
            .expect("demo frame must render");

        let options = SvgOptions {
            title: "ox — oxide-code".to_owned(),
            canvas: mocha_canvas(),
        };
        let svg = render_buffer_to_svg(terminal.backend().buffer(), &options);
        writeln!(self.manifest, "{filename} {duration_ms}").expect("manifest write must succeed");
        self.frames.push((filename, svg));
    }

    fn finish(self) -> DemoFrames {
        DemoFrames {
            frames: self.frames,
            manifest: self.manifest,
        }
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

fn record_scene_1_initial(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 1 (1100ms): Clean initial composer with rounded pill statusline (4% context).
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 8_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    recorder.capture(app, 1100);
}

fn record_scene_2_prompt_and_trigger(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 2: Natural typing bursts with @ file completion for a Rust bug fix.
    app.set_input("Fix timeout handling in ".to_owned());
    recorder.capture(app, 220);

    app.set_input("Fix timeout handling in @crates/ox-core/".to_owned());
    recorder.capture(app, 420);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 0,
    }));
    recorder.capture(app, 1500);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 24,
        end_byte: 40,
        query: "crates/ox-core/".to_owned(),
        candidates: file_trigger_candidates(),
        selected: 1,
    }));
    recorder.capture(app, 600);

    app.set_active_trigger(None);
    app.set_input(
        "Fix timeout handling in @crates/ox-core/src/plugin.rs and add a test".to_owned(),
    );
    recorder.capture(app, 700);
}

fn record_scene_3_skill_and_tools(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 3: Agent auto-loads the `rust` skill for `.rs` edits, reads, edits, and runs `cargo test`.
    app.set_input(String::new());
    _ = app.submit_user_message(
        "Fix timeout handling in @crates/ox-core/src/plugin.rs and add a test".to_owned(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Touching a Rust source file — loading the `rust` skill first, then inspecting plugin.rs."
            .to_owned(),
    ));
    recorder.capture(app, 1300);

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".to_owned(),
        name: "load_skill".to_owned(),
        arguments: json!({ "name": "rust" }),
    });
    recorder.capture(app, 1500);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".to_owned(),
        name: "load_skill".to_owned(),
        content:
            r#"<skill name="rust">Rust style, error handling, and cargo test rules loaded.</skill>"#
                .to_owned(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_2".to_owned(),
        name: "read".to_owned(),
        arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
    });
    recorder.capture(app, 1600);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_2".to_owned(),
        name: "read".to_owned(),
        content: "84: let resp = transport.request(req).await?;".to_owned(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_3".to_owned(),
        name: "edit".to_owned(),
        arguments: json!({ "path": "crates/ox-core/src/plugin.rs" }),
    });
    recorder.capture(app, 1500);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_3".to_owned(),
        name: "edit".to_owned(),
        content: "Updated crates/ox-core/src/plugin.rs (+12 -3)".to_owned(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_4".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({ "command": "cargo test -p ox-core plugin::timeout" }),
    });
    recorder.capture(app, 1600);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_4".to_owned(),
        name: "bash".to_owned(),
        content:
            "test plugin::tests::timeout_returns_error ... ok\ntest result: ok. 1 passed; 0 failed"
                .to_owned(),
        is_error: false,
    });
    recorder.capture(app, 1800);
}

fn record_scene_4_summary_and_command(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 4: Streaming Markdown summary, updated context meter (4% -> 24%), and `/` command lookup.
    app.apply_agent_event(AgentEvent::TextDelta(
        "## Timeout Handling Fix\n\n".to_owned(),
    ));
    recorder.capture(app, 240);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Wrapped plugin RPC requests in `tokio::time::timeout` and mapped `Elapsed` to `PluginError::Timeout`.\n\n"
            .to_owned(),
    ));
    recorder.capture(app, 280);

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
    recorder.capture(app, 320);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Added `plugin::tests::timeout_returns_error` — `cargo test -p ox-core` passes.\n"
            .to_owned(),
    ));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 48_000,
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
    recorder.capture(app, 3500);

    // User invokes a slash command via inline `/` completion.
    app.set_input("/s".to_owned());
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 2,
        query: "s".to_owned(),
        candidates: command_trigger_candidates(),
        selected: 0,
    }));
    recorder.capture(app, 1800);

    app.set_active_trigger(None);
    app.set_input(String::new());
    recorder.capture(app, 3800);
}

/// Renders all deterministic demo frames in memory.
#[must_use]
pub fn render_demo_frames() -> DemoFrames {
    let mut recorder = FrameRecorder::new();
    let mut app = base_app();

    record_scene_1_initial(&mut app, &mut recorder);
    record_scene_2_prompt_and_trigger(&mut app, &mut recorder);
    record_scene_3_skill_and_tools(&mut app, &mut recorder);
    record_scene_4_summary_and_command(&mut app, &mut recorder);

    recorder.finish()
}
