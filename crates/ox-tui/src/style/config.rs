//! Declarative TUI layout, input, chrome, and glyph configuration and preset loading.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context as _, Result};
use ox_core::config::deep_merge_table;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr as _;

use crate::style::loader::{InheritedToml, load_inherited_file, load_inherited_toml};

const BUILTIN_TUI_PRESET_NAMES: &[&str] = &["default", "ascii", "nerd"];
const DEFAULT_TUI_PRESET_TOML: &str = include_str!("../../tui/default.toml");
const ASCII_TUI_PRESET_TOML: &str = include_str!("../../tui/ascii.toml");
const NERD_TUI_PRESET_TOML: &str = include_str!("../../tui/nerd.toml");

static DEFAULT_TUI_TABLE: LazyLock<toml::Table> = LazyLock::new(|| {
    toml::from_str(DEFAULT_TUI_PRESET_TOML).expect("bundled default TUI preset TOML must be valid")
});

static DEFAULT_TUI_CONFIG: LazyLock<TuiConfig> = LazyLock::new(|| {
    toml::from_str(DEFAULT_TUI_PRESET_TOML)
        .expect("bundled default TUI preset TOML must be valid and complete")
});

static ASCII_PRESET_TABLE: LazyLock<toml::Table> = LazyLock::new(|| {
    load_tui_preset_from_toml(ASCII_TUI_PRESET_TOML)
        .expect("bundled ascii TUI preset TOML must parse and resolve cleanly")
});

static NERD_PRESET_TABLE: LazyLock<toml::Table> = LazyLock::new(|| {
    load_tui_preset_from_toml(NERD_TUI_PRESET_TOML)
        .expect("bundled nerd TUI preset TOML must parse and resolve cleanly")
});

/// Named vertical slot rendered in the TUI layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutSlot {
    /// Single-row header bar showing model and workspace info.
    Header,
    /// Scrollable conversation transcript.
    Transcript,
    /// Multi-line prompt input box.
    Input,
    /// Single-row statusline bar.
    Statusline,
    /// Single-row keybinding hints bar.
    Hints,
}

/// Border style for the TUI prompt input box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBorderStyle {
    /// Hairline horizontal rules above and below the input area.
    #[default]
    TopBottom,
    /// Full rounded box border.
    Rounded,
    /// No border around the input area.
    None,
}

/// First-line and continuation prefix for a transcript message role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum MessagePrefix {
    /// Single string prefix for the first line.
    ///
    /// Continuation lines default to hanging-indent spaces matching the display width of the
    /// first-line prefix, or `""` when empty.
    Simple(String),
    /// Explicit first-line and optional continuation prefix.
    ///
    /// When `continuation` is omitted, continuation lines default to hanging-indent spaces
    /// matching the display width of `first`, or `""` when `first` is empty.
    Detailed {
        /// Prefix prepended to the first visual row of the message.
        first: String,
        /// Optional prefix prepended to wrapped and subsequent rows.
        #[serde(skip_serializing_if = "Option::is_none")]
        continuation: Option<String>,
    },
}

impl MessagePrefix {
    /// Creates a simple first-line prefix whose continuation lines hang-indent to match its width.
    #[must_use]
    pub fn simple(first: impl Into<String>) -> Self {
        Self::Simple(first.into())
    }

    /// Creates a detailed prefix with explicit first-line and continuation strings.
    #[must_use]
    pub fn detailed(first: impl Into<String>, continuation: impl Into<String>) -> Self {
        Self::Detailed {
            first: first.into(),
            continuation: Some(continuation.into()),
        }
    }

    /// Creates a repeating rail prefix where both first and continuation lines use `glyph`.
    #[must_use]
    pub fn rail(glyph: impl Into<String>) -> Self {
        let glyph = glyph.into();
        Self::Detailed {
            first: glyph.clone(),
            continuation: Some(glyph),
        }
    }

    /// Returns the prefix string prepended to the first visual row.
    #[must_use]
    pub fn first(&self) -> &str {
        match self {
            Self::Simple(first) | Self::Detailed { first, .. } => first.as_str(),
        }
    }

    /// Returns the prefix string prepended to wrapped and subsequent visual rows.
    ///
    /// When no explicit continuation is configured, returns `""` for an empty first-line prefix
    /// and hanging-indent spaces matching the display width of `first` otherwise.
    #[must_use]
    pub fn continuation(&self) -> Cow<'_, str> {
        match self {
            Self::Detailed {
                continuation: Some(continuation),
                ..
            } => Cow::Borrowed(continuation.as_str()),
            Self::Simple(first)
            | Self::Detailed {
                first,
                continuation: None,
            } => {
                if first.is_empty() {
                    Cow::Borrowed("")
                } else {
                    Cow::Owned(" ".repeat(first.width()))
                }
            }
        }
    }

    /// Returns `true` when both first-line and continuation prefixes are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.first().is_empty() && self.continuation().is_empty()
    }

    /// Returns the wider display column width between the first-line and continuation prefixes.
    #[must_use]
    pub fn max_width(&self) -> usize {
        self.first().width().max(self.continuation().width())
    }

    /// Returns the available content width in terminal columns after subtracting
    /// [`Self::max_width`], clamped to at least `1` when `inner_width > 0`.
    #[must_use]
    pub fn content_width(&self, inner_width: u16) -> u16 {
        if inner_width == 0 {
            return 0;
        }
        let gutter = u16::try_from(self.max_width()).unwrap_or(u16::MAX);
        inner_width.saturating_sub(gutter).max(1)
    }

    /// Returns `true` when all configured prefix strings use only 7-bit ASCII characters.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        match self {
            Self::Simple(first) => first.is_ascii(),
            Self::Detailed {
                first,
                continuation,
            } => first.is_ascii() && continuation.as_deref().is_none_or(str::is_ascii),
        }
    }
}

impl From<String> for MessagePrefix {
    fn from(value: String) -> Self {
        Self::Simple(value)
    }
}

impl From<&str> for MessagePrefix {
    fn from(value: &str) -> Self {
        Self::Simple(value.to_owned())
    }
}

/// Vertical spacing density between transcript entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    /// No blank lines between entries.
    Compact,
    /// One blank line between entries.
    #[default]
    Normal,
}

/// Single static glyph or ordered list of animation frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GlyphFrames {
    /// Static single glyph rendered across all ticks.
    Single(String),
    /// Ordered frame sequence cycled on each spinner tick.
    Frames(Vec<String>),
}

impl GlyphFrames {
    /// Returns `true` when no non-empty frame is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Single(frame) => frame.is_empty(),
            Self::Frames(frames) => frames.iter().all(String::is_empty),
        }
    }

    /// Returns the frame for `tick`, or `None` when no non-empty frame is configured.
    #[must_use]
    pub fn frame(&self, tick: usize) -> Option<&str> {
        match self {
            Self::Single(frame) => (!frame.is_empty()).then_some(frame.as_str()),
            Self::Frames(frames) => {
                let count = frames.iter().filter(|frame| !frame.is_empty()).count();
                if count == 0 {
                    return None;
                }
                frames
                    .iter()
                    .filter(|frame| !frame.is_empty())
                    .nth(tick % count)
                    .map(String::as_str)
            }
        }
    }

    /// Returns `true` when every configured frame uses only 7-bit ASCII characters.
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        match self {
            Self::Single(frame) => frame.is_ascii(),
            Self::Frames(frames) => frames.iter().all(|frame| frame.is_ascii()),
        }
    }
}

impl From<String> for GlyphFrames {
    fn from(value: String) -> Self {
        Self::Single(value)
    }
}

impl From<&str> for GlyphFrames {
    fn from(value: &str) -> Self {
        Self::Single(value.to_owned())
    }
}

impl From<Vec<String>> for GlyphFrames {
    fn from(value: Vec<String>) -> Self {
        Self::Frames(value)
    }
}

/// Resolved layout settings for the TUI (`[layout]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutConfig {
    /// Ordered list of vertical slots to render.
    pub slots: Vec<LayoutSlot>,
    /// Whether to open the right-hand `/diff` side pane by default on wide terminals.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff_pane: bool,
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
        use serde::ser::SerializeMap as _;

        let entries = [
            ("user", &self.user),
            ("thinking", &self.thinking),
            ("assistant", &self.assistant),
            ("system", &self.system),
        ];
        let mut map = serializer.serialize_map(Some(entries.len()))?;
        // Emit scalar (`Simple`) entries before table (`Detailed`) entries so TOML serializers
        // never fail with `ValueAfterTable`.
        for &(key, value) in &entries {
            if matches!(value, MessagePrefix::Simple(_)) {
                map.serialize_entry(key, value)?;
            }
        }
        for &(key, value) in &entries {
            if matches!(value, MessagePrefix::Detailed { .. }) {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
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

/// Optional metadata segment rendered after the fixed status icon and task name in the
/// background task strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStripSegment {
    /// Resolved model display name (omitted for plugin tasks that have no model).
    Model,
    /// Compact elapsed duration since task start (frozen on completion).
    Elapsed,
    /// Live activity, latest output line, or task description filling remaining width.
    Summary,
}

/// Resolved background task strip settings for the TUI (`[tasks]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiTasksConfig {
    /// Ordered metadata segments rendered after the fixed status icon and task name.
    pub segments: Vec<TaskStripSegment>,
}

impl Default for TuiTasksConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.tasks.clone()
    }
}

/// Resolved declarative TUI layout, input, chrome, glyph, hint, and task strip configuration.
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
    /// Background task strip segment layout.
    pub tasks: TuiTasksConfig,
}

impl Default for TuiConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.clone()
    }
}

/// Returns the names of all built-in TUI presets.
pub const fn builtin_tui_preset_names() -> &'static [&'static str] {
    BUILTIN_TUI_PRESET_NAMES
}

/// Returns a built-in TUI preset TOML table by name, or `None` if unknown.
pub fn load_builtin_tui_preset(name: &str) -> Option<toml::Table> {
    let cached = match name.trim().to_ascii_lowercase().as_str() {
        "default" => &*DEFAULT_TUI_TABLE,
        "ascii" => &*ASCII_PRESET_TABLE,
        "nerd" => &*NERD_PRESET_TABLE,
        _ => return None,
    };
    Some(cached.clone())
}

/// Parses a TOML TUI preset document, resolving any optional `inherits` chain.
pub fn load_tui_preset_from_toml(input: &str) -> Result<toml::Table> {
    let table = load_inherited_toml::<TuiPresetLoader>(input)?;
    _ = resolve_tui_config(None, Some(&table), &toml::Table::new())
        .context("invalid TUI preset configuration")?;
    Ok(table)
}

/// Loads a TOML TUI preset file from disk, resolving `inherits` against built-in presets or
/// relative / absolute preset file paths with cycle detection.
pub fn load_tui_preset_file(path: impl AsRef<Path>) -> Result<toml::Table> {
    let table = load_inherited_file::<TuiPresetLoader>(path.as_ref())?;
    _ = resolve_tui_config(None, Some(&table), &toml::Table::new())
        .context("invalid TUI preset configuration")?;
    Ok(table)
}

struct TuiPresetLoader;

impl InheritedToml for TuiPresetLoader {
    const KIND: &'static str = "TUI preset";

    fn load_builtin(name: &str) -> Option<toml::Table> {
        load_builtin_tui_preset(name)
    }

    fn default_base() -> toml::Table {
        toml::Table::new()
    }

    fn merge(base: &mut toml::Table, overlay: toml::Table) {
        merge_tui_table(base, overlay);
    }
}

/// Deep-merges a `[tui]` overlay table into `base`, replacing leaf `chrome.prefixes.*` entries
/// atomically so a `{ first = "..." }` override does not inherit a stale `continuation` key.
pub(crate) fn merge_tui_table(base: &mut toml::Table, overlay: toml::Table) {
    if let (Some(toml::Value::Table(base_chrome)), Some(toml::Value::Table(overlay_chrome))) =
        (base.get_mut("chrome"), overlay.get("chrome"))
        && let (Some(toml::Value::Table(base_prefixes)), Some(toml::Value::Table(overlay_prefixes))) = (
            base_chrome.get_mut("prefixes"),
            overlay_chrome.get("prefixes"),
        )
    {
        for key in overlay_prefixes.keys() {
            _ = base_prefixes.remove(key);
        }
    }
    deep_merge_table(base, overlay);
}

/// Resolves the effective [`TuiConfig`] using 4-layer precedence:
/// `tui/default.toml` < `theme_defaults` < `preset` < `user_overrides`.
pub fn resolve_tui_config(
    theme_defaults: Option<&toml::Table>,
    preset: Option<&toml::Table>,
    user_overrides: &toml::Table,
) -> Result<TuiConfig> {
    let mut merged = DEFAULT_TUI_TABLE.clone();
    if let Some(theme_table) = theme_defaults {
        merge_tui_table(&mut merged, theme_table.clone());
    }
    if let Some(preset_table) = preset {
        merge_tui_table(&mut merged, preset_table.clone());
    }
    merge_tui_table(&mut merged, user_overrides.clone());

    let mut config: TuiConfig = toml::Value::Table(merged)
        .try_into()
        .context("invalid TUI configuration")?;
    config.input.chord_timeout_ms = config.input.chord_timeout_ms.max(50);
    config.input.mouse.scroll_lines = config.input.mouse.scroll_lines.max(1);
    let mut seen = Vec::with_capacity(config.tasks.segments.len());
    config.tasks.segments.retain(|seg| {
        if seen.contains(seg) {
            false
        } else {
            seen.push(*seg);
            true
        }
    });
    Ok(config)
}

#[cfg(test)]
mod tests;
