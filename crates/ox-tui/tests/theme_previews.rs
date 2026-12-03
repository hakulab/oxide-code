//! Deterministic SVG preview snapshot generator for built-in `ox-tui` themes.

use std::fs;
use std::path::{Path, PathBuf};

use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_tui::{App, Theme, render};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

const COLS: u16 = 88;
const ROWS: u16 = 28;

fn canvas_for_theme(name: &str) -> CanvasPalette {
    match name {
        "catppuccin-mocha" => CanvasPalette {
            bg: "#1e1e2e",
            fg: "#cdd6f4",
            chrome_bg: "#181825",
            border: "#45475a",
            title_fg: "#a6adc8",
        },
        "catppuccin-latte" => CanvasPalette {
            bg: "#eff1f5",
            fg: "#4c4f69",
            chrome_bg: "#e6e9ef",
            border: "#bcc0cc",
            title_fg: "#6c6f85",
        },
        "material-dark" => CanvasPalette {
            bg: "#141218",
            fg: "#e6e0e9",
            chrome_bg: "#1d1b20",
            border: "#49454f",
            title_fg: "#cac4d0",
        },
        "ansi" => CanvasPalette {
            bg: "#1c1c1c",
            fg: "#e5e5e5",
            chrome_bg: "#161616",
            border: "#383838",
            title_fg: "#a0a0a0",
        },
        other => panic!("missing canvas palette for built-in theme `{other}`"),
    }
}

fn build_preview_app(theme: Theme) -> App {
    let mut tui_config = ox_tui::TuiConfig::default();
    tui_config.hints.enabled = false;
    let mut app = App::new("claude-opus-5-5")
        .with_model_display_name("Claude Opus 5.5")
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code");

    _ = app.submit_user_message(
        "Summarize how Theme::by_name loads built-in palettes.".to_owned(),
        Vec::new(),
    );

    app.apply_agent_event(AgentEvent::ThinkingDelta(
        "Inspecting crates/ox-tui/src/style/theme.rs to verify built-in palette loading."
            .to_owned(),
    ));

    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_1".to_owned(),
        name: "read".to_owned(),
        arguments: json!({ "path": "crates/ox-tui/src/style/theme.rs" }),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".to_owned(),
        name: "read".to_owned(),
        content: "245: pub fn by_name(name: &str) -> Option<Self> { ... }".to_owned(),
        is_error: false,
    });

    let assistant_markdown = indoc! {"
        ## Built-in Palettes

        - Embedded from `crates/ox-tui/themes/` and documented in [Themes](docs/reference/tui/themes.md).

        ```rust
        // Resolve a built-in palette by name
        pub fn load_palette(name: &str) -> Theme {
            Theme::by_name(name).unwrap_or_default()
        }
        ```

        | Theme | Mode |
        | --- | --- |
        | catppuccin-mocha | Dark |
        | catppuccin-latte | Light |
    "};
    app.apply_agent_event(AgentEvent::TextDelta(assistant_markdown.to_owned()));

    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: 18_400,
        output_tokens: 420,
        reasoning_tokens: 180,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });

    app.set_input("Show the semantic slots table".to_owned());
    app
}

fn previews_dir() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-tui must live two levels below workspace root");
    workspace_root.join("docs/assets/themes")
}

#[test]
fn builtin_theme_svg_previews_are_up_to_date() {
    let update = std::env::var_os("UPDATE_THEME_PREVIEWS").is_some();
    let dir = previews_dir();
    if update {
        fs::create_dir_all(&dir).expect("docs/assets/themes directory must be creatable");
    }

    for &name in Theme::builtin_names() {
        let theme = Theme::by_name(name).expect("built-in theme name must resolve");
        let app = build_preview_app(theme);
        let backend = TestBackend::new(COLS, ROWS);
        let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
        _ = terminal
            .draw(|frame| render(&app, frame))
            .expect("TUI preview frame must render");

        let options = SvgOptions {
            title: format!("ox - {name}"),
            canvas: canvas_for_theme(name),
        };
        let svg = render_buffer_to_svg(terminal.backend().buffer(), &options);
        let path = dir.join(format!("{name}.svg"));

        if update {
            fs::write(&path, &svg).expect("SVG preview snapshot must be writable");
        } else {
            let path_display = path.display();
            let expected = fs::read_to_string(&path).unwrap_or_else(|err| {
                panic!(
                    "missing SVG preview snapshot at {path_display} ({err}). Run \
                     `UPDATE_THEME_PREVIEWS=1 cargo test -p ox-tui --test theme_previews`"
                )
            });
            assert_eq!(
                svg, expected,
                "SVG preview snapshot out of date at {path_display}. Run \
                 `UPDATE_THEME_PREVIEWS=1 cargo test -p ox-tui --test theme_previews`"
            );
        }
    }
}
