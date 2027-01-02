//! Composer text-editing commands, steering recall, and prompt-history navigation for [`App`].

use std::time::Instant;

use crate::app::{App, AppAction, OverlayKind};
use crate::hints::HINT_ID_CLEAR_INPUT;
use crate::input::history::format_history_preview;
use crate::input::keymap::CommandId;
use crate::input::overlay::{Overlay, SelectItem};
use crate::input::text_input::TextInput;
use crate::input::trigger::parse_shell_prefix;

enum SteeringRecall {
    Recalled,
    RequestDaemon,
    None,
}

impl App {
    #[cfg(test)]
    pub(in crate::app) fn execute_input_command(
        &mut self,
        command: CommandId,
    ) -> Option<AppAction> {
        let now = self.task_clock_now();
        self.execute_input_command_at(command, now)
    }

    pub(super) fn execute_input_command_at(
        &mut self,
        command: CommandId,
        now: Instant,
    ) -> Option<AppAction> {
        match command {
            CommandId::Backspace => {
                let session = self.active_session_mut();
                session.composer.backspace_at_cursor();
                session.composer.reset_history_browsing();
                session.activity.record_typing(now);
            }
            CommandId::Delete => {
                let session = self.active_session_mut();
                session.composer.delete_at_cursor();
                session.composer.reset_history_browsing();
                session.activity.record_typing(now);
            }
            CommandId::MoveCursorLeft => {
                self.active_session_mut().composer.move_left();
                self.clamp_cursor_to_shell_body();
            }
            CommandId::MoveCursorRight => self.active_session_mut().composer.move_right(),
            CommandId::MoveWordLeft => {
                self.active_session_mut().composer.move_word_left();
                self.clamp_cursor_to_shell_body();
            }
            CommandId::MoveWordRight => self.active_session_mut().composer.move_word_right(),
            CommandId::KillWordLeft => {
                let session = self.active_session_mut();
                session.composer.kill_word_left();
                session.composer.reset_history_browsing();
                session.activity.record_typing(now);
            }
            CommandId::KillWordRight => {
                let session = self.active_session_mut();
                session.composer.kill_word_right();
                session.composer.reset_history_browsing();
                session.activity.record_typing(now);
            }
            CommandId::ClearInput => {
                self.mark_hint_feature_used(HINT_ID_CLEAR_INPUT);
                let session = self.active_session_mut();
                if !session.composer.is_empty() {
                    session.composer.clear_all();
                    session.activity.record_typing(now);
                }
            }
            CommandId::KillToLineStart | CommandId::KillToLineEnd => {
                self.execute_line_kill_at(command, now);
            }
            CommandId::HistoryPrev => {
                if self.active_session().composer.is_empty() {
                    match self.recall_pending_steering() {
                        SteeringRecall::Recalled => return None,
                        SteeringRecall::RequestDaemon => {
                            return Some(AppAction::RecallPendingSteering);
                        }
                        SteeringRecall::None => {}
                    }
                }
                if self.active_session_mut().composer.move_up() {
                    self.clamp_cursor_to_shell_body();
                } else {
                    self.active_session_mut().composer.history_prev();
                }
            }
            CommandId::HistoryNext => {
                let composer = &mut self.active_session_mut().composer;
                if !composer.move_down() && !composer.history_next() {
                    _ = self.focus_task_strip();
                }
            }
            CommandId::ReverseSearch => self.open_reverse_search(),
            other => self.execute_fallback_input_command_at(other, now),
        }
        None
    }

    fn execute_line_kill_at(&mut self, command: CommandId, now: Instant) {
        let should_trigger_hint = {
            let session = self.active_session_mut();
            let was_multiline = session.composer.input.as_str().contains('\n');
            let before_len = session.composer.input.as_str().len();
            if apply_text_input_command(&mut session.composer.input, command) {
                session.composer.reset_history_browsing();
                session.composer.recompute_local_ghost();
                session.activity.record_typing(now);
            }
            was_multiline
                && session.composer.input.as_str().len() < before_len
                && !session.composer.is_empty()
        };
        if should_trigger_hint {
            self.trigger_partial_line_kill_hint();
        }
    }

    fn execute_fallback_input_command_at(&mut self, command: CommandId, now: Instant) {
        let mutated = {
            let session = self.active_session_mut();
            let before_cursor = session.composer.input.cursor();
            let mutated = apply_text_input_command(&mut session.composer.input, command);
            if mutated {
                session.composer.reset_history_browsing();
                session.activity.record_typing(now);
            }
            if mutated || session.composer.input.cursor() != before_cursor {
                session.composer.recompute_local_ghost();
            }
            mutated
        };
        if !mutated
            && matches!(
                command,
                CommandId::MoveCursorHome | CommandId::MoveLineStart
            )
        {
            self.clamp_cursor_to_shell_body();
        }
    }

    fn clamp_cursor_to_shell_body(&mut self) {
        let triggers = self.tui_config.input.triggers;
        let composer = &mut self.active_session_mut().composer;
        if let Some(prefix) = parse_shell_prefix(composer.input.as_str(), triggers)
            && composer.input.cursor() < prefix.body_offset
        {
            composer.input.set_cursor(prefix.body_offset);
            composer.recompute_local_ghost();
        }
    }

    fn recall_pending_steering(&mut self) -> SteeringRecall {
        let session = self.sessions.active_mut();
        if session.is_read_only() {
            return SteeringRecall::None;
        }
        if let Some(sender) = session.activity.active_steering() {
            let Some((msg, _mode)) = sender.pop_last_user() else {
                return SteeringRecall::None;
            };
            session.load_composer_blocks(msg.into_display_content(), &self.tui_config.glyphs);
            return SteeringRecall::Recalled;
        }
        if session.activity.has_daemon_pending_steering() {
            return SteeringRecall::RequestDaemon;
        }
        SteeringRecall::None
    }

    pub(super) fn open_reverse_search(&mut self) {
        self.reload_prompt_history();
        let project_entries = self.project_history_newest_first();
        if !project_entries.is_empty() {
            self.open_reverse_search_overlay(project_entries, false);
            return;
        }

        if let Some(all_entries) = self.load_all_projects_history_newest_first()
            && !all_entries.is_empty()
        {
            self.open_reverse_search_overlay(all_entries, true);
        }
    }

    fn open_reverse_search_overlay(&mut self, raw_entries: Vec<String>, all_projects: bool) {
        let items = history_previews(&raw_entries);
        self.open_overlay_with_kind(
            Overlay::select(reverse_search_title(all_projects), items),
            OverlayKind::ReverseSearch {
                raw_entries,
                all_projects,
            },
        );
    }

    pub(super) fn toggle_reverse_search_scope(&mut self) -> bool {
        let Some(current_all) = self.overlay.as_ref().and_then(|active| match active.kind {
            OverlayKind::ReverseSearch { all_projects, .. } => Some(all_projects),
            _ => None,
        }) else {
            return false;
        };

        let next_all = !current_all;
        let next_raw = if next_all {
            self.load_all_projects_history_newest_first()
                .unwrap_or_else(|| self.project_history_newest_first())
        } else {
            self.reload_prompt_history();
            self.project_history_newest_first()
        };
        let next_items = history_previews(&next_raw);
        let next_title = reverse_search_title(next_all);

        if let Some(active) = self.overlay.as_mut() {
            if let Overlay::Select { title, list, .. } = &mut active.overlay {
                next_title.clone_into(title);
                list.items = next_items.into_iter().map(SelectItem::from).collect();
                list.selected = 0;
            }
            if let OverlayKind::ReverseSearch {
                raw_entries,
                all_projects,
            } = &mut active.kind
            {
                *raw_entries = next_raw;
                *all_projects = next_all;
            }
        }
        true
    }

    fn project_history_newest_first(&self) -> Vec<String> {
        self.active_session()
            .composer
            .history
            .entries()
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    fn load_all_projects_history_newest_first(&self) -> Option<Vec<String>> {
        let cfg = self.tui_config.input.history;
        if !cfg.enabled || cfg.max_entries == 0 {
            return None;
        }
        let store = self.env.history_store.as_ref()?;
        let mut entries = store.load_all(cfg.max_entries);
        entries.reverse();
        Some(entries)
    }

    pub(super) fn record_prompt_history(&mut self, text: &str, has_leading_space: bool) {
        let cfg = self.tui_config.input.history;
        if !cfg.enabled || cfg.max_entries == 0 {
            return;
        }
        if cfg.ignore_space && has_leading_space {
            return;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.len() > cfg.max_entry_bytes {
            return;
        }
        let cwd = self.normalized_cwd();
        self.sessions
            .active_mut()
            .composer
            .history
            .push(trimmed.to_owned(), cfg.max_entries);
        if let (Some(store), Some(cwd)) = (self.env.history_store.as_mut(), cwd.as_deref()) {
            store.append(cwd, trimmed, &cfg);
        }
    }
}

/// Returns `true` when the command may have mutated the buffer.
pub(in crate::app) fn apply_text_input_command(input: &mut TextInput, command: CommandId) -> bool {
    match command {
        CommandId::InsertNewline => {
            input.insert_char('\n');
            true
        }
        CommandId::MoveCursorLeft => {
            input.move_left();
            false
        }
        CommandId::MoveCursorRight => {
            input.move_right();
            false
        }
        CommandId::MoveCursorHome => {
            input.move_home();
            false
        }
        CommandId::MoveCursorEnd => {
            input.move_end();
            false
        }
        CommandId::MoveLineStart => {
            input.move_line_start();
            false
        }
        CommandId::MoveLineEnd => {
            input.move_line_end();
            false
        }
        CommandId::MoveWordLeft => {
            input.move_word_left();
            false
        }
        CommandId::MoveWordRight => {
            input.move_word_right();
            false
        }
        CommandId::KillToLineStart => {
            input.kill_to_line_start();
            true
        }
        CommandId::KillToLineEnd => {
            input.kill_to_line_end();
            true
        }
        CommandId::ClearInput => {
            if input.is_empty() {
                return false;
            }
            input.clear();
            true
        }
        CommandId::KillWordLeft => {
            input.kill_word_left();
            true
        }
        CommandId::KillWordRight => {
            input.kill_word_right();
            true
        }
        CommandId::Yank => {
            input.yank();
            true
        }
        CommandId::Undo => input.undo(),
        CommandId::Redo => input.redo(),
        _ => false,
    }
}

fn history_previews(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| format_history_preview(entry))
        .collect()
}

fn reverse_search_title(all_projects: bool) -> &'static str {
    if all_projects {
        "Reverse search (all projects)"
    } else {
        "Reverse search (this project)"
    }
}
