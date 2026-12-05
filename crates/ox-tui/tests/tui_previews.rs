//! Deterministic SVG preview snapshot generator for `ox-tui` themes and feature UIs.

#[path = "common/demo_frames.rs"]
mod demo_frames;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::json;

use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::message::ContentBlock;
use ox_tui::{
    ActiveTrigger, App, HintContext, Overlay, PendingAttachment, RenderCtx, StatusLineConfig,
    StatusLineStyle, Theme, TriggerCandidate, TuiConfig, build_statusline, render,
};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};

const THEME_COLS: u16 = 88;
const THEME_ROWS: u16 = 28;
const FEATURE_COLS: u16 = 88;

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

fn workspace_root() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("crates/ox-tui must live two levels below workspace root")
        .to_path_buf()
}

fn base_app(theme: Theme, hints_enabled: bool) -> App {
    let mut tui_config = TuiConfig::default();
    tui_config.hints.enabled = hints_enabled;
    App::new("claude-opus-5-5")
        .with_model_display_name("Claude Opus 5.5")
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code")
}

fn mocha_theme() -> Theme {
    Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve")
}

fn mocha_canvas() -> CanvasPalette {
    canvas_for_theme("catppuccin-mocha")
}

fn apply_completed_turn(app: &mut App, user_text: &str, assistant_text: &str, input_tokens: u64) {
    _ = app.submit_user_message(user_text.to_owned(), Vec::new());
    app.apply_agent_event(AgentEvent::TextDelta(assistant_text.to_owned()));
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens,
        output_tokens: 180,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    let messages = app.messages().to_vec();
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });
}

fn render_app_svg(app: &App, cols: u16, rows: u16, title: &str, canvas: CanvasPalette) -> String {
    let backend = TestBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| render(app, frame))
        .expect("TUI preview frame must render");

    let options = SvgOptions {
        title: title.to_owned(),
        canvas,
    };
    render_buffer_to_svg(terminal.backend().buffer(), &options)
}

fn assert_or_update_svg(path: &Path, svg: &str, update: bool) {
    if update {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("SVG preview directory must be creatable");
        }
        fs::write(path, svg).expect("SVG preview snapshot must be writable");
        return;
    }

    let path_display = path.display();
    let expected = fs::read_to_string(path).unwrap_or_else(|err| {
        panic!(
            "missing SVG preview snapshot at {path_display} ({err}). Run \
             `OX_UPDATE_TUI_PREVIEWS=1 cargo test -p ox-tui --test tui_previews`"
        )
    });
    assert_eq!(
        svg, expected,
        "SVG preview snapshot out of date at {path_display}. Run \
         `OX_UPDATE_TUI_PREVIEWS=1 cargo test -p ox-tui --test tui_previews`"
    );
}

fn build_theme_preview_app(theme: Theme) -> App {
    let mut app = base_app(theme, false);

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
    let messages = app.messages().to_vec();
    app.apply_agent_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages,
    });

    app.set_input("Show the semantic slots table".to_owned());
    app
}

fn build_command_palette_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Check which commands can compact or copy the transcript.",
        "Open the command palette with `Ctrl+Shift+P` or `/palette` to search commands.",
        12_400,
    );
    app.open_palette();
    for ch in ['c', 'o'] {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    render_app_svg(
        &app,
        FEATURE_COLS,
        22,
        "ox - command palette",
        mocha_canvas(),
    )
}

fn build_trigger_completion_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Where is the TUI statusline rendered?",
        "The built-in statusline lives in `crates/ox-tui/src/render/statusline.rs`.",
        9_800,
    );
    app.set_input("Compare @crates/ox-tui/src/render/".to_owned());
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 8,
        end_byte: 34,
        query: "crates/ox-tui/src/render/".to_owned(),
        candidates: vec![
            TriggerCandidate {
                label: "crates/ox-tui/src/render/ui.rs".to_owned(),
                insert_text: "@crates/ox-tui/src/render/ui.rs".to_owned(),
                description: "Root layout and overlays".to_owned(),
                source_tag: "[file]",
            },
            TriggerCandidate {
                label: "crates/ox-tui/src/render/statusline.rs".to_owned(),
                insert_text: "@crates/ox-tui/src/render/statusline.rs".to_owned(),
                description: "Built-in and external statusline".to_owned(),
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
            TriggerCandidate {
                label: "crates/ox-tui/src/render/overlay.rs".to_owned(),
                insert_text: "@crates/ox-tui/src/render/overlay.rs".to_owned(),
                description: "Palette and picker overlays".to_owned(),
                source_tag: "[file]",
            },
        ],
        selected: 1,
    }));

    render_app_svg(
        &app,
        FEATURE_COLS,
        20,
        "ox - trigger completion",
        mocha_canvas(),
    )
}

fn build_rewind_picker_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Inspect the overlay layout in crates/ox-tui/src/render/ui.rs.",
        "Reviewed `render_overlay` and the inline slot reservation above the composer.",
        8_200,
    );
    apply_completed_turn(
        &mut app,
        "Refactor the rewind picker to prefill the selected prompt.",
        "Updated `open_rewind_picker` so `Esc Esc` prefills the rewound turn in the input box.",
        14_600,
    );
    apply_completed_turn(
        &mut app,
        "Add unit tests for Esc Esc rewind selection.",
        "Added coverage in `crates/ox-tui/src/app.rs` for double-Esc rewind and prefill.",
        19_100,
    );

    let now = Instant::now();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), now);

    render_app_svg(&app, 98, 22, "ox - rewind picker", mocha_canvas())
}

fn build_permission_confirm_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    _ = app.submit_user_message(
        "Run the ox-tui snapshot suite to verify the alignment fix.".to_owned(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_bash_1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({ "command": "cargo test -p ox-tui --test tui_previews" }),
    });
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow `bash` to run `cargo test -p ox-tui --test tui_previews`?",
    ));

    render_app_svg(
        &app,
        FEATURE_COLS,
        20,
        "ox - permission confirm",
        mocha_canvas(),
    )
}

fn build_composer_chrome_svg() -> String {
    let mut app = base_app(mocha_theme(), true);
    apply_completed_turn(
        &mut app,
        "Review the updated architecture diagram and test output.",
        "Ready to inspect the attached diagram and pasted log snippet.",
        11_200,
    );

    app.push_pending_attachment(PendingAttachment {
        label: "architecture.png".to_owned(),
        block: ContentBlock::Text {
            text: String::new(),
        },
    });

    let pasted = (1..=14)
        .map(|idx| format!("line {idx:02}: ok"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste(pasted);
    for ch in " Explain the failure in the second stage.".chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

    _ = app.hint_engine_mut().evaluate(
        &HintContext {
            turn_count: 1,
            has_tool_error: false,
            has_collapsed_tools: true,
            has_long_input: false,
            now_ms: 1_000,
        },
        None,
    );

    render_app_svg(
        &app,
        FEATURE_COLS,
        18,
        "ox - composer chrome",
        mocha_canvas(),
    )
}

fn build_statusline_styles_svg() -> String {
    let theme = mocha_theme();
    let rows = [
        ("pill (default)", StatusLineStyle::Pill, 1_u16),
        ("plain", StatusLineStyle::Plain, 4_u16),
        ("powerline", StatusLineStyle::Powerline, 7_u16),
    ];

    let backend = TestBackend::new(FEATURE_COLS, 10);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| {
            let label_style = theme.chrome.muted;
            let render_ctx = RenderCtx {
                theme: &theme,
                width: FEATURE_COLS,
                expanded: true,
            };
            for (label, style, y) in rows {
                let mut app = base_app(theme.clone(), false).with_statusline(StatusLineConfig {
                    style,
                    ..StatusLineConfig::default()
                });
                _ = app.submit_user_message("inspect statusline".to_owned(), Vec::new());
                app.apply_agent_event(AgentEvent::TurnUsage(Usage {
                    input_tokens: 124_000,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(label, label_style))),
                    Rect::new(0, y, FEATURE_COLS, 1),
                );
                let line = build_statusline(&app, render_ctx, FEATURE_COLS);
                frame.render_widget(
                    Paragraph::new(line).style(theme.chrome.status_bar),
                    Rect::new(0, y + 1, FEATURE_COLS, 1),
                );
            }
        })
        .expect("statusline comparison frame must render");

    let options = SvgOptions {
        title: "ox - statusline styles".to_owned(),
        canvas: mocha_canvas(),
    };
    render_buffer_to_svg(terminal.backend().buffer(), &options)
}

#[test]
fn builtin_theme_svg_previews_are_up_to_date() {
    let update = std::env::var_os("OX_UPDATE_TUI_PREVIEWS").is_some();
    let dir = workspace_root().join("docs/assets/themes");

    for &name in Theme::builtin_names() {
        let theme = Theme::by_name(name).expect("built-in theme name must resolve");
        let app = build_theme_preview_app(theme);
        let svg = render_app_svg(
            &app,
            THEME_COLS,
            THEME_ROWS,
            &format!("ox - {name}"),
            canvas_for_theme(name),
        );
        let path = dir.join(format!("{name}.svg"));
        assert_or_update_svg(&path, &svg, update);
    }
}

#[test]
fn tui_feature_svg_previews_are_up_to_date() {
    let update = std::env::var_os("OX_UPDATE_TUI_PREVIEWS").is_some();
    let dir = workspace_root().join("docs/assets/tui");

    let scenes = [
        ("command-palette.svg", build_command_palette_svg()),
        ("trigger-completion.svg", build_trigger_completion_svg()),
        ("rewind-picker.svg", build_rewind_picker_svg()),
        ("permission-confirm.svg", build_permission_confirm_svg()),
        ("composer-chrome.svg", build_composer_chrome_svg()),
        ("statusline-styles.svg", build_statusline_styles_svg()),
    ];

    for (filename, svg) in scenes {
        let path = dir.join(filename);
        assert_or_update_svg(&path, &svg, update);
    }
}

#[test]
fn demo_webp_frames_are_up_to_date() {
    let update = std::env::var_os("OX_UPDATE_TUI_PREVIEWS").is_some();
    let path = workspace_root().join("docs/assets/demo/ox-demo.sha256");
    let expected = demo_frames::render_demo_frames().sha256();
    assert_or_update_svg(&path, &expected, update);
}
