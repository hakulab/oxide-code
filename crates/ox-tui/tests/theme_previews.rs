//! Deterministic SVG preview snapshot generator for built-in `ox-tui` themes.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use indoc::{indoc, writedoc};
use ox_core::agent::{AgentEvent, AgentStopReason};
use ox_core::client::{StopReason, Usage};
use ox_tui::{App, Theme, render};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use serde_json::json;
use unicode_width::UnicodeWidthStr as _;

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextRun {
    start_col: u16,
    cols: u16,
    style: RunStyle,
    text: String,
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

const ANSI_16: [&str; 16] = [
    "#1c1c1c", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf",
    "#5c6370", "#f48771", "#b5e890", "#f0d399", "#82c4ff", "#d898eb", "#78d2dc", "#ffffff",
];

fn resolve_color(color: Color, default_hex: &str) -> String {
    match color {
        Color::Reset => default_hex.to_owned(),
        Color::Black => ANSI_16[0].to_owned(),
        Color::Red => ANSI_16[1].to_owned(),
        Color::Green => ANSI_16[2].to_owned(),
        Color::Yellow => ANSI_16[3].to_owned(),
        Color::Blue => ANSI_16[4].to_owned(),
        Color::Magenta => ANSI_16[5].to_owned(),
        Color::Cyan => ANSI_16[6].to_owned(),
        Color::Gray => ANSI_16[7].to_owned(),
        Color::DarkGray => ANSI_16[8].to_owned(),
        Color::LightRed => ANSI_16[9].to_owned(),
        Color::LightGreen => ANSI_16[10].to_owned(),
        Color::LightYellow => ANSI_16[11].to_owned(),
        Color::LightBlue => ANSI_16[12].to_owned(),
        Color::LightMagenta => ANSI_16[13].to_owned(),
        Color::LightCyan => ANSI_16[14].to_owned(),
        Color::White => ANSI_16[15].to_owned(),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Indexed(idx) => resolve_indexed_color(idx),
    }
}

fn resolve_indexed_color(idx: u8) -> String {
    match idx {
        0..=15 => ANSI_16[usize::from(idx)].to_owned(),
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
    let mut app = App::new("claude-sonnet-4-6")
        .with_model_display_name("Claude Sonnet 4.6")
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
    _ = writedoc!(
        svg,
        r##"
        <svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" role="img" aria-label="{title}">
          <defs>
            <clipPath id="window-clip"><rect x="0" y="0" width="{width}" height="{height}" rx="10" ry="10"/></clipPath>
          </defs>
          <g clip-path="url(#window-clip)">
            <rect x="0" y="0" width="{width}" height="{height}" fill="{bg_color}"/>
            <rect x="0" y="0" width="{width}" height="{TITLE_BAR_H}" fill="{chrome_bg}"/>
            <line x1="0" y1="{TITLE_BAR_H}" x2="{width}" y2="{TITLE_BAR_H}" stroke="{border}" stroke-width="1"/>
            <circle cx="18" cy="17" r="5" fill="#ff5f56"/>
            <circle cx="34" cy="17" r="5" fill="#ffbd2e"/>
            <circle cx="50" cy="17" r="5" fill="#27c93f"/>
            <text x="{title_x}" y="21" fill="{title_fg}" font-family="{FONT_FAMILY}" font-size="12" text-anchor="middle">{title}</text>
        "##
    );

    write_background_fills(&mut svg, buffer, canvas);
    write_text_rows(&mut svg, buffer, canvas);

    let border_w = width - 1;
    let border_h = height - 1;
    _ = writedoc!(
        svg,
        r#"
          </g>
          <rect x="0.5" y="0.5" width="{border_w}" height="{border_h}" rx="9.5" ry="9.5" fill="none" stroke="{border}" stroke-width="1"/>
        </svg>
        "#
    );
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
                r#"      <rect x="{x}" y="{y}" width="{w}" height="{CELL_H}" fill="{bg}"/>"#
            );
        }
    }
    _ = writeln!(svg, "    </g>");
}

fn write_text_rows(svg: &mut String, buffer: &Buffer, canvas: CanvasPalette) {
    let area = buffer.area;
    _ = writeln!(
        svg,
        r#"    <g font-family="{FONT_FAMILY}" font-size="{FONT_SIZE}">"#
    );
    for row in 0..area.height {
        let mut runs: Vec<TextRun> = Vec::new();
        let mut col = 0;
        while col < area.width {
            let cell = &buffer[(area.x + col, area.y + row)];
            let symbol = cell.symbol();
            if symbol.is_empty() {
                col += 1;
                continue;
            }
            let cell_cols = u16::try_from(symbol.width()).unwrap_or(1).max(1);
            let style = RunStyle {
                fg: resolved_cell_fg(cell.fg, cell.bg, cell.modifier, canvas),
                modifier: cell.modifier
                    & (Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::DIM),
            };
            if let Some(last) = runs.last_mut()
                && last.style == style
                && last.start_col + last.cols == col
            {
                last.text.push_str(symbol);
                last.cols += cell_cols;
            } else {
                runs.push(TextRun {
                    start_col: col,
                    cols: cell_cols,
                    style,
                    text: symbol.to_owned(),
                });
            }
            col += cell_cols;
        }

        let has_visible_text = runs.iter().any(|run| !run.text.trim().is_empty());
        if !has_visible_text {
            continue;
        }

        let y = TITLE_BAR_H + PAD_Y + u32::from(row) * CELL_H + BASELINE_OFFSET;
        _ = write!(svg, r#"      <text y="{y}" xml:space="preserve">"#);
        for run in runs {
            if run.text.trim().is_empty() && !run.style.modifier.contains(Modifier::UNDERLINED) {
                continue;
            }
            let run_x = PAD_X + u32::from(run.start_col) * CELL_W;
            let run_w = u32::from(run.cols) * CELL_W;
            let fg = run.style.fg;
            _ = write!(
                svg,
                r#"<tspan x="{run_x}" textLength="{run_w}" lengthAdjust="spacing" fill="{fg}""#
            );
            if run.style.modifier.contains(Modifier::BOLD) {
                _ = write!(svg, r#" font-weight="bold""#);
            }
            if run.style.modifier.contains(Modifier::ITALIC) {
                _ = write!(svg, r#" font-style="italic""#);
            }
            if run.style.modifier.contains(Modifier::UNDERLINED) {
                _ = write!(svg, r#" text-decoration="underline""#);
            }
            if run.style.modifier.contains(Modifier::DIM) {
                _ = write!(svg, r#" fill-opacity="0.6""#);
            }
            let escaped = escape_xml(&run.text);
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
