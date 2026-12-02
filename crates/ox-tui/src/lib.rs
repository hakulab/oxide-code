//! Terminal user interface for `oxide-code`.

mod app;
mod command;
mod config;
mod keymap;
mod markdown;
mod overlay;
mod runner;
mod statusline;
mod theme;
mod ui;

pub use app::{
    App, AppAction, AppStatus, DEFAULT_CLEAR_KEEP_TURNS, ToolCallStatus, TranscriptEntry,
};
pub use command::{CommandEffect, CommandRegistry, CommandSpec};
pub use config::{
    Density, GlyphPreset, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiInputConfig,
    TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch, resolve_tui_config,
};
pub use keymap::{CommandId, KeyChord, Keymap};
pub use markdown::{MarkdownCache, render_markdown, render_markdown_incremental};
pub use overlay::{Overlay, OverlayOutcome};
pub use runner::{run_tui, run_tui_with_app, run_tui_with_theme};
pub use statusline::{
    CommandStatusLine, ContextInput, ContextThresholds, ModelInput, SegmentStatusLine,
    StatusContext, StatusLineConfig, StatusLineInput, StatusLineProvider, StatusSegment,
    WorkspaceInput, build_statusline, parse_ansi_line, render_statusline, run_statusline_command,
};
pub use theme::{RenderCtx, StyleSpec, Theme, ThemeFile};
pub use ui::render;

/// Returns the crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::version;

    #[test]
    fn version_returns_package_version() {
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
    }
}
