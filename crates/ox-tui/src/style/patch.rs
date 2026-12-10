//! Declarative TUI layout, input, chrome, and glyph configuration.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthStr as _;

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

pub(crate) fn serialize_prefix_entries<S: serde::Serializer>(
    entries: [(&'static str, Option<&MessagePrefix>); 4],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap as _;

    let count = entries.iter().filter(|(_, value)| value.is_some()).count();
    let mut map = serializer.serialize_map(Some(count))?;
    // Emit scalar (`Simple`) entries before table (`Detailed`) entries so TOML serializers never
    // fail with `ValueAfterTable`.
    for &(key, value) in &entries {
        if let Some(prefix @ MessagePrefix::Simple(_)) = value {
            map.serialize_entry(key, prefix)?;
        }
    }
    for &(key, value) in &entries {
        if let Some(prefix @ MessagePrefix::Detailed { .. }) = value {
            map.serialize_entry(key, prefix)?;
        }
    }
    map.end()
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

/// Partial override for TUI layout settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutPatch {
    /// Override for vertical slot ordering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots: Option<Vec<LayoutSlot>>,
}

/// Partial override for TUI mouse input settings (`[tui.input.mouse]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiMousePatch {
    /// Override for terminal mouse capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<bool>,
    /// Override for transcript lines scrolled per mouse wheel tick.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scroll_lines: Option<u16>,
}

/// Partial override for TUI bracketed-paste folding settings (`[tui.input.paste]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPastePatch {
    /// Override for pasted line count threshold above which pastes fold into a chip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fold_lines: Option<usize>,
    /// Override for pasted character count threshold above which pastes fold into a chip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fold_chars: Option<usize>,
}

/// Partial override for TUI input trigger prefixes (`[tui.input.triggers]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiTriggerPatch {
    /// Override for the line-start slash command trigger character.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<char>,
    /// Override for the line-start local shell trigger character.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<char>,
    /// Override for the inline file completion trigger character.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<char>,
    /// Override for the inline skill trigger character.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<char>,
    /// Override for whether single-prefix shell commands inject output into context by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell_inject_default: Option<bool>,
}

/// Partial override for TUI prompt input settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiInputPatch {
    /// Override for input box border style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<InputBorderStyle>,
    /// Override for input prompt prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Override for input placeholder text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Override for minimum input height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_height: Option<u16>,
    /// Override for maximum input height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u16>,
    /// Override for the multi-key chord sequence timeout in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chord_timeout_ms: Option<u64>,
    /// Partial mouse input overrides (`[tui.input.mouse]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mouse: Option<TuiMousePatch>,
    /// Partial bracketed-paste overrides (`[tui.input.paste]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste: Option<TuiPastePatch>,
    /// Partial trigger prefix overrides (`[tui.input.triggers]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triggers: Option<TuiTriggerPatch>,
}

/// Partial override for TUI transcript message prefixes (`[tui.chrome.prefixes]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPrefixesPatch {
    /// Override for user prompt prefix.
    pub user: Option<MessagePrefix>,
    /// Override for model reasoning prefix.
    pub thinking: Option<MessagePrefix>,
    /// Override for assistant response prefix.
    pub assistant: Option<MessagePrefix>,
    /// Override for system notice prefix.
    pub system: Option<MessagePrefix>,
}

impl Serialize for TuiPrefixesPatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_prefix_entries(
            [
                ("user", self.user.as_ref()),
                ("thinking", self.thinking.as_ref()),
                ("assistant", self.assistant.as_ref()),
                ("system", self.system.as_ref()),
            ],
            serializer,
        )
    }
}

/// Partial override for TUI transcript chrome settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromePatch {
    /// Override for transcript vertical density.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub density: Option<Density>,
    /// Override for live activity indicator visibility above the input box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_indicator: Option<bool>,
    /// Partial per-role message prefix overrides (`[tui.chrome.prefixes]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefixes: Option<TuiPrefixesPatch>,
}

/// Partial override for TUI glyph and icon settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsPatch {
    /// Override for collapsed tool fold marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_collapsed: Option<String>,
    /// Override for expanded tool fold marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_expanded: Option<String>,
    /// Override for successful tool status icon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_ok: Option<String>,
    /// Override for failed tool status icon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_error: Option<String>,
    /// Override for spinner frames used by the activity indicator and running tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spinner: Option<GlyphFrames>,
    /// Override for running tool call and subagent status glyph or animation frames.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_running: Option<GlyphFrames>,
    /// Override for statusline and header segment separator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_separator: Option<String>,
    /// Override for pending attachment chip icon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<String>,
    /// Override for search input icon in the command palette.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
}

/// Partial override for TUI contextual hint settings (`[tui.hints]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiHintsPatch {
    /// Override for whether contextual hints are enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Override for maximum times each hint is shown before retirement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_shows_per_hint: Option<u32>,
    /// Override for per-hint cooldown duration in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u64>,
    /// Override for minimum interval in seconds between showing any two hints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_interval_secs: Option<u64>,
}

/// Partial override for TUI configuration, used in theme files and layered user configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfigPatch {
    /// Optional TUI preset name (`default`, `ascii`, `nerd`, or discovered `tui/<name>.toml` stem)
    /// or path to a custom preset TOML file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Partial layout overrides (`[tui.layout]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<TuiLayoutPatch>,
    /// Partial input overrides (`[tui.input]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<TuiInputPatch>,
    /// Partial chrome overrides (`[tui.chrome]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chrome: Option<TuiChromePatch>,
    /// Partial glyph overrides (`[tui.glyphs]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glyphs: Option<TuiGlyphsPatch>,
    /// Partial contextual hint overrides (`[tui.hints]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hints: Option<TuiHintsPatch>,
}

macro_rules! merge_fields {
    ($target:expr, $overlay:expr, [$($field:ident),+ $(,)?]) => {
        $(
            merge_opt(&mut $target.$field, $overlay.$field);
        )+
    };
}

macro_rules! merge_nested {
    ($target:expr, $overlay:expr, $section:ident, [$($field:ident),+ $(,)?]) => {
        if let Some(overlay_section) = $overlay.$section {
            let target_section = $target.$section.get_or_insert_default();
            merge_fields!(target_section, overlay_section, [$($field),+]);
        }
    };
}

impl TuiConfigPatch {
    /// Deserializes a [`TuiConfigPatch`] from a merged `[tui]` TOML table.
    pub fn from_toml_table(table: toml::Table) -> Result<Self, toml::de::Error> {
        toml::Value::Table(table).try_into()
    }

    /// Returns `true` when no override field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.layout.is_none()
            && self.input.is_none()
            && self.chrome.is_none()
            && self.glyphs.is_none()
            && self.hints.is_none()
    }

    /// Merges `overlay` onto `self`, letting any `Some` field in `overlay` win.
    pub fn merge(&mut self, overlay: Self) {
        if let Some(preset) = overlay.preset.filter(|s| !s.trim().is_empty()) {
            self.preset = Some(preset);
        }

        merge_nested!(self, overlay, layout, [slots]);

        if let Some(overlay_input) = overlay.input {
            let target = self.input.get_or_insert_default();
            merge_input_patch(target, overlay_input);
        }

        if let Some(overlay_chrome) = overlay.chrome {
            let target = self.chrome.get_or_insert_default();
            merge_chrome_patch(target, overlay_chrome);
        }

        merge_nested!(
            self,
            overlay,
            glyphs,
            [
                tool_collapsed,
                tool_expanded,
                tool_ok,
                tool_error,
                spinner,
                tool_running,
                status_separator,
                attachment,
                search,
            ]
        );

        merge_nested!(
            self,
            overlay,
            hints,
            [
                enabled,
                max_shows_per_hint,
                cooldown_secs,
                min_interval_secs,
            ]
        );
    }
}

fn merge_opt<T>(target: &mut Option<T>, overlay: Option<T>) {
    if overlay.is_some() {
        *target = overlay;
    }
}

fn merge_input_patch(target: &mut TuiInputPatch, overlay: TuiInputPatch) {
    merge_fields!(
        target,
        overlay,
        [
            border,
            prompt,
            placeholder,
            min_height,
            max_height,
            chord_timeout_ms,
        ]
    );
    merge_nested!(target, overlay, mouse, [capture, scroll_lines]);
    merge_nested!(target, overlay, paste, [fold_lines, fold_chars]);
    merge_nested!(
        target,
        overlay,
        triggers,
        [command, shell, file, skill, shell_inject_default]
    );
}

fn merge_chrome_patch(target: &mut TuiChromePatch, overlay: TuiChromePatch) {
    merge_fields!(target, overlay, [density, activity_indicator]);
    merge_nested!(
        target,
        overlay,
        prefixes,
        [user, thinking, assistant, system]
    );
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn from_toml_table_parses_valid_and_rejects_unknown_fields() {
        let valid: toml::Table = toml::from_str(indoc! {r#"
            preset = "nerd"

            [chrome]
            density = "compact"
        "#})
        .unwrap();
        let patch = TuiConfigPatch::from_toml_table(valid).unwrap();
        assert_eq!(patch.preset.as_deref(), Some("nerd"));
        assert_eq!(patch.chrome.unwrap().density, Some(Density::Compact));

        let invalid: toml::Table = toml::from_str("unknown_field = true").unwrap();
        assert!(TuiConfigPatch::from_toml_table(invalid).is_err());
    }

    #[test]
    fn tui_config_patch_merge_layers_all_fields() {
        let base_toml = indoc! {r#"
            [layout]
            slots = ["header", "transcript", "input", "statusline"]

            [input]
            border = "rounded"
            prompt = "» "
            placeholder = "Ask..."
            min_height = 2
            max_height = 8
            chord_timeout_ms = 600

            [input.mouse]
            capture = true
            scroll_lines = 5

            [input.paste]
            fold_lines = 12
            fold_chars = 800

            [input.triggers]
            command = "/"
            shell = "!"
            file = "@"
            skill = "$"
            shell_inject_default = true

            [chrome]
            density = "normal"
            activity_indicator = true

            [chrome.prefixes]
            user = "❯ "
            thinking = { first = "▎ ", continuation = "▎ " }
            assistant = ""
            system = "· "
        "#};
        let overlay_toml = indoc! {r##"
            [layout]
            slots = ["statusline", "transcript", "input", "hints"]

            [input]
            border = "none"
            prompt = "> "
            placeholder = "Type..."
            min_height = 1
            max_height = 4
            chord_timeout_ms = 250

            [input.mouse]
            capture = false
            scroll_lines = 2

            [input.paste]
            fold_lines = 4
            fold_chars = 200

            [input.triggers]
            command = ":"
            shell = "%"
            file = "#"
            skill = "/"
            shell_inject_default = false

            [chrome]
            density = "compact"
            activity_indicator = false

            [chrome.prefixes]
            user = { first = "┃ ", continuation = "┃ " }
            assistant = "ox> "
        "##};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);

        let layout = base.layout.expect("layout patch should be present");
        assert_eq!(
            layout.slots,
            Some(vec![
                LayoutSlot::Statusline,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Hints,
            ])
        );

        let input = base.input.expect("input patch should be present");
        assert_merged_input(&input);

        let chrome = base.chrome.expect("chrome patch should be present");
        assert_eq!(chrome.density, Some(Density::Compact));
        assert_eq!(chrome.activity_indicator, Some(false));
        let prefixes = chrome.prefixes.expect("prefixes patch should be present");
        assert_eq!(prefixes.user, Some(MessagePrefix::rail("┃ ")));
        assert_eq!(prefixes.thinking, Some(MessagePrefix::rail("▎ ")));
        assert_eq!(prefixes.assistant, Some(MessagePrefix::simple("ox> ")));
        assert_eq!(prefixes.system, Some(MessagePrefix::simple("· ")));
    }

    fn assert_merged_input(input: &TuiInputPatch) {
        assert_eq!(input.border, Some(InputBorderStyle::None));
        assert_eq!(input.prompt.as_deref(), Some("> "));
        assert_eq!(input.placeholder.as_deref(), Some("Type..."));
        assert_eq!(input.min_height, Some(1));
        assert_eq!(input.max_height, Some(4));
        assert_eq!(input.chord_timeout_ms, Some(250));

        let mouse = input.mouse.as_ref().expect("mouse patch should be present");
        assert_eq!(mouse.capture, Some(false));
        assert_eq!(mouse.scroll_lines, Some(2));

        let paste = input.paste.as_ref().expect("paste patch should be present");
        assert_eq!(paste.fold_lines, Some(4));
        assert_eq!(paste.fold_chars, Some(200));

        let triggers = input
            .triggers
            .as_ref()
            .expect("triggers patch should be present");
        assert_eq!(triggers.command, Some(':'));
        assert_eq!(triggers.shell, Some('%'));
        assert_eq!(triggers.file, Some('#'));
        assert_eq!(triggers.skill, Some('/'));
        assert_eq!(triggers.shell_inject_default, Some(false));
    }

    #[test]
    fn tui_glyph_patch_merge_layers_overrides() {
        let base_toml = indoc! {r#"
            preset = "ascii"

            [glyphs]
            tool_collapsed = ">"
            tool_expanded = "v"
            tool_ok = "OK"
            tool_error = "ERR"
            spinner = ["-", "\\", "|", "/"]
            tool_running = "..."
            status_separator = " / "
        "#};
        let overlay_toml = indoc! {r#"
            preset = "nerd"

            [glyphs]
            tool_collapsed = "+"
            tool_expanded = "-"
            tool_ok = "Y"
            tool_error = "N"
            spinner = ["◐", "◓", "◑", "◒"]
            tool_running = "*"
            status_separator = " :: "
        "#};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);
        assert_eq!(base.preset.as_deref(), Some("nerd"));

        let glyphs = base.glyphs.expect("glyphs patch should be present");
        assert_eq!(glyphs.tool_collapsed.as_deref(), Some("+"));
        assert_eq!(glyphs.tool_expanded.as_deref(), Some("-"));
        assert_eq!(glyphs.tool_ok.as_deref(), Some("Y"));
        assert_eq!(glyphs.tool_error.as_deref(), Some("N"));
        assert_eq!(
            glyphs.spinner,
            Some(GlyphFrames::Frames(vec![
                "◐".into(),
                "◓".into(),
                "◑".into(),
                "◒".into(),
            ]))
        );
        assert_eq!(glyphs.tool_running, Some(GlyphFrames::Single("*".into())));
        assert_eq!(glyphs.status_separator.as_deref(), Some(" :: "));
    }

    #[test]
    fn tui_hints_patch_merge_and_is_empty() {
        let mut patch = TuiConfigPatch::default();
        assert!(patch.is_empty());

        let base_toml = indoc! {r"
            [hints]
            enabled = true
            max_shows_per_hint = 5
            cooldown_secs = 3600
            min_interval_secs = 60
        "};
        let overlay_toml = indoc! {r"
            [hints]
            enabled = false
            max_shows_per_hint = 2
            cooldown_secs = 7200
            min_interval_secs = 120
        "};

        let base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();
        assert!(!base.is_empty());

        patch.merge(base);
        patch.merge(overlay);
        assert!(!patch.is_empty());

        let hints = patch.hints.expect("hints patch should be present");
        assert_eq!(hints.enabled, Some(false));
        assert_eq!(hints.max_shows_per_hint, Some(2));
        assert_eq!(hints.cooldown_secs, Some(7200));
        assert_eq!(hints.min_interval_secs, Some(120));
    }

    #[test]
    fn message_prefix_parses_simple_detailed_empty_and_rejects_unknown_fields() {
        let patch: TuiConfigPatch = toml::from_str(indoc! {r#"
            [chrome.prefixes]
            user = "❯ "
            thinking = { first = "▎ ", continuation = "▎ " }
            assistant = ""
            system = { first = "· " }
        "#})
        .expect("valid prefixes table should parse");
        let prefixes = patch.chrome.unwrap().prefixes.unwrap();

        let user = prefixes.user.unwrap();
        assert_eq!(user, MessagePrefix::Simple("❯ ".into()));
        assert_eq!(user.first(), "❯ ");
        assert_eq!(user.continuation(), "  ");
        assert!(!user.is_empty());
        assert_eq!(user.max_width(), 2);

        let thinking = prefixes.thinking.unwrap();
        assert_eq!(thinking, MessagePrefix::rail("▎ "));
        assert_eq!(thinking.first(), "▎ ");
        assert_eq!(thinking.continuation(), "▎ ");
        assert_eq!(thinking.max_width(), 2);

        let assistant = prefixes.assistant.unwrap();
        assert_eq!(assistant, MessagePrefix::Simple(String::new()));
        assert_eq!(assistant.first(), "");
        assert_eq!(assistant.continuation(), "");
        assert!(assistant.is_empty());
        assert_eq!(assistant.max_width(), 0);

        let system = prefixes.system.unwrap();
        assert_eq!(
            system,
            MessagePrefix::Detailed {
                first: "· ".into(),
                continuation: None,
            }
        );
        assert_eq!(system.first(), "· ");
        assert_eq!(system.continuation(), "  ");
        assert_eq!(system.max_width(), 2);

        let empty_detailed: TuiConfigPatch = toml::from_str(indoc! {r#"
            [chrome.prefixes]
            assistant = { first = "" }
        "#})
        .expect("empty detailed prefix should parse");
        let empty_prefix = empty_detailed
            .chrome
            .unwrap()
            .prefixes
            .unwrap()
            .assistant
            .unwrap();
        assert_eq!(empty_prefix.first(), "");
        assert_eq!(empty_prefix.continuation(), "");
        assert!(empty_prefix.is_empty());
        assert_eq!(empty_prefix.max_width(), 0);

        let explicit_empty_cont: TuiConfigPatch = toml::from_str(indoc! {r#"
            [chrome.prefixes]
            user = { first = "ox> ", continuation = "" }
        "#})
        .expect("explicit empty continuation should parse");
        let user_prefix = explicit_empty_cont
            .chrome
            .unwrap()
            .prefixes
            .unwrap()
            .user
            .unwrap();
        assert_eq!(user_prefix.first(), "ox> ");
        assert_eq!(user_prefix.continuation(), "");
        assert!(!user_prefix.is_empty());
        assert_eq!(user_prefix.max_width(), 4);

        let unknown_prefix_field = indoc! {r#"
            [chrome.prefixes]
            user = { first = "> ", extra = true }
        "#};
        assert!(toml::from_str::<TuiConfigPatch>(unknown_prefix_field).is_err());

        let unknown_role = indoc! {r#"
            [chrome.prefixes]
            tool = "> "
        "#};
        assert!(toml::from_str::<TuiConfigPatch>(unknown_role).is_err());
    }

    #[test]
    fn message_prefix_content_width_handles_empty_asymmetric_cjk_and_narrow_viewports() {
        let empty = MessagePrefix::simple("");
        assert_eq!(empty.content_width(80), 80);
        assert_eq!(empty.content_width(1), 1);
        assert_eq!(empty.content_width(0), 0);

        let rail = MessagePrefix::rail("▎ ");
        assert_eq!(rail.content_width(80), 78);
        assert_eq!(rail.content_width(3), 1);
        assert_eq!(rail.content_width(2), 1);
        assert_eq!(rail.content_width(1), 1);
        assert_eq!(rail.content_width(0), 0);

        let asymmetric = MessagePrefix::detailed("ox> ", "│ ");
        assert_eq!(asymmetric.max_width(), 4);
        assert_eq!(asymmetric.content_width(80), 76);
        assert_eq!(asymmetric.content_width(4), 1);

        let wider_cont = MessagePrefix::detailed("> ", "    ");
        assert_eq!(wider_cont.max_width(), 4);
        assert_eq!(wider_cont.content_width(80), 76);

        let cjk = MessagePrefix::simple("问 ");
        assert_eq!(cjk.continuation(), "   ");
        assert_eq!(cjk.max_width(), 3);
        assert_eq!(cjk.content_width(20), 17);
    }

    #[test]
    fn tui_prefixes_patch_roundtrips_mixed_simple_and_detailed_through_toml() {
        let patch = TuiConfigPatch {
            chrome: Some(TuiChromePatch {
                density: Some(Density::Compact),
                activity_indicator: Some(false),
                prefixes: Some(TuiPrefixesPatch {
                    user: Some(MessagePrefix::rail("▎ ")),
                    thinking: Some(MessagePrefix::detailed("│ ", "│ ")),
                    assistant: Some(MessagePrefix::simple("")),
                    system: Some(MessagePrefix::simple("· ")),
                }),
            }),
            ..TuiConfigPatch::default()
        };
        let serialized = toml::to_string(&patch).expect("mixed prefixes patch should serialize");
        let parsed: TuiConfigPatch =
            toml::from_str(&serialized).expect("serialized patch should deserialize");
        assert_eq!(parsed, patch);
    }
}
