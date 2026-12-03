//! Deterministic SVG preview snapshot generator for built-in `ox-tui` themes.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use indoc::indoc;
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_tui::{App, Theme, render};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use serde_json::json;

const COLS: u16 = 88;
const ROWS: u16 = 28;
const CELL_W: u32 = 8;
const CELL_H: u32 = 18;
const FONT_SIZE: u32 = 13;
const BASELINE_OFFSET: u32 = 13;
const PAD_X: u32 = 16;
const PAD_Y: u32 = 12;
const TITLE_BAR_H: u32 = 34;

const FONT_FAMILY: &str =
    "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, 'Liberation Mono', monospace";

#[derive(Debug, Clone, Copy)]
struct CanvasPalette {
    bg: &'static str,
    fg: &'static str,
    chrome_bg: &'static str,
    border: &'static str,
    title_fg: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunStyle {
    fg: String,
    modifier: Modifier,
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

fn resolve_color(color: Color, default_hex: &str) -> String {
    match color {
        Color::Reset => default_hex.to_owned(),
        Color::Black => "#1c1c1c".to_owned(),
        Color::Red => "#e06c75".to_owned(),
        Color::Green => "#98c379".to_owned(),
        Color::Yellow => "#e5c07b".to_owned(),
        Color::Blue => "#61afef".to_owned(),
        Color::Magenta => "#c678dd".to_owned(),
        Color::Cyan => "#56b6c2".to_owned(),
        Color::Gray => "#abb2bf".to_owned(),
        Color::DarkGray => "#5c6370".to_owned(),
        Color::LightRed => "#f48771".to_owned(),
        Color::LightGreen => "#b5e890".to_owned(),
        Color::LightYellow => "#f0d399".to_owned(),
        Color::LightBlue => "#82c4ff".to_owned(),
        Color::LightMagenta => "#d898eb".to_owned(),
        Color::LightCyan => "#78d2dc".to_owned(),
        Color::White => "#ffffff".to_owned(),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(idx) => resolve_indexed_color(idx),
    }
}

fn resolve_indexed_color(idx: u8) -> String {
    match idx {
        0 => "#1c1c1c".to_owned(),
        1 => "#e06c75".to_owned(),
        2 => "#98c379".to_owned(),
        3 => "#e5c07b".to_owned(),
        4 => "#61afef".to_owned(),
        5 => "#c678dd".to_owned(),
        6 => "#56b6c2".to_owned(),
        7 => "#abb2bf".to_owned(),
        8 => "#5c6370".to_owned(),
        9 => "#f48771".to_owned(),
        10 => "#b5e890".to_owned(),
        11 => "#f0d399".to_owned(),
        12 => "#82c4ff".to_owned(),
        13 => "#d898eb".to_owned(),
        14 => "#78d2dc".to_owned(),
        15 => "#ffffff".to_owned(),
        16..=231 => {
            let offset = idx - 16;
            let r = cube_component(offset / 36);
            let g = cube_component((offset % 36) / 6);
            let b = cube_component(offset % 6);
            format!("#{r:02x}{g:02x}{b:02x}")
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            format!("#{level:02x}{level:02x}{level:02x}")
        }
    }
}

const fn cube_component(step: u8) -> u8 {
    if step == 0 { 0 } else { 55 + step * 40 }
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn build_preview_app(theme: Theme) -> App {
    let mut app = App::new("claude-sonnet-4-5")
        .with_model_display_name("Claude Sonnet 4.5")
        .with_theme(theme)
        .with_context_window(200_000)
        .with_cwd("oxide-code");

    _ = app.submit_user_message("Summarize how Theme::by_name loads built-in palettes.".to_owned());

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

    let assistant_markdown = indoc! {r#"
        ## Built-in Palettes

        - Embedded from `crates/ox-tui/themes/` and documented in [Themes](docs/reference/tui/themes.md).

        ```rust
        // Resolve a built-in palette by name
        pub fn default_slots() -> usize {
            let _theme = Theme::by_name("catppuccin-mocha");
            33
        }
        ```

        | Theme | Mode |
        | --- | --- |
        | catppuccin-mocha | Dark |
        | catppuccin-latte | Light |
    "#};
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

fn render_buffer_to_svg(buffer: &Buffer, theme_name: &str, canvas: CanvasPalette) -> String {
    let area = buffer.area;
    let width = u32::from(area.width) * CELL_W + PAD_X * 2;
    let height = TITLE_BAR_H + u32::from(area.height) * CELL_H + PAD_Y * 2;
    let title = escape_xml(&format!("ox - {theme_name}"));
    let title_x = width / 2;
    let bg_color = canvas.bg;
    let chrome_bg = canvas.chrome_bg;
    let border = canvas.border;
    let title_fg = canvas.title_fg;

    let mut svg = String::new();
    _ = writeln!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" role=\"img\" aria-label=\"{title}\">"
    );
    _ = writeln!(svg, "  <defs>");
    _ = writeln!(
        svg,
        "    <clipPath id=\"window-clip\"><rect x=\"0\" y=\"0\" width=\"{width}\" height=\"{height}\" rx=\"10\" ry=\"10\"/></clipPath>"
    );
    _ = writeln!(svg, "  </defs>");
    _ = writeln!(svg, "  <g clip-path=\"url(#window-clip)\">");
    _ = writeln!(
        svg,
        "    <rect x=\"0\" y=\"0\" width=\"{width}\" height=\"{height}\" fill=\"{bg_color}\"/>"
    );
    _ = writeln!(
        svg,
        "    <rect x=\"0\" y=\"0\" width=\"{width}\" height=\"{TITLE_BAR_H}\" fill=\"{chrome_bg}\"/>"
    );
    _ = writeln!(
        svg,
        "    <line x1=\"0\" y1=\"{TITLE_BAR_H}\" x2=\"{width}\" y2=\"{TITLE_BAR_H}\" stroke=\"{border}\" stroke-width=\"1\"/>"
    );
    _ = writeln!(
        svg,
        "    <circle cx=\"18\" cy=\"17\" r=\"5\" fill=\"#ff5f56\"/>"
    );
    _ = writeln!(
        svg,
        "    <circle cx=\"34\" cy=\"17\" r=\"5\" fill=\"#ffbd2e\"/>"
    );
    _ = writeln!(
        svg,
        "    <circle cx=\"50\" cy=\"17\" r=\"5\" fill=\"#27c93f\"/>"
    );
    _ = writeln!(
        svg,
        "    <text x=\"{title_x}\" y=\"21\" fill=\"{title_fg}\" font-family=\"{FONT_FAMILY}\" font-size=\"12\" text-anchor=\"middle\">{title}</text>"
    );

    write_background_fills(&mut svg, buffer, canvas);
    write_text_rows(&mut svg, buffer, canvas);

    _ = writeln!(svg, "  </g>");
    let border_w = width - 1;
    let border_h = height - 1;
    _ = writeln!(
        svg,
        "  <rect x=\"0.5\" y=\"0.5\" width=\"{border_w}\" height=\"{border_h}\" rx=\"9.5\" ry=\"9.5\" fill=\"none\" stroke=\"{border}\" stroke-width=\"1\"/>"
    );
    _ = writeln!(svg, "</svg>");
    svg
}

fn write_background_fills(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    _ = writeln!(svg, "    <g>");
    for row in 0..area.height {
        let mut col = 0;
        while col < area.width {
            let cell = &buffer[(area.x + col, area.y + row)];
            let bg = resolved_cell_bg(cell.fg, cell.bg, cell.modifier, canvas);
            if bg == canvas.bg {
                col += 1;
                continue;
            }
            let start = col;
            col += 1;
            while col < area.width {
                let next = &buffer[(area.x + col, area.y + row)];
                let next_bg = resolved_cell_bg(next.fg, next.bg, next.modifier, canvas);
                if next_bg != bg {
                    break;
                }
                col += 1;
            }
            let x = PAD_X + u32::from(start) * CELL_W;
            let y = TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H;
            let w = u32::from(col - start) * CELL_W;
            _ = writeln!(
                svg,
                "      <rect x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{CELL_H}\" fill=\"{bg}\"/>"
            );
        }
    }
    _ = writeln!(svg, "    </g>");
}

fn write_text_rows(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    _ = writeln!(
        svg,
        "    <g font-family=\"{FONT_FAMILY}\" font-size=\"{FONT_SIZE}\">"
    );
    for row in 0..area.height {
        let mut runs: Vec<(RunStyle, String)> = Vec::new();
        for col in 0..area.width {
            let cell = &buffer[(area.x + col, area.y + row)];
            let symbol = cell.symbol();
            if symbol.is_empty() {
                continue;
            }
            let style = RunStyle {
                fg: resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas),
                modifier: cell.modifier
                    & (Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::DIM),
            };
            if let Some((last_style, last_text)) = runs.last_mut()
                && *last_style == style
            {
                last_text.push_str(symbol);
            } else {
                runs.push((style, symbol.to_owned()));
            }
        }

        let has_visible_text = runs.iter().any(|(_, text)| !text.trim().is_empty());
        if !has_visible_text {
            continue;
        }

        let y = TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H + BASELINE_OFFSET;
        _ = write!(
            svg,
            "      <text x=\"{PAD_X}\" y=\"{y}\" xml:space=\"preserve\">"
        );
        for (style, text) in runs {
            let fg = style.fg;
            _ = write!(svg, "<tspan fill=\"{fg}\"");
            if style.modifier.contains(Modifier::BOLD) {
                _ = write!(svg, " font-weight=\"bold\"");
            }
            if style.modifier.contains(Modifier::ITALIC) {
                _ = write!(svg, " font-style=\"italic\"");
            }
            if style.modifier.contains(Modifier::UNDERLINED) {
                _ = write!(svg, " text-decoration=\"underline\"");
            }
            if style.modifier.contains(Modifier::DIM) {
                _ = write!(svg, " fill-opacity=\"0.6\"");
            }
            let escaped = escape_xml(&text);
            _ = write!(svg, ">{escaped}</tspan>");
        }
        _ = writeln!(svg, "</text>");
    }
    _ = writeln!(svg, "    </g>");
}

fn resolved_cell_fg(fg: Color, bg: Color, modifier: Modifier, canvas: CanvasPalette) -> String {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(bg, canvas.bg)
    } else {
        resolve_color(fg, canvas.fg)
    }
}

fn resolved_cell_bg(fg: Color, bg: Color, modifier: Modifier, canvas: CanvasPalette) -> String {
    if modifier.contains(Modifier::REVERSED) {
        resolve_color(fg, canvas.fg)
    } else {
        resolve_color(bg, canvas.bg)
    }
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

        let svg = render_buffer_to_svg(terminal.backend().buffer(), name, canvas_for_theme(name));
        let path = dir.join(format!("{name}.svg"));

        if update {
            fs::write(&path, &svg).expect("SVG preview snapshot must be writable");
        } else {
            let expected = fs::read_to_string(&path).unwrap_or_else(|err| {
                panic!(
                    "missing SVG preview snapshot at {} ({err}); run \
                     `UPDATE_THEME_PREVIEWS=1 cargo test -p ox-tui --test theme_previews`",
                    path.display()
                )
            });
            assert_eq!(
                svg,
                expected,
                "SVG preview snapshot out of date at {}; run \
                 `UPDATE_THEME_PREVIEWS=1 cargo test -p ox-tui --test theme_previews`",
                path.display()
            );
        }
    }
}
