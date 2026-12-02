//! Declarative TUI layout, input, chrome, and glyph configuration.

use serde::{Deserialize, Serialize};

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
    /// Full plain box border.
    Plain,
    /// No border around the input area.
    None,
}

/// Visual style for user, assistant, and thinking messages in the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStyle {
    /// Left accent bar (`▎ `) on user and thinking messages, unprefixed assistant prose.
    #[default]
    AccentBar,
    /// Prompt glyph (`❯ `) on user messages, unprefixed assistant prose.
    Prompt,
    /// Classic text prefixes (`you> `, `thinking> `, `ox> `).
    Prefix,
    /// Boxed user messages with unprefixed assistant prose.
    Box,
}

/// Visual style for tool call entries in the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStyle {
    /// Single-line collapsible summary with an indented gutter when expanded.
    #[default]
    Compact,
    /// Bordered card presentation for tool calls.
    Card,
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
    /// Two blank lines between entries.
    Relaxed,
}

/// Resolved vertical layout and horizontal padding settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiLayoutConfig {
    /// Ordered list of vertical slots to render.
    #[serde(default = "default_layout_slots")]
    pub slots: Vec<LayoutSlot>,
    /// Horizontal padding in terminal columns applied to borderless panes.
    #[serde(default = "default_padding_x")]
    pub padding_x: u16,
}

impl Default for TuiLayoutConfig {
    fn default() -> Self {
        Self {
            slots: default_layout_slots(),
            padding_x: default_padding_x(),
        }
    }
}

/// Resolved prompt input box settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiInputConfig {
    /// Border style around the input box.
    #[serde(default)]
    pub border: InputBorderStyle,
    /// Prompt prefix rendered before the first input line.
    #[serde(default = "default_input_prompt")]
    pub prompt: String,
    /// Muted placeholder text shown when the input buffer is empty.
    #[serde(default = "default_input_placeholder")]
    pub placeholder: String,
    /// Horizontal padding in terminal columns inside the input box.
    #[serde(default = "default_padding_x")]
    pub padding_x: u16,
    /// Minimum visible content rows in the input box.
    #[serde(default = "default_input_min_height")]
    pub min_height: u16,
    /// Maximum visible content rows in the input box.
    #[serde(default = "default_input_max_height")]
    pub max_height: u16,
}

impl Default for TuiInputConfig {
    fn default() -> Self {
        Self {
            border: InputBorderStyle::default(),
            prompt: default_input_prompt(),
            placeholder: default_input_placeholder(),
            padding_x: default_padding_x(),
            min_height: default_input_min_height(),
            max_height: default_input_max_height(),
        }
    }
}

/// Resolved visual chrome settings for the TUI transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiChromeConfig {
    /// Whether to draw a border around the transcript pane.
    #[serde(default)]
    pub transcript_border: bool,
    /// Visual presentation for conversation messages.
    #[serde(default)]
    pub message_style: MessageStyle,
    /// Visual presentation for tool calls.
    #[serde(default)]
    pub tool_style: ToolStyle,
    /// Vertical spacing density between transcript entries.
    #[serde(default)]
    pub density: Density,
    /// Whether to draw horizontal divider rules between transcript entries.
    #[serde(default)]
    pub show_dividers: bool,
}

/// Preset icon set for [`TuiGlyphsConfig`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlyphPreset {
    /// Clean Unicode box-drawing and geometric symbols.
    #[default]
    Unicode,
    /// Pure 7-bit ASCII symbols for legacy terminals.
    Ascii,
    /// Nerd Font glyphs for patched terminal fonts.
    Nerd,
}

/// Resolved glyph and icon overrides for the TUI transcript and statusline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiGlyphsConfig {
    /// Base icon preset (`unicode`, `ascii`, or `nerd`).
    #[serde(default)]
    pub preset: GlyphPreset,
    /// Left accent bar prefix for user and thinking messages.
    #[serde(default = "default_glyph_accent_bar")]
    pub accent_bar: String,
    /// Fold marker for collapsed tool calls.
    #[serde(default = "default_glyph_tool_collapsed")]
    pub tool_collapsed: String,
    /// Fold marker for expanded tool calls.
    #[serde(default = "default_glyph_tool_expanded")]
    pub tool_expanded: String,
    /// Status icon for successful tool calls.
    #[serde(default = "default_glyph_tool_ok")]
    pub tool_ok: String,
    /// Status icon for failed tool calls.
    #[serde(default = "default_glyph_tool_error")]
    pub tool_error: String,
    /// Status icon for running tool calls.
    #[serde(default = "default_glyph_tool_running")]
    pub tool_running: String,
    /// Separator placed between statusline and header segments.
    #[serde(default = "default_glyph_status_separator")]
    pub status_separator: String,
}

impl Default for TuiGlyphsConfig {
    fn default() -> Self {
        Self::from_preset(GlyphPreset::Unicode)
    }
}

impl TuiGlyphsConfig {
    /// Constructs a [`TuiGlyphsConfig`] populated with all icons for `preset`.
    #[must_use]
    pub fn from_preset(preset: GlyphPreset) -> Self {
        match preset {
            GlyphPreset::Unicode => Self {
                preset,
                accent_bar: default_glyph_accent_bar(),
                tool_collapsed: default_glyph_tool_collapsed(),
                tool_expanded: default_glyph_tool_expanded(),
                tool_ok: default_glyph_tool_ok(),
                tool_error: default_glyph_tool_error(),
                tool_running: default_glyph_tool_running(),
                status_separator: default_glyph_status_separator(),
            },

            GlyphPreset::Ascii => Self {
                preset,
                accent_bar: "| ".to_owned(),
                tool_collapsed: ">".to_owned(),
                tool_expanded: "v".to_owned(),
                tool_ok: "+".to_owned(),
                tool_error: "x".to_owned(),
                tool_running: "...".to_owned(),
                status_separator: " | ".to_owned(),
            },

            GlyphPreset::Nerd => Self {
                preset,
                accent_bar: "▎ ".to_owned(),
                tool_collapsed: "\u{f054}".to_owned(),
                tool_expanded: "\u{f078}".to_owned(),
                tool_ok: "\u{f00c}".to_owned(),
                tool_error: "\u{f00d}".to_owned(),
                tool_running: "\u{f110}".to_owned(),
                status_separator: " \u{e0b1} ".to_owned(),
            },
        }
    }
}

/// Resolved declarative TUI layout, input, chrome, and glyph configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiConfig {
    /// Vertical slot ordering and horizontal padding.
    #[serde(default)]
    pub layout: TuiLayoutConfig,
    /// Prompt input box appearance and sizing.
    #[serde(default)]
    pub input: TuiInputConfig,
    /// Transcript chrome and message presentation.
    #[serde(default)]
    pub chrome: TuiChromeConfig,
    /// Configurable UI glyphs and separators.
    #[serde(default)]
    pub glyphs: TuiGlyphsConfig,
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
            if let Some(border) = input.border {
                self.input.border = border;
            }
            if let Some(prompt) = &input.prompt {
                self.input.prompt.clone_from(prompt);
            }
            if let Some(placeholder) = &input.placeholder {
                self.input.placeholder.clone_from(placeholder);
            }
            if let Some(padding_x) = input.padding_x {
                self.input.padding_x = padding_x;
            }
            if let Some(min_height) = input.min_height {
                self.input.min_height = min_height;
            }
            if let Some(max_height) = input.max_height {
                self.input.max_height = max_height;
            }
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
        }

        if let Some(glyphs) = &patch.glyphs {
            if let Some(preset) = glyphs.preset {
                self.glyphs = TuiGlyphsConfig::from_preset(preset);
            }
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
        }
    }
}

/// Partial override for [`TuiLayoutConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutPatch {
    /// Override for vertical slot ordering.
    pub slots: Option<Vec<LayoutSlot>>,
    /// Override for horizontal padding.
    pub padding_x: Option<u16>,
}

/// Partial override for [`TuiInputConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiInputPatch {
    /// Override for input box border style.
    pub border: Option<InputBorderStyle>,
    /// Override for input prompt prefix.
    pub prompt: Option<String>,
    /// Override for input placeholder text.
    pub placeholder: Option<String>,
    /// Override for input horizontal padding.
    pub padding_x: Option<u16>,
    /// Override for minimum input height.
    pub min_height: Option<u16>,
    /// Override for maximum input height.
    pub max_height: Option<u16>,
}

/// Partial override for [`TuiChromeConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromePatch {
    /// Override for transcript border visibility.
    pub transcript_border: Option<bool>,
    /// Override for conversation message style.
    pub message_style: Option<MessageStyle>,
    /// Override for tool call presentation style.
    pub tool_style: Option<ToolStyle>,
    /// Override for transcript vertical density.
    pub density: Option<Density>,
    /// Override for divider rules between entries.
    pub show_dividers: Option<bool>,
}

/// Partial override for [`TuiGlyphsConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsPatch {
    /// Override for the base icon preset (`unicode`, `ascii`, or `nerd`).
    pub preset: Option<GlyphPreset>,
    /// Override for left accent bar prefix.
    pub accent_bar: Option<String>,
    /// Override for collapsed tool fold marker.
    pub tool_collapsed: Option<String>,
    /// Override for expanded tool fold marker.
    pub tool_expanded: Option<String>,
    /// Override for successful tool status icon.
    pub tool_ok: Option<String>,
    /// Override for failed tool status icon.
    pub tool_error: Option<String>,
    /// Override for running tool status icon.
    pub tool_running: Option<String>,
    /// Override for statusline and header segment separator.
    pub status_separator: Option<String>,
}

/// Partial override for [`TuiConfig`], used in theme files and layered user configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfigPatch {
    /// Partial layout overrides (`[tui.layout]`).
    pub layout: Option<TuiLayoutPatch>,
    /// Partial input overrides (`[tui.input]`).
    pub input: Option<TuiInputPatch>,
    /// Partial chrome overrides (`[tui.chrome]`).
    pub chrome: Option<TuiChromePatch>,
    /// Partial glyph overrides (`[tui.glyphs]`).
    pub glyphs: Option<TuiGlyphsPatch>,
}

impl TuiConfigPatch {
    /// Returns `true` when no override field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.layout.is_none()
            && self.input.is_none()
            && self.chrome.is_none()
            && self.glyphs.is_none()
    }

    /// Merges `overlay` onto `self`, letting any `Some` field in `overlay` win.
    pub fn merge(&mut self, overlay: Self) {
        if let Some(overlay_layout) = overlay.layout {
            let target = self.layout.get_or_insert_with(TuiLayoutPatch::default);
            if overlay_layout.slots.is_some() {
                target.slots = overlay_layout.slots;
            }
            if overlay_layout.padding_x.is_some() {
                target.padding_x = overlay_layout.padding_x;
            }
        }

        if let Some(overlay_input) = overlay.input {
            let target = self.input.get_or_insert_with(TuiInputPatch::default);
            if overlay_input.border.is_some() {
                target.border = overlay_input.border;
            }
            if overlay_input.prompt.is_some() {
                target.prompt = overlay_input.prompt;
            }
            if overlay_input.placeholder.is_some() {
                target.placeholder = overlay_input.placeholder;
            }
            if overlay_input.padding_x.is_some() {
                target.padding_x = overlay_input.padding_x;
            }
            if overlay_input.min_height.is_some() {
                target.min_height = overlay_input.min_height;
            }
            if overlay_input.max_height.is_some() {
                target.max_height = overlay_input.max_height;
            }
        }

        if let Some(overlay_chrome) = overlay.chrome {
            let target = self.chrome.get_or_insert_with(TuiChromePatch::default);
            if overlay_chrome.transcript_border.is_some() {
                target.transcript_border = overlay_chrome.transcript_border;
            }
            if overlay_chrome.message_style.is_some() {
                target.message_style = overlay_chrome.message_style;
            }
            if overlay_chrome.tool_style.is_some() {
                target.tool_style = overlay_chrome.tool_style;
            }
            if overlay_chrome.density.is_some() {
                target.density = overlay_chrome.density;
            }
            if overlay_chrome.show_dividers.is_some() {
                target.show_dividers = overlay_chrome.show_dividers;
            }
        }

        if let Some(overlay_glyphs) = overlay.glyphs {
            let target = self.glyphs.get_or_insert_with(TuiGlyphsPatch::default);
            if overlay_glyphs.preset.is_some() {
                target.preset = overlay_glyphs.preset;
            }
            if overlay_glyphs.accent_bar.is_some() {
                target.accent_bar = overlay_glyphs.accent_bar;
            }
            if overlay_glyphs.tool_collapsed.is_some() {
                target.tool_collapsed = overlay_glyphs.tool_collapsed;
            }
            if overlay_glyphs.tool_expanded.is_some() {
                target.tool_expanded = overlay_glyphs.tool_expanded;
            }
            if overlay_glyphs.tool_ok.is_some() {
                target.tool_ok = overlay_glyphs.tool_ok;
            }
            if overlay_glyphs.tool_error.is_some() {
                target.tool_error = overlay_glyphs.tool_error;
            }
            if overlay_glyphs.tool_running.is_some() {
                target.tool_running = overlay_glyphs.tool_running;
            }
            if overlay_glyphs.status_separator.is_some() {
                target.status_separator = overlay_glyphs.status_separator;
            }
        }
    }

    /// Resolves this patch onto [`TuiConfig::default`].
    #[must_use]
    pub fn resolve(&self) -> TuiConfig {
        let mut config = TuiConfig::default();
        config.apply(self);
        config
    }
}

fn default_layout_slots() -> Vec<LayoutSlot> {
    vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ]
}

const fn default_padding_x() -> u16 {
    1
}

fn default_input_prompt() -> String {
    "❯ ".to_owned()
}

fn default_input_placeholder() -> String {
    "Ask anything... (/help)".to_owned()
}

const fn default_input_min_height() -> u16 {
    1
}

const fn default_input_max_height() -> u16 {
    6
}

fn default_glyph_accent_bar() -> String {
    "▎ ".to_owned()
}

fn default_glyph_tool_collapsed() -> String {
    "▸".to_owned()
}

fn default_glyph_tool_expanded() -> String {
    "▾".to_owned()
}

fn default_glyph_tool_ok() -> String {
    "✓".to_owned()
}

fn default_glyph_tool_error() -> String {
    "✗".to_owned()
}

fn default_glyph_tool_running() -> String {
    "⋯".to_owned()
}

fn default_glyph_status_separator() -> String {
    " · ".to_owned()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn tui_config_patch_merge_and_resolve_layer_all_fields() {
        let base_toml = indoc! {r#"
            [layout]
            slots = ["header", "transcript", "input", "statusline"]
            padding_x = 2

            [input]
            border = "rounded"
            prompt = "» "
            placeholder = "Ask..."
            padding_x = 2
            min_height = 2
            max_height = 8

            [chrome]
            transcript_border = true
            message_style = "prompt"
            tool_style = "card"
            density = "relaxed"
            show_dividers = true
        "#};
        let overlay_toml = indoc! {r#"
            [layout]
            slots = ["statusline", "transcript", "input", "hints"]
            padding_x = 3

            [input]
            border = "plain"
            prompt = "> "
            placeholder = "Type..."
            padding_x = 0
            min_height = 1
            max_height = 4

            [chrome]
            transcript_border = false
            message_style = "box"
            tool_style = "compact"
            density = "compact"
            show_dividers = false
        "#};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);
        let resolved = base.resolve();

        assert_eq!(
            resolved.layout.slots,
            vec![
                LayoutSlot::Statusline,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Hints,
            ]
        );
        assert_eq!(resolved.layout.padding_x, 3);
        assert_eq!(resolved.input.border, InputBorderStyle::Plain);
        assert_eq!(resolved.input.prompt, "> ");
        assert_eq!(resolved.input.placeholder, "Type...");
        assert_eq!(resolved.input.padding_x, 0);
        assert_eq!(resolved.input.min_height, 1);
        assert_eq!(resolved.input.max_height, 4);
        assert!(!resolved.chrome.transcript_border);
        assert_eq!(resolved.chrome.message_style, MessageStyle::Box);
        assert_eq!(resolved.chrome.tool_style, ToolStyle::Compact);
        assert_eq!(resolved.chrome.density, Density::Compact);
        assert!(!resolved.chrome.show_dividers);
    }

    #[test]
    fn tui_glyph_presets_and_patch_merge_layer_overrides() {
        let cases = [
            (
                "unicode",
                GlyphPreset::Unicode,
                "▎ ",
                "▸",
                "▾",
                "✓",
                "✗",
                "⋯",
                " · ",
            ),
            (
                "ascii",
                GlyphPreset::Ascii,
                "| ",
                ">",
                "v",
                "+",
                "x",
                "...",
                " | ",
            ),
            (
                "nerd",
                GlyphPreset::Nerd,
                "▎ ",
                "\u{f054}",
                "\u{f078}",
                "\u{f00c}",
                "\u{f00d}",
                "\u{f110}",
                " \u{e0b1} ",
            ),
        ];

        for (name, preset, bar, collapsed, expanded, ok, err, running, sep) in cases {
            let glyphs = TuiGlyphsConfig::from_preset(preset);
            assert_eq!(glyphs.preset, preset, "{name}");
            assert_eq!(glyphs.accent_bar, bar, "{name}");
            assert_eq!(glyphs.tool_collapsed, collapsed, "{name}");
            assert_eq!(glyphs.tool_expanded, expanded, "{name}");
            assert_eq!(glyphs.tool_ok, ok, "{name}");
            assert_eq!(glyphs.tool_error, err, "{name}");
            assert_eq!(glyphs.tool_running, running, "{name}");
            assert_eq!(glyphs.status_separator, sep, "{name}");
        }

        let base_toml = indoc! {r#"
            [glyphs]
            preset = "ascii"
            accent_bar = "! "
            tool_collapsed = ">"
            tool_expanded = "v"
            tool_ok = "OK"
            tool_error = "ERR"
            tool_running = "..."
            status_separator = " / "
        "#};
        let overlay_toml = indoc! {r#"
            [glyphs]
            preset = "nerd"
            accent_bar = "┃ "
            tool_collapsed = "+"
            tool_expanded = "-"
            tool_ok = "Y"
            tool_error = "N"
            tool_running = "*"
            status_separator = " :: "
        "#};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);
        let resolved = base.resolve();

        assert_eq!(resolved.glyphs.preset, GlyphPreset::Nerd);
        assert_eq!(resolved.glyphs.accent_bar, "┃ ");
        assert_eq!(resolved.glyphs.tool_collapsed, "+");
        assert_eq!(resolved.glyphs.tool_expanded, "-");
        assert_eq!(resolved.glyphs.tool_ok, "Y");
        assert_eq!(resolved.glyphs.tool_error, "N");
        assert_eq!(resolved.glyphs.tool_running, "*");
        assert_eq!(resolved.glyphs.status_separator, " :: ");
    }
}
