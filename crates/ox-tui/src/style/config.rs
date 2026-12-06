//! Declarative TUI layout, input, chrome, and glyph configuration and preset loading.

use std::path::Path;

use anyhow::Result;
pub use ox_core::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromePatch, TuiConfigPatch,
    TuiGlyphsPatch, TuiHintsPatch, TuiInputPatch, TuiLayoutPatch, TuiMousePatch, TuiPastePatch,
    TuiTriggerPatch,
};
use serde::{Deserialize, Serialize};

use crate::style::loader::{InheritedToml, load_inherited_file, load_inherited_toml};

const BUILTIN_TUI_PRESET_NAMES: &[&str] = &["default", "ascii", "nerd", "compact"];
const DEFAULT_TUI_PRESET_TOML: &str = include_str!("../../tui/default.toml");
const ASCII_TUI_PRESET_TOML: &str = include_str!("../../tui/ascii.toml");
const NERD_TUI_PRESET_TOML: &str = include_str!("../../tui/nerd.toml");
const COMPACT_TUI_PRESET_TOML: &str = include_str!("../../tui/compact.toml");

/// Resolved vertical layout and horizontal padding settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutConfig {
    /// Ordered list of vertical slots to render.
    pub slots: Vec<LayoutSlot>,
    /// Horizontal padding in terminal columns applied to borderless panes.
    pub padding_x: u16,
}

impl Default for TuiLayoutConfig {
    fn default() -> Self {
        TuiConfig::default().layout
    }
}

/// Resolved mouse input settings for the TUI (`[input.mouse]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiMouseConfig {
    /// Whether to enable terminal mouse capture for wheel scrolling.
    pub capture: bool,
    /// Number of transcript lines scrolled per mouse wheel tick (minimum `1`).
    pub scroll_lines: u16,
}

impl Default for TuiMouseConfig {
    fn default() -> Self {
        TuiConfig::default().input.mouse
    }
}

/// Resolved bracketed-paste folding settings for the TUI (`[input.paste]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPasteConfig {
    /// Line count threshold above which pasted text folds into a placeholder chip.
    pub fold_lines: usize,
    /// Character count threshold above which pasted text folds into a placeholder chip.
    pub fold_chars: usize,
}

impl Default for TuiPasteConfig {
    fn default() -> Self {
        TuiConfig::default().input.paste
    }
}

/// Resolved input trigger prefix settings for the TUI (`[input.triggers]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiTriggerConfig {
    /// Line-start prefix character for slash commands (default `'/'`).
    pub command: char,
    /// Line-start prefix character for local shell execution (default `'!'`).
    pub shell: char,
    /// Inline prefix character for workspace file completion (default `'@'`).
    pub file: char,
    /// Inline prefix character for skill completion and expansion (default `'$'`).
    pub skill: char,
    /// Whether single-prefix shell commands inject their output into context by default.
    pub shell_inject_default: bool,
}

impl Default for TuiTriggerConfig {
    fn default() -> Self {
        TuiConfig::default().input.triggers
    }
}

/// Resolved prompt input box settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiInputConfig {
    /// Border style around the input box.
    pub border: InputBorderStyle,
    /// Prompt prefix rendered before the first input line.
    pub prompt: String,
    /// Muted placeholder text shown when the input buffer is empty.
    pub placeholder: String,
    /// Horizontal padding in terminal columns inside the input box.
    pub padding_x: u16,
    /// Minimum visible content rows in the input box.
    pub min_height: u16,
    /// Maximum visible content rows in the input box.
    pub max_height: u16,
    /// Timeout in milliseconds before a pending multi-key chord prefix expires (minimum `50`).
    pub chord_timeout_ms: u64,
    /// Mouse capture and wheel scroll settings (`[input.mouse]`).
    pub mouse: TuiMouseConfig,
    /// Bracketed-paste folding thresholds (`[input.paste]`).
    pub paste: TuiPasteConfig,
    /// Configurable input trigger prefixes (`[input.triggers]`).
    pub triggers: TuiTriggerConfig,
}

impl Default for TuiInputConfig {
    fn default() -> Self {
        TuiConfig::default().input
    }
}

/// Resolved visual chrome settings for the TUI transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromeConfig {
    /// Whether to draw a border around the transcript pane.
    pub transcript_border: bool,
    /// Visual presentation for conversation messages.
    pub message_style: MessageStyle,
    /// Visual presentation for tool calls.
    pub tool_style: ToolStyle,
    /// Vertical spacing density between transcript entries.
    pub density: Density,
    /// Whether to draw horizontal divider rules between transcript entries.
    pub show_dividers: bool,
    /// Whether to show the live activity indicator row above the input box while busy.
    pub activity_indicator: bool,
}

impl Default for TuiChromeConfig {
    fn default() -> Self {
        TuiConfig::default().chrome
    }
}

/// Resolved glyph and icon overrides for the TUI transcript and statusline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsConfig {
    /// Left accent bar prefix for user and thinking messages.
    pub accent_bar: String,
    /// Fold marker for collapsed thinking blocks and tool calls.
    pub tool_collapsed: String,
    /// Fold marker for expanded tool calls.
    pub tool_expanded: String,
    /// Status icon for successful tool calls.
    pub tool_ok: String,
    /// Status icon for failed tool calls.
    pub tool_error: String,
    /// Status icon for running tool calls and subagents (built-in presets animate a Braille /
    /// ASCII spinner, while a custom value renders statically).
    pub tool_running: String,
    /// Separator placed between statusline and header segments.
    pub status_separator: String,
    /// Icon prefix rendered before pending attachment chips.
    pub attachment: String,
    /// Search input icon shown in the command palette.
    pub search: String,
}

impl Default for TuiGlyphsConfig {
    fn default() -> Self {
        TuiConfig::default().glyphs
    }
}

impl TuiGlyphsConfig {
    /// Returns `true` when every configured glyph uses only 7-bit ASCII characters.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        self.accent_bar.is_ascii()
            && self.tool_collapsed.is_ascii()
            && self.tool_expanded.is_ascii()
            && self.tool_ok.is_ascii()
            && self.tool_error.is_ascii()
            && self.tool_running.is_ascii()
            && self.status_separator.is_ascii()
            && self.attachment.is_ascii()
            && self.search.is_ascii()
    }

    /// Returns `true` when any configured glyph uses a Private Use Area (Nerd Font) codepoint.
    #[must_use]
    pub fn is_nerd(&self) -> bool {
        fn has_pua(s: &str) -> bool {
            s.chars()
                .map(u32::from)
                .any(|cp| matches!(cp, 0xE000..=0xF8FF | 0x000F_0000..=0x000F_FFFD))
        }

        has_pua(&self.accent_bar)
            || has_pua(&self.tool_collapsed)
            || has_pua(&self.tool_expanded)
            || has_pua(&self.tool_ok)
            || has_pua(&self.tool_error)
            || has_pua(&self.tool_running)
            || has_pua(&self.status_separator)
            || has_pua(&self.attachment)
            || has_pua(&self.search)
    }

    /// Returns `true` when `tool_running` matches one of the built-in preset defaults.
    #[must_use]
    pub(crate) fn is_default_tool_running(&self) -> bool {
        matches!(self.tool_running.as_str(), "⋯" | "...")
    }
}

/// Resolved contextual hint settings for the TUI (`[hints]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiHintsConfig {
    /// Whether contextual hints are enabled.
    pub enabled: bool,
    /// Maximum times each hint is shown before retirement.
    pub max_shows_per_hint: u32,
    /// Per-hint cooldown duration in seconds.
    pub cooldown_secs: u64,
    /// Minimum interval in seconds between showing any two hints.
    pub min_interval_secs: u64,
}

impl Default for TuiHintsConfig {
    fn default() -> Self {
        TuiConfig::default().hints
    }
}

/// Resolved declarative TUI layout, input, chrome, glyph, and hint configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    /// Vertical slot ordering and horizontal padding.
    pub layout: TuiLayoutConfig,
    /// Prompt input box appearance and sizing.
    pub input: TuiInputConfig,
    /// Transcript chrome and message presentation.
    pub chrome: TuiChromeConfig,
    /// Configurable UI glyphs and separators.
    pub glyphs: TuiGlyphsConfig,
    /// Contextual hint cadence and suppression settings.
    pub hints: TuiHintsConfig,
}

impl Default for TuiConfig {
    fn default() -> Self {
        toml::from_str(DEFAULT_TUI_PRESET_TOML)
            .expect("bundled default TUI preset TOML must be valid and complete")
    }
}

impl TuiConfig {
    /// Applies every set field from `patch` onto `self`.
    pub fn apply(&mut self, patch: &TuiConfigPatch) {
        if let Some(layout) = &patch.layout {
            if let Some(slots) = &layout.slots {
                self.layout.slots.clone_from(slots);
            }
            if let Some(padding_x) = layout.padding_x {
                self.layout.padding_x = padding_x;
            }
        }

        if let Some(input) = &patch.input {
            apply_input_patch(&mut self.input, input);
        }

        if let Some(chrome) = &patch.chrome {
            if let Some(transcript_border) = chrome.transcript_border {
                self.chrome.transcript_border = transcript_border;
            }
            if let Some(message_style) = chrome.message_style {
                self.chrome.message_style = message_style;
            }
            if let Some(tool_style) = chrome.tool_style {
                self.chrome.tool_style = tool_style;
            }
            if let Some(density) = chrome.density {
                self.chrome.density = density;
            }
            if let Some(show_dividers) = chrome.show_dividers {
                self.chrome.show_dividers = show_dividers;
            }
            if let Some(activity_indicator) = chrome.activity_indicator {
                self.chrome.activity_indicator = activity_indicator;
            }
        }

        if let Some(glyphs) = &patch.glyphs {
            if let Some(accent_bar) = &glyphs.accent_bar {
                self.glyphs.accent_bar.clone_from(accent_bar);
            }
            if let Some(tool_collapsed) = &glyphs.tool_collapsed {
                self.glyphs.tool_collapsed.clone_from(tool_collapsed);
            }
            if let Some(tool_expanded) = &glyphs.tool_expanded {
                self.glyphs.tool_expanded.clone_from(tool_expanded);
            }
            if let Some(tool_ok) = &glyphs.tool_ok {
                self.glyphs.tool_ok.clone_from(tool_ok);
            }
            if let Some(tool_error) = &glyphs.tool_error {
                self.glyphs.tool_error.clone_from(tool_error);
            }
            if let Some(tool_running) = &glyphs.tool_running {
                self.glyphs.tool_running.clone_from(tool_running);
            }
            if let Some(status_separator) = &glyphs.status_separator {
                self.glyphs.status_separator.clone_from(status_separator);
            }
            if let Some(attachment) = &glyphs.attachment {
                self.glyphs.attachment.clone_from(attachment);
            }
            if let Some(search) = &glyphs.search {
                self.glyphs.search.clone_from(search);
            }
        }

        if let Some(hints) = &patch.hints {
            if let Some(enabled) = hints.enabled {
                self.hints.enabled = enabled;
            }
            if let Some(max_shows_per_hint) = hints.max_shows_per_hint {
                self.hints.max_shows_per_hint = max_shows_per_hint;
            }
            if let Some(cooldown_secs) = hints.cooldown_secs {
                self.hints.cooldown_secs = cooldown_secs;
            }
            if let Some(min_interval_secs) = hints.min_interval_secs {
                self.hints.min_interval_secs = min_interval_secs;
            }
        }
    }
}

fn apply_input_patch(target: &mut TuiInputConfig, patch: &TuiInputPatch) {
    if let Some(border) = patch.border {
        target.border = border;
    }
    if let Some(prompt) = &patch.prompt {
        target.prompt.clone_from(prompt);
    }
    if let Some(placeholder) = &patch.placeholder {
        target.placeholder.clone_from(placeholder);
    }
    if let Some(padding_x) = patch.padding_x {
        target.padding_x = padding_x;
    }
    if let Some(min_height) = patch.min_height {
        target.min_height = min_height;
    }
    if let Some(max_height) = patch.max_height {
        target.max_height = max_height;
    }
    if let Some(chord_timeout_ms) = patch.chord_timeout_ms {
        target.chord_timeout_ms = chord_timeout_ms.max(50);
    }
    if let Some(mouse) = &patch.mouse {
        if let Some(capture) = mouse.capture {
            target.mouse.capture = capture;
        }
        if let Some(scroll_lines) = mouse.scroll_lines {
            target.mouse.scroll_lines = scroll_lines.max(1);
        }
    }
    if let Some(paste) = &patch.paste {
        if let Some(fold_lines) = paste.fold_lines {
            target.paste.fold_lines = fold_lines;
        }
        if let Some(fold_chars) = paste.fold_chars {
            target.paste.fold_chars = fold_chars;
        }
    }
    if let Some(triggers) = &patch.triggers {
        if let Some(command) = triggers.command {
            target.triggers.command = command;
        }
        if let Some(shell) = triggers.shell {
            target.triggers.shell = shell;
        }
        if let Some(file) = triggers.file {
            target.triggers.file = file;
        }
        if let Some(skill) = triggers.skill {
            target.triggers.skill = skill;
        }
        if let Some(shell_inject_default) = triggers.shell_inject_default {
            target.triggers.shell_inject_default = shell_inject_default;
        }
    }
}

/// Serializable TOML TUI preset definition supporting optional inheritance from a built-in preset
/// or another preset file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPresetFile {
    /// Optional parent built-in preset name (see [`builtin_tui_preset_names`]) or relative /
    /// absolute path to another preset TOML file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inherits: Option<String>,
    /// Partial layout overrides (`[layout]`).
    pub layout: Option<TuiLayoutPatch>,
    /// Partial input overrides (`[input]`).
    pub input: Option<TuiInputPatch>,
    /// Partial chrome overrides (`[chrome]`).
    pub chrome: Option<TuiChromePatch>,
    /// Partial glyph overrides (`[glyphs]`).
    pub glyphs: Option<TuiGlyphsPatch>,
    /// Partial contextual hint overrides (`[hints]`).
    pub hints: Option<TuiHintsPatch>,
}

impl TuiPresetFile {
    fn into_patch(self) -> TuiConfigPatch {
        TuiConfigPatch {
            preset: None,
            layout: self.layout,
            input: self.input,
            chrome: self.chrome,
            glyphs: self.glyphs,
            hints: self.hints,
        }
    }
}

/// Returns the names of all built-in TUI presets.
#[must_use]
pub const fn builtin_tui_preset_names() -> &'static [&'static str] {
    BUILTIN_TUI_PRESET_NAMES
}

/// Returns a built-in TUI preset patch by name, or `None` if unknown.
#[must_use]
pub fn load_builtin_tui_preset(name: &str) -> Option<TuiConfigPatch> {
    let raw = match name.trim().to_ascii_lowercase().as_str() {
        "default" => DEFAULT_TUI_PRESET_TOML,
        "ascii" => ASCII_TUI_PRESET_TOML,
        "nerd" => NERD_TUI_PRESET_TOML,
        "compact" => COMPACT_TUI_PRESET_TOML,
        _ => return None,
    };
    Some(
        load_tui_preset_from_toml(raw)
            .expect("bundled built-in TUI preset TOML must parse and resolve cleanly"),
    )
}

/// Parses a TOML TUI preset document, resolving any optional `inherits` chain.
pub fn load_tui_preset_from_toml(input: &str) -> Result<TuiConfigPatch> {
    load_inherited_toml::<TuiPresetLoader>(input)
}

/// Loads a TOML TUI preset file from disk, resolving `inherits` against built-in presets or
/// relative / absolute preset file paths with cycle detection.
pub fn load_tui_preset_file(path: impl AsRef<Path>) -> Result<TuiConfigPatch> {
    load_inherited_file::<TuiPresetLoader>(path.as_ref())
}

struct TuiPresetLoader;

impl InheritedToml for TuiPresetLoader {
    type Spec = TuiPresetFile;
    type Output = TuiConfigPatch;
    const KIND: &'static str = "TUI preset";

    fn parent_ref(spec: &Self::Spec) -> Option<&str> {
        spec.inherits.as_deref()
    }

    fn load_builtin(name: &str) -> Option<Self::Output> {
        load_builtin_tui_preset(name)
    }

    fn default_base() -> Self::Output {
        TuiConfigPatch::default()
    }

    fn apply(mut base: Self::Output, spec: Self::Spec) -> Result<Self::Output> {
        base.merge(spec.into_patch());
        Ok(base)
    }
}

/// Resolves the effective [`TuiConfig`] using 4-layer precedence:
/// `tui/default.toml` < `theme_defaults` < `preset_patch` < `user_overrides`.
#[must_use]
pub fn resolve_tui_config(
    theme_defaults: Option<&TuiConfigPatch>,
    preset_patch: Option<&TuiConfigPatch>,
    user_overrides: &TuiConfigPatch,
) -> TuiConfig {
    let mut config = TuiConfig::default();
    if let Some(theme_patch) = theme_defaults {
        config.apply(theme_patch);
    }
    if let Some(preset) = preset_patch {
        config.apply(preset);
    }
    config.apply(user_overrides);
    config
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::{
        Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig, TuiConfig,
        TuiConfigPatch, TuiGlyphsConfig, TuiHintsConfig, TuiInputConfig, TuiLayoutConfig,
        builtin_tui_preset_names, load_builtin_tui_preset, load_tui_preset_file,
        load_tui_preset_from_toml, resolve_tui_config,
    };

    #[test]
    fn defaults_match_minimal_chrome_and_layout() {
        let cfg = TuiConfig::default();
        assert_eq!(
            cfg,
            resolve_tui_config(None, None, &TuiConfigPatch::default())
        );
        assert_eq!(cfg.layout, TuiLayoutConfig::default());
        assert_eq!(cfg.input, TuiInputConfig::default());
        assert_eq!(cfg.chrome, TuiChromeConfig::default());
        assert_eq!(cfg.glyphs, TuiGlyphsConfig::default());
        assert_eq!(cfg.hints, TuiHintsConfig::default());
        assert!(cfg.hints.enabled);
        assert_eq!(cfg.hints.max_shows_per_hint, 3);
        assert_eq!(cfg.hints.cooldown_secs, 86_400);
        assert_eq!(cfg.hints.min_interval_secs, 300);
        assert_eq!(
            cfg.layout.slots,
            vec![
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ]
        );
        assert_eq!(cfg.layout.padding_x, 0);
        assert_eq!(cfg.input.border, InputBorderStyle::TopBottom);
        assert_eq!(cfg.input.prompt, "❯ ");
        assert_eq!(cfg.input.placeholder, "Ask anything... (/help)");
        assert_eq!(cfg.input.padding_x, 0);
        assert_eq!(cfg.input.min_height, 1);
        assert_eq!(cfg.input.max_height, 6);
        assert!(cfg.input.mouse.capture);
        assert_eq!(cfg.input.mouse.scroll_lines, 3);
        assert_eq!(cfg.input.paste.fold_lines, 8);
        assert_eq!(cfg.input.paste.fold_chars, 500);
        assert_eq!(cfg.input.triggers.command, '/');
        assert_eq!(cfg.input.triggers.shell, '!');
        assert_eq!(cfg.input.triggers.file, '@');
        assert_eq!(cfg.input.triggers.skill, '$');
        assert!(cfg.input.triggers.shell_inject_default);
        assert!(!cfg.chrome.transcript_border);
        assert_eq!(cfg.chrome.message_style, MessageStyle::Prompt);
        assert_eq!(cfg.chrome.tool_style, ToolStyle::Compact);
        assert_eq!(cfg.chrome.density, Density::Normal);
        assert!(!cfg.chrome.show_dividers);
        assert!(cfg.chrome.activity_indicator);
        assert_eq!(cfg.glyphs.accent_bar, "▎ ");
        assert_eq!(cfg.glyphs.tool_collapsed, "▸");
        assert_eq!(cfg.glyphs.tool_expanded, "▾");
        assert_eq!(cfg.glyphs.tool_ok, "✓");
        assert_eq!(cfg.glyphs.tool_error, "✗");
        assert_eq!(cfg.glyphs.tool_running, "⋯");
        assert_eq!(cfg.glyphs.status_separator, " · ");
    }

    #[test]
    fn builtin_presets_load_and_layer_cleanly() {
        assert_eq!(
            builtin_tui_preset_names(),
            &["default", "ascii", "nerd", "compact"]
        );
        assert!(load_builtin_tui_preset("unknown").is_none());

        let cases = [
            ("default", "❯ ", "▎ ", "▸", "▾", " · ", 0, Density::Normal),
            ("ascii", "> ", "| ", ">", "v", " | ", 0, Density::Normal),
            (" ASCII ", "> ", "| ", ">", "v", " | ", 0, Density::Normal),
            (
                "nerd",
                "❯ ",
                "▎ ",
                "\u{f196}",
                "\u{f147}",
                " \u{e0b1} ",
                0,
                Density::Normal,
            ),
            ("compact", "❯ ", "▎ ", "▸", "▾", " · ", 0, Density::Compact),
        ];

        for (name, prompt, accent_bar, tool_collapsed, tool_expanded, sep, padding_x, density) in
            cases
        {
            let patch = load_builtin_tui_preset(name).expect("built-in preset should load");
            let resolved = resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default());
            assert_eq!(resolved.input.prompt, prompt, "{name}");
            assert_eq!(resolved.glyphs.accent_bar, accent_bar, "{name}");
            assert_eq!(resolved.glyphs.tool_collapsed, tool_collapsed, "{name}");
            assert_eq!(resolved.glyphs.tool_expanded, tool_expanded, "{name}");
            assert_eq!(resolved.glyphs.status_separator, sep, "{name}");
            assert!(resolved.glyphs.is_default_tool_running(), "{name}");
            assert_eq!(resolved.layout.padding_x, padding_x, "{name}");
            assert_eq!(resolved.chrome.density, density, "{name}");
        }

        for custom_glyph in ["*", "\u{f110}"] {
            let custom = TuiGlyphsConfig {
                tool_running: custom_glyph.into(),
                ..TuiGlyphsConfig::default()
            };
            assert!(!custom.is_default_tool_running(), "{custom_glyph}");
        }
    }

    #[test]
    fn user_overrides_take_precedence_over_preset_and_theme_defaults() {
        let theme_toml = indoc! {r#"
            [layout]
            slots = ["header", "transcript", "input", "statusline"]
            padding_x = 2

            [input]
            border = "rounded"
            prompt = "> "

            [chrome]
            density = "relaxed"
            tool_style = "card"
        "#};
        let user_toml = indoc! {r#"
            [input]
            border = "none"

            [chrome]
            activity_indicator = false

            [glyphs]
            tool_ok = "OK"
        "#};

        let theme_patch: TuiConfigPatch =
            toml::from_str(theme_toml).expect("theme tui patch should parse");
        let preset_patch = load_builtin_tui_preset("compact").expect("compact preset should load");
        let user_patch: TuiConfigPatch =
            toml::from_str(user_toml).expect("user tui patch should parse");

        let resolved = resolve_tui_config(Some(&theme_patch), Some(&preset_patch), &user_patch);
        // Layer 1 (tui/default.toml): untouched fields stay at default.
        assert_eq!(resolved.glyphs.tool_collapsed, "▸");
        // Layer 2 (theme [tui]): fields not overridden by preset or user win over default.
        assert_eq!(
            resolved.layout.slots,
            vec![
                LayoutSlot::Header,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ]
        );
        assert_eq!(resolved.input.prompt, "> ");
        assert_eq!(resolved.chrome.tool_style, ToolStyle::Card);
        // Layer 3 (preset): overrides theme [tui].
        assert_eq!(resolved.layout.padding_x, 0);
        assert_eq!(resolved.chrome.density, Density::Compact);
        // Layer 4 (user [tui.*]): overrides preset and theme.
        assert_eq!(resolved.input.border, InputBorderStyle::None);
        assert!(!resolved.chrome.activity_indicator);
        assert_eq!(resolved.glyphs.tool_ok, "OK");
    }

    #[test]
    fn load_tui_preset_inherits_builtin_relative_absolute_and_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base_path = dir.path().join("base.toml");
        let rel_child = dir.path().join("rel-child.toml");
        let abs_child = dir.path().join("abs-child.toml");
        let cycle_a = dir.path().join("cycle-a.toml");
        let cycle_b = dir.path().join("cycle-b.toml");

        std::fs::write(
            &base_path,
            indoc! {r#"
                inherits = "ascii"

                [chrome]
                density = "compact"
            "#},
        )
        .expect("write base.toml");
        std::fs::write(
            &rel_child,
            indoc! {r#"
                inherits = "base.toml"

                [glyphs]
                tool_ok = "YES"
            "#},
        )
        .expect("write rel-child.toml");
        let base = base_path.display().to_string();
        std::fs::write(
            &abs_child,
            formatdoc! {r#"
                inherits = {base:?}

                [input]
                prompt = ">> "
            "#},
        )
        .expect("write abs-child.toml");
        std::fs::write(
            &cycle_a,
            indoc! {r#"
                inherits = "cycle-b.toml"
            "#},
        )
        .expect("write cycle-a.toml");
        std::fs::write(
            &cycle_b,
            indoc! {r#"
                inherits = "cycle-a.toml"
            "#},
        )
        .expect("write cycle-b.toml");

        let rel_resolved = resolve_tui_config(
            None,
            Some(&load_tui_preset_file(&rel_child).expect("relative inherits should load")),
            &TuiConfigPatch::default(),
        );
        assert_eq!(rel_resolved.glyphs.accent_bar, "| ");
        assert_eq!(rel_resolved.chrome.density, Density::Compact);
        assert_eq!(rel_resolved.glyphs.tool_ok, "YES");

        let abs_resolved = resolve_tui_config(
            None,
            Some(&load_tui_preset_file(&abs_child).expect("absolute inherits should load")),
            &TuiConfigPatch::default(),
        );
        assert_eq!(abs_resolved.glyphs.accent_bar, "| ");
        assert_eq!(abs_resolved.input.prompt, ">> ");

        let cycle_err = load_tui_preset_file(&cycle_a).unwrap_err();
        assert!(cycle_err.to_string().contains("cycle"));

        let self_cycle = dir.path().join("self-cycle.toml");
        std::fs::write(
            &self_cycle,
            indoc! {r#"
                inherits = "self-cycle.toml"
            "#},
        )
        .expect("write self-cycle.toml");
        let self_cycle_err = load_tui_preset_file(&self_cycle).unwrap_err();
        assert!(self_cycle_err.to_string().contains("cycle"));

        let missing_parent_err = load_tui_preset_from_toml(indoc! {r#"
            inherits = "missing-parent.toml"
        "#})
        .unwrap_err();
        assert!(
            missing_parent_err
                .to_string()
                .contains("unknown inherited TUI preset")
        );

        let unreadable_err = load_tui_preset_file(dir.path().join("nope.toml")).unwrap_err();
        assert!(
            unreadable_err
                .to_string()
                .contains("failed to read TUI preset file")
        );
    }

    #[test]
    fn tui_config_rejects_unknown_fields() {
        let valid = toml::to_string(&TuiConfig::default()).expect("serialize default TuiConfig");

        let top_level_unknown = format!("{valid}\nextra_top_level = true\n");
        let err = toml::from_str::<TuiConfig>(&top_level_unknown)
            .expect_err("unknown top-level field must be rejected");
        assert!(err.to_string().contains("unknown field"));

        let nested_unknown = valid.replace("[layout]\n", "[layout]\nextra_nested = 1\n");
        let err = toml::from_str::<TuiConfig>(&nested_unknown)
            .expect_err("unknown nested field must be rejected");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn hints_overrides_apply_from_preset_and_user_patch() {
        let preset = load_tui_preset_from_toml(indoc! {r"
            [hints]
            max_shows_per_hint = 5
            cooldown_secs = 3600
        "})
        .expect("preset with hints should parse");
        let user: TuiConfigPatch = toml::from_str(indoc! {r"
            [hints]
            enabled = false
            min_interval_secs = 60
        "})
        .expect("user hints patch should parse");

        let resolved = resolve_tui_config(None, Some(&preset), &user);
        assert!(!resolved.hints.enabled);
        assert_eq!(resolved.hints.max_shows_per_hint, 5);
        assert_eq!(resolved.hints.cooldown_secs, 3600);
        assert_eq!(resolved.hints.min_interval_secs, 60);
    }

    #[test]
    fn chord_timeout_ms_defaults_overrides_and_clamps_to_minimum() {
        assert_eq!(TuiConfig::default().input.chord_timeout_ms, 500);

        let custom: TuiConfigPatch = toml::from_str(indoc! {r"
            [input]
            chord_timeout_ms = 750
        "})
        .expect("custom chord_timeout_ms patch should parse");
        let resolved = resolve_tui_config(None, None, &custom);
        assert_eq!(resolved.input.chord_timeout_ms, 750);

        let clamped_patch: TuiConfigPatch = toml::from_str(indoc! {r"
            [input]
            chord_timeout_ms = 10
        "})
        .expect("small chord_timeout_ms patch should parse");
        let clamped = resolve_tui_config(None, None, &clamped_patch);
        assert_eq!(clamped.input.chord_timeout_ms, 50);
    }
}
