//! Terminal user interface for `oxide-code`.

mod app;
mod command;
mod config;
mod highlight;
mod keymap;
mod loader;
mod markdown;
mod overlay;
mod runner;
mod statusline;
mod text_input;
mod theme;
mod ui;

pub use app::{
    App, AppAction, AppStatus, DEFAULT_CLEAR_KEEP_TURNS, SubagentState, SubagentStatus,
    ToolCallStatus, TranscriptEntry,
};
pub use command::{CommandEffect, CommandRegistry, CommandSpec};
pub use config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiInputConfig,
    TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch, TuiPresetFile, builtin_tui_preset_names,
    load_builtin_tui_preset, load_tui_preset_file, load_tui_preset_from_toml, resolve_tui_config,
};
pub use keymap::{CommandId, KeyChord, Keymap};
pub use markdown::{
    Hyperlink, MarkdownCache, extract_links, format_osc8, render_markdown,
    render_markdown_incremental,
};
pub use overlay::{Overlay, OverlayOutcome};
pub use runner::{run_tui, run_tui_with_app, run_tui_with_theme};
pub use statusline::{
    CommandStatusLine, ContextInput, ContextThresholds, ModelInput, SegmentStatusLine,
    StatusContext, StatusLineConfig, StatusLineInput, StatusLineProvider, StatusSegment,
    WorkspaceInput, build_statusline, parse_ansi_line, render_statusline, run_statusline_command,
};
pub use theme::{
    ChromeTheme, ChromeThemePatch, CodeTheme, CodeThemePatch, MarkdownTheme, MarkdownThemePatch,
    MessageTheme, MessageThemePatch, OverlayTheme, OverlayThemePatch, RenderCtx, StyleSpec, Theme,
    ThemePatch, ToolTheme, ToolThemePatch,
};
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
