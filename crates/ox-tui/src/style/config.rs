//! Declarative TUI layout, input, chrome, and glyph configuration and preset loading.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use ox_core::attachments::media_type_matches;
use ox_core::config::deep_merge_table;
use ox_protocol::tui::TranscriptViewMode;
use serde::ser::SerializeMap as _;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr as _;

use crate::style::loader::{InheritedToml, load_inherited_file, load_inherited_toml};

#[cfg(test)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutSlot {
    Header,
    Transcript,
    Input,
    Statusline,
    Hints,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBorderStyle {
    #[default]
    TopBottom,
    Rounded,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum MessagePrefix {
    /// Continuation lines hang-indent to match the display width of the prefix, or `""` when empty.
    Simple(String),
    /// When `continuation` is `None`, continuation lines hang-indent to match `first`.
    Detailed {
        first: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        continuation: Option<String>,
    },
}

impl MessagePrefix {
    #[must_use]
    pub fn simple(first: impl Into<String>) -> Self {
        Self::Simple(first.into())
    }

    #[must_use]
    pub fn detailed(first: impl Into<String>, continuation: impl Into<String>) -> Self {
        Self::Detailed {
            first: first.into(),
            continuation: Some(continuation.into()),
        }
    }

    #[must_use]
    pub fn rail(glyph: impl Into<String>) -> Self {
        let glyph = glyph.into();
        Self::Detailed {
            first: glyph.clone(),
            continuation: Some(glyph),
        }
    }

    #[must_use]
    pub fn first(&self) -> &str {
        match self {
            Self::Simple(first) | Self::Detailed { first, .. } => first.as_str(),
        }
    }

    /// Defaults to hanging-indent spaces matching `first`'s display width (or `""` when empty)
    /// when unset.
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

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.first().is_empty() && self.continuation().is_empty()
    }

    #[must_use]
    pub fn max_width(&self) -> usize {
        self.first().width().max(self.continuation().width())
    }

    /// Remaining columns after subtracting [`Self::max_width`], clamped to at least `1` when
    /// `inner_width > 0`.
    #[must_use]
    pub fn content_width(&self, inner_width: u16) -> u16 {
        if inner_width == 0 {
            return 0;
        }
        let gutter = u16::try_from(self.max_width()).unwrap_or(u16::MAX);
        inner_width.saturating_sub(gutter).max(1)
    }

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    /// No blank lines between entries.
    Compact,
    /// One blank line between entries.
    #[default]
    Normal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GlyphFrames {
    Single(String),
    Frames(Vec<String>),
}

impl GlyphFrames {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Single(frame) => frame.is_empty(),
            Self::Frames(frames) => frames.iter().all(String::is_empty),
        }
    }

    /// Cycles over non-empty frames, returning `None` if all frames are empty.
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

    #[must_use]
    pub fn is_ascii(&self) -> bool {
        !self.any_frame(|frame| !frame.is_ascii())
    }

    fn any_frame(&self, mut pred: impl FnMut(&str) -> bool) -> bool {
        match self {
            Self::Single(frame) => pred(frame),
            Self::Frames(frames) => frames.iter().any(|frame| pred(frame)),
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

pub const DEFAULT_SIDE_BREAKPOINT: u16 = 100;
pub const DEFAULT_MIN_PRIMARY_COLS: u16 = 52;
pub const SIDE_DOCK_MIN_RATIO: f32 = 0.15;
pub const SIDE_DOCK_MAX_RATIO: f32 = 0.55;
pub const BOTTOM_DOCK_MIN_RATIO: f32 = 0.15;
pub const BOTTOM_DOCK_MAX_RATIO: f32 = 0.50;
pub const DEFAULT_LEFT_DOCK_RATIO: f32 = 0.24;
pub const DEFAULT_RIGHT_DOCK_RATIO: f32 = 0.42;
pub const DEFAULT_BOTTOM_DOCK_RATIO: f32 = 0.28;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockSlot {
    Left,
    Right,
    Bottom,
}

impl DockSlot {
    pub const ALL: [Self; 3] = [Self::Left, Self::Right, Self::Bottom];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Bottom => "bottom",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Bottom => "Bottom",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_horizontal_split(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    #[must_use]
    pub const fn min_ratio(self) -> f32 {
        match self {
            Self::Left | Self::Right => SIDE_DOCK_MIN_RATIO,
            Self::Bottom => BOTTOM_DOCK_MIN_RATIO,
        }
    }

    #[must_use]
    pub const fn max_ratio(self) -> f32 {
        match self {
            Self::Left | Self::Right => SIDE_DOCK_MAX_RATIO,
            Self::Bottom => BOTTOM_DOCK_MAX_RATIO,
        }
    }

    #[must_use]
    pub const fn default_ratio(self) -> f32 {
        match self {
            Self::Left => DEFAULT_LEFT_DOCK_RATIO,
            Self::Right => DEFAULT_RIGHT_DOCK_RATIO,
            Self::Bottom => DEFAULT_BOTTOM_DOCK_RATIO,
        }
    }

    #[must_use]
    pub fn clamp_ratio(self, ratio: f32) -> f32 {
        if !ratio.is_finite() {
            return self.default_ratio();
        }
        ratio.clamp(self.min_ratio(), self.max_ratio())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiDockSlotConfig {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub open: bool,
    pub ratio: f32,
}

const fn default_left_dock_config() -> TuiDockSlotConfig {
    TuiDockSlotConfig {
        open: false,
        ratio: DEFAULT_LEFT_DOCK_RATIO,
    }
}

const fn default_right_dock_config() -> TuiDockSlotConfig {
    TuiDockSlotConfig {
        open: false,
        ratio: DEFAULT_RIGHT_DOCK_RATIO,
    }
}

const fn default_bottom_dock_config() -> TuiDockSlotConfig {
    TuiDockSlotConfig {
        open: false,
        ratio: DEFAULT_BOTTOM_DOCK_RATIO,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiDocksConfig {
    #[serde(default = "default_left_dock_config")]
    pub left: TuiDockSlotConfig,
    #[serde(default = "default_right_dock_config")]
    pub right: TuiDockSlotConfig,
    #[serde(default = "default_bottom_dock_config")]
    pub bottom: TuiDockSlotConfig,
}

impl Default for TuiDocksConfig {
    fn default() -> Self {
        Self {
            left: default_left_dock_config(),
            right: default_right_dock_config(),
            bottom: default_bottom_dock_config(),
        }
    }
}

impl TuiDocksConfig {
    #[must_use]
    pub const fn slot(&self, slot: DockSlot) -> TuiDockSlotConfig {
        match slot {
            DockSlot::Left => self.left,
            DockSlot::Right => self.right,
            DockSlot::Bottom => self.bottom,
        }
    }
}

const fn default_agents_slot() -> DockSlot {
    DockSlot::Right
}

const fn default_side_chat_slot() -> DockSlot {
    DockSlot::Right
}

const fn default_diff_slot() -> DockSlot {
    DockSlot::Right
}

const fn default_sessions_slot() -> DockSlot {
    DockSlot::Right
}

const fn default_plugin_view_slot() -> DockSlot {
    DockSlot::Bottom
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPanePlacementConfig {
    #[serde(default = "default_agents_slot")]
    pub agents: DockSlot,
    #[serde(default = "default_side_chat_slot")]
    pub side_chat: DockSlot,
    #[serde(default = "default_diff_slot")]
    pub diff: DockSlot,
    #[serde(default = "default_sessions_slot")]
    pub sessions: DockSlot,
    #[serde(default = "default_plugin_view_slot")]
    pub plugin_view: DockSlot,
}

impl Default for TuiPanePlacementConfig {
    fn default() -> Self {
        Self {
            agents: default_agents_slot(),
            side_chat: default_side_chat_slot(),
            diff: default_diff_slot(),
            sessions: default_sessions_slot(),
            plugin_view: default_plugin_view_slot(),
        }
    }
}

const fn default_side_breakpoint() -> u16 {
    DEFAULT_SIDE_BREAKPOINT
}

const fn default_min_primary_cols() -> u16 {
    DEFAULT_MIN_PRIMARY_COLS
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutConfig {
    pub slots: Vec<LayoutSlot>,
    /// Open the `/diff` side pane by default on wide terminals when no `ui-state.toml` override
    /// exists.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub diff_pane: bool,
    /// Terminal column breakpoint below which open side docks responsively demote to the bottom
    /// dock.
    #[serde(default = "default_side_breakpoint")]
    pub side_breakpoint: u16,
    #[serde(default = "default_min_primary_cols")]
    pub min_primary_cols: u16,
    #[serde(default)]
    pub docks: TuiDocksConfig,
    #[serde(default)]
    pub panes: TuiPanePlacementConfig,
}

impl Default for TuiLayoutConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.layout.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiMouseConfig {
    pub capture: bool,
    /// Clamped to at least `1`.
    pub scroll_lines: u16,
}

impl Default for TuiMouseConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.input.mouse
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPasteConfig {
    pub fold_lines: usize,
    pub fold_chars: usize,
}

impl Default for TuiPasteConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.input.paste
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiHistoryConfig {
    pub enabled: bool,
    pub max_entries: usize,
    pub max_entry_bytes: usize,
    pub ignore_space: bool,
}

impl Default for TuiHistoryConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.input.history
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiTriggerConfig {
    pub command: char,
    pub shell: char,
    pub file: char,
    pub skill: char,
    /// Whether single-prefix shell commands inject their output into context by default.
    pub shell_inject_default: bool,
}

impl Default for TuiTriggerConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.input.triggers
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiInputConfig {
    pub border: InputBorderStyle,
    pub prompt: String,
    pub placeholder: String,
    pub min_height: u16,
    pub max_height: u16,
    /// Clamped to at least `50` ms.
    pub chord_timeout_ms: u64,
    pub mouse: TuiMouseConfig,
    pub paste: TuiPasteConfig,
    pub history: TuiHistoryConfig,
    pub triggers: TuiTriggerConfig,
}

impl Default for TuiInputConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.input.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPrefixesConfig {
    pub user: MessagePrefix,
    pub thinking: MessagePrefix,
    pub assistant: MessagePrefix,
    pub system: MessagePrefix,
}

impl Default for TuiPrefixesConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.chrome.prefixes.clone()
    }
}

impl TuiPrefixesConfig {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromeConfig {
    pub density: Density,
    pub activity_indicator: bool,
    pub prefixes: TuiPrefixesConfig,
}

impl Default for TuiChromeConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.chrome.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachmentKind {
    Image,
    Text,
    Pdf,
    Audio,
    Video,
    Other,
}

impl AttachmentKind {
    #[must_use]
    pub(crate) fn from_media_type(media_type: &str) -> Self {
        if media_type_matches("image/*", media_type) {
            Self::Image
        } else if media_type_matches("text/*", media_type)
            || media_type_matches("application/json", media_type)
            || media_type_matches("application/xml", media_type)
        {
            Self::Text
        } else if media_type_matches("application/pdf", media_type) {
            Self::Pdf
        } else if media_type_matches("audio/*", media_type) {
            Self::Audio
        } else if media_type_matches("video/*", media_type) {
            Self::Video
        } else {
            Self::Other
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Image => "Image",
            Self::Pdf => "PDF",
            Self::Audio => "Audio",
            Self::Video => "Video",
            Self::Text | Self::Other => "File",
        }
    }
}

#[must_use]
pub(crate) fn format_attachment_chip(
    media_type: &str,
    filename: Option<&str>,
    index: usize,
    glyphs: Option<&TuiGlyphsConfig>,
) -> String {
    let icon = glyphs.map_or("", |g| g.attachment_icon(media_type));
    let kind = AttachmentKind::from_media_type(media_type).label();
    let head = if icon.is_empty() {
        format!("{kind} #{index}")
    } else {
        format!("{icon} {kind} #{index}")
    };
    match filename.and_then(crate::sanitize_single_line_text) {
        Some(clean) => format!("[{head}: {clean}]"),
        None => format!("[{head}]"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsConfig {
    pub tool_collapsed: String,
    pub tool_expanded: String,
    pub tool_ok: String,
    pub tool_error: String,
    pub spinner: GlyphFrames,
    /// Inherits [`Self::spinner`] when unset or empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_running: Option<GlyphFrames>,
    pub status_separator: String,
    /// Fallback inline attachment chip icon (empty omits the icon prefix).
    pub attachment: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_pdf: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_audio: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_video: Option<String>,
    pub search: String,
    pub copy: String,
    pub tip: String,
}

impl Default for TuiGlyphsConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.glyphs.clone()
    }
}

impl TuiGlyphsConfig {
    #[must_use]
    pub fn is_ascii(&self) -> bool {
        !self.any_glyph(|s| !s.is_ascii())
    }

    /// True when any glyph uses a Private Use Area (Nerd Font) codepoint.
    #[must_use]
    pub fn is_nerd(&self) -> bool {
        self.any_glyph(|s| {
            s.chars()
                .map(u32::from)
                .any(|cp| matches!(cp, 0xE000..=0xF8FF | 0x000F_0000..=0x000F_FFFD))
        })
    }

    fn any_glyph(&self, mut pred: impl FnMut(&str) -> bool) -> bool {
        let Self {
            tool_collapsed,
            tool_expanded,
            tool_ok,
            tool_error,
            spinner,
            tool_running,
            status_separator,
            attachment,
            attachment_image,
            attachment_text,
            attachment_pdf,
            attachment_audio,
            attachment_video,
            search,
            copy,
            tip,
        } = self;

        pred(tool_collapsed)
            || pred(tool_expanded)
            || pred(tool_ok)
            || pred(tool_error)
            || spinner.any_frame(&mut pred)
            || tool_running
                .as_ref()
                .is_some_and(|frames| frames.any_frame(&mut pred))
            || pred(status_separator)
            || pred(attachment)
            || attachment_image.as_deref().is_some_and(&mut pred)
            || attachment_text.as_deref().is_some_and(&mut pred)
            || attachment_pdf.as_deref().is_some_and(&mut pred)
            || attachment_audio.as_deref().is_some_and(&mut pred)
            || attachment_video.as_deref().is_some_and(&mut pred)
            || pred(search)
            || pred(copy)
            || pred(tip)
    }

    /// Resolves the inline attachment chip icon for `media_type`, falling back to
    /// [`Self::attachment`] when a media-specific icon is unset or empty.
    #[must_use]
    pub fn attachment_icon(&self, media_type: &str) -> &str {
        let specific = match AttachmentKind::from_media_type(media_type) {
            AttachmentKind::Image => self.attachment_image.as_deref(),
            AttachmentKind::Text => self.attachment_text.as_deref(),
            AttachmentKind::Pdf => self.attachment_pdf.as_deref(),
            AttachmentKind::Audio => self.attachment_audio.as_deref(),
            AttachmentKind::Video => self.attachment_video.as_deref(),
            AttachmentKind::Other => None,
        };
        specific
            .map(str::trim)
            .filter(|icon| !icon.is_empty())
            .unwrap_or_else(|| self.attachment.trim())
    }

    /// Falls back to `"..."` when `spinner` is empty.
    #[must_use]
    pub fn spinner_frame(&self, tick: usize) -> &str {
        self.spinner.frame(tick).unwrap_or("...")
    }

    /// Inherits [`Self::spinner_frame`] when `tool_running` is unset or empty.
    #[must_use]
    pub fn tool_running_frame(&self, tick: usize) -> &str {
        self.tool_running
            .as_ref()
            .and_then(|frames| frames.frame(tick))
            .unwrap_or_else(|| self.spinner_frame(tick))
    }

    /// Formatted label for the code-block copy affordance (e.g. `"⧉ copy"` or `"copy"`).
    #[must_use]
    pub fn code_copy_label(&self) -> Cow<'static, str> {
        let glyph = self.copy.trim();
        if glyph.is_empty() {
            Cow::Borrowed("copy")
        } else {
            Cow::Owned(format!("{glyph} copy"))
        }
    }

    /// Formatted label for the temporary copied confirmation (e.g. `"✓ copied"` or `"+ copied"`).
    #[must_use]
    pub fn code_copied_label(&self) -> Cow<'static, str> {
        let glyph = self.tool_ok.trim();
        if glyph.is_empty() {
            Cow::Borrowed("copied")
        } else {
            Cow::Owned(format!("{glyph} copied"))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiHintsConfig {
    pub enabled: bool,
    pub max_shows_per_hint: u32,
    pub cooldown_secs: u64,
    pub min_interval_secs: u64,
}

impl Default for TuiHintsConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.hints
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStripSegment {
    Model,
    Elapsed,
    Summary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiTasksConfig {
    pub segments: Vec<TaskStripSegment>,
    pub max_visible: usize,
}

impl Default for TuiTasksConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.tasks.clone()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiRecapConfig {
    #[serde(alias = "recap_idle_secs")]
    pub idle_secs: Option<u64>,
    pub model: Option<String>,
    pub profile: Option<String>,
}

impl TuiRecapConfig {
    #[must_use]
    pub fn effective_idle_duration(&self) -> Option<Duration> {
        self.idle_secs
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
    }
}

const fn default_show_welcome() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    #[serde(default = "default_show_welcome")]
    pub show_welcome: bool,
    #[serde(default)]
    pub transcript_view: TranscriptViewMode,
    pub layout: TuiLayoutConfig,
    pub input: TuiInputConfig,
    pub chrome: TuiChromeConfig,
    pub glyphs: TuiGlyphsConfig,
    pub hints: TuiHintsConfig,
    pub tasks: TuiTasksConfig,
    #[serde(default)]
    pub recap: TuiRecapConfig,
}

impl Default for TuiConfig {
    fn default() -> Self {
        DEFAULT_TUI_CONFIG.clone()
    }
}

#[cfg(test)]
pub const fn builtin_tui_preset_names() -> &'static [&'static str] {
    BUILTIN_TUI_PRESET_NAMES
}

pub fn load_builtin_tui_preset(name: &str) -> Option<toml::Table> {
    let cached = match name.trim().to_ascii_lowercase().as_str() {
        "default" => &*DEFAULT_TUI_TABLE,
        "ascii" => &*ASCII_PRESET_TABLE,
        "nerd" => &*NERD_PRESET_TABLE,
        _ => return None,
    };
    Some(cached.clone())
}

pub fn load_tui_preset_from_toml(input: &str) -> Result<toml::Table> {
    let table = load_inherited_toml::<TuiPresetLoader>(input)?;
    _ = resolve_tui_config(None, Some(&table), &toml::Table::new())
        .context("invalid TUI preset configuration")?;
    Ok(table)
}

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

/// Precedence: `tui/default.toml` < `theme_defaults` < `preset` < `user_overrides`.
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
    if config.recap.model.is_some() && config.recap.profile.is_some() {
        bail!("invalid TUI configuration: `[tui.recap]` cannot specify both `model` and `profile`");
    }
    config.layout.docks.left.ratio = DockSlot::Left.clamp_ratio(config.layout.docks.left.ratio);
    config.layout.docks.right.ratio = DockSlot::Right.clamp_ratio(config.layout.docks.right.ratio);
    config.layout.docks.bottom.ratio =
        DockSlot::Bottom.clamp_ratio(config.layout.docks.bottom.ratio);
    config.input.chord_timeout_ms = config.input.chord_timeout_ms.max(50);
    config.input.mouse.scroll_lines = config.input.mouse.scroll_lines.max(1);
    config.tasks.max_visible = config.tasks.max_visible.max(1);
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
