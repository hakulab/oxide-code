//! Semantic color palette and rendering context for the terminal UI.

use ratatui::style::{Color, Modifier, Style};

/// Semantic styles used across the TUI transcript, overlays, input box, and status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// Border style for panes and cards.
    pub border: Style,
    /// Focused border style for active input or overlay panes.
    pub border_focused: Style,
    /// Muted placeholder or secondary metadata text.
    pub muted: Style,
    /// Prefix label for user prompts.
    pub user_prefix: Style,
    /// Body text for user prompts.
    pub user_body: Style,
    /// Prefix label for model reasoning.
    pub thinking_prefix: Style,
    /// Body text for model reasoning.
    pub thinking_body: Style,
    /// Prefix label for assistant responses.
    pub assistant_prefix: Style,
    /// Body text for assistant responses.
    pub assistant_body: Style,
    /// Running tool status label.
    pub tool_running: Style,
    /// Successful tool status label.
    pub tool_ok: Style,
    /// Failed tool status label.
    pub tool_error: Style,
    /// Indented tool arguments and output body.
    pub tool_body: Style,
    /// System notice or harness error text.
    pub system: Style,
    /// Markdown heading lines.
    pub md_heading: Style,
    /// Markdown list bullet markers.
    pub md_bullet: Style,
    /// Markdown inline code spans.
    pub md_inline_code: Style,
    /// Markdown fenced code block body.
    pub md_code_block: Style,
    /// Markdown fenced code block border and language tag.
    pub md_code_fence: Style,
    /// Overlay title and prompt text.
    pub overlay_title: Style,
    /// Highlighted item in an overlay list or confirmation bar.
    pub overlay_selected: Style,
    /// Unselected item in an overlay list or confirmation bar.
    pub overlay_item: Style,
    /// Status bar background and foreground.
    pub status_bar: Style,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            border: Style::default().fg(Color::DarkGray),
            border_focused: Style::default().fg(Color::Cyan),
            muted: Style::default().fg(Color::DarkGray),
            user_prefix: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            user_body: Style::default().fg(Color::White),
            thinking_prefix: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            thinking_body: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            assistant_prefix: Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            assistant_body: Style::default(),
            tool_running: Style::default().fg(Color::Yellow),
            tool_ok: Style::default().fg(Color::Blue),
            tool_error: Style::default().fg(Color::Red),
            tool_body: Style::default().fg(Color::Gray),
            system: Style::default().fg(Color::Magenta),
            md_heading: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            md_bullet: Style::default().fg(Color::Cyan),
            md_inline_code: Style::default().fg(Color::Yellow),
            md_code_block: Style::default().fg(Color::Gray),
            md_code_fence: Style::default().fg(Color::DarkGray),
            overlay_title: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            overlay_selected: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            overlay_item: Style::default(),
            status_bar: Style::default().fg(Color::Black).bg(Color::Gray),
        }
    }
}

/// Read-only rendering parameters passed down to transcript and widget builders.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    /// Available content width in terminal columns.
    pub width: u16,
    /// Active semantic theme.
    pub theme: &'a Theme,
    /// Whether collapsible tool outputs are expanded.
    pub expanded: bool,
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::{RenderCtx, Theme};

    #[test]
    fn default_theme_sets_distinct_semantic_styles() {
        let theme = Theme::default();
        assert_eq!(theme.user_prefix.fg, Some(Color::Cyan));
        assert_eq!(theme.assistant_prefix.fg, Some(Color::Green));
        assert_eq!(theme.tool_error.fg, Some(Color::Red));
        assert_eq!(theme.status_bar.bg, Some(Color::Gray));
    }

    #[test]
    fn render_ctx_carries_width_theme_and_expanded_flag() {
        let theme = Theme::default();
        let ctx = RenderCtx {
            width: 80,
            theme: &theme,
            expanded: true,
        };
        assert_eq!(ctx.width, 80);
        assert!(ctx.expanded);
        assert_eq!(ctx.theme, &theme);
    }
}
