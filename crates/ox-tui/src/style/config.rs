//! Declarative TUI layout, input, chrome, and glyph configuration and preset loading.

use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::style::loader::{InheritedToml, load_inherited_file, load_inherited_toml};
use crate::style::patch::serialize_prefix_entries;
pub use crate::style::patch::{
    Density, GlyphFrames, InputBorderStyle, LayoutSlot, MessagePrefix, TuiChromePatch,
    TuiConfigPatch, TuiGlyphsPatch, TuiHintsPatch, TuiInputPatch, TuiLayoutPatch, TuiMousePatch,
    TuiPastePatch, TuiPrefixesPatch, TuiTriggerPatch,
};

const BUILTIN_TUI_PRESET_NAMES: &[&str] = &["default", "ascii", "nerd"];
const DEFAULT_TUI_PRESET_TOML: &str = include_str!("../../tui/default.toml");
const ASCII_TUI_PRESET_TOML: &str = include_str!("../../tui/ascii.toml");
const NERD_TUI_PRESET_TOML: &str = include_str!("../../tui/nerd.toml");

static DEFAULT_TUI_CONFIG: LazyLock<TuiConfig> = LazyLock::new(|| {
    toml::from_str(DEFAULT_TUI_PRESET_TOML)
        .expect("bundled default TUI preset TOML must be valid and complete")
});

static DEFAULT_PRESET_PATCH: LazyLock<TuiConfigPatch> = LazyLock::new(|| {
    load_tui_preset_from_toml(DEFAULT_TUI_PRESET_TOML)
        .expect("bundled default TUI preset TOML must parse and resolve cleanly")
});

static ASCII_PRESET_PATCH: LazyLock<TuiConfigPatch> = LazyLock::new(|| {
    load_tui_preset_from_toml(ASCII_TUI_PRESET_TOML)
        .expect("bundled ascii TUI preset TOML must parse and resolve cleanly")
});

static NERD_PRESET_PATCH: LazyLock<TuiConfigPatch> = LazyLock::new(|| {
    load_tui_preset_from_toml(NERD_TUI_PRESET_TOML)
        .expect("bundled nerd TUI preset TOML must parse and resolve cleanly")
});

/// Resolved vertical layout settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutConfig {
    /// Ordered list of vertical slots to render.
    pub slots: Vec<LayoutSlot>,
}

impl Default for TuiLayoutConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.layout.clone()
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
        DEFAULT_TUI_CONFIG.input.mouse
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
        DEFAULT_TUI_CONFIG.input.paste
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
        DEFAULT_TUI_CONFIG.input.triggers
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
        DEFAULT_TUI_CONFIG.input.clone()
    }
}

/// Resolved per-role message prefixes for the TUI transcript (`[chrome.prefixes]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPrefixesConfig {
    /// Prefix for user prompts.
    pub user: MessagePrefix,
    /// Prefix for model reasoning blocks.
    pub thinking: MessagePrefix,
    /// Prefix for assistant responses.
    pub assistant: MessagePrefix,
    /// Prefix for system notices and harness errors.
    pub system: MessagePrefix,
}

impl Default for TuiPrefixesConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.chrome.prefixes.clone()
    }
}

impl TuiPrefixesConfig {
    /// Returns `true` when every configured message prefix uses only 7-bit ASCII characters.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        self.user.is_ascii()
            && self.thinking.is_ascii()
            && self.assistant.is_ascii()
            && self.system.is_ascii()
    }
}

impl Serialize for TuiPrefixesConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_prefix_entries(
            [
                ("user", Some(&self.user)),
                ("thinking", Some(&self.thinking)),
                ("assistant", Some(&self.assistant)),
                ("system", Some(&self.system)),
            ],
            serializer,
        )
    }
}

/// Resolved visual chrome settings for the TUI transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromeConfig {
    /// Vertical spacing density between transcript entries.
    pub density: Density,
    /// Whether to show the live activity indicator row above the input box while busy.
    pub activity_indicator: bool,
    /// Per-role message prefixes (`[chrome.prefixes]`).
    pub prefixes: TuiPrefixesConfig,
}

impl Default for TuiChromeConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.chrome.clone()
    }
}

/// Resolved glyph and icon overrides for the TUI transcript and statusline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsConfig {
    /// Fold marker for collapsed thinking blocks and tool calls.
    pub tool_collapsed: String,
    /// Fold marker for expanded tool calls.
    pub tool_expanded: String,
    /// Status icon for successful tool calls.
    pub tool_ok: String,
    /// Status icon for failed tool calls.
    pub tool_error: String,
    /// Spinner glyph or ordered animation frames used by the activity indicator and inherited by
    /// running tool calls and subagents.
    pub spinner: GlyphFrames,
    /// Optional override for running tool calls and subagents (inherits [`Self::spinner`] when
    /// unset or empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_running: Option<GlyphFrames>,
    /// Separator placed between statusline and header segments.
    pub status_separator: String,
    /// Icon prefix rendered before pending attachment chips.
    pub attachment: String,
    /// Search input icon shown in the command palette.
    pub search: String,
}

impl Default for TuiGlyphsConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.glyphs.clone()
    }
}

impl TuiGlyphsConfig {
    /// Returns `true` when every configured glyph uses only 7-bit ASCII characters.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        self.tool_collapsed.is_ascii()
            && self.tool_expanded.is_ascii()
            && self.tool_ok.is_ascii()
            && self.tool_error.is_ascii()
            && self.spinner.is_ascii()
            && self.tool_running.as_ref().is_none_or(GlyphFrames::is_ascii)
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

        fn has_pua_frames(frames: &GlyphFrames) -> bool {
            match frames {
                GlyphFrames::Single(frame) => has_pua(frame),
                GlyphFrames::Frames(list) => list.iter().any(|frame| has_pua(frame)),
            }
        }

        has_pua(&self.tool_collapsed)
            || has_pua(&self.tool_expanded)
            || has_pua(&self.tool_ok)
            || has_pua(&self.tool_error)
            || has_pua_frames(&self.spinner)
            || self.tool_running.as_ref().is_some_and(has_pua_frames)
            || has_pua(&self.status_separator)
            || has_pua(&self.attachment)
            || has_pua(&self.search)
    }

    /// Returns the spinner glyph for `tick`, falling back to `"..."` when `spinner` is empty.
    #[must_use]
    pub fn spinner_frame(&self, tick: usize) -> &str {
        self.spinner.frame(tick).unwrap_or("...")
    }

    /// Returns the running tool / subagent glyph for `tick`, inheriting [`Self::spinner_frame`]
    /// when `tool_running` is unset or empty.
    #[must_use]
    pub fn tool_running_frame(&self, tick: usize) -> &str {
        self.tool_running
            .as_ref()
            .and_then(|frames| frames.frame(tick))
            .unwrap_or_else(|| self.spinner_frame(tick))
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
        DEFAULT_TUI_CONFIG.hints
    }
}

/// Resolved declarative TUI layout, input, chrome, glyph, and hint configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    /// Vertical slot ordering.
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
        DEFAULT_TUI_CONFIG.clone()
    }
}

macro_rules! apply_fields {
    ($target:expr, $patch:expr, copy: [$($field:ident),* $(,)?]) => {
        $(
            if let Some(value) = $patch.$field {
                $target.$field = value;
            }
        )*
    };
    ($target:expr, $patch:expr, clone: [$($field:ident),* $(,)?]) => {
        $(
            if let Some(value) = &$patch.$field {
                $target.$field.clone_from(value);
            }
        )*
    };
}

impl TuiConfig {
    /// Applies every set field from `patch` onto `self`.
    pub fn apply(&mut self, patch: &TuiConfigPatch) {
        if let Some(layout) = &patch.layout
            && let Some(slots) = &layout.slots
        {
            self.layout.slots.clone_from(slots);
        }

        if let Some(input) = &patch.input {
            apply_input_patch(&mut self.input, input);
        }

        if let Some(chrome) = &patch.chrome {
            apply_chrome_patch(&mut self.chrome, chrome);
        }

        if let Some(glyphs) = &patch.glyphs {
            apply_fields!(
                self.glyphs,
                glyphs,
                clone: [
                    tool_collapsed,
                    tool_expanded,
                    tool_ok,
                    tool_error,
                    spinner,
                    status_separator,
                    attachment,
                    search,
                ]
            );
            if let Some(tool_running) = &glyphs.tool_running {
                self.glyphs.tool_running = Some(tool_running.clone());
            }
        }

        if let Some(hints) = &patch.hints {
            apply_fields!(
                self.hints,
                hints,
                copy: [enabled, max_shows_per_hint, cooldown_secs, min_interval_secs]
            );
        }
    }
}

fn apply_input_patch(target: &mut TuiInputConfig, patch: &TuiInputPatch) {
    apply_fields!(target, patch, copy: [border, min_height, max_height]);
    apply_fields!(target, patch, clone: [prompt, placeholder]);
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
        apply_fields!(target.paste, paste, copy: [fold_lines, fold_chars]);
    }
    if let Some(triggers) = &patch.triggers {
        apply_fields!(
            target.triggers,
            triggers,
            copy: [command, shell, file, skill, shell_inject_default]
        );
    }
}

fn apply_chrome_patch(target: &mut TuiChromeConfig, patch: &TuiChromePatch) {
    apply_fields!(target, patch, copy: [density, activity_indicator]);
    if let Some(prefixes) = &patch.prefixes {
        apply_fields!(
            target.prefixes,
            prefixes,
            clone: [user, thinking, assistant, system]
        );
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
    let cached = match name.trim().to_ascii_lowercase().as_str() {
        "default" => &*DEFAULT_PRESET_PATCH,
        "ascii" => &*ASCII_PRESET_PATCH,
        "nerd" => &*NERD_PRESET_PATCH,
        _ => return None,
    };
    Some(cached.clone())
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
mod tests;
