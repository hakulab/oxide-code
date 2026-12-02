//! Declarative TUI layout, input, and chrome configuration.

pub use ox_core::config::{
    Density, GlyphPreset, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiInputConfig,
    TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch,
};

/// Resolves the effective [`TuiConfig`] by layering optional theme `[tui]` defaults underneath
/// explicit user `[tui]` overrides.
#[must_use]
pub fn resolve_tui_config(
    theme_defaults: Option<&TuiConfigPatch>,
    user_overrides: &TuiConfigPatch,
) -> TuiConfig {
    let mut config = TuiConfig::default();
    if let Some(theme_patch) = theme_defaults {
        config.apply(theme_patch);
    }
    config.apply(user_overrides);
    config
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::{
        Density, GlyphPreset, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig,
        TuiConfigPatch, resolve_tui_config,
    };

    #[test]
    fn defaults_match_minimal_chrome_and_layout() {
        let cfg = TuiConfig::default();
        assert_eq!(
            cfg.layout.slots,
            vec![
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ]
        );
        assert_eq!(cfg.layout.padding_x, 1);
        assert_eq!(cfg.input.border, InputBorderStyle::TopBottom);
        assert_eq!(cfg.input.prompt, "❯ ");
        assert_eq!(cfg.input.placeholder, "Ask anything... (/help)");
        assert_eq!(cfg.input.padding_x, 1);
        assert_eq!(cfg.input.min_height, 1);
        assert_eq!(cfg.input.max_height, 6);
        assert!(!cfg.chrome.transcript_border);
        assert_eq!(cfg.chrome.message_style, MessageStyle::AccentBar);
        assert_eq!(cfg.chrome.tool_style, ToolStyle::Compact);
        assert_eq!(cfg.chrome.density, Density::Normal);
        assert!(!cfg.chrome.show_dividers);
    }

    #[test]
    fn user_overrides_take_precedence_over_theme_tui_defaults() {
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
            density = "compact"
        "#};

        let theme_patch: TuiConfigPatch =
            toml::from_str(theme_toml).expect("theme tui patch should parse");
        let user_patch: TuiConfigPatch =
            toml::from_str(user_toml).expect("user tui patch should parse");

        let resolved = resolve_tui_config(Some(&theme_patch), &user_patch);
        assert_eq!(
            resolved.layout.slots,
            vec![
                LayoutSlot::Header,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Statusline,
            ]
        );
        assert_eq!(resolved.layout.padding_x, 2);
        assert_eq!(resolved.input.border, InputBorderStyle::None);
        assert_eq!(resolved.input.prompt, "> ");
        assert_eq!(resolved.chrome.density, Density::Compact);
        assert_eq!(resolved.chrome.tool_style, ToolStyle::Card);
    }

    #[test]
    fn glyph_preset_populates_icons_and_allows_individual_overrides() {
        let user_toml = indoc! {r#"
            [glyphs]
            preset = "ascii"
            tool_ok = "OK"
        "#};
        let patch: TuiConfigPatch = toml::from_str(user_toml).expect("glyph patch should parse");
        let resolved = resolve_tui_config(None, &patch);

        assert_eq!(resolved.glyphs.preset, GlyphPreset::Ascii);
        assert_eq!(resolved.glyphs.accent_bar, "| ");
        assert_eq!(resolved.glyphs.tool_collapsed, ">");
        assert_eq!(resolved.glyphs.tool_expanded, "v");
        assert_eq!(resolved.glyphs.tool_ok, "OK");
        assert_eq!(resolved.glyphs.tool_error, "x");
        assert_eq!(resolved.glyphs.tool_running, "...");
        assert_eq!(resolved.glyphs.status_separator, " | ");
    }
}
