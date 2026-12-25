//! Session-only `/theme` live-preview picker and direct theme switching for [`App`].

use std::time::Duration;

use super::{App, AppAction, OverlayKind, ThemeRestore};
use crate::input::overlay::Overlay;
use crate::notices::{Notice, NoticeSeverity};
use crate::style::config::resolve_tui_config;
use crate::style::theme::{Theme, ThemeEntry, discover_themes, resolve_theme_spec};

const THEME_SWITCH_NOTICE_KEY: &str = "theme.switch";
const THEME_NOTICE_TTL: Duration = Duration::from_secs(8);

/// Saved `[tui]` configuration layers so live theme switches can re-resolve theme-bundled `[tui]`
/// defaults without losing preset or user overrides.
#[derive(Debug, Clone)]
pub(super) struct TuiOverrideLayers {
    pub(super) preset: Option<toml::Table>,
    pub(super) user_tui: toml::Table,
}

impl App {
    pub(super) fn apply_theme_command(&mut self, target: Option<String>) -> Option<AppAction> {
        let Some(spec) = target else {
            self.open_theme_picker();
            return None;
        };

        match resolve_theme_spec(
            &spec,
            self.theme_state.dir.as_deref(),
            self.theme_state.dir_is_config_local,
        ) {
            Ok((name, theme, config_value)) => {
                self.apply_theme_session_only(&name, theme, &config_value);
            }
            Err(err) => self.queue_theme_notice(NoticeSeverity::Warn, err.to_string()),
        }
        None
    }

    fn open_theme_picker(&mut self) {
        let entries = discover_themes(self.theme_state.dir.as_deref());
        let selected = entries
            .iter()
            .position(|entry| {
                entry
                    .name
                    .eq_ignore_ascii_case(&self.theme_state.active_name)
            })
            .unwrap_or(0);
        let items: Vec<String> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                let custom_suffix = if entry.is_custom() { " (custom)" } else { "" };
                let active_suffix = if idx == selected
                    && entry
                        .name
                        .eq_ignore_ascii_case(&self.theme_state.active_name)
                {
                    " (active)"
                } else {
                    ""
                };
                format!("{}{custom_suffix}{active_suffix}", entry.name)
            })
            .collect();
        let previous = Box::new(ThemeRestore {
            theme: self.theme_state.theme.clone(),
            theme_name: self.theme_state.active_name.clone(),
            tui_config: (*self.tui_config).clone(),
        });

        self.open_overlay_with_kind(
            Overlay::select_with_selected("Theme", items, selected),
            OverlayKind::ThemePicker {
                entries,
                previous,
                previewed_index: Some(selected),
            },
        );
    }

    /// Live-previews the highlighted `/theme` picker row when selection or filtering moves.
    pub(super) fn sync_theme_preview(&mut self) {
        let next_entry = {
            let Some(active) = self.overlay.as_mut() else {
                return;
            };
            let selected_idx = active.overlay.selected_unfiltered_index();
            let OverlayKind::ThemePicker {
                entries,
                previewed_index,
                ..
            } = &mut active.kind
            else {
                return;
            };
            if *previewed_index == selected_idx {
                return;
            }
            *previewed_index = selected_idx;
            selected_idx.and_then(|idx| entries.get(idx).cloned())
        };

        let Some(entry) = next_entry else {
            return;
        };
        match entry.load() {
            Ok(theme) => {
                if let Err(err) = self.apply_live_theme(theme) {
                    self.queue_theme_notice(
                        NoticeSeverity::Warn,
                        format!("Theme preview applied without [tui] overrides: {err}"),
                    );
                }
            }
            Err(err) => self.queue_theme_notice(NoticeSeverity::Warn, err.to_string()),
        }
    }

    pub(super) fn commit_theme_selection(
        &mut self,
        entries: &[ThemeEntry],
        index: usize,
        previous: ThemeRestore,
    ) {
        let Some(entry) = entries.get(index) else {
            self.restore_theme(previous);
            return;
        };
        let config_value = entry.config_value(self.theme_state.dir_is_config_local);
        match entry.load() {
            Ok(theme) => self.apply_theme_session_only(&entry.name, theme, &config_value),
            Err(err) => {
                self.restore_theme(previous);
                self.queue_theme_notice(NoticeSeverity::Warn, err.to_string());
            }
        }
    }

    pub(super) fn restore_theme(&mut self, mut previous: ThemeRestore) {
        previous.tui_config.input.mouse.capture = self.tui_config.input.mouse.capture;
        self.theme_state.theme = previous.theme;
        self.theme_state.active_name = previous.theme_name;
        self.apply_tui_config(previous.tui_config);
    }

    fn apply_theme_session_only(&mut self, name: &str, theme: Theme, config_value: &str) {
        let tui_warning = self.apply_live_theme(theme).err();
        name.clone_into(&mut self.theme_state.active_name);
        let (severity, summary) = match tui_warning {
            Some(err) => (
                NoticeSeverity::Warn,
                format!("Theme: {name} ([tui] overrides skipped: {err})"),
            ),
            None => (NoticeSeverity::Info, format!("Theme: {name}")),
        };
        self.notify_session_only_switch(
            THEME_SWITCH_NOTICE_KEY,
            severity,
            summary,
            Some(("theme", config_value)),
            None,
        );
    }

    fn queue_theme_notice(&mut self, severity: NoticeSeverity, message: String) {
        self.upsert_notice(
            Notice::new(THEME_SWITCH_NOTICE_KEY, severity, message).queued_for(THEME_NOTICE_TTL),
        );
    }

    fn apply_live_theme(&mut self, theme: Theme) -> Result<(), String> {
        let mut tui_err = None;
        if let Some(layers) = &self.theme_state.tui_layers {
            match resolve_tui_config(
                theme.tui_overrides(),
                layers.preset.as_ref(),
                &layers.user_tui,
            ) {
                Ok(mut resolved) => {
                    resolved.input.mouse.capture = self.tui_config.input.mouse.capture;
                    self.apply_tui_config(resolved);
                }
                Err(err) => {
                    tui_err = Some(format!("{err:#}"));
                }
            }
        }
        self.theme_state.theme = theme;
        tui_err.map_or(Ok(()), Err)
    }
}
