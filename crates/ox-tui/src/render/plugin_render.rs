//! Shared plugin rendering context, theme serialization, ANSI palette, and ANSI line parsing.

use std::borrow::Cow;

pub(crate) use ox_protocol::tui::{
    AnsiPalette, GlyphsInput, PluginThemeInput, RenderContextInput, ThemeStyle,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;

use crate::app::App;
use crate::render::ui::{inset_x, split_fullscreen_content, split_fullscreen_frame};
use crate::style::config::TuiGlyphsConfig;
use crate::style::theme::Theme;

pub(crate) fn theme_style_from_style(style: Style) -> ThemeStyle {
    ThemeStyle {
        fg: style.fg.map(format_color),
        bg: style.bg.map(format_color),
        bold: modifier_flag(style, Modifier::BOLD),
        dim: modifier_flag(style, Modifier::DIM),
        italic: modifier_flag(style, Modifier::ITALIC),
        underlined: modifier_flag(style, Modifier::UNDERLINED),
    }
}

pub(crate) fn glyphs_input_from_config(glyphs: &TuiGlyphsConfig) -> GlyphsInput {
    GlyphsInput {
        ascii: glyphs.is_ascii(),
        nerd: glyphs.is_nerd(),
        status_separator: glyphs.status_separator.clone(),
    }
}

pub(crate) fn plugin_theme_input_from_theme(theme: &Theme) -> PluginThemeInput {
    PluginThemeInput {
        fg: theme_style_from_style(theme.overlay.item),
        muted: theme_style_from_style(theme.chrome.muted),
        border: theme_style_from_style(theme.chrome.border),
        border_focused: theme_style_from_style(theme.chrome.border_focused),
        selected: theme_style_from_style(theme.overlay.selected),
        title: theme_style_from_style(theme.overlay.title),
        heading: theme_style_from_style(theme.markdown.heading),
        accent: theme_style_from_style(theme.markdown.inline_code),
        link: theme_style_from_style(theme.markdown.link),
        table_header: theme_style_from_style(theme.markdown.table_header),
        table_border: theme_style_from_style(theme.markdown.table_border),
        ok: theme_style_from_style(theme.tool.ok),
        warn: theme_style_from_style(theme.tool.running),
        error: theme_style_from_style(theme.tool.error),
        info: theme_style_from_style(theme.message.system),
    }
}

pub(crate) fn render_context_from_app(
    app: &App,
    body_width: u16,
    body_height: u16,
) -> RenderContextInput {
    let theme = plugin_theme_input_from_theme(app.theme());
    let ansi = AnsiPalette::from_theme_input(&theme);
    RenderContextInput {
        width: body_width,
        height: body_height,
        glyphs: glyphs_input_from_config(&app.tui_config().glyphs),
        theme,
        ansi,
    }
}

pub(crate) const PLUGIN_VIEW_BODY_PAD_X: u16 = 1;

pub(crate) fn plugin_view_body_size(terminal_size: (u16, u16)) -> (u16, u16) {
    let (term_w, term_h) = terminal_size;
    let [content_area, _] = split_fullscreen_frame(Rect::new(0, 0, term_w, term_h));
    let (_, _, body_area, _) = split_fullscreen_content(content_area);
    let inner = inset_x(body_area, PLUGIN_VIEW_BODY_PAD_X);
    (inner.width, inner.height)
}

/// Parses a single ANSI-styled line, stripping any remaining escape or control sequences,
/// expanding tabs to four spaces, and falling back to sanitized plain text if ANSI parsing fails.
pub(crate) fn parse_single_ansi_line(line: &str) -> Line<'static> {
    ansi_to_tui::IntoText::into_text(&line)
        .ok()
        .and_then(|text| text.lines.into_iter().next())
        .map_or_else(
            || Line::raw(crate::sanitize_body_line(line).into_owned()),
            sanitize_ansi_line,
        )
}

fn sanitize_ansi_line(mut line: Line<'static>) -> Line<'static> {
    for span in &mut line.spans {
        if let Cow::Owned(clean) = crate::sanitize_body_line(&span.content) {
            span.content = Cow::Owned(clean);
        }
    }
    line
}

fn format_color(color: Color) -> String {
    let name = match color {
        Color::Rgb(r, g, b) => return format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Black => "black",
        Color::Red => "red",
        Color::Green => "green",
        Color::Yellow => "yellow",
        Color::Blue => "blue",
        Color::Magenta => "magenta",
        Color::Cyan => "cyan",
        Color::Gray => "gray",
        Color::DarkGray => "dark_gray",
        Color::LightRed => "light_red",
        Color::LightGreen => "light_green",
        Color::LightYellow => "light_yellow",
        Color::LightBlue => "light_blue",
        Color::LightMagenta => "light_magenta",
        Color::LightCyan => "light_cyan",
        Color::White => "white",
        Color::Reset => "reset",
        Color::Indexed(idx) => return idx.to_string(),
    };
    name.to_owned()
}

const fn modifier_flag(style: Style, modifier: Modifier) -> Option<bool> {
    if style.add_modifier.contains(modifier) {
        Some(true)
    } else if style.sub_modifier.contains(modifier) {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use ox_core::test_support::TEST_MODEL;
    use ratatui::style::{Color, Modifier, Style};

    use super::*;
    use crate::app::App;

    #[test]
    fn theme_style_to_ansi_sgr_formats_rgb_named_reset_and_modifiers() {
        let rgb_bold = theme_style_from_style(
            Style::default()
                .fg(Color::Rgb(137, 180, 250))
                .bg(Color::Rgb(30, 30, 46))
                .add_modifier(Modifier::BOLD | Modifier::ITALIC),
        );
        assert_eq!(
            rgb_bold.to_ansi_sgr(),
            "\x1b[1;3;38;2;137;180;250;48;2;30;30;46m"
        );

        let named = theme_style_from_style(
            Style::default()
                .fg(Color::LightCyan)
                .bg(Color::Reset)
                .add_modifier(Modifier::DIM | Modifier::UNDERLINED),
        );
        assert_eq!(named.to_ansi_sgr(), "\x1b[2;4;96;49m");

        let indexed = theme_style_from_style(
            Style::default()
                .fg(Color::Indexed(208))
                .bg(Color::Indexed(235)),
        );
        assert_eq!(indexed.fg.as_deref(), Some("208"));
        assert_eq!(indexed.bg.as_deref(), Some("235"));
        assert_eq!(indexed.to_ansi_sgr(), "\x1b[38;5;208;48;5;235m");
    }

    #[test]
    fn render_context_from_app_populates_dimensions_theme_and_ansi_palette() {
        let app = App::new(TEST_MODEL);
        let ctx = render_context_from_app(&app, 102, 22);
        assert_eq!(ctx.width, 102);
        assert_eq!(ctx.height, 22);
        assert_eq!(ctx.ansi.reset, "\x1b[0m");
        assert_eq!(ctx.ansi.bold, "\x1b[1m");
        assert_eq!(ctx.ansi.dim, "\x1b[2m");
        assert_eq!(ctx.ansi.title, ctx.theme.title.to_ansi_sgr());
        assert_eq!(ctx.ansi.ok, ctx.theme.ok.to_ansi_sgr());
    }

    #[test]
    fn plugin_view_body_size_matches_fullscreen_chrome_at_normal_and_degenerate_sizes() {
        let cases = [
            ("standard viewport", (104, 30), (102, 26)),
            ("min full chrome (content_h == 4)", (20, 5), (18, 1)),
            ("compact chrome (content_h < 4)", (20, 4), (18, 2)),
            ("single-row content (content_h == 1)", (20, 2), (18, 1)),
            ("single-row terminal (term_h == 1)", (20, 1), (18, 1)),
            ("zero-height terminal (term_h == 0)", (20, 0), (18, 0)),
            ("narrow width (term_w == 1)", (1, 10), (1, 6)),
            ("zero width (term_w == 0)", (0, 10), (0, 6)),
        ];

        for (label, terminal_size, expected) in cases {
            assert_eq!(
                plugin_view_body_size(terminal_size),
                expected,
                "{label} ({terminal_size:?})"
            );
        }
    }

    #[test]
    fn parse_single_ansi_line_preserves_sgr_and_sanitizes_control_sequences() {
        let styled = parse_single_ansi_line(concat!("\x1b[31m", "red", "\x1b[0m plain"));
        assert!(
            styled
                .spans
                .iter()
                .any(|s| s.content == "red" && s.style.fg == Some(Color::Red))
        );
        assert!(styled.spans.iter().any(|s| s.content == " plain"));

        let injected = parse_single_ansi_line(concat!(
            "\x1b[32m",
            "ok\tcol",
            "\x1b[0m\x1b]52;c;ZGF0YQ==\x07\x07\u{009b}2J",
            "tail",
        ));
        let text: String = injected.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!text.chars().any(char::is_control));
        assert!(text.contains("ok    col"));

        let fallback =
            parse_single_ansi_line("pre\t\x1b[99999999999999999999999999m\x1b]0;pwn\x07end");
        let fallback_text: String = fallback.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!fallback_text.chars().any(char::is_control));
        assert!(fallback_text.contains("pre    "));
        assert!(fallback_text.contains("end"));
    }
}
