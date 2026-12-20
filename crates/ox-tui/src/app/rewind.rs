//! Fullscreen `/rewind` picker state and key handling.

use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::events::is_rewindable_user_turn;
use super::{App, AppAction, BUSY_COMMAND_NOTICE_KEY, FullscreenMode, RewindState, message_text};
use crate::notices::NoticeSeverity;

impl RewindState {
    const fn new(turn_count: usize, prefill: bool, saved_expanded: bool) -> Self {
        Self {
            selected_turn: turn_count.saturating_sub(1),
            turn_count,
            prefill,
            saved_expanded,
            scroll: Cell::new(0),
            needs_scroll_to_selected: Cell::new(true),
        }
    }

    fn select_prev(&mut self) {
        self.selected_turn = self.selected_turn.saturating_sub(1);
        self.needs_scroll_to_selected.set(true);
    }

    fn select_next(&mut self) {
        let max_turn = self.turn_count.saturating_sub(1);
        self.selected_turn = (self.selected_turn + 1).min(max_turn);
        self.needs_scroll_to_selected.set(true);
    }

    pub(super) fn select_turn(&mut self, idx: usize) -> bool {
        if idx >= self.turn_count {
            return false;
        }
        self.selected_turn = idx;
        self.needs_scroll_to_selected.set(false);
        true
    }

    pub(super) fn scroll_by(&self, lines: u16, up: bool) {
        let next = if up {
            self.scroll.get().saturating_add(lines)
        } else {
            self.scroll.get().saturating_sub(lines)
        };
        self.scroll.set(next);
        self.needs_scroll_to_selected.set(false);
    }
}

impl App {
    pub(super) fn open_rewind_picker(&mut self, prefill: bool) {
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot rewind while the agent is busy.",
            );
            return;
        }
        let has_summary = self.transcript.has_leading_compaction_summary;
        let turn_count = self
            .transcript
            .messages
            .iter()
            .enumerate()
            .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
            .count();
        if turn_count == 0 {
            self.push_system_message("no user turns to rewind to");
            return;
        }
        self.clear_overlay();
        self.last_click = None;
        self.composer.clear_trigger();
        self.set_fullscreen(FullscreenMode::Rewind(RewindState::new(
            turn_count,
            prefill,
            self.transcript.expanded,
        )));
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
                    state.select_prev();
                }
                None
            }

            (KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::Rewind(state)) = &mut self.fullscreen {
                    state.select_next();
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
        let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        Some(AppAction::Rewind {
            turn_index: state.selected_turn,
            prefill: state.prefill,
        })
    }

    pub(super) fn fork_rewind(&mut self) -> Option<AppAction> {
        let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() else {
            return None;
        };
        self.last_click = None;
        self.transcript.expanded = state.saved_expanded;
        let has_summary = self.transcript.has_leading_compaction_summary;
        let prefill = if state.prefill {
            self.transcript
                .messages
                .iter()
                .enumerate()
                .filter(|&(idx, message)| is_rewindable_user_turn(idx, message, has_summary))
                .nth(state.selected_turn)
                .map(|(_, msg)| message_text(msg))
        } else {
            None
        };
        Some(AppAction::Fork {
            turn_index: Some(state.selected_turn),
            prefill,
        })
    }

    pub(super) fn cancel_rewind(&mut self) {
        if let Some(FullscreenMode::Rewind(state)) = self.take_fullscreen() {
            self.last_click = None;
            self.transcript.expanded = state.saved_expanded;
        }
    }
}
