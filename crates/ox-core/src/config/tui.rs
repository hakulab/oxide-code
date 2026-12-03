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

/// Partial override for TUI layout settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutPatch {
    /// Override for vertical slot ordering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slots: Option<Vec<LayoutSlot>>,
    /// Override for horizontal padding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<u16>,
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
    /// Override for input horizontal padding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<u16>,
    /// Override for minimum input height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_height: Option<u16>,
    /// Override for maximum input height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u16>,
    /// Override for terminal mouse capture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mouse_capture: Option<bool>,
    /// Override for transcript lines scrolled per mouse wheel tick.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mouse_scroll_lines: Option<u16>,
    /// Override for pasted line count threshold above which pastes fold into a chip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste_fold_lines: Option<usize>,
    /// Override for pasted character count threshold above which pastes fold into a chip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste_fold_chars: Option<usize>,
}

/// Partial override for TUI transcript chrome settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromePatch {
    /// Override for transcript border visibility.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_border: Option<bool>,
    /// Override for conversation message style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_style: Option<MessageStyle>,
    /// Override for tool call presentation style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_style: Option<ToolStyle>,
    /// Override for transcript vertical density.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub density: Option<Density>,
    /// Override for divider rules between entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_dividers: Option<bool>,
}

/// Partial override for TUI glyph and icon settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsPatch {
    /// Override for left accent bar prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_bar: Option<String>,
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
    /// Override for running tool status icon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_running: Option<String>,
    /// Override for statusline and header segment separator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_separator: Option<String>,
}

/// Partial override for TUI configuration, used in theme files and layered user configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfigPatch {
    /// Optional TUI preset name (`default`, `ascii`, `nerd`, `compact`, or discovered
    /// `tui/<name>.toml` stem) or path to a custom preset TOML file.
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
}

impl TuiConfigPatch {
    /// Returns `true` when no override field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.layout.is_none()
            && self.input.is_none()
            && self.chrome.is_none()
            && self.glyphs.is_none()
    }

    /// Merges `overlay` onto `self`, letting any `Some` field in `overlay` win.
    pub fn merge(&mut self, overlay: Self) {
        fn merge_opt<T>(target: &mut Option<T>, overlay: Option<T>) {
            if overlay.is_some() {
                *target = overlay;
            }
        }

        if let Some(preset) = overlay.preset.filter(|s| !s.trim().is_empty()) {
            self.preset = Some(preset);
        }

        if let Some(overlay_layout) = overlay.layout {
            let target = self.layout.get_or_insert_with(TuiLayoutPatch::default);
            merge_opt(&mut target.slots, overlay_layout.slots);
            merge_opt(&mut target.padding_x, overlay_layout.padding_x);
        }

        if let Some(overlay_input) = overlay.input {
            let target = self.input.get_or_insert_with(TuiInputPatch::default);
            merge_opt(&mut target.border, overlay_input.border);
            merge_opt(&mut target.prompt, overlay_input.prompt);
            merge_opt(&mut target.placeholder, overlay_input.placeholder);
            merge_opt(&mut target.padding_x, overlay_input.padding_x);
            merge_opt(&mut target.min_height, overlay_input.min_height);
            merge_opt(&mut target.max_height, overlay_input.max_height);
            merge_opt(&mut target.mouse_capture, overlay_input.mouse_capture);
            merge_opt(
                &mut target.mouse_scroll_lines,
                overlay_input.mouse_scroll_lines,
            );
            merge_opt(&mut target.paste_fold_lines, overlay_input.paste_fold_lines);
            merge_opt(&mut target.paste_fold_chars, overlay_input.paste_fold_chars);
        }

        if let Some(overlay_chrome) = overlay.chrome {
            let target = self.chrome.get_or_insert_with(TuiChromePatch::default);
            merge_opt(
                &mut target.transcript_border,
                overlay_chrome.transcript_border,
            );
            merge_opt(&mut target.message_style, overlay_chrome.message_style);
            merge_opt(&mut target.tool_style, overlay_chrome.tool_style);
            merge_opt(&mut target.density, overlay_chrome.density);
            merge_opt(&mut target.show_dividers, overlay_chrome.show_dividers);
        }

        if let Some(overlay_glyphs) = overlay.glyphs {
            let target = self.glyphs.get_or_insert_with(TuiGlyphsPatch::default);
            merge_opt(&mut target.accent_bar, overlay_glyphs.accent_bar);
            merge_opt(&mut target.tool_collapsed, overlay_glyphs.tool_collapsed);
            merge_opt(&mut target.tool_expanded, overlay_glyphs.tool_expanded);
            merge_opt(&mut target.tool_ok, overlay_glyphs.tool_ok);
            merge_opt(&mut target.tool_error, overlay_glyphs.tool_error);
            merge_opt(&mut target.tool_running, overlay_glyphs.tool_running);
            merge_opt(
                &mut target.status_separator,
                overlay_glyphs.status_separator,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn tui_config_patch_merge_layers_all_fields() {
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
            mouse_capture = true
            mouse_scroll_lines = 5
            paste_fold_lines = 12
            paste_fold_chars = 800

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
            mouse_capture = false
            mouse_scroll_lines = 2
            paste_fold_lines = 4
            paste_fold_chars = 200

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
        assert_eq!(layout.padding_x, Some(3));

        let input = base.input.expect("input patch should be present");
        assert_eq!(input.border, Some(InputBorderStyle::Plain));
        assert_eq!(input.prompt.as_deref(), Some("> "));
        assert_eq!(input.placeholder.as_deref(), Some("Type..."));
        assert_eq!(input.padding_x, Some(0));
        assert_eq!(input.min_height, Some(1));
        assert_eq!(input.max_height, Some(4));
        assert_eq!(input.mouse_capture, Some(false));
        assert_eq!(input.mouse_scroll_lines, Some(2));
        assert_eq!(input.paste_fold_lines, Some(4));
        assert_eq!(input.paste_fold_chars, Some(200));

        let chrome = base.chrome.expect("chrome patch should be present");
        assert_eq!(chrome.transcript_border, Some(false));
        assert_eq!(chrome.message_style, Some(MessageStyle::Box));
        assert_eq!(chrome.tool_style, Some(ToolStyle::Compact));
        assert_eq!(chrome.density, Some(Density::Compact));
        assert_eq!(chrome.show_dividers, Some(false));
    }

    #[test]
    fn tui_glyph_patch_merge_layers_overrides() {
        let base_toml = indoc! {r#"
            preset = "ascii"

            [glyphs]
            accent_bar = "! "
            tool_collapsed = ">"
            tool_expanded = "v"
            tool_ok = "OK"
            tool_error = "ERR"
            tool_running = "..."
            status_separator = " / "
        "#};
        let overlay_toml = indoc! {r#"
            preset = "nerd"

            [glyphs]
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
        assert_eq!(base.preset.as_deref(), Some("nerd"));

        let glyphs = base.glyphs.expect("glyphs patch should be present");
        assert_eq!(glyphs.accent_bar.as_deref(), Some("┃ "));
        assert_eq!(glyphs.tool_collapsed.as_deref(), Some("+"));
        assert_eq!(glyphs.tool_expanded.as_deref(), Some("-"));
        assert_eq!(glyphs.tool_ok.as_deref(), Some("Y"));
        assert_eq!(glyphs.tool_error.as_deref(), Some("N"));
        assert_eq!(glyphs.tool_running.as_deref(), Some("*"));
        assert_eq!(glyphs.status_separator.as_deref(), Some(" :: "));
    }
}
