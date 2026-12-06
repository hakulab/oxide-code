//! Terminal user interface for `oxide-code`.

mod app;
mod clipboard;
mod hints;
mod input;
mod render;
mod runner;
mod style;
#[cfg(test)]
pub(crate) mod test_support;
pub mod transcript;

pub use app::{
    App, AppAction, AppStatus, DEFAULT_CLEAR_KEEP_TURNS, PendingAttachment, SubagentState,
    SubagentStatus, ToolCallStatus, TranscriptEntry,
};
pub use clipboard::{
    CLIPBOARD_SOCK_ENV, ClipboardContent, CopySummary, MAX_CLIPBOARD_SOCKET_BYTES,
    OSC52_LARGE_PAYLOAD_BYTES, TerminalMultiplexer, copy_to_clipboard, detect_multiplexer,
    detect_multiplexer_from, format_osc52, format_osc52_for, is_remote_session,
    is_remote_session_from, is_ssh_session, is_ssh_session_from, read_clipboard,
    read_clipboard_from_socket, read_local_clipboard, write_clipboard_socket_response,
};
pub use hints::{
    ActiveHint, HintContext, HintEngine, HintRecord, HintSpec, HintTrigger, PLUGIN_HINT_MAX_CHARS,
    PLUGIN_HINT_MAX_PRIORITY, STATE_KV_HINTS_KEY, sanitize_plugin_hint_text,
};
pub use input::command::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec,
};
pub use input::keymap::{CommandId, KeyChord, KeyMatch, KeySequence, Keymap, KeymapError};
pub use input::overlay::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
pub use input::trigger::{
    ActiveTrigger, TriggerCandidate, TriggerContext, TriggerRouter, TriggerScope, TriggerSource,
    expand_inline_skills,
};
pub use render::markdown::{
    CodeBlockSnippet, Hyperlink, MarkdownCache, extract_code_blocks, extract_links, format_osc8,
    render_markdown, render_markdown_incremental,
};
pub use render::statusline::{
    ContextInput, ContextThresholds, MAX_EXTERNAL_STATUSLINE_LINES, ModelInput, StatusContext,
    StatusLineConfig, StatusLineContextWindowInput, StatusLineCurrentUsageInput, StatusLineInput,
    StatusLineStyle, StatusSegment, WorkspaceInput, build_statusline, build_statusline_lines,
    parse_ansi_line, parse_ansi_lines, render_statusline, run_statusline_command,
};
pub use render::ui::render;
pub use runner::{run_tui, run_tui_with_app, run_tui_with_theme};
pub use style::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiHintsConfig,
    TuiHintsPatch, TuiInputConfig, TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch, TuiMouseConfig,
    TuiMousePatch, TuiPasteConfig, TuiPastePatch, TuiPresetFile, TuiTriggerConfig, TuiTriggerPatch,
    builtin_tui_preset_names, load_builtin_tui_preset, load_tui_preset_file,
    load_tui_preset_from_toml, resolve_tui_config,
};
pub use style::theme::{
    ChromeTheme, ChromeThemePatch, CodeTheme, CodeThemePatch, MarkdownTheme, MarkdownThemePatch,
    MessageTheme, MessageThemePatch, OverlayTheme, OverlayThemePatch, RenderCtx, StyleSpec, Theme,
    ThemePatch, ToolTheme, ToolThemePatch,
};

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
