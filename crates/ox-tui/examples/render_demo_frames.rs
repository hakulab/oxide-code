//! Deterministic SVG frame generator for the `ox-tui` 4K animated WebP demo.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_tui::{ActiveTrigger, App, Theme, TriggerCandidate, TuiConfig, render};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};

const COLS: u16 = 96;
const ROWS: u16 = 30;
const OUTPUT_DIR: &str = "/tmp/ox/demo/frames";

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
    let mut tui_config = TuiConfig::default();
    tui_config.hints.enabled = false;
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve");
    App::new("claude-opus-5-5")
        .with_model_display_name("Claude Opus 5.5")
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code")
}

struct FrameRecorder {
    out_dir: std::path::PathBuf,
    manifest: String,
    index: usize,
}

impl FrameRecorder {
    fn new(out_dir: impl AsRef<Path>) -> Self {
        let out_dir = out_dir.as_ref().to_path_buf();
        if out_dir.exists() {
            fs::remove_dir_all(&out_dir).expect("old frame directory must be removable");
        }
        fs::create_dir_all(&out_dir).expect("frame directory must be creatable");
        Self {
            out_dir,
            manifest: String::new(),
            index: 0,
        }
    }

    fn capture(&mut self, app: &App, duration_ms: u32) {
        self.index += 1;
        let filename = format!("frame_{:03}.svg", self.index);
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
        fs::write(self.out_dir.join(&filename), svg).expect("frame SVG must be writable");
        writeln!(self.manifest, "{filename} {duration_ms}").expect("manifest write must succeed");
    }

    fn finish(self) -> usize {
        fs::write(self.out_dir.join("manifest.txt"), &self.manifest)
            .expect("manifest.txt must be writable");
        self.index
    }
}

fn trigger_candidates() -> Vec<TriggerCandidate> {
    vec![
        TriggerCandidate {
            label: "crates/ox-tui/src/render/ui.rs".to_owned(),
            insert_text: "@crates/ox-tui/src/render/ui.rs".to_owned(),
            description: "Root layout and overlays".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-tui/src/render/statusline.rs".to_owned(),
            insert_text: "@crates/ox-tui/src/render/statusline.rs".to_owned(),
            description: "Built-in rounded pill statusline".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-tui/src/render/markdown.rs".to_owned(),
            insert_text: "@crates/ox-tui/src/render/markdown.rs".to_owned(),
            description: "Streaming Markdown renderer".to_owned(),
            source_tag: "[file]",
        },
        TriggerCandidate {
            label: "crates/ox-tui/src/render/composer.rs".to_owned(),
            insert_text: "@crates/ox-tui/src/render/composer.rs".to_owned(),
            description: "Input box, chips, and hints".to_owned(),
            source_tag: "[file]",
        },
    ]
}

fn record_typing_scene(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 2: Natural typing bursts, hesitation around @, and scan pause on completion popup.
    app.set_input("Explain ".to_owned());
    recorder.capture(app, 160);

    app.set_input("Explain @crates/".to_owned());
    recorder.capture(app, 400);

    app.set_input("Explain @crates/ox-tui/".to_owned());
    recorder.capture(app, 150);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 8,
        end_byte: 23,
        query: "crates/ox-tui/".to_owned(),
        candidates: trigger_candidates(),
        selected: 0,
    }));
    recorder.capture(app, 750);

    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 8,
        end_byte: 23,
        query: "crates/ox-tui/".to_owned(),
        candidates: trigger_candidates(),
        selected: 1,
    }));
    recorder.capture(app, 300);

    app.set_active_trigger(None);
    app.set_input("Explain @crates/ox-tui/src/render/statusline.rs".to_owned());
    recorder.capture(app, 450);
}

fn record_agent_turn_scene(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 3: Agent turn (thinking -> read tool -> brisk streaming -> 2.2s reading pause).
    app.set_input(String::new());
    _ = app.submit_user_message(
        "Explain @crates/ox-tui/src/render/statusline.rs".to_owned(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Inspecting crates/ox-tui/src/render/statusline.rs to summarize the pill renderer."
            .to_owned(),
    ));
    recorder.capture(app, 650);

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".to_owned(),
        name: "read".to_owned(),
        arguments: json!({ "path": "crates/ox-tui/src/render/statusline.rs" }),
    });
    recorder.capture(app, 700);

    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".to_owned(),
        name: "read".to_owned(),
        content:
            "142: pub fn build_statusline(ctx: &RenderCtx<'_>, cfg: &StatusLineConfig) -> Line<'static>"
                .to_owned(),
        is_error: false,
    });
    app.apply_agent_event(AgentEvent::TextDelta(
        "## Rounded Pill Statusline\n\n".to_owned(),
    ));
    recorder.capture(app, 180);

    app.apply_agent_event(AgentEvent::TextDelta(
        "- Renders rounded pill segments via `build_statusline` using `StatusLineStyle::Pill`.\n\n"
            .to_owned(),
    ));
    recorder.capture(app, 210);

    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            ```rust
            // Build rounded pill segments for model, activity, and context
            pub fn pill_segment(label: &str, style: Style) -> Vec<Span<'static>> {
        "}
        .to_owned(),
    ));
    recorder.capture(app, 160);

    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
                vec![cap_left(), Span::styled(label.to_owned(), style), cap_right()]
            }
            ```

        "}
        .to_owned(),
    ));
    recorder.capture(app, 240);

    app.apply_agent_event(AgentEvent::TextDelta(
        indoc! {"
            | Segment | Default |
            | --- | --- |
            | Model | `◆ Claude Opus 5.5` |
        "}
        .to_owned(),
    ));
    recorder.capture(app, 190);

    app.apply_agent_event(AgentEvent::TextDelta("| Context | `◐ 14%` |\n".to_owned()));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 28_000,
        output_tokens: 340,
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
    recorder.capture(app, 2200);
}

fn record_overlays_scene(app: &mut App, recorder: &mut FrameRecorder) {
    // Scene 4: Command Palette (Ctrl+Shift+P) -> type "co" -> reading pause on /compact.
    app.open_palette();
    recorder.capture(app, 650);

    _ = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
    recorder.capture(app, 120);

    _ = app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    recorder.capture(app, 220);

    // Highlight /compact (index 1 under "co").
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    recorder.capture(app, 1200);

    // Scene 5: Close palette, open /rewind (Esc Esc) picker -> highlight turn -> reading pause.
    let now = Instant::now();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(esc, now);
    recorder.capture(app, 650);

    _ = app.handle_key_at(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), now);
    recorder.capture(app, 1100);

    // Close rewind picker -> Scene 6 (2.2s hold): Clean final hero frame before looping.
    _ = app.handle_key_at(esc, now);
    recorder.capture(app, 2200);
}

fn main() {
    let mut recorder = FrameRecorder::new(OUTPUT_DIR);
    let mut app = base_app();

    // Scene 1 (900ms): Clean initial composer with rounded pill statusline (4% context).
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 8_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    recorder.capture(&app, 900);

    record_typing_scene(&mut app, &mut recorder);
    record_agent_turn_scene(&mut app, &mut recorder);
    record_overlays_scene(&mut app, &mut recorder);

    let count = recorder.finish();
    println!("Wrote {count} SVG frames to {OUTPUT_DIR}");
}
