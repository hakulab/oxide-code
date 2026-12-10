//! Shared deterministic SVG scene generator for static `ox-tui` theme and feature WebP previews.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::message::{ContentBlock, Message};
use ox_core::plugin::{
    BarItem, ColumnAlign, HeatmapDay, KpiItem, MeterSegment, MeterStatus, MeterTone, NoticeTone,
    PluginView, TableColumn, ViewBlock, ViewFilter, ViewTab,
};
use ox_core::session::{SessionStore, SessionSummary};
use ox_core::state::now_millis;
use ox_core::tools::{DisplayBlock, ToolDisplay};
use ox_tui::{
    ActiveTrigger, App, HintContext, Overlay, PendingAttachment, StatusLineConfig, Theme,
    TriggerCandidate, TuiConfigPatch, load_builtin_tui_preset, render, render_statusline,
    resolve_tui_config,
};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::cursor_backend::CursorTrackingBackend;
use crate::statusline_helper::StatuslineHelper;
use crate::{
    SHOWCASE_MODEL_GOOGLE, SHOWCASE_MODEL_OPENAI, SHOWCASE_MODEL_PRIMARY, SHOWCASE_MODEL_SECONDARY,
    showcase_model,
};

const PREVIEW_COLS: u16 = 104;
const THEME_ROWS: u16 = 28;
const CONTEXT_TOKENS_26_PCT: u64 = 52_000;

/// Rendered static preview SVGs keyed by relative asset path (for example `themes/ansi.svg`).
pub struct StaticPreviews {
    /// Sorted `(relative_svg_path, svg_content)` pairs.
    pub previews: Vec<(String, String)>,
}

impl StaticPreviews {
    /// Computes a deterministic per-file SHA-256 manifest over all static preview SVGs.
    #[must_use]
    pub fn sha256_manifest(&self) -> String {
        let mut out = String::new();
        for (rel_path, svg) in &self.previews {
            let digest = Sha256::digest(svg.as_bytes());
            for byte in digest {
                write!(out, "{byte:02x}").expect("hex formatting into String cannot fail");
            }
            writeln!(out, "  {rel_path}").expect("manifest line write cannot fail");
        }
        out
    }
}

/// Renders all deterministic static theme and feature preview SVGs in memory.
#[must_use]
pub fn render_static_previews() -> StaticPreviews {
    let mut statusline = StatuslineHelper::spawn();
    let mut previews = Vec::new();

    for &name in Theme::builtin_names() {
        let theme = Theme::by_name(name).expect("built-in theme name must resolve");
        let mut app = build_theme_preview_app(theme);
        let svg = render_app_svg(
            &mut app,
            &mut statusline,
            THEME_ROWS,
            &format!("ox - {name}"),
            canvas_for_theme(name),
        );
        previews.push((format!("themes/{name}.svg"), svg));
    }

    let feature_scenes = [
        (
            "plugins/stats-command.svg",
            build_stats_command_svg(&mut statusline),
        ),
        (
            "plugins/stats-context.svg",
            build_stats_context_svg(&mut statusline),
        ),
        (
            "plugins/statusline-styles.svg",
            build_statusline_styles_svg(&mut statusline),
        ),
        (
            "tui/command-palette.svg",
            build_command_palette_svg(&mut statusline),
        ),
        (
            "tui/composer-chrome.svg",
            build_composer_chrome_svg(&mut statusline),
        ),
        (
            "tui/permission-confirm.svg",
            build_permission_confirm_svg(&mut statusline),
        ),
        (
            "tui/resume-picker.svg",
            build_resume_picker_svg(&mut statusline),
        ),
        (
            "tui/rewind-picker.svg",
            build_rewind_picker_svg(&mut statusline),
        ),
        (
            "tui/trigger-completion.svg",
            build_trigger_completion_svg(&mut statusline),
        ),
    ];
    for (rel_path, svg) in feature_scenes {
        previews.push((rel_path.to_owned(), svg));
    }

    previews.sort_by(|a, b| a.0.cmp(&b.0));
    StaticPreviews { previews }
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
        summary: Some("crates/ox-tui/src/style/theme.rs".to_owned()),
    });
    app.apply_agent_event(AgentEvent::ToolResult {
        call_id: "call_1".to_owned(),
        name: "read".to_owned(),
        content: "245: pub fn by_name(name: &str) -> Option<Self> { ... }".to_owned(),
        is_error: false,
        display: Some(
            ToolDisplay::default()
                .with_summary("crates/ox-tui/src/style/theme.rs")
                .with_preview("42 lines")
                .with_block(DisplayBlock::Code {
                    lang: Some("rs".to_owned()),
                    title: None,
                    start_line: Some(245),
                    content: "pub fn by_name(name: &str) -> Option<Self> { ... }".to_owned(),
                    truncated: false,
                    omitted_lines: None,
                }),
        ),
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
        input_tokens: CONTEXT_TOKENS_26_PCT,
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

fn render_app_svg(
    app: &mut App,
    statusline: &mut StatuslineHelper,
    rows: u16,
    title: &str,
    canvas: CanvasPalette,
) -> String {
    statusline.populate(app, PREVIEW_COLS);
    let backend = CursorTrackingBackend::new(PREVIEW_COLS, rows);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| render(app, frame))
        .expect("TUI preview frame must render");

    let options = SvgOptions {
        title: title.to_owned(),
        canvas,
        cursor: terminal.backend().visible_cursor(),
    };
    render_buffer_to_svg(terminal.backend().buffer(), &options)
}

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

fn build_command_palette_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Check which commands can compact or copy the transcript.",
        "Open the command palette with `Ctrl+Shift+P` or `/palette` to search commands.",
        CONTEXT_TOKENS_26_PCT,
    );
    app.open_palette();
    for ch in ['c', 'o'] {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        statusline,
        22,
        "ox - command palette",
        mocha_canvas(),
    )
}

fn build_composer_chrome_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), true);
    apply_completed_turn(
        &mut app,
        "Review the updated architecture diagram and test output.",
        "Ready to inspect the attached diagram and pasted log snippet.",
        CONTEXT_TOKENS_26_PCT,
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
        &mut app,
        statusline,
        18,
        "ox - composer chrome",
        mocha_canvas(),
    )
}

fn build_permission_confirm_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    app.apply_agent_event(AgentEvent::TurnUsage(Usage {
        input_tokens: CONTEXT_TOKENS_26_PCT,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    }));
    _ = app.submit_user_message(
        "Run the ox-tui snapshot suite to verify the alignment fix.".to_owned(),
        Vec::new(),
    );
    app.apply_agent_event(AgentEvent::ToolCallStart {
        id: "call_bash_1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({ "command": "cargo test -p ox-tui --test tui_previews" }),
        summary: Some("cargo test -p ox-tui --test tui_previews".to_owned()),
    });
    app.set_elapsed_turn_secs_override(Some(2));
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow `bash` to run `cargo test -p ox-tui --test tui_previews`?",
    ));

    render_app_svg(
        &mut app,
        statusline,
        20,
        "ox - permission confirm",
        mocha_canvas(),
    )
}

fn build_resume_picker_svg(statusline: &mut StatuslineHelper) -> String {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store must open"),
    ));
    {
        let primary_id = &showcase_model(SHOWCASE_MODEL_PRIMARY).id;
        let guard = store.lock().expect("session store lock must succeed");
        guard
            .create_session(
                "s-rpc-timeout",
                "Fix plugin RPC timeout handling",
                primary_id,
                "oxide-code",
            )
            .expect("create active session");
        guard
            .create_session(
                "s-overlay-polish",
                "Unify overlay search and confirm UI",
                primary_id,
                "oxide-code",
            )
            .expect("create selected session");
        for msg in [
            Message::user(
                "Unify the search bar across Select and Palette overlays and render Confirm messages as Markdown.",
            ),
            Message::assistant(
                "Extracted `search_bar_lines` in `crates/ox-tui/src/render/ui/overlay.rs` and wired `render_markdown_with_base_style` into `Confirm` overlays so inline code renders without literal backticks.",
            ),
            Message::user("Did you also widen the horizontal padding inside overlays?"),
            Message::assistant(
                "Yes, widened `OVERLAY_HORIZONTAL_PADDING` from 1 to 2 cells and updated the overlay snapshot tests in `crates/ox-tui/src/render/ui/tests/overlays.rs`.",
            ),
        ] {
            guard
                .append_message("s-overlay-polish", &msg)
                .expect("append preview message");
        }
    }

    // Offset timestamps into the middle of each relative-age bucket so `format_relative_age`
    // stays deterministic across test execution delays.
    let summaries = preview_resume_summaries(now_millis());

    let mut app = base_app(mocha_theme(), false)
        .with_session_id("s-rpc-timeout")
        .with_session_store(store);
    app.open_resume_picker(summaries);
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        statusline,
        24,
        "ox - resume picker",
        mocha_canvas(),
    )
}

fn preview_resume_summaries(now: i64) -> Vec<SessionSummary> {
    let primary_id = &showcase_model(SHOWCASE_MODEL_PRIMARY).id;
    let secondary_id = &showcase_model(SHOWCASE_MODEL_SECONDARY).id;
    vec![
        SessionSummary {
            id: "s-rpc-timeout".to_owned(),
            title: "Fix plugin RPC timeout handling".to_owned(),
            model: primary_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 30 * 60_000,
            updated_at: now - 12 * 60_000 - 30_000,
            message_count: 8,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-overlay-polish".to_owned(),
            title: "Unify overlay search and confirm UI".to_owned(),
            model: primary_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 4 * 3_600_000,
            updated_at: now - 2 * 3_600_000 - 1_800_000,
            message_count: 14,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-thinking-collapse".to_owned(),
            title: "Collapse multi-line thinking blocks".to_owned(),
            model: secondary_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: Some("s-overlay-polish".to_owned()),
            created_at: now - 2 * 86_400_000,
            updated_at: now - 86_400_000 - 43_200_000,
            message_count: 6,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-narrow-hints".to_owned(),
            title: "Fit statusline and hints at narrow width".to_owned(),
            model: primary_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 4 * 86_400_000,
            updated_at: now - 3 * 86_400_000 - 43_200_000,
            message_count: 11,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-devkit-flake".to_owned(),
            title: "Update Nix flake inputs".to_owned(),
            model: secondary_id.clone(),
            working_dir: "/repo/devkit".to_owned(),
            parent_session_id: None,
            created_at: now - 6 * 86_400_000,
            updated_at: now - 5 * 86_400_000 - 43_200_000,
            message_count: 4,
            compaction_count: 0,
        },
    ]
}

fn build_rewind_picker_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Inspect the overlay layout in crates/ox-tui/src/render/ui.rs.",
        "Reviewed `render_overlay` and the inline slot reservation above the composer.",
        32_000,
    );
    apply_completed_turn(
        &mut app,
        "Refactor the rewind picker to prefill the selected prompt.",
        "Updated `open_rewind_picker` so `Esc Esc` prefills the rewound turn in the input box.",
        44_000,
    );
    apply_completed_turn(
        &mut app,
        "Add unit tests for Esc Esc rewind selection.",
        "Added coverage in `crates/ox-tui/src/app.rs` for double-Esc rewind and prefill.",
        CONTEXT_TOKENS_26_PCT,
    );

    let now = Instant::now();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), now);

    render_app_svg(
        &mut app,
        statusline,
        22,
        "ox - rewind picker",
        mocha_canvas(),
    )
}

fn build_stats_command_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    app.open_plugin_view("stats".to_owned(), "stats".to_owned(), preview_stats_view());

    render_app_svg(&mut app, statusline, 25, "ox - /stats", mocha_canvas())
}

fn build_stats_context_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    app.open_plugin_view("stats".to_owned(), "stats".to_owned(), preview_stats_view());
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        statusline,
        28,
        "ox - /stats (context)",
        mocha_canvas(),
    )
}

fn preview_stats_view() -> PluginView {
    PluginView {
        title: "Stats".to_owned(),
        filters: vec![
            ViewFilter {
                id: "7d".to_owned(),
                label: "7d".to_owned(),
                args: "7d".to_owned(),
            },
            ViewFilter {
                id: "30d".to_owned(),
                label: "30d".to_owned(),
                args: "30d".to_owned(),
            },
            ViewFilter {
                id: "all".to_owned(),
                label: "All".to_owned(),
                args: "all".to_owned(),
            },
        ],
        active_filter: Some("30d".to_owned()),
        tabs: vec![
            preview_stats_overview_tab(),
            ViewTab {
                id: "models".to_owned(),
                label: "Models".to_owned(),
                scope_label: Some("Last 30 days".to_owned()),
                filterable: true,
                blocks: Vec::new(),
            },
            ViewTab {
                id: "tools".to_owned(),
                label: "Tools".to_owned(),
                scope_label: Some("Last 30 days".to_owned()),
                filterable: true,
                blocks: Vec::new(),
            },
            preview_stats_context_tab(),
        ],
    }
}

fn preview_stats_overview_tab() -> ViewTab {
    let heatmap_days = preview_stats_heatmap_days();
    let active_days = heatmap_days.iter().filter(|day| day.value > 0).count();

    ViewTab {
        id: "overview".to_owned(),
        label: "Overview".to_owned(),
        scope_label: Some("Last 30 days".to_owned()),
        filterable: true,
        blocks: vec![
            ViewBlock::KpiStrip {
                items: vec![
                    KpiItem {
                        label: "Sessions".to_owned(),
                        value: "42".to_owned(),
                        detail: Some("318 turns".to_owned()),
                    },
                    KpiItem {
                        label: "Total Tokens".to_owned(),
                        value: "4.82M".to_owned(),
                        detail: Some("3.94M in · 214.6K out".to_owned()),
                    },
                    KpiItem {
                        label: "Cache Hit Rate".to_owned(),
                        value: "74.2%".to_owned(),
                        detail: Some("2.92M read".to_owned()),
                    },
                    KpiItem {
                        label: "Output TPS".to_owned(),
                        value: "86.4 tok/s".to_owned(),
                        detail: Some("avg 3.2s · TTFT 420ms".to_owned()),
                    },
                ],
            },
            ViewBlock::Heatmap {
                title: "Activity (last 24 weeks)".to_owned(),
                subtitle: Some(format!("{active_days} active days")),
                days: heatmap_days,
                metric_label: "tokens".to_owned(),
            },
            ViewBlock::Table {
                title: Some("Highlights".to_owned()),
                columns: vec![
                    TableColumn {
                        header: "Metric".to_owned(),
                        align: ColumnAlign::Left,
                        priority: 0,
                    },
                    TableColumn {
                        header: "Value".to_owned(),
                        align: ColumnAlign::Right,
                        priority: 0,
                    },
                ],
                rows: vec![
                    vec!["Current streak".to_owned(), "12 days".to_owned()],
                    vec!["Longest streak".to_owned(), "19 days".to_owned()],
                    vec![
                        "Peak day".to_owned(),
                        "2026-11-18 (412.5K tokens)".to_owned(),
                    ],
                    vec![
                        "Favorite model".to_owned(),
                        format!("{} (58.4%)", showcase_model(SHOWCASE_MODEL_PRIMARY).id),
                    ],
                    vec![
                        "Avg turn latency".to_owned(),
                        "3.2s (TTFT 420ms)".to_owned(),
                    ],
                ],
                footer: None,
            },
            preview_stats_top_models(),
        ],
    }
}

fn preview_stats_top_models() -> ViewBlock {
    ViewBlock::BarList {
        title: "Top Models".to_owned(),
        items: vec![
            BarItem {
                label: showcase_model(SHOWCASE_MODEL_PRIMARY).id.clone(),
                value_label: "2.81M".to_owned(),
                share: 0.584,
                detail: Some("58.4% · 174 turns".to_owned()),
            },
            BarItem {
                label: showcase_model(SHOWCASE_MODEL_SECONDARY).id.clone(),
                value_label: "1.34M".to_owned(),
                share: 0.278,
                detail: Some("27.8% · 96 turns".to_owned()),
            },
            BarItem {
                label: showcase_model(SHOWCASE_MODEL_OPENAI).id.clone(),
                value_label: "486.2K".to_owned(),
                share: 0.101,
                detail: Some("10.1% · 34 turns".to_owned()),
            },
            BarItem {
                label: showcase_model(SHOWCASE_MODEL_GOOGLE).id.clone(),
                value_label: "178.4K".to_owned(),
                share: 0.037,
                detail: Some("3.7% · 14 turns".to_owned()),
            },
        ],
    }
}

fn preview_stats_context_tab() -> ViewTab {
    ViewTab {
        id: "context".to_owned(),
        label: "Context".to_owned(),
        scope_label: Some("Current session".to_owned()),
        filterable: false,
        blocks: vec![
            preview_stats_context_meter(),
            preview_stats_context_table(),
            ViewBlock::Notice {
                tone: NoticeTone::Tip,
                text: "Context usage is healthy. Use /compact [focus] anytime to trim older history or /clear to start fresh.".to_owned(),
            },
        ],
    }
}

fn preview_stats_context_meter() -> ViewBlock {
    let primary_id = &showcase_model(SHOWCASE_MODEL_PRIMARY).id;
    ViewBlock::Meter {
        title: "Context Window".to_owned(),
        subtitle: Some(format!("{primary_id} (anthropic) · 36.2% of 1.00M")),
        total: 1_000_000,
        used: 362_000,
        unit: "tokens".to_owned(),
        threshold_pct: Some(80.0),
        status: MeterStatus::Healthy,
        segments: vec![
            MeterSegment {
                label: "System prompt".to_owned(),
                value: 18_400,
                detail: None,
                tone: MeterTone::Primary,
            },
            MeterSegment {
                label: "Tool definitions".to_owned(),
                value: 24_600,
                detail: Some("14 tools (3 deferred loaded)".to_owned()),
                tone: MeterTone::Accent,
            },
            MeterSegment {
                label: "Conversation messages".to_owned(),
                value: 148_200,
                detail: Some("12 user · 18 assistant".to_owned()),
                tone: MeterTone::Success,
            },
            MeterSegment {
                label: "Tool outputs".to_owned(),
                value: 134_800,
                detail: Some("29 results · largest: read (31.4K)".to_owned()),
                tone: MeterTone::Warning,
            },
            MeterSegment {
                label: "Reasoning / thinking".to_owned(),
                value: 36_000,
                detail: None,
                tone: MeterTone::Error,
            },
            MeterSegment {
                label: "Free space".to_owned(),
                value: 638_000,
                detail: None,
                tone: MeterTone::Muted,
            },
        ],
    }
}

fn preview_stats_context_table() -> ViewBlock {
    ViewBlock::Table {
        title: Some("Context Breakdown".to_owned()),
        columns: vec![
            TableColumn {
                header: "Category".to_owned(),
                align: ColumnAlign::Left,
                priority: 0,
            },
            TableColumn {
                header: "Tokens".to_owned(),
                align: ColumnAlign::Right,
                priority: 0,
            },
            TableColumn {
                header: "Share".to_owned(),
                align: ColumnAlign::Right,
                priority: 1,
            },
            TableColumn {
                header: "Details".to_owned(),
                align: ColumnAlign::Left,
                priority: 2,
            },
        ],
        rows: vec![
            vec![
                "System prompt".to_owned(),
                "18.4K".to_owned(),
                "1.8%".to_owned(),
                "Active system prompt".to_owned(),
            ],
            vec![
                "Tool definitions".to_owned(),
                "24.6K".to_owned(),
                "2.5%".to_owned(),
                "14 tools (3 deferred loaded)".to_owned(),
            ],
            vec![
                "Conversation messages".to_owned(),
                "148.2K".to_owned(),
                "14.8%".to_owned(),
                "12 user · 18 assistant".to_owned(),
            ],
            vec![
                "Tool outputs".to_owned(),
                "134.8K".to_owned(),
                "13.5%".to_owned(),
                "29 results · largest: read (31.4K)".to_owned(),
            ],
            vec![
                "Reasoning / thinking".to_owned(),
                "36.0K".to_owned(),
                "3.6%".to_owned(),
                "Reasoning blocks".to_owned(),
            ],
            vec![
                "Free space".to_owned(),
                "638.0K".to_owned(),
                "63.8%".to_owned(),
                "Remaining context window".to_owned(),
            ],
        ],
        footer: Some(vec![
            "Total Used".to_owned(),
            "362.0K".to_owned(),
            "36.2%".to_owned(),
            "of 1.00M window".to_owned(),
        ]),
    }
}

/// Generates 24 complete Mon-Sun weeks (2026-06-22 through 2026-12-06) with realistic weekday-heavy
/// coding intensity and a 12-day active streak at the end.
fn preview_stats_heatmap_days() -> Vec<HeatmapDay> {
    const MONTH_DAYS: [(u32, u32); 7] = [
        (6, 30),
        (7, 31),
        (8, 31),
        (9, 30),
        (10, 31),
        (11, 30),
        (12, 31),
    ];

    let mut days = Vec::with_capacity(168);
    let mut month_idx = 0usize;
    let mut dom = 22u32;

    for offset in 0..168usize {
        let (month, max_dom) = MONTH_DAYS[month_idx];
        let dow = offset % 7;
        let week = offset / 7;
        let is_weekend = dow >= 5;
        let is_recent_streak = offset >= 156;
        let level = if is_recent_streak {
            match (offset * 5 + dow) % 4 {
                0 => 2,
                1 => 3,
                2 => 4,
                _ => 1,
            }
        } else if is_weekend {
            match (week * 3 + dow) % 7 {
                0 | 1 => 2,
                2 | 3 => 1,
                _ => 0,
            }
        } else {
            match (week * 5 + dow * 3 + (week / 4)) % 11 {
                0 | 1 => 0,
                2 | 3 => 1,
                4..=6 => 2,
                7..=9 => 3,
                _ => 4,
            }
        };
        let value = match level {
            0 => 0,
            1 => 42_000,
            2 => 118_000,
            3 => 246_000,
            _ => 384_000,
        };
        days.push(HeatmapDay {
            date: format!("2026-{month:02}-{dom:02}"),
            value,
            level,
        });

        dom += 1;
        if dom > max_dom {
            dom = 1;
            month_idx += 1;
        }
    }
    days
}

fn build_statusline_styles_svg(statusline: &mut StatuslineHelper) -> String {
    let theme = mocha_theme();
    let rows = [
        ("pill (default)", "pill", 1_u16),
        ("plain", "plain", 4_u16),
        ("powerline", "powerline", 7_u16),
    ];

    let backend = CursorTrackingBackend::new(PREVIEW_COLS, 10);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| {
            let label_style = theme.chrome.muted;
            for (label, style, y) in rows {
                let mut cfg = StatusLineConfig::default();
                cfg.options.insert("style".to_owned(), json!(style));
                let mut app = base_app(theme.clone(), false).with_statusline(cfg);
                app.set_expanded(true);
                _ = app.submit_user_message("inspect statusline".to_owned(), Vec::new());
                app.apply_agent_event(AgentEvent::TurnUsage(Usage {
                    input_tokens: 124_000,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
                statusline.populate(&mut app, PREVIEW_COLS);
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(label, label_style))),
                    Rect::new(0, y, PREVIEW_COLS, 1),
                );
                render_statusline(&app, frame, Rect::new(0, y + 1, PREVIEW_COLS, 1));
            }
        })
        .expect("statusline comparison frame must render");

    let options = SvgOptions {
        title: "ox - statusline styles".to_owned(),
        canvas: mocha_canvas(),
        cursor: terminal.backend().visible_cursor(),
    };
    render_buffer_to_svg(terminal.backend().buffer(), &options)
}

fn build_trigger_completion_svg(statusline: &mut StatuslineHelper) -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Where is the TUI statusline rendered?",
        "The built-in statusline lives in `crates/ox-tui/src/render/statusline.rs`.",
        CONTEXT_TOKENS_26_PCT,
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
        &mut app,
        statusline,
        20,
        "ox - trigger completion",
        mocha_canvas(),
    )
}

fn base_app(theme: Theme, hints_enabled: bool) -> App {
    let nerd = load_builtin_tui_preset("nerd").expect("nerd TUI preset must load");
    let mut tui_config = resolve_tui_config(None, Some(&nerd), &TuiConfigPatch::default());
    tui_config.hints.enabled = hints_enabled;
    let primary = showcase_model(SHOWCASE_MODEL_PRIMARY);
    App::new(&primary.id)
        .with_model_display_name(primary.display_name())
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code")
}

fn mocha_theme() -> Theme {
    Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve")
}

pub(crate) fn mocha_canvas() -> CanvasPalette {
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
