//! Declarative TUI layout, input, chrome, and glyph configuration and preset loading.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

pub use ox_core::config::{
    Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiChromeConfig,
    TuiChromePatch, TuiConfig, TuiConfigPatch, TuiGlyphsConfig, TuiGlyphsPatch, TuiInputConfig,
    TuiInputPatch, TuiLayoutConfig, TuiLayoutPatch,
};

const BUILTIN_TUI_PRESET_NAMES: &[&str] = &["default", "ascii", "nerd", "compact"];
const DEFAULT_TUI_PRESET_TOML: &str = include_str!("../tui/default.toml");
const ASCII_TUI_PRESET_TOML: &str = include_str!("../tui/ascii.toml");
const NERD_TUI_PRESET_TOML: &str = include_str!("../tui/nerd.toml");
const COMPACT_TUI_PRESET_TOML: &str = include_str!("../tui/compact.toml");

/// Serializable TOML TUI preset definition supporting optional inheritance from a built-in preset
/// or another preset file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiPresetFile {
    /// Optional parent preset name (`default`, `ascii`, `nerd`, `compact`) or relative / absolute
    /// path to another preset TOML file.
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
}

impl TuiPresetFile {
    fn into_patch(self) -> TuiConfigPatch {
        TuiConfigPatch {
            preset: None,
            layout: self.layout,
            input: self.input,
            chrome: self.chrome,
            glyphs: self.glyphs,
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
    let mut visited = HashSet::new();
    load_tui_preset_from_toml_with_context(input, None, &mut visited)
}

/// Loads a TOML TUI preset file from disk, resolving `inherits` against built-in presets or
/// relative / absolute preset file paths with cycle detection.
pub fn load_tui_preset_file(path: impl AsRef<Path>) -> Result<TuiConfigPatch> {
    let mut visited = HashSet::new();
    load_tui_preset_file_inner(path.as_ref(), &mut visited)
}

fn load_tui_preset_file_inner(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<TuiConfigPatch> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical.clone()) {
        bail!(
            "TUI preset inheritance cycle detected at `{}`",
            canonical.display()
        );
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read TUI preset file `{}`", path.display()))?;
    let base_dir = path.parent();
    let result = load_tui_preset_from_toml_with_context(&content, base_dir, visited);
    visited.remove(&canonical);
    result
}

fn load_tui_preset_from_toml_with_context(
    input: &str,
    base_dir: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
) -> Result<TuiConfigPatch> {
    let spec: TuiPresetFile = toml::from_str(input).context("failed to parse TUI preset TOML")?;
    let mut patch = if let Some(parent) = spec.inherits.as_deref() {
        if let Some(builtin) = load_builtin_tui_preset(parent) {
            builtin
        } else {
            let parent_path = Path::new(parent);
            let resolved = if parent_path.is_absolute() {
                parent_path.to_path_buf()
            } else if let Some(dir) = base_dir {
                dir.join(parent_path)
            } else {
                parent_path.to_path_buf()
            };
            if !resolved.exists() {
                bail!("unknown inherited TUI preset `{parent}`");
            }
            load_tui_preset_file_inner(&resolved, visited)?
        }
    } else {
        TuiConfigPatch::default()
    };

    patch.merge(spec.into_patch());
    Ok(patch)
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
    if let Some(default_patch) = load_builtin_tui_preset("default") {
        config.apply(&default_patch);
    }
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
        Density, InputBorderStyle, LayoutSlot, MessageStyle, ToolStyle, TuiConfig, TuiConfigPatch,
        builtin_tui_preset_names, load_builtin_tui_preset, load_tui_preset_file,
        load_tui_preset_from_toml, resolve_tui_config,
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
    fn builtin_presets_load_and_layer_cleanly() {
        assert_eq!(
            builtin_tui_preset_names(),
            &["default", "ascii", "nerd", "compact"]
        );
        assert!(load_builtin_tui_preset("unknown").is_none());

        let cases = [
            ("default", "❯ ", "▎ ", "▸", " · ", 1, Density::Normal),
            ("ascii", "> ", "| ", ">", " | ", 1, Density::Normal),
            (" ASCII ", "> ", "| ", ">", " | ", 1, Density::Normal),
            (
                "nerd",
                "❯ ",
                "▎ ",
                "\u{f054}",
                " \u{e0b1} ",
                1,
                Density::Normal,
            ),
            ("compact", "❯ ", "▎ ", "▸", " · ", 0, Density::Compact),
        ];

        for (name, prompt, accent_bar, tool_collapsed, sep, padding_x, density) in cases {
            let patch = load_builtin_tui_preset(name).expect("built-in preset should load");
            let resolved = resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default());
            assert_eq!(resolved.input.prompt, prompt, "{name}");
            assert_eq!(resolved.glyphs.accent_bar, accent_bar, "{name}");
            assert_eq!(resolved.glyphs.tool_collapsed, tool_collapsed, "{name}");
            assert_eq!(resolved.glyphs.status_separator, sep, "{name}");
            assert_eq!(resolved.layout.padding_x, padding_x, "{name}");
            assert_eq!(resolved.chrome.density, density, "{name}");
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
}
