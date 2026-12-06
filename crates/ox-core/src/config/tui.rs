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
    AccentBar,
    /// Prompt glyph (`❯ `) on user messages, unprefixed assistant prose.
    #[default]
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
    /// Override for horizontal padding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<u16>,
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
    /// Override for input horizontal padding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<u16>,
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
    /// Override for live activity indicator visibility above the input box.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_indicator: Option<bool>,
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
    /// Partial contextual hint overrides (`[tui.hints]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hints: Option<TuiHintsPatch>,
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
            && self.hints.is_none()
    }

    /// Merges `overlay` onto `self`, letting any `Some` field in `overlay` win.
    pub fn merge(&mut self, overlay: Self) {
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
            merge_input_patch(target, overlay_input);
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
            merge_opt(
                &mut target.activity_indicator,
                overlay_chrome.activity_indicator,
            );
        }

        if let Some(overlay_glyphs) = overlay.glyphs {
            let target = self.glyphs.get_or_insert_with(TuiGlyphsPatch::default);
            merge_opt(&mut target.accent_bar, overlay_glyphs.accent_bar);
            merge_opt(&mut target.tool_collapsed, overlay_glyphs.tool_collapsed);
            merge_opt(&mut target.tool_expanded, overlay_glyphs.tool_expanded);
            merge_opt(&mut target.tool_ok, overlay_glyphs.tool_ok);
            merge_opt(&mut target.tool_error, overlay_glyphs.tool_error);
            merge_opt(&mut target.spinner, overlay_glyphs.spinner);
            merge_opt(&mut target.tool_running, overlay_glyphs.tool_running);
            merge_opt(
                &mut target.status_separator,
                overlay_glyphs.status_separator,
            );
            merge_opt(&mut target.attachment, overlay_glyphs.attachment);
            merge_opt(&mut target.search, overlay_glyphs.search);
        }

        if let Some(overlay_hints) = overlay.hints {
            let target = self.hints.get_or_insert_with(TuiHintsPatch::default);
            merge_opt(&mut target.enabled, overlay_hints.enabled);
            merge_opt(
                &mut target.max_shows_per_hint,
                overlay_hints.max_shows_per_hint,
            );
            merge_opt(&mut target.cooldown_secs, overlay_hints.cooldown_secs);
            merge_opt(
                &mut target.min_interval_secs,
                overlay_hints.min_interval_secs,
            );
        }
    }
}

fn merge_opt<T>(target: &mut Option<T>, overlay: Option<T>) {
    if overlay.is_some() {
        *target = overlay;
    }
}

fn merge_input_patch(target: &mut TuiInputPatch, overlay: TuiInputPatch) {
    merge_opt(&mut target.border, overlay.border);
    merge_opt(&mut target.prompt, overlay.prompt);
    merge_opt(&mut target.placeholder, overlay.placeholder);
    merge_opt(&mut target.padding_x, overlay.padding_x);
    merge_opt(&mut target.min_height, overlay.min_height);
    merge_opt(&mut target.max_height, overlay.max_height);
    merge_opt(&mut target.chord_timeout_ms, overlay.chord_timeout_ms);

    if let Some(overlay_mouse) = overlay.mouse {
        let mouse = target.mouse.get_or_insert_with(TuiMousePatch::default);
        merge_opt(&mut mouse.capture, overlay_mouse.capture);
        merge_opt(&mut mouse.scroll_lines, overlay_mouse.scroll_lines);
    }

    if let Some(overlay_paste) = overlay.paste {
        let paste = target.paste.get_or_insert_with(TuiPastePatch::default);
        merge_opt(&mut paste.fold_lines, overlay_paste.fold_lines);
        merge_opt(&mut paste.fold_chars, overlay_paste.fold_chars);
    }

    if let Some(overlay_triggers) = overlay.triggers {
        let triggers = target.triggers.get_or_insert_with(TuiTriggerPatch::default);
        merge_opt(&mut triggers.command, overlay_triggers.command);
        merge_opt(&mut triggers.shell, overlay_triggers.shell);
        merge_opt(&mut triggers.file, overlay_triggers.file);
        merge_opt(&mut triggers.skill, overlay_triggers.skill);
        merge_opt(
            &mut triggers.shell_inject_default,
            overlay_triggers.shell_inject_default,
        );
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
            transcript_border = true
            message_style = "prompt"
            tool_style = "card"
            density = "relaxed"
            show_dividers = true
            activity_indicator = true
        "#};
        let overlay_toml = indoc! {r##"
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
            transcript_border = false
            message_style = "box"
            tool_style = "compact"
            density = "compact"
            show_dividers = false
            activity_indicator = false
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
        assert_eq!(layout.padding_x, Some(3));

        let input = base.input.expect("input patch should be present");
        assert_merged_input(&input);

        let chrome = base.chrome.expect("chrome patch should be present");
        assert_eq!(chrome.transcript_border, Some(false));
        assert_eq!(chrome.message_style, Some(MessageStyle::Box));
        assert_eq!(chrome.tool_style, Some(ToolStyle::Compact));
        assert_eq!(chrome.density, Some(Density::Compact));
        assert_eq!(chrome.show_dividers, Some(false));
        assert_eq!(chrome.activity_indicator, Some(false));
    }

    fn assert_merged_input(input: &TuiInputPatch) {
        assert_eq!(input.border, Some(InputBorderStyle::Plain));
        assert_eq!(input.prompt.as_deref(), Some("> "));
        assert_eq!(input.placeholder.as_deref(), Some("Type..."));
        assert_eq!(input.padding_x, Some(0));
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
            accent_bar = "! "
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
            accent_bar = "┃ "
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
        assert_eq!(glyphs.accent_bar.as_deref(), Some("┃ "));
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
}
