//! Completion trigger popup navigation, acceptance, and refresh for [`App`].

use std::path::Path;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::input::trigger::{TriggerContext, TriggerRouter};

impl App {
    pub(super) fn handle_trigger_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let Some(trigger) = self.composer.active_trigger.as_mut() else {
            return false;
        };
        match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                trigger.select_prev();
                true
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                trigger.select_next();
                true
            }
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.composer.clear_trigger();
                true
            }
            (KeyCode::Tab, KeyModifiers::NONE) => {
                let selected = trigger.selected;
                self.accept_trigger_candidate(selected, now);
                true
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let selected = trigger.selected;
                let is_line_start_command = trigger.prefix
                    == self.tui_config.input.triggers.command
                    && self.composer.input.as_str()[..trigger.start_byte]
                        .trim()
                        .is_empty();
                if is_line_start_command {
                    self.replace_trigger_candidate(selected, false, now);
                    return false;
                }
                let current_token = self
                    .composer
                    .input
                    .as_str()
                    .get(trigger.start_byte..trigger.end_byte);
                if trigger
                    .selected_candidate()
                    .is_some_and(|c| current_token == Some(c.insert_text.as_str()))
                {
                    self.composer.clear_trigger();
                    return false;
                }
                self.accept_trigger_candidate(selected, now);
                true
            }
            _ => false,
        }
    }

    pub(in crate::app) fn accept_trigger_candidate(&mut self, candidate_idx: usize, now: Instant) {
        self.replace_trigger_candidate(candidate_idx, true, now);
    }

    fn replace_trigger_candidate(
        &mut self,
        candidate_idx: usize,
        trailing_space: bool,
        now: Instant,
    ) {
        let Some(trigger) = self.composer.active_trigger.as_ref() else {
            return;
        };
        if candidate_idx >= trigger.candidates.len() {
            return;
        }
        let Some(trigger) = self.composer.active_trigger.take() else {
            return;
        };
        self.composer.cached_trigger_files = None;
        if let Some(candidate) = trigger.candidates.get(candidate_idx) {
            let replacement = if trailing_space {
                format!("{} ", candidate.insert_text)
            } else {
                candidate.insert_text.clone()
            };
            self.composer
                .input
                .replace_range(trigger.start_byte, trigger.end_byte, &replacement);
            self.composer.reset_history_browsing();
            self.activity.record_typing(now);
        }
    }

    pub(super) fn refresh_trigger(&mut self) {
        if self.fullscreen.is_some() || self.overlay.is_some() {
            self.composer.clear_trigger();
            return;
        }
        let router = TriggerRouter::from_config(&self.tui_config.input.triggers);
        let ctx = TriggerContext {
            commands: &self.commands,
            skills: self.session.skills.as_deref(),
            cwd: self.session.cwd.as_deref().map(Path::new),
        };
        let detected = router.detect_with_file_cache(
            self.composer.input.as_str(),
            self.composer.input.cursor(),
            &ctx,
            &mut self.composer.cached_trigger_files,
        );
        let token_spans = self.composer.inline_token_spans();
        let inside_token = detected.as_ref().is_some_and(|trigger| {
            token_spans
                .iter()
                .any(|span| span.start <= trigger.start_byte && trigger.start_byte < span.end)
        });
        if inside_token {
            self.composer.clear_trigger();
        } else {
            self.composer.active_trigger = detected;
        }
    }
}
