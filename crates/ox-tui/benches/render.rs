//! Criterion benchmarks for `ox-tui` rendering and SVG snapshot hot paths.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_core::test_support::TEST_MODEL;
use ox_tui::preview_support::{
    MarkdownCache, MarkdownOptions, render, render_markdown, render_markdown_incremental,
};
use ox_tui::{App, Theme, TuiConfig};
use ox_tui_svg::{CanvasPalette, SvgOptions, render_buffer_to_svg};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

const SAMPLE_MARKDOWN: &str = indoc! {"
    # Streaming Renderer Architecture

    The TUI renders assistant responses incrementally using **pulldown-cmark** and `syntect`,
    keeping frame latency low even when transcripts include tables and fenced code blocks.

    ## Highlights

    - Incremental block cache for streaming turns
    - GFM tables with Unicode box-drawing borders
    - [oxide-code](https://github.com/hakulab/oxide-code) link extraction

    ### Checklist

    1. Parse Markdown events with table and task-list extensions
    2. Highlight fenced code blocks with `two-face`
    3. Flush styled `Line<'static>` values into Ratatui

    > Keep `ox-core` free of terminal UI dependencies so headless and ACP modes stay lean.

    | Stage        | Crate        | Hot Path                     |
    | ------------ | ------------ | ---------------------------- |
    | SSE framing  | `ox-core`    | `parse_sse_stream`           |
    | Markdown     | `ox-tui`     | `render_markdown`            |
    | Frame draw   | `ox-tui`     | `render`                     |
    | SVG snapshot | `ox-tui-svg` | `render_buffer_to_svg`       |

    ```rust
    use std::collections::BTreeMap;

    pub fn summarize_counts(items: &[&str]) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for &item in items {
            *counts.entry(item.to_owned()).or_insert(0) += 1;
        }
        counts
    }
    ```
"};

fn bench_markdown(c: &mut Criterion) {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve");
    let opts = MarkdownOptions::new(&theme);
    let mut group = c.benchmark_group("ox_tui/markdown");

    group.bench_function("render_markdown_multi_block", |b| {
        b.iter(|| render_markdown(black_box(SAMPLE_MARKDOWN), black_box(&opts)));
    });

    let mut cache = MarkdownCache::default();
    _ = render_markdown_incremental(&mut cache, SAMPLE_MARKDOWN, &opts);
    group.bench_function("render_markdown_incremental_warm", |b| {
        b.iter(|| {
            render_markdown_incremental(&mut cache, black_box(SAMPLE_MARKDOWN), black_box(&opts))
        });
    });

    group.finish();
}

fn bench_render_ui(c: &mut Criterion) {
    let app = populated_app();
    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");

    let mut group = c.benchmark_group("ox_tui/ui");
    group.bench_function("render_populated_transcript_120x40", |b| {
        b.iter(|| {
            _ = terminal
                .draw(|frame| render(black_box(&app), frame))
                .expect("TUI benchmark frame must render");
            black_box(terminal.backend().buffer());
        });
    });
    group.finish();
}

fn bench_svg_snapshot(c: &mut Criterion) {
    let app = populated_app();
    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).expect("test terminal must initialize");
    _ = terminal
        .draw(|frame| render(&app, frame))
        .expect("TUI benchmark frame must render");
    let buffer = terminal.backend().buffer().clone();
    let options = SvgOptions {
        title: "ox - benchmark".to_owned(),
        canvas: mocha_canvas(),
        cursor: None,
        overlay: None,
    };

    let mut group = c.benchmark_group("ox_tui/svg");
    group.bench_function("buffer_to_svg_120x40", |b| {
        b.iter(|| render_buffer_to_svg(black_box(&buffer), black_box(&options)));
    });
    group.finish();
}

fn populated_app() -> App {
    let theme = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha theme must resolve");
    let mut app = App::new(TEST_MODEL)
        .with_model_display_name("Test Model")
        .with_theme(theme)
        .with_tui_config(TuiConfig::default())
        .with_context_window(200_000)
        .with_cwd("oxide-code");

    for turn in 0..4 {
        _ = app.submit_user_message(
            format!("Turn {turn}: inspect rendering hot paths and summarize the timings."),
            Vec::new(),
        );
        app.apply_agent_event(AgentEvent::ToolCallStart {
            id: format!("call_{turn}"),
            name: "read".to_owned(),
            arguments: json!({ "path": "crates/ox-tui/src/render/ui.rs" }),
            summary: None,
        });
        app.apply_agent_event(AgentEvent::ToolResult {
            call_id: format!("call_{turn}"),
            name: "read".to_owned(),
            content: "pub fn render(app: &App, frame: &mut Frame) { ... }\n".repeat(6),
            is_error: false,
            display: None,
        });
        app.apply_agent_event(AgentEvent::TextDelta(SAMPLE_MARKDOWN.to_owned()));
        app.apply_agent_event(AgentEvent::TurnUsage(Usage {
            input_tokens: 12_000 + u64::try_from(turn).unwrap_or(0) * 1_500,
            output_tokens: 420,
            reasoning_tokens: 180,
            cache_read_tokens: 6_000,
            cache_write_tokens: 0,
        }));
        let messages = app.messages().to_vec();
        app.apply_agent_event(AgentEvent::Done {
            reason: AgentStopReason::Completed(StopReason::EndTurn),
            turns: 1,
            messages,
        });
    }

    app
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

criterion_group!(benches, bench_markdown, bench_render_ui, bench_svg_snapshot);
criterion_main!(benches);
