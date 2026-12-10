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
    App, AppAction, AppStatus, DEFAULT_CLEAR_KEEP_TURNS, PendingAttachment, QUIT_CONFIRM_WINDOW,
    SubagentState, SubagentStatus, ToolCallStatus, TranscriptEntry,
};
pub use clipboard::{
    ClipboardContent, CopySummary, OSC52_LARGE_PAYLOAD_BYTES, TerminalMultiplexer,
    copy_to_clipboard, detect_multiplexer, format_osc52, is_remote_session, is_ssh_session,
    read_clipboard, read_local_clipboard,
};
pub use hints::{
    ActiveHint, HintContext, HintEngine, HintRecord, HintSpec, HintTrigger, PLUGIN_HINT_MAX_CHARS,
    PLUGIN_HINT_MAX_PRIORITY, STATE_KV_HINTS_KEY, sanitize_plugin_hint_text,
};
pub use input::command::{
    CommandContext, CommandEffect, CommandRegistry, CommandSource, CommandSpec,
};
pub use input::keymap::{
    CommandId, KeyBindingValue, KeyChord, KeyMatch, KeySequence, KeybindingsConfig, Keymap,
    KeymapError, parse_keybindings_table,
};
pub use input::overlay::{Overlay, OverlayOutcome, PaletteEntry, PaletteTarget};
pub use input::trigger::{
    ActiveTrigger, TriggerCandidate, TriggerContext, TriggerRouter, TriggerScope, TriggerSource,
    expand_inline_skills,
};
pub use render::markdown::{
    CodeBlockSnippet, Hyperlink, MarkdownCache, MarkdownOptions, extract_code_blocks,
    extract_links, format_osc8, render_markdown, render_markdown_incremental,
};
pub use render::plugin_render::{
    AnsiPalette, GlyphsInput, PluginThemeInput, RenderContextInput, ThemeStyle,
    parse_single_ansi_line, plugin_view_body_size,
};
pub use render::plugin_view_types::{
    CachedPluginView, CachedViewTab, MAX_VIEW_FILTERS, MAX_VIEW_LABEL_CHARS, MAX_VIEW_LINE_BYTES,
    MAX_VIEW_LINES_PER_TAB, MAX_VIEW_TABS, MAX_VIEW_TOTAL_BYTES, ViewFilter,
};
pub use render::statusline::{
    ContextInput, MAX_EXTERNAL_STATUSLINE_LINES, ModelInput, StatusLineConfig, StatusLineInput,
    StatusLineOutput, ThemeInput, parse_ansi_lines, render_statusline, run_statusline_command,
};
pub use render::ui::render;
pub use runner::run_tui;
pub use style::config::{
    Density, GlyphFrames, InputBorderStyle, LayoutSlot, MessagePrefix, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiHintsConfig,
    TuiHintsPatch, TuiInputConfig, TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch, TuiMouseConfig,
    TuiMousePatch, TuiPasteConfig, TuiPastePatch, TuiPrefixesConfig, TuiPrefixesPatch,
    TuiPresetFile, TuiTriggerConfig, TuiTriggerPatch, builtin_tui_preset_names,
    load_builtin_tui_preset, load_tui_preset_file, load_tui_preset_from_toml, resolve_tui_config,
};
pub use style::theme::{
    ChromeTheme, ChromeThemePatch, CodeTheme, CodeThemePatch, DiffTheme, DiffThemePatch,
    MarkdownTheme, MarkdownThemePatch, MessageTheme, MessageThemePatch, OverlayTheme,
    OverlayThemePatch, RenderCtx, StatusLineTheme, StatusLineThemePatch, StyleSpec, Theme,
    ThemePatch, ToolTheme, ToolThemePatch,
};

/// Returns the crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
