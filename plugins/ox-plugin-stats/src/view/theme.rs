//! Theme palette, glyph sets, and viewport breakpoints for `/stats` views.

use ox_protocol::tui::{GlyphsInput, PluginThemeInput, ThemeStyle};
use ox_tui_ansi::parse_color;
use ratatui::style::{Color, Modifier, Style};
use serde::Deserialize;
use serde_json::Value;

const DEFAULT_VIEW_WIDTH: u16 = 102;
const WIDE_MIN_WIDTH: u16 = 98;
const MEDIUM_MIN_WIDTH: u16 = 78;

/// Semantic theme palette parsed from `context.render.theme` with Catppuccin Mocha defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsTheme {
    /// Primary body foreground.
    pub fg: Style,
    /// Muted / secondary metadata.
    pub muted: Style,
    /// Neutral border / divider.
    pub border: Style,
    /// Focused border / heatmap level 1.
    pub border_focused: Style,
    /// Title / prominent KPI values.
    pub title: Style,
    /// Section headings.
    pub heading: Style,
    /// Accent / bar chart fill.
    pub accent: Style,
    /// Link / heatmap level 2.
    pub link: Style,
    /// Table horizontal rule.
    pub table_border: Style,
    /// Healthy / success tone.
    pub ok: Style,
    /// Caution / warning tone.
    pub warn: Style,
    /// Error / critical tone.
    pub error: Style,
    /// Informational notice tone.
    pub info: Style,
}

impl Default for StatsTheme {
    fn default() -> Self {
        let rgb = |r, g, b| Style::new().fg(Color::Rgb(r, g, b));
        Self {
            fg: rgb(0xcd, 0xd6, 0xf4),
            muted: rgb(0x6c, 0x70, 0x86),
            border: rgb(0x45, 0x47, 0x5a),
            border_focused: rgb(0xb4, 0xbe, 0xfe),
            title: rgb(0x89, 0xb4, 0xfa).add_modifier(Modifier::BOLD),
            heading: rgb(0x89, 0xb4, 0xfa).add_modifier(Modifier::BOLD),
            accent: rgb(0xf9, 0xe2, 0xaf),
            link: rgb(0x89, 0xb4, 0xfa),
            table_border: rgb(0x6c, 0x70, 0x86),
            ok: rgb(0x89, 0xb4, 0xfa),
            warn: rgb(0xf9, 0xe2, 0xaf),
            error: rgb(0xf3, 0x8b, 0xa8),
            info: rgb(0xcb, 0xa6, 0xf7),
        }
    }
}

macro_rules! resolve_theme_fields {
    ($src:expr, $defaults:expr, $($field:ident),+ $(,)?) => {
        StatsTheme {
            $($field: resolve_theme_style(&$src.$field, $defaults.$field),)+
        }
    };
}

impl StatsTheme {
    /// Resolves a [`StatsTheme`] from a host [`PluginThemeInput`], falling back to defaults for
    /// unset slots.
    #[must_use]
    pub fn from_input(input: &PluginThemeInput) -> Self {
        let d = Self::default();
        resolve_theme_fields!(
            input,
            d,
            fg,
            muted,
            border,
            border_focused,
            title,
            heading,
            accent,
            link,
            table_border,
            ok,
            warn,
            error,
            info,
        )
    }
}

/// Parsed host render context forwarded via `PluginCommandContext::render`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderContext {
    /// Available body width in display columns.
    pub width: u16,
    /// Glyph capabilities.
    pub glyphs: GlyphsInput,
    /// Resolved semantic theme palette.
    pub theme: StatsTheme,
}

impl Default for RenderContext {
    fn default() -> Self {
        Self {
            width: DEFAULT_VIEW_WIDTH,
            glyphs: GlyphsInput::default(),
            theme: StatsTheme::default(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct WireRenderContext {
    width: Option<u16>,
    glyphs: Option<GlyphsInput>,
    theme: Option<PluginThemeInput>,
}

impl RenderContext {
    /// Parses a [`RenderContext`] from an optional `context.render` JSON value, falling back to
    /// defaults for missing or malformed fields.
    #[must_use]
    pub fn from_value(raw: Option<&Value>) -> Self {
        let defaults = Self::default();
        let Some(val) = raw else {
            return defaults;
        };
        let Ok(wire) = serde_json::from_value::<WireRenderContext>(val.clone()) else {
            return defaults;
        };
        let theme = wire
            .theme
            .as_ref()
            .map_or(defaults.theme, StatsTheme::from_input);
        Self {
            width: wire.width.unwrap_or(defaults.width).max(1),
            glyphs: wire.glyphs.unwrap_or(defaults.glyphs),
            theme,
        }
    }
}

pub(super) fn resolve_theme_style(wire: &ThemeStyle, fallback: Style) -> Style {
    let mut style = fallback;
    if let Some(c) = wire.fg.as_deref().and_then(parse_color) {
        style = style.fg(c);
    }
    if let Some(c) = wire.bg.as_deref().and_then(parse_color) {
        style = style.bg(c);
    }
    for (flag, modifier) in [
        (wire.bold, Modifier::BOLD),
        (wire.dim, Modifier::DIM),
        (wire.italic, Modifier::ITALIC),
        (wire.underlined, Modifier::UNDERLINED),
    ] {
        match flag {
            Some(true) => style = style.add_modifier(modifier),
            Some(false) => style = style.remove_modifier(modifier),
            None => {}
        }
    }
    style
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Breakpoint {
    Wide,
    Medium,
    Narrow,
}

impl Breakpoint {
    pub(super) const fn from_width(width: u16) -> Self {
        if width >= WIDE_MIN_WIDTH {
            Self::Wide
        } else if width >= MEDIUM_MIN_WIDTH {
            Self::Medium
        } else {
            Self::Narrow
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ViewGlyphs {
    pub(super) sep: &'static str,
    pub(super) heatmap_levels: [&'static str; 5],
    pub(super) bar_filled: &'static str,
    pub(super) bar_empty: &'static str,
    pub(super) meter_segments: [&'static str; 5],
    pub(super) meter_empty: &'static str,
    pub(super) threshold_marker: &'static str,
    pub(super) rule_h: char,
    pub(super) rule_v: &'static str,
    pub(super) notice_bar: &'static str,
    pub(super) notice_info: &'static str,
    pub(super) notice_tip: &'static str,
    pub(super) notice_warning: &'static str,
}

pub(super) const UNICODE_GLYPHS: ViewGlyphs = ViewGlyphs {
    sep: " · ",
    heatmap_levels: ["·", "░", "▒", "▓", "█"],
    bar_filled: "█",
    bar_empty: "░",
    meter_segments: ["█", "▓", "▒", "░", "·"],
    meter_empty: "─",
    threshold_marker: "▾",
    rule_h: '─',
    rule_v: "│",
    notice_bar: "▎ ",
    notice_info: "ℹ",
    notice_tip: "✦",
    notice_warning: "▲",
};

const NERD_GLYPHS: ViewGlyphs = ViewGlyphs {
    notice_info: "\u{f05a}",
    notice_tip: "\u{f0eb}",
    notice_warning: "\u{f071}",
    ..UNICODE_GLYPHS
};

pub(super) const ASCII_GLYPHS: ViewGlyphs = ViewGlyphs {
    sep: " | ",
    heatmap_levels: [".", ":", "+", "#", "@"],
    bar_filled: "#",
    bar_empty: ".",
    meter_segments: ["#", "=", "+", "-", "."],
    meter_empty: "_",
    threshold_marker: "v",
    rule_h: '-',
    rule_v: "|",
    notice_bar: "| ",
    notice_info: "[i]",
    notice_tip: "[*]",
    notice_warning: "[!]",
};

impl ViewGlyphs {
    pub(super) const fn from_glyphs(glyphs: &GlyphsInput) -> &'static Self {
        if glyphs.ascii {
            &ASCII_GLYPHS
        } else if glyphs.nerd {
            &NERD_GLYPHS
        } else {
            &UNICODE_GLYPHS
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct DrawCtx {
    pub(super) theme: StatsTheme,
    pub(super) glyphs: &'static ViewGlyphs,
    pub(super) breakpoint: Breakpoint,
}

pub(super) fn fg_only(mut style: Style) -> Style {
    style = style.remove_modifier(Modifier::UNDERLINED);
    style.bg = None;
    style
}
