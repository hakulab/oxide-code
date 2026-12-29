//! Wire protocol re-exports and local theme and config resolution for `ox-plugin-statusline`.

pub use ox_protocol::plugin::SessionMode;
pub use ox_protocol::tui::{
    ContextInput, GlyphsInput, HitRegionAction, ModelInput, StatusLineInput, StatusLineOutput,
    SurfaceHitRegion, ThemeInput, ThemeStyle, TranscriptViewHintsInput, TranscriptViewMode,
};
use serde::Deserialize as _;

pub use crate::color::Style;
use crate::color::{Effects, resolve_theme_style, rgb};
pub use crate::config::StatusLineConfig;

/// Resolved concrete styles derived from [`ThemeInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTheme {
    /// Status bar background and foreground.
    pub status_bar: Style,
    /// Muted separator and secondary label style.
    pub muted: Style,
    /// Border style for neutral pill backgrounds.
    pub border: Style,
    /// Focused border accent style.
    pub border_focused: Style,
    /// Selected highlight style.
    pub selected: Style,
    /// Healthy / ok semantic style.
    pub tool_ok: Style,
    /// Positive / clean semantic style (for example clean Git status).
    pub success: Style,
    /// Active / warning semantic style.
    pub tool_running: Style,
    /// Error / critical semantic style.
    pub tool_error: Style,
    /// Optional theme override for `model`.
    pub model: Option<Style>,
    /// Optional theme override for `expanded`.
    pub expanded: Option<Style>,
    /// Optional theme override for command segments.
    pub command: Option<Style>,
}

/// Resolves a wire [`ThemeInput`] into concrete [`Style`] values, applying Catppuccin Mocha
/// defaults for omitted base slots.
pub fn resolve_theme(theme: &ThemeInput) -> ResolvedTheme {
    let default_status_bar = Style::default()
        .fg(rgb(0xcd, 0xd6, 0xf4))
        .bg(rgb(0x31, 0x32, 0x44));
    let default_muted = Style::default().fg(rgb(0x6c, 0x70, 0x86));
    let default_border = Style::default().fg(rgb(0x45, 0x47, 0x5a));
    let default_border_focused = Style::default().fg(rgb(0xb4, 0xbe, 0xfe));
    let default_selected = Style::default()
        .fg(rgb(0x1e, 0x1e, 0x2e))
        .bg(rgb(0xb4, 0xbe, 0xfe))
        .add_effect(Effects::BOLD);
    let default_tool_ok = Style::default().fg(rgb(0x89, 0xb4, 0xfa));
    let default_success = Style::default().fg(rgb(0xa6, 0xe3, 0xa1));
    let default_tool_running = Style::default().fg(rgb(0xf9, 0xe2, 0xaf));
    let default_tool_error = Style::default().fg(rgb(0xf3, 0x8b, 0xa8));

    ResolvedTheme {
        status_bar: theme
            .status_bar
            .as_ref()
            .map_or(default_status_bar, resolve_theme_style),
        muted: theme
            .muted
            .as_ref()
            .map_or(default_muted, resolve_theme_style),
        border: theme
            .border
            .as_ref()
            .map_or(default_border, resolve_theme_style),
        border_focused: theme
            .border_focused
            .as_ref()
            .map_or(default_border_focused, resolve_theme_style),
        selected: theme
            .selected
            .as_ref()
            .map_or(default_selected, resolve_theme_style),
        tool_ok: theme
            .tool_ok
            .as_ref()
            .map_or(default_tool_ok, resolve_theme_style),
        success: theme
            .success
            .as_ref()
            .map_or(default_success, resolve_theme_style),
        tool_running: theme
            .tool_running
            .as_ref()
            .map_or(default_tool_running, resolve_theme_style),
        tool_error: theme
            .tool_error
            .as_ref()
            .map_or(default_tool_error, resolve_theme_style),
        model: theme.model.as_ref().map(resolve_theme_style),
        expanded: theme.expanded.as_ref().map(resolve_theme_style),
        command: theme.command.as_ref().map(resolve_theme_style),
    }
}

/// Deserializes [`StatusLineInput::config`] into [`StatusLineConfig`], defaulting when `null`.
pub fn parse_statusline_config(
    input: &StatusLineInput,
) -> Result<StatusLineConfig, serde_json::Error> {
    if input.config.is_null() {
        return Ok(StatusLineConfig::default());
    }
    StatusLineConfig::deserialize(&input.config)
}
