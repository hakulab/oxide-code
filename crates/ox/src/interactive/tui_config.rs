//! TUI theme, preset, statusline, and keymap configuration resolution.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use ox_tui::{
    Keymap, StatusLineConfig, Theme, TuiConfig, default_themes_dir, load_builtin_tui_preset,
    load_tui_preset_file, parse_keybindings_table, resolve_tui_config,
};

use crate::runtime::RawTuiConfig;

pub(super) struct ParsedTuiConfig {
    pub(super) theme: Theme,
    pub(super) theme_name: String,
    pub(super) themes_dir: Option<PathBuf>,
    pub(super) themes_dir_is_config_local: bool,
    pub(super) tui_config: TuiConfig,
    pub(super) tui_preset: Option<toml::Table>,
    pub(super) user_tui: toml::Table,
    pub(super) statusline: StatusLineConfig,
    pub(super) keymap: Keymap,
}

pub(super) fn parse_tui_config(mut raw: RawTuiConfig) -> Result<ParsedTuiConfig> {
    let location = raw
        .source_path
        .as_deref()
        .map_or_else(|| "configuration".to_owned(), |p| p.display().to_string());
    if let Some(other) = raw.tui.remove("preset") {
        bail!(
            "invalid `[tui]` configuration in {location}: `preset` must be a string, got {}",
            other.type_str()
        );
    }
    let theme = resolve_theme(raw.theme.as_deref())?;
    let theme_name = derive_theme_name(raw.theme.as_deref());
    let (themes_dir, themes_dir_is_config_local) = resolve_themes_dir(raw.source_path.as_deref());
    let preset = resolve_tui_preset(raw.preset.as_deref())?;
    let tui_config = resolve_tui_config(theme.tui_overrides(), preset.as_ref(), &raw.tui)
        .with_context(|| format!("invalid `[tui]` configuration in {location}"))?;
    let statusline = StatusLineConfig::from_toml_table(raw.statusline)
        .with_context(|| format!("invalid `[statusline]` configuration in {location}"))?;
    let keybindings = parse_keybindings_table(raw.keybindings)
        .with_context(|| format!("invalid `[keybindings]` configuration in {location}"))?;
    let keymap = Keymap::from_config(&keybindings)?;
    Ok(ParsedTuiConfig {
        theme,
        theme_name,
        themes_dir,
        themes_dir_is_config_local,
        tui_config,
        tui_preset: preset,
        user_tui: raw.tui,
        statusline,
        keymap,
    })
}

fn derive_theme_name(spec: Option<&str>) -> String {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        Some(spec) if Theme::by_name(spec).is_some() => spec.to_ascii_lowercase(),
        Some(spec) => Path::new(spec)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or(spec)
            .to_owned(),
        None => Theme::builtin_names()[0].to_owned(),
    }
}

pub(super) fn resolve_themes_dir(source_path: Option<&Path>) -> (Option<PathBuf>, bool) {
    let default_dir = default_themes_dir();
    if let Some(dir) = source_path
        .and_then(|path| {
            if path.is_dir() {
                Some(path)
            } else {
                path.parent()
            }
        })
        .map(|base| base.join("themes"))
    {
        if dir.is_dir() {
            return (Some(dir), true);
        }
        let is_config_local = default_dir.as_deref() == Some(dir.as_path());
        return (default_dir, is_config_local);
    }
    (default_dir, true)
}

pub(super) fn resolve_theme(theme: Option<&str>) -> Result<Theme> {
    match theme {
        Some(spec) => {
            if let Some(builtin) = Theme::by_name(spec) {
                Ok(builtin)
            } else {
                Theme::load_file(spec).with_context(|| format!("failed to load theme `{spec}`"))
            }
        }

        None => Ok(Theme::default()),
    }
}

pub(super) fn resolve_tui_preset(preset: Option<&str>) -> Result<Option<toml::Table>> {
    match preset {
        Some(spec) => {
            if let Some(builtin) = load_builtin_tui_preset(spec) {
                Ok(Some(builtin))
            } else {
                load_tui_preset_file(spec)
                    .map(Some)
                    .with_context(|| format!("failed to load TUI preset `{spec}`"))
            }
        }

        None => Ok(None),
    }
}
