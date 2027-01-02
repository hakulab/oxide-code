//! Shared deterministic SVG scene generator for static `ox-tui` theme and feature WebP previews.

use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason, SessionMode};
use ox_core::client::{ReasoningEffort, StopReason, Usage};
use ox_core::message::Message;
use ox_core::session::{SessionRecord, SessionStore, SessionSummary};
use ox_daemon::DaemonSessionInfo;
use ox_plugin_stats::{
    DailyActivity, ModelUsageSummary, RenderContext, SessionContextSnapshot, StatsRange,
    StatsReport, UsageSummary, build_stats_view,
};
use ox_plugin_statusline::git::GitInfo;
use ox_protocol::display::{DisplayBlock, ToolDisplay};
use ox_tui::preview_support::{
    ActiveTrigger, CachedPluginView, CommandId, DaemonCommandSpec, DiffFile, DiffFileStatus,
    DiffScope, DiffSnapshot, HintContext, Overlay, PluginCommandTarget, TriggerCandidate, render,
    render_statusline,
};
use ox_tui::{App, StatusLineConfig, Theme, load_builtin_tui_preset, resolve_tui_config};
use ox_tui_svg::{CanvasPalette, InputOverlay, SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::cursor_backend::CursorTrackingBackend;
use crate::statusline_helper::{populate_statusline, populate_statusline_with_git};
use crate::{
    SHOWCASE_MODEL_ANTHROPIC, SHOWCASE_MODEL_GOOGLE, SHOWCASE_MODEL_OPENAI, showcase_model,
};

pub(crate) const PREVIEW_COLS: u16 = 104;
const THEME_ROWS: u16 = 28;
pub(crate) const CONTEXT_TOKENS_26_PCT: u64 = 52_000;
pub(crate) const PREVIEW_RESUME_NOW_MS: i64 = 1_760_000_000_000;

pub struct StaticPreviews {
    /// Sorted `(relative_svg_path, svg_content)` pairs.
    pub previews: Vec<(String, String)>,
}

impl StaticPreviews {
    #[must_use]
    pub fn sha256_manifest(&self) -> String {
        let mut out = String::new();
        for (rel_path, svg) in &self.previews {
            let hex = sha256_hex(&Sha256::digest(svg.as_bytes()));
            writeln!(out, "{hex}  {rel_path}").expect("manifest line write cannot fail");
        }
        out
    }
}

pub(crate) fn sha256_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(hex, "{byte:02x}").expect("hex formatting into String cannot fail");
    }
    hex
}

type FeatureSceneBuilder = (&'static str, fn() -> String);

const FEATURE_SCENES: &[FeatureSceneBuilder] = &[
    ("plugins/stats-command", build_stats_command_svg),
    ("plugins/stats-context", build_stats_context_svg),
    ("plugins/statusline-styles", build_statusline_styles_svg),
    ("tui/command-palette", build_command_palette_svg),
    ("tui/composer-chrome", build_composer_chrome_svg),
    ("tui/diff-pane", build_diff_pane_svg),
    ("tui/mode-picker", build_mode_picker_svg),
    ("tui/permission-confirm", build_permission_confirm_svg),
    ("tui/recap-card", build_recap_card_svg),
    ("tui/resume-picker", build_resume_picker_svg),
    ("tui/rewind-picker", build_rewind_picker_svg),
    ("tui/side-chat", build_side_chat_svg),
    ("tui/trigger-completion", build_trigger_completion_svg),
    ("tui/welcome", build_welcome_svg),
];

#[must_use]
pub fn static_preview_stems() -> Vec<String> {
    let mut stems: Vec<String> = Theme::builtin_names()
        .iter()
        .map(|name| format!("themes/{name}"))
        .chain(FEATURE_SCENES.iter().map(|(stem, _)| (*stem).to_owned()))
        .collect();
    stems.sort();
    stems
}

#[must_use]
pub fn render_static_preview(rel_stem: &str) -> Option<(String, String)> {
    if let Some(theme_name) = rel_stem.strip_prefix("themes/") {
        let &canonical = Theme::builtin_names()
            .iter()
            .find(|&&name| name == theme_name)?;
        return Some(render_theme_preview(canonical));
    }

    let (_, builder) = FEATURE_SCENES.iter().find(|(stem, _)| *stem == rel_stem)?;
    Some((format!("{rel_stem}.svg"), builder()))
}

#[must_use]
pub fn render_static_previews() -> StaticPreviews {
    let mut previews = Vec::new();

    for &name in Theme::builtin_names() {
        previews.push(render_theme_preview(name));
    }

    for &(rel_stem, builder) in FEATURE_SCENES {
        previews.push((format!("{rel_stem}.svg"), builder()));
    }

    previews.sort_by(|a, b| a.0.cmp(&b.0));
    StaticPreviews { previews }
}

fn render_theme_preview(name: &str) -> (String, String) {
    let theme = Theme::by_name(name).expect("built-in theme name must resolve");
    let mut app = build_theme_preview_app(theme);
    let svg = render_app_svg(
        &mut app,
        PREVIEW_COLS,
        THEME_ROWS,
        &format!("ox - {name}"),
        canvas_for_theme(name),
    );
    (format!("themes/{name}.svg"), svg)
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
        display: serde_json::to_value(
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
        )
        .ok(),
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

pub(crate) fn render_app_svg(
    app: &mut App,
    cols: u16,
    rows: u16,
    title: &str,
    canvas: CanvasPalette,
) -> String {
    render_app_frame(app, cols, rows, title, canvas, None).0
}

pub(crate) fn render_app_frame(
    app: &mut App,
    cols: u16,
    rows: u16,
    title: &str,
    canvas: CanvasPalette,
    overlay: Option<&InputOverlay>,
) -> (String, Buffer) {
    populate_statusline(app, cols);
    let backend = CursorTrackingBackend::new(cols, rows);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| render(app, frame))
        .expect("TUI preview frame must render");

    let options = SvgOptions {
        title: title.to_owned(),
        canvas,
        cursor: terminal.backend().visible_cursor(),
        overlay: overlay.cloned(),
    };
    let buffer = terminal.backend().buffer().clone();
    let svg = render_buffer_to_svg(&buffer, &options);
    (svg, buffer)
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

fn build_stats_command_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    open_preview_stats(&mut app, (PREVIEW_COLS, 25));

    render_app_svg(&mut app, PREVIEW_COLS, 25, "ox - /stats", mocha_canvas())
}

fn build_stats_context_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    open_preview_stats(&mut app, (PREVIEW_COLS, 22));
    _ = app.handle_key(KeyEvent::new(KeyCode::Char('7'), KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        22,
        "ox - /stats (context)",
        mocha_canvas(),
    )
}

pub(crate) fn open_preview_stats(app: &mut App, viewport: (u16, u16)) {
    let view = preview_stats_view(app, viewport);
    app.open_plugin_view(
        "stats".to_owned(),
        "stats".to_owned(),
        view,
        "30d".to_owned(),
        viewport,
    );
}

fn preview_stats_view(app: &App, viewport: (u16, u16)) -> CachedPluginView {
    let report = preview_stats_report();
    let snapshot = preview_stats_context_snapshot(app);
    let cmd_ctx = app.plugin_command_context(Some(viewport));
    let render_ctx = RenderContext::from_value(cmd_ctx.render.as_ref());
    let stats_view = build_stats_view(
        StatsRange::Month,
        &report,
        Some(&snapshot),
        &render_ctx,
        None,
    );
    let raw = serde_json::to_value(stats_view).expect("serialize preview stats view");
    CachedPluginView::from_value(raw).expect("parse preview stats view")
}

fn preview_stats_report() -> StatsReport {
    let anthropic = showcase_model(SHOWCASE_MODEL_ANTHROPIC).id.clone();
    let openai = showcase_model(SHOWCASE_MODEL_OPENAI).id.clone();
    let google = showcase_model(SHOWCASE_MODEL_GOOGLE).id.clone();

    StatsReport {
        usage: UsageSummary {
            sessions: 128,
            turns: 1_840,
            error_turns: 0,
            input_tokens: 9_400_000,
            output_tokens: 1_230_000,
            cache_read_tokens: 153_400_000,
            cache_write_tokens: 7_470_000,
            cache_hit_pct: Some(90.1),
            avg_duration_ms: Some(3_200.0),
            avg_ttft_ms: Some(420.0),
            output_tps: Some(104.2),
            cost_micros: Some(241_500_000),
            priced_turns: 1_840,
            active_duration_ms: 5_888_000,
            by_model: vec![
                ModelUsageSummary {
                    model: google.clone(),
                    turns: 980,
                    error_turns: 0,
                    share_pct: 53.9,
                    input_tokens: 4_850_000,
                    output_tokens: 610_000,
                    cache_read_tokens: 82_400_000,
                    cache_write_tokens: 4_640_000,
                    cache_hit_pct: Some(89.7),
                    output_tps: Some(118.5),
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: Some(148_250_000),
                    priced_turns: 980,
                },
                ModelUsageSummary {
                    model: anthropic,
                    turns: 520,
                    error_turns: 0,
                    share_pct: 29.9,
                    input_tokens: 2_900_000,
                    output_tokens: 380_000,
                    cache_read_tokens: 46_200_000,
                    cache_write_tokens: 1_720_000,
                    cache_hit_pct: Some(90.9),
                    output_tps: Some(84.6),
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: Some(64_800_000),
                    priced_turns: 520,
                },
                ModelUsageSummary {
                    model: openai,
                    turns: 340,
                    error_turns: 0,
                    share_pct: 16.2,
                    input_tokens: 1_650_000,
                    output_tokens: 240_000,
                    cache_read_tokens: 24_800_000,
                    cache_write_tokens: 1_110_000,
                    cache_hit_pct: Some(90.0),
                    output_tps: Some(92.4),
                    avg_duration_ms: None,
                    avg_ttft_ms: None,
                    cost_micros: Some(28_450_000),
                    priced_turns: 340,
                },
            ],
        },
        tools: Vec::new(),
        heatmap: preview_stats_heatmap_days(),
        daily_trends: Vec::new(),
        current_streak_days: 12,
        longest_streak_days: 19,
        peak_day: Some(("2026-11-18".to_owned(), 14_820_000)),
        favorite_model: Some((google, 53.9)),
        ..StatsReport::default()
    }
}

fn preview_stats_context_snapshot(app: &App) -> SessionContextSnapshot {
    let model = showcase_model(app.model());
    SessionContextSnapshot {
        model: model.id.clone(),
        model_display_name: Some(model.display_name().to_owned()),
        provider: Some(model.wire.as_str().to_owned()),
        session_id: Some("session-preview".to_owned()),
        context_window: Some(1_000_000),
        latest_context_tokens: 362_000,
        auto_compact_threshold_pct: Some(80),
        compaction_threshold_tokens: Some(400_000),
        system_tokens: 18_400,
        tool_schema_tokens: 24_600,
        compaction_summary_tokens: 0,
        user_tokens: 58_200,
        assistant_tokens: 90_000,
        tool_output_tokens: 134_800,
        reasoning_tokens: 36_000,
        attachment_tokens: 0,
        user_turns: 12,
        assistant_messages: 18,
        tool_count: 14,
        deferred_tools_loaded: 3,
        tool_result_count: 29,
        largest_tool_output: Some(("read".to_owned(), 31_400)),
        ..SessionContextSnapshot::default()
    }
}

fn preview_stats_heatmap_days() -> Vec<DailyActivity> {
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
        days.push(DailyActivity {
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

fn build_statusline_styles_svg() -> String {
    let theme = mocha_theme();
    let git = GitInfo {
        branch: "main".to_owned(),
        ahead: 2,
        staged: 1,
        modified: 1,
        ..GitInfo::default()
    };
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
                populate_statusline_with_git(&mut app, PREVIEW_COLS, Some(&git));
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
        overlay: None,
    };
    render_buffer_to_svg(terminal.backend().buffer(), &options)
}

fn build_command_palette_svg() -> String {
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
        PREVIEW_COLS,
        22,
        "ox - command palette",
        mocha_canvas(),
    )
}

fn build_composer_chrome_svg() -> String {
    let mut app = base_app(mocha_theme(), true);
    apply_completed_turn(
        &mut app,
        "Review the updated architecture diagram and test output.",
        "Ready to inspect the attached diagram and pasted log snippet.",
        CONTEXT_TOKENS_26_PCT,
    );

    for ch in "Compare ".chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.attach_bytes(
        b"png-stub",
        "image/png",
        Some("architecture.png".to_owned()),
    );
    for ch in " with ".chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

    let pasted = (1..=14)
        .map(|idx| format!("line {idx:02}: ok"))
        .collect::<Vec<_>>()
        .join("\n");
    app.handle_paste(pasted);
    for ch in " and explain the failure in the second stage.".chars() {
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
        PREVIEW_COLS,
        18,
        "ox - composer chrome",
        mocha_canvas(),
    )
}

fn build_diff_pane_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    let diff_key = app
        .keymap()
        .compact_label(CommandId::ToggleDiffPane)
        .unwrap_or_else(|| "Ctrl+X Ctrl+D".to_owned());
    let assistant_reply = format!(
        "Wrapped `transport.request(req)` with `timeout(self.timeout, ...)` and added `timeout_returns_error` in `src/plugin/tests.rs`. Press `/diff` or `{diff_key}` to inspect changes."
    );
    apply_completed_turn(
        &mut app,
        "Tighten the timeout error path in src/plugin.rs and add a unit test.",
        &assistant_reply,
        CONTEXT_TOKENS_26_PCT,
    );

    _ = app.open_diff_pane(true);
    let files = vec![
        DiffFile {
            path: "src/plugin.rs".to_owned(),
            status: DiffFileStatus::Modified,
            additions: 4,
            deletions: 1,
            patch: indoc! {"
                @@ -82,4 +82,7 @@
                 async fn send(&self, r: Req)
                -  let res = tx.send(r)?;
                +  let res = timeout(
                +    self.timeout,
                +    tx.send(r),
                +  ).await??;
                   Ok(res.into_result()?)
            "}
            .to_owned(),
        },
        DiffFile {
            path: "src/plugin/tests.rs".to_owned(),
            status: DiffFileStatus::Modified,
            additions: 14,
            deletions: 0,
            patch: indoc! {"
                @@ -210,2 +210,16 @@
                +#[tokio::test]
                +async fn timeout_returns_err() {
                +    let err = slow().await;
                +    assert!(err.is_timeout());
                +}
            "}
            .to_owned(),
        },
        DiffFile {
            path: "docs/tui.md".to_owned(),
            status: DiffFileStatus::Modified,
            additions: 3,
            deletions: 2,
            patch: indoc! {"
                @@ -48,2 +48,3 @@
                 | `diff_pane` | `boolean` |
            "}
            .to_owned(),
        },
    ];
    app.set_diff_snapshot(DiffSnapshot::from_files(
        "fix/timeout".to_owned(),
        Some("main".to_owned()),
        DiffScope::WorkingTree,
        files,
        false,
    ));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        19,
        "ox - /diff pane",
        mocha_canvas(),
    )
}

fn build_mode_picker_svg() -> String {
    let mut app = base_app(mocha_theme(), false).with_permission_classifier(true);
    app.set_session_mode(SessionMode::Auto);
    apply_completed_turn(
        &mut app,
        "Switch to Plan mode before drafting the migration.",
        "Run `/mode` (or `Shift+Tab`) to switch session approval modes.",
        CONTEXT_TOKENS_26_PCT,
    );
    app.open_mode_picker();
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        20,
        "ox - /mode picker",
        mocha_canvas(),
    )
}

fn build_permission_confirm_svg() -> String {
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
        arguments: json!({ "command": "cargo test -p ox-tui-previews --test tui_previews" }),
        summary: Some("cargo test -p ox-tui-previews --test tui_previews".to_owned()),
    });
    app.set_elapsed_turn_secs_override(Some(2));
    app.open_overlay(Overlay::permission(
        "Permission Required",
        indoc! {r#"
            Allow tool `bash` to run?

            `{"command":"cargo test -p ox-tui-previews --test tui_previews"}`"#
        },
        true,
        Some("bash: cargo test".into()),
    ));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        20,
        "ox - permission confirm",
        mocha_canvas(),
    )
}

fn build_recap_card_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Add timeout guards to plugin RPC calls and cover the retry path with unit tests.",
        "Wrapped `transport.request` with `tokio::time::timeout` and added `PluginError::Timeout`.",
        CONTEXT_TOKENS_26_PCT,
    );
    app.push_recap_card(indoc! {"
        - **Goal**: Guard plugin RPC calls against hung child processes and test retry behavior.
        - **Progress**: Wrapped `transport.request` with `tokio::time::timeout` in `src/rpc.rs`.
        - **Decisions**: Surface timed-out calls as `PluginError::Timeout` so retries stay explicit.
        - **Next**: Add `timeout_retries_once` in `src/rpc/tests.rs` and run `cargo test -p ox-plugin`."
    });

    render_app_svg(&mut app, PREVIEW_COLS, 15, "ox - /recap", mocha_canvas())
}

fn build_resume_picker_svg() -> String {
    let store = Arc::new(Mutex::new(
        SessionStore::open_in_memory().expect("in-memory session store must open"),
    ));
    {
        let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
        let guard = store.lock().expect("session store lock must succeed");
        guard
            .create_session(
                "s-rpc-timeout",
                "Fix plugin RPC timeout handling",
                google_id,
                "oxide-code",
            )
            .expect("create active session");
        guard
            .create_session(
                "s-overlay-polish",
                "Unify overlay search and confirm UI",
                google_id,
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

    // Pin wall-clock time so seeded timestamps and `format_relative_age` stay deterministic.
    let summaries = preview_resume_summaries(PREVIEW_RESUME_NOW_MS);

    let mut app = base_app(mocha_theme(), false)
        .with_session_id("s-rpc-timeout")
        .with_session_store(store);
    app.set_wall_clock_ms_override(Some(PREVIEW_RESUME_NOW_MS));
    app.open_resume_picker(summaries);
    let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
    let anthropic_id = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    app.merge_daemon_sessions(vec![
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
            session_id: "s-narrow-hints".to_owned(),
            cwd: "oxide-code".to_owned(),
            title: Some("Fit statusline and hints at narrow width".to_owned()),
            model: anthropic_id.clone(),
            mode: "manual".to_owned(),
            state: "idle".to_owned(),
            attached_clients: 0,
            latest_seq: 11,
            created_at: None,
            updated_at: None,
        },
    ]);
    _ = app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        24,
        "ox - resume picker",
        mocha_canvas(),
    )
}

fn preview_resume_summaries(now: i64) -> Vec<SessionSummary> {
    let anthropic_id = &showcase_model(SHOWCASE_MODEL_ANTHROPIC).id;
    let openai_id = &showcase_model(SHOWCASE_MODEL_OPENAI).id;
    let google_id = &showcase_model(SHOWCASE_MODEL_GOOGLE).id;
    vec![
        SessionSummary {
            id: "s-rpc-timeout".to_owned(),
            title: "Fix plugin RPC timeout handling".to_owned(),
            model: google_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 30 * 60_000,
            updated_at: now - 12 * 60_000 - 30_000,
            archived_at: None,
            message_count: 8,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-overlay-polish".to_owned(),
            title: "Unify overlay search and confirm UI".to_owned(),
            model: google_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 4 * 3_600_000,
            updated_at: now - 2 * 3_600_000 - 1_800_000,
            archived_at: None,
            message_count: 14,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-thinking-collapse".to_owned(),
            title: "Collapse multi-line thinking blocks".to_owned(),
            model: openai_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: Some("s-overlay-polish".to_owned()),
            created_at: now - 2 * 86_400_000,
            updated_at: now - 86_400_000 - 43_200_000,
            archived_at: None,
            message_count: 6,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-narrow-hints".to_owned(),
            title: "Fit statusline and hints at narrow width".to_owned(),
            model: anthropic_id.clone(),
            working_dir: "oxide-code".to_owned(),
            parent_session_id: None,
            created_at: now - 4 * 86_400_000,
            updated_at: now - 3 * 86_400_000 - 43_200_000,
            archived_at: None,
            message_count: 11,
            compaction_count: 0,
        },
        SessionSummary {
            id: "s-devkit-flake".to_owned(),
            title: "Update Nix flake inputs".to_owned(),
            model: google_id.clone(),
            working_dir: "/repo/devkit".to_owned(),
            parent_session_id: None,
            created_at: now - 6 * 86_400_000,
            updated_at: now - 5 * 86_400_000 - 43_200_000,
            archived_at: None,
            message_count: 4,
            compaction_count: 0,
        },
    ]
}

fn build_rewind_picker_svg() -> String {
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

    let now = app.task_clock_now();
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(esc, now);
    _ = app.handle_key_at(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), now);

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        22,
        "ox - rewind picker",
        mocha_canvas(),
    )
}

fn build_side_chat_svg() -> String {
    let mut app = base_app(mocha_theme(), false);
    apply_completed_turn(
        &mut app,
        "Refactor MarkdownCache in render/markdown.rs to avoid full re-renders.",
        "Caching rendered lines per entry and invalidating only on width or theme changes keeps scrolling O(1) per frame.",
        CONTEXT_TOKENS_26_PCT,
    );
    app.open_side_chat(
        Some("side-cache-audit".to_owned()),
        "Cache".to_owned(),
        app.messages().to_vec(),
        2,
    );
    for ch in "Does MarkdownCache also invalidate on preset switches?".chars() {
        _ = app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    _ = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.apply_side_chat_event(AgentEvent::TextDelta(
        "Yes: `MarkdownOptions` hashes both theme slots and glyph config, so switching presets drops stale entries without touching the main transcript.".to_owned(),
    ));
    app.apply_side_chat_event(AgentEvent::Done {
        reason: AgentStopReason::Completed(StopReason::EndTurn),
        turns: 1,
        messages: Vec::new(),
    });
    app.set_input("Next: wire cache invalidation into /theme live preview".to_owned());

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        18,
        "ox - /side chat pane",
        mocha_canvas(),
    )
}

fn build_trigger_completion_svg() -> String {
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
                label: "crates/ox-tui/src/render/ui/input.rs".to_owned(),
                insert_text: "@crates/ox-tui/src/render/ui/input.rs".to_owned(),
                description: "Input box, chips, and hints".to_owned(),
                source_tag: "[file]",
            },
            TriggerCandidate {
                label: "crates/ox-tui/src/render/ui/overlay.rs".to_owned(),
                insert_text: "@crates/ox-tui/src/render/ui/overlay.rs".to_owned(),
                description: "Palette and picker overlays".to_owned(),
                source_tag: "[file]",
            },
        ],
        selected: 1,
        scroll_offset: Cell::new(0),
    }));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        20,
        "ox - trigger completion",
        mocha_canvas(),
    )
}

fn build_welcome_svg() -> String {
    let preview_skills: Vec<DaemonCommandSpec> =
        ["benchmarks", "code-layout", "rust", "tui-previews"]
            .into_iter()
            .map(|name| DaemonCommandSpec {
                name: format!("skills:{name}"),
                description: format!("{name} skill"),
                usage: None,
                requires_args: false,
                plugin_target: Some(PluginCommandTarget {
                    plugin: "skills".to_owned(),
                    command: name.to_owned(),
                }),
                inline_trigger: Some("$".to_owned()),
            })
            .collect();
    let recent: Vec<SessionRecord> = preview_resume_summaries(PREVIEW_RESUME_NOW_MS)
        .into_iter()
        .map(|s| SessionRecord {
            id: s.id,
            title: s.title,
            model: s.model,
            working_dir: s.working_dir,
            parent_session_id: s.parent_session_id,
            forked_from_seq: None,
            created_at: s.created_at,
            updated_at: s.updated_at,
            archived_at: s.archived_at,
            cost_micros: None,
        })
        .collect();
    let mut app = base_app(mocha_theme(), false)
        .with_provider("google")
        .with_sandbox_enabled(true)
        .with_recent_sessions(recent);
    app.set_daemon_commands(preview_skills);
    app.set_wall_clock_ms_override(Some(PREVIEW_RESUME_NOW_MS));
    app.set_plugin_count_override(Some(3));

    render_app_svg(
        &mut app,
        PREVIEW_COLS,
        16,
        "ox - welcome screen",
        mocha_canvas(),
    )
}

pub(crate) fn base_app(theme: Theme, hints_enabled: bool) -> App {
    let nerd = load_builtin_tui_preset("nerd").expect("nerd TUI preset must load");
    let mut tui_config = resolve_tui_config(None, Some(&nerd), &toml::Table::new())
        .expect("nerd TUI config must resolve");
    tui_config.hints.enabled = hints_enabled;
    let google = showcase_model(SHOWCASE_MODEL_GOOGLE);
    let mut app = App::new(&google.id)
        .with_app_version(env!("CARGO_PKG_VERSION"))
        .with_model_display_name(google.display_name())
        .with_reasoning_effort(ReasoningEffort::Medium)
        .with_theme(theme)
        .with_tui_config(tui_config)
        .with_context_window(200_000)
        .with_cwd("oxide-code");
    app.set_task_clock_override(Some(Instant::now()));
    app
}

pub(crate) fn mocha_theme() -> Theme {
    Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve")
}

pub(crate) fn mocha_canvas() -> CanvasPalette {
    canvas_for_theme("catppuccin-mocha")
}

pub(crate) fn apply_completed_turn(
    app: &mut App,
    user_text: &str,
    assistant_text: &str,
    input_tokens: u64,
) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_plugin_view_accepts_all_seven_stats_tabs_and_six_calendar_filters_without_clamping() {
        let app = base_app(mocha_theme(), true);
        let report = preview_stats_report();
        let snapshot = preview_stats_context_snapshot(&app);
        let cmd_ctx = app.plugin_command_context(Some((120, 40)));
        let render_ctx = RenderContext::from_value(cmd_ctx.render.as_ref());

        let calendar_range = StatsRange::CalendarMonth {
            year: 2026,
            month: 3,
        };
        let stats_view =
            build_stats_view(calendar_range, &report, Some(&snapshot), &render_ctx, None);
        let raw = serde_json::to_value(stats_view).expect("serialize stats view");
        let cached = CachedPluginView::from_value(raw).expect("parse cached stats view");

        assert_eq!(cached.tabs.len(), 7);
        assert_eq!(cached.filters.len(), 6);
        assert_eq!(cached.active_filter.as_deref(), Some("2026-03"));
    }
}
