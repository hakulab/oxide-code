//! Completion trigger popup navigation, acceptance, and refresh for [`App`].

use std::path::Path;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::input::trigger::{TriggerContext, TriggerRouter};

impl App {
    pub(super) fn handle_trigger_key(&mut self, key: KeyEvent, now: Instant) -> bool {
        let command_trigger = self.tui_config.input.triggers.command;
        let composer = &mut self.active_session_mut().composer;
        let Some(trigger) = composer.active_trigger.as_mut() else {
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
                composer.clear_trigger();
                true
            }
            (KeyCode::Tab, KeyModifiers::NONE) => {
                let selected = trigger.selected;
                self.accept_trigger_candidate(selected, now);
                true
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let selected = trigger.selected;
                let is_line_start_command = trigger.prefix == command_trigger
                    && composer.input.as_str()[..trigger.start_byte]
                        .trim()
                        .is_empty();
                if is_line_start_command {
                    self.replace_trigger_candidate(selected, false, now);
                    return false;
                }
                let current_token = composer
                    .input
                    .as_str()
                    .get(trigger.start_byte..trigger.end_byte);
                if trigger
                    .selected_candidate()
                    .is_some_and(|c| current_token == Some(c.insert_text.as_str()))
                {
                    composer.clear_trigger();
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
        let session = self.active_session_mut();
        let Some(trigger) = session.composer.active_trigger.as_ref() else {
            return;
        };
        if candidate_idx >= trigger.candidates.len() {
            return;
        }
        let Some(trigger) = session.composer.active_trigger.take() else {
            return;
        };
        session.composer.cached_trigger_files = None;
        if let Some(candidate) = trigger.candidates.get(candidate_idx) {
            let replacement = if trailing_space {
                format!("{} ", candidate.insert_text)
            } else {
                candidate.insert_text.clone()
            };
            session.composer.input.replace_range(
                trigger.start_byte,
                trigger.end_byte,
                &replacement,
            );
            session.composer.reset_history_browsing();
            session.composer.recompute_local_ghost();
            session.activity.record_typing(now);
        }
    }

    pub(super) fn refresh_trigger(&mut self) {
        if self.fullscreen.is_some() || self.overlay.is_some() {
            self.active_session_mut().composer.clear_trigger();
            return;
        }
        let router = TriggerRouter::from_config(&self.tui_config.input.triggers);
        let session = self.sessions.active_mut();
        let had_trigger = session.composer.active_trigger.is_some();
        let ctx = TriggerContext {
            commands: &self.commands,
            cwd: session.meta.cwd.as_deref().map(Path::new),
        };
        let detected = router.detect_with_file_cache(
            session.composer.input.as_str(),
            session.composer.input.cursor(),
            &ctx,
            &mut session.composer.cached_trigger_files,
        );
        let token_spans = session.composer.inline_token_spans();
        let inside_token = detected.as_ref().is_some_and(|trigger| {
            token_spans
                .iter()
                .any(|span| span.start <= trigger.start_byte && trigger.start_byte < span.end)
        });
        if inside_token {
            session.composer.clear_trigger();
        } else {
            session.composer.active_trigger = detected;
        }
        if session.composer.active_trigger.is_some() {
            session.composer.ghost_suffix = None;
        } else if had_trigger {
            session.composer.recompute_local_ghost();
        }
    }
}
