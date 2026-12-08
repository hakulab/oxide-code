//! Fullscreen `/rewind` picker state and key handling.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::session::is_user_turn;

use super::{App, AppAction, FullscreenMode, RewindState, message_text};

impl App {
    pub(super) fn open_rewind_picker(&mut self, prefill: bool) {
        if self.is_busy() {
            self.push_system_message("Cannot rewind while the agent is busy.");
            return;
        }
        let turn_count = self
            .transcript
            .messages
            .iter()
            .filter(|message| is_user_turn(message))
            .count();
        if turn_count == 0 {
            self.push_system_message("no user turns to rewind to");
            return;
        }
        self.overlay = None;
        self.last_click = None;
        self.composer.clear_trigger();
        self.fullscreen = Some(FullscreenMode::Rewind(RewindState {
            selected_turn: turn_count - 1,
            turn_count,
            prefill,
            saved_expanded: self.transcript.expanded,
            scroll: Cell::new(0),
            needs_scroll_to_selected: Cell::new(true),
        }));
    }

    pub(super) fn handle_rewind_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if let Some(command) = self.keymap.resolve(&key)
            && self.execute_transcript_viewport_command(command)
        {
            return None;
        }

        match (key.code, key.modifiers) {
            (KeyCode::Up | KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::BackTab, _) => {
                if let Some(FullscreenMode::Rewind(state)) = &mut self.fullscreen {
                    state.selected_turn = state.selected_turn.saturating_sub(1);
                    state.needs_scroll_to_selected.set(true);
                }
                None
            }

            (KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::Rewind(state)) = &mut self.fullscreen {
                    let max_turn = state.turn_count.saturating_sub(1);
                    state.selected_turn = (state.selected_turn + 1).min(max_turn);
                    state.needs_scroll_to_selected.set(true);
                }
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => self.confirm_rewind(),

            (KeyCode::Char('f'), KeyModifiers::NONE) => self.fork_rewind(),

            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.cancel_rewind();
                None
            }

            _ => None,
        }
    }

    pub(super) fn confirm_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        self.apply_rewind(state.selected_turn, state.prefill);
        Some(AppAction::Rewind {
            turn_index: state.selected_turn,
            prefill: state.prefill,
        })
    }

    pub(super) fn fork_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        if state.prefill
            && let Some(msg) = self
                .transcript
                .messages
                .iter()
                .filter(|message| is_user_turn(message))
                .nth(state.selected_turn)
        {
            self.set_input(message_text(msg));
        }
        Some(AppAction::Fork(Some(state.selected_turn)))
    }

    pub(super) fn cancel_rewind(&mut self) {
        if let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() {
            self.last_click = None;
            self.transcript.expanded = state.saved_expanded;
        }
    }
}
