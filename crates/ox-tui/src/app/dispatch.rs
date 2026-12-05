//! Keyboard, mouse, slash-command, and prompt-history dispatch for [`App`].

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};

use ox_core::agent::SteeringMode;
use ox_core::attachments::{attachment_from_bytes, load_attachment_from_path};
use ox_core::message::ContentBlock;
use ox_core::session::is_user_turn;

use super::{
    App, AppAction, FullscreenMode, OverlayKind, PendingAttachment, PendingChord, RewindState,
    format_attachment_label, message_text,
};
use crate::clipboard::is_remote_session;
use crate::input::command::{CommandContext, CommandEffect};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteTarget};
use crate::input::paste::{
    PasteResult, parse_missing_local_media_paths, parse_pasted_data_uri, parse_pasted_file_paths,
};
use crate::input::trigger::{
    TriggerContext, TriggerRouter, collect_workspace_files, current_token_range,
    expand_inline_skills,
};
use crate::render::markdown::CodeBlockSnippet;

/// Maximum character length of a code preview line in the `/copy code` picker.
const CODE_PREVIEW_MAX_CHARS: usize = 50;

/// Outcome of matching a key event against the active chord sequence or keymap.
enum ChordDispatch {
    Handled(Option<AppAction>),
    Unmatched,
}

impl App {
    /// Handles a terminal bracketed-paste event, folding long pastes into placeholder chips.
    ///
    /// Paste events are ignored while a fullscreen mode or inline overlay is open.
    pub fn handle_paste(&mut self, text: String) {
        self.handle_paste_with_remote(text, is_remote_session());
    }

    pub(crate) fn handle_paste_with_remote(&mut self, text: String, is_remote: bool) {
        self.pending_chord = None;
        if self.fullscreen.is_some() || self.overlay.is_some() {
            return;
        }
        if let Some(parsed) = parse_pasted_data_uri(&text, self.composer.attachment_max_bytes) {
            match parsed {
                Ok(img) => {
                    self.attach_bytes(&img.bytes, img.media_type, Some(img.filename.to_owned()));
                }
                Err(err) => {
                    self.push_system_message(format!("failed to attach pasted image: {err}"));
                }
            }
            return;
        }
        let media_paths = parse_pasted_file_paths(&text);
        if !media_paths.is_empty() {
            self.attach_pasted_paths(media_paths);
            return;
        }
        if is_remote {
            let missing_local = parse_missing_local_media_paths(&text);
            if let Some(first) = missing_local.first() {
                self.push_system_message(format!(
                    "Cannot attach `{}`: file does not exist on this remote host (it looks like a \
                     local workstation path). Forward your clipboard with `ox clip-serve` and \
                     `OX_CLIPBOARD_SOCK`, paste a `data:image/...;base64,...` URI, or copy the \
                     file with `scp`.",
                    first.display()
                ));
                return;
            }
        }
        let max_lines = self.tui_config.input.paste.fold_lines;
        let max_chars = self.tui_config.input.paste.fold_chars;
        let inserted = match self.composer.paste_store.insert(text, max_lines, max_chars) {
            PasteResult::Inline(s) | PasteResult::Folded(s) => s,
        };
        self.composer.input.insert_str(&inserted);
        self.reset_history_browsing();
        self.refresh_trigger();
        self.evaluate_hints();
    }

    /// Stages raw bytes as a pending attachment (for example from a pasted data URI or clipboard).
    pub fn attach_bytes(
        &mut self,
        bytes: &[u8],
        media_type: impl Into<String>,
        filename: Option<String>,
    ) {
        let media_type = media_type.into();
        let filename = filename.or_else(|| Some(default_pasted_filename(&media_type).to_owned()));
        match attachment_from_bytes(
            bytes,
            media_type,
            filename,
            self.composer.attachment_max_bytes,
        ) {
            Ok(block) => {
                let label = match &block {
                    ContentBlock::Attachment {
                        media_type,
                        filename,
                        ..
                    } => format_attachment_label(media_type, filename.as_deref()),
                    _ => "[attachment]".to_owned(),
                };
                self.composer
                    .pending_attachments
                    .push(PendingAttachment { label, block });
            }

            Err(err) => {
                self.push_system_message(format!("failed to attach image: {err}"));
            }
        }
    }

    fn attach_pasted_paths(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            match load_attachment_from_path(&path, self.composer.attachment_max_bytes) {
                Ok(block) => {
                    let label = match &block {
                        ContentBlock::Attachment {
                            media_type,
                            filename,
                            ..
                        } => format_attachment_label(media_type, filename.as_deref()),
                        _ => format!("[{}]", path.display()),
                    };
                    self.composer
                        .pending_attachments
                        .push(PendingAttachment { label, block });
                }

                Err(err) => {
                    self.push_system_message(format!("failed to attach {}: {err}", path.display()));
                }
            }
        }
    }

    /// Handles a terminal mouse event for transcript wheel scrolling.
    ///
    /// Mouse wheel events scroll the active fullscreen view when open, and are ignored while an
    /// inline overlay is open.
    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let step = self.tui_config.input.mouse.scroll_lines;
        if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    state.scroll.set(state.scroll.get().saturating_add(step));
                    state.needs_scroll_to_selected.set(false);
                }

                MouseEventKind::ScrollDown => {
                    state.scroll.set(state.scroll.get().saturating_sub(step));
                    state.needs_scroll_to_selected.set(false);
                }

                _ => {}
            }
            return;
        }
        if self.fullscreen.is_some() {
            return;
        }
        if self.overlay.is_some() {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.transcript.scroll = self.transcript.scroll.saturating_add(step);
            }

            MouseEventKind::ScrollDown => {
                self.transcript.scroll = self.transcript.scroll.saturating_sub(step);
            }

            _ => {}
        }
    }

    /// Handles a terminal key event and returns any [`AppAction`] for the runner to execute.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        self.handle_key_at(key, Instant::now())
    }

    /// Handles a terminal key event at an explicit monotonic timestamp `now`.
    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }

        self.expire_pending_chord(now);

        if self.keymap.resolve(&key) == Some(CommandId::Quit) {
            self.pending_chord = None;
            self.should_quit = true;
            return Some(AppAction::Quit);
        }

        if self.fullscreen.is_some() {
            self.pending_chord = None;
            return self.handle_fullscreen_key(key);
        }

        if self.overlay.is_some() {
            self.pending_chord = None;
            return self.handle_overlay_key(key);
        }

        if self.composer.active_trigger.is_some() {
            self.pending_chord = None;
            if self.handle_trigger_key(key) {
                return None;
            }
        }

        if let ChordDispatch::Handled(action) = self.dispatch_chord_or_prefix(key, now) {
            return action;
        }

        self.insert_plain_char(key);
        None
    }

    fn expire_pending_chord(&mut self, now: Instant) {
        let timeout = Duration::from_millis(self.tui_config.input.chord_timeout_ms);
        if let Some(pending) = &self.pending_chord
            && now.saturating_duration_since(pending.started_at) >= timeout
        {
            self.pending_chord = None;
        }
    }

    fn handle_fullscreen_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_key(key),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_key(key),
            None => None,
        }
    }

    fn handle_rewind_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        if self.keymap.resolve(&key) == Some(CommandId::ToggleExpand) {
            self.transcript.expanded = !self.transcript.expanded;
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

            (KeyCode::Up, KeyModifiers::SHIFT) => {
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_add(1));
                    state.needs_scroll_to_selected.set(false);
                }
                None
            }

            (KeyCode::Down, KeyModifiers::SHIFT) => {
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_sub(1));
                    state.needs_scroll_to_selected.set(false);
                }
                None
            }

            (KeyCode::PageUp, KeyModifiers::NONE) => {
                let step = self.page_scroll_step();
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_add(step));
                    state.needs_scroll_to_selected.set(false);
                }
                None
            }

            (KeyCode::PageDown, KeyModifiers::NONE) => {
                let step = self.page_scroll_step();
                if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
                    state.scroll.set(state.scroll.get().saturating_sub(step));
                    state.needs_scroll_to_selected.set(false);
                }
                None
            }

            (KeyCode::Enter, KeyModifiers::NONE) => {
                let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() else {
                    return None;
                };
                self.transcript.expanded = state.saved_expanded;
                self.apply_rewind(state.selected_turn, state.prefill);
                Some(AppAction::Rewind {
                    turn_index: state.selected_turn,
                    prefill: state.prefill,
                })
            }

            (KeyCode::Char('f'), KeyModifiers::NONE) => {
                let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() else {
                    return None;
                };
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

            (KeyCode::Esc, KeyModifiers::NONE) => {
                if let Some(FullscreenMode::Rewind(state)) = self.fullscreen.take() {
                    self.transcript.expanded = state.saved_expanded;
                }
                None
            }

            _ => None,
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let outcome = self.overlay.as_mut()?.overlay.handle_key(key)?;
        let kind = self.overlay.take()?.kind;
        let palette_target = match &outcome {
            OverlayOutcome::PaletteSelected(target) => Some(target.clone()),
            _ => None,
        };
        let action = match (kind, &outcome) {
            (OverlayKind::ReverseSearch, OverlayOutcome::Selected { value, .. }) => {
                self.set_input(value.clone());
                None
            }
            (OverlayKind::CopyCodeBlock { blocks }, OverlayOutcome::Selected { index, .. }) => {
                blocks
                    .get(*index)
                    .map(|block| AppAction::CopyToClipboard(block.code.clone()))
            }
            _ => None,
        };
        self.last_overlay_outcome = Some(outcome);
        if action.is_some() {
            return action;
        }
        if let Some(target) = palette_target {
            return self.execute_palette_target(target);
        }
        None
    }

    fn execute_palette_target(&mut self, target: PaletteTarget) -> Option<AppAction> {
        match target {
            PaletteTarget::SlashCommand(name) => {
                let ctx = self.command_context();
                self.commands
                    .dispatch_by_name(&name, "", &ctx)
                    .and_then(|effect| self.apply_command_effect(effect))
            }

            PaletteTarget::KeyAction(action) => self.execute_command_id(action),
        }
    }

    fn handle_trigger_key(&mut self, key: KeyEvent) -> bool {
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
                self.composer.active_trigger = None;
                self.composer.cached_trigger_files = None;
                true
            }
            (KeyCode::Tab | KeyCode::Enter, KeyModifiers::NONE) => {
                let current_token = self
                    .composer
                    .input
                    .as_str()
                    .get(trigger.start_byte..trigger.end_byte);
                if key.code == KeyCode::Enter
                    && trigger
                        .selected_candidate()
                        .is_some_and(|c| current_token == Some(c.insert_text.as_str()))
                {
                    self.composer.active_trigger = None;
                    self.composer.cached_trigger_files = None;
                    return false;
                }
                let Some(trigger) = self.composer.active_trigger.take() else {
                    return false;
                };
                self.composer.cached_trigger_files = None;
                if let Some(candidate) = trigger.selected_candidate() {
                    let replacement = format!("{} ", candidate.insert_text);
                    self.composer.input.replace_range(
                        trigger.start_byte,
                        trigger.end_byte,
                        &replacement,
                    );
                    self.reset_history_browsing();
                }
                true
            }
            _ => false,
        }
    }

    fn refresh_trigger(&mut self) {
        if self.fullscreen.is_some() || self.overlay.is_some() {
            self.composer.active_trigger = None;
            self.composer.cached_trigger_files = None;
            return;
        }
        let triggers = self.tui_config.input.triggers;
        let router = TriggerRouter::from_config(&triggers);
        let text = self.composer.input.as_str();
        let cursor = self.composer.input.cursor();
        let token_prefix = current_token_prefix(text, cursor);
        if token_prefix == Some(triggers.file) {
            if self.composer.cached_trigger_files.is_none()
                && let Some(cwd) = self.session.cwd.as_deref()
            {
                self.composer.cached_trigger_files = Some(collect_workspace_files(Path::new(cwd)));
            }
        } else {
            self.composer.cached_trigger_files = None;
        }
        let ctx = TriggerContext {
            commands: &self.commands,
            skills: self.session.skills.as_deref(),
            cwd: self.session.cwd.as_deref().map(Path::new),
            cached_files: self.composer.cached_trigger_files.as_deref(),
        };
        let next = router.detect(text, cursor, &ctx);
        if next.as_ref().is_none_or(|t| t.prefix != triggers.file) {
            self.composer.cached_trigger_files = None;
        }
        self.composer.active_trigger = next;
    }

    fn dispatch_chord_or_prefix(&mut self, key: KeyEvent, now: Instant) -> ChordDispatch {
        let chord = KeyChord::from(&key);
        let had_pending = self.pending_chord.is_some();
        let mut candidate = self
            .pending_chord
            .take()
            .map_or_else(Vec::new, |pending| pending.chords);
        candidate.push(chord);

        match self.keymap.resolve_sequence(&candidate) {
            KeyMatch::Exact(command) => {
                let action = self.execute_command_id(command);
                self.refresh_trigger();
                ChordDispatch::Handled(action)
            }
            KeyMatch::ExactAndPrefix(CommandId::DismissOverlay) => {
                if !self.is_busy() && self.active_hint().is_some() {
                    self.dismiss_active_hint();
                }
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                ChordDispatch::Handled(None)
            }
            KeyMatch::Prefix | KeyMatch::ExactAndPrefix(_) => {
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                ChordDispatch::Handled(None)
            }
            KeyMatch::None if had_pending => ChordDispatch::Handled(self.handle_key_at(key, now)),
            KeyMatch::None => ChordDispatch::Unmatched,
        }
    }

    fn insert_plain_char(&mut self, key: KeyEvent) {
        if let KeyCode::Char(ch) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            self.composer.input.insert_char(ch);
            self.reset_history_browsing();
            self.refresh_trigger();
        }
    }

    fn execute_command_id(&mut self, command: CommandId) -> Option<AppAction> {
        match command {
            CommandId::Quit => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            CommandId::QuitIfEmpty => {
                if self.composer.input.is_empty() && self.composer.pending_attachments.is_empty() {
                    self.should_quit = true;
                    Some(AppAction::Quit)
                } else {
                    self.delete_at_cursor();
                    self.reset_history_browsing();
                    None
                }
            }
            CommandId::DismissOverlay => {
                if !self.is_busy() && self.active_hint().is_some() {
                    self.dismiss_active_hint();
                }
                None
            }
            CommandId::ToggleExpand => {
                self.transcript.expanded = !self.transcript.expanded;
                None
            }
            CommandId::ClearScreen => {
                self.clear_screen(None);
                Some(AppAction::ClearScreen)
            }
            CommandId::Submit => self.handle_submit(),
            CommandId::SteerInterrupt => self.handle_steer_interrupt(),
            CommandId::OpenPalette => {
                self.open_palette();
                None
            }
            CommandId::OpenEditor => (!self.is_busy()).then_some(AppAction::OpenEditor),
            CommandId::PasteClipboard => Some(AppAction::PasteClipboard),
            CommandId::OpenRewind => {
                self.open_rewind_picker(true);
                None
            }
            CommandId::ScrollUp => {
                self.transcript.scroll = self.transcript.scroll.saturating_add(1);
                None
            }
            CommandId::ScrollDown => {
                self.transcript.scroll = self.transcript.scroll.saturating_sub(1);
                None
            }
            CommandId::PageUp => {
                let step = self.page_scroll_step();
                self.transcript.scroll = self.transcript.scroll.saturating_add(step);
                None
            }
            CommandId::PageDown => {
                let step = self.page_scroll_step();
                self.transcript.scroll = self.transcript.scroll.saturating_sub(step);
                None
            }
            other => {
                self.execute_input_command(other);
                None
            }
        }
    }

    fn handle_submit(&mut self) -> Option<AppAction> {
        self.composer.active_trigger = None;
        self.composer.cached_trigger_files = None;
        if self.composer.input.as_str().trim().is_empty()
            && self.composer.pending_attachments.is_empty()
        {
            return None;
        }

        let triggers = self.tui_config.input.triggers;
        let trimmed_start = self.composer.input.as_str().trim_start();
        if trimmed_start.starts_with(triggers.shell) {
            return self.handle_shell_submit(triggers.shell, triggers.shell_inject_default);
        }

        if trimmed_start.starts_with(triggers.command) {
            return self.handle_command_submit(triggers.command);
        }

        if self.is_busy() {
            return self.handle_busy_submit();
        }

        Some(self.handle_prompt_submit())
    }

    fn handle_shell_submit(
        &mut self,
        shell_prefix: char,
        inject_default: bool,
    ) -> Option<AppAction> {
        let trimmed_start = self.composer.input.as_str().trim_start();
        let after_first = trimmed_start.strip_prefix(shell_prefix)?;
        let (raw_cmd, inject) = match after_first.strip_prefix(shell_prefix) {
            Some(rest) => (rest.trim(), !inject_default),
            None => (after_first.trim(), inject_default),
        };
        if raw_cmd.is_empty() {
            return None;
        }
        let text = self.take_expanded_input();
        self.record_history(&text);
        let trimmed_expanded = text.trim_start();
        let command = trimmed_expanded
            .strip_prefix(shell_prefix)
            .and_then(|rest| rest.strip_prefix(shell_prefix).or(Some(rest)))
            .unwrap_or_default()
            .trim()
            .to_owned();
        Some(AppAction::RunShell { command, inject })
    }

    fn handle_command_submit(&mut self, command_prefix: char) -> Option<AppAction> {
        let text = self.take_expanded_input();
        self.record_history(&text);
        self.dispatch_command(&text, command_prefix)
            .and_then(|effect| self.apply_command_effect(effect))
    }

    fn handle_busy_submit(&mut self) -> Option<AppAction> {
        if !self.composer.pending_attachments.is_empty() {
            self.push_system_message("Cannot attach files while the agent is busy.");
            return None;
        }
        let text = self.take_expanded_input();
        self.record_history(&text);
        let expanded = self.expand_skills_if_present(text);
        Some(AppAction::Steer {
            text: expanded,
            mode: SteeringMode::Queue,
        })
    }

    fn handle_prompt_submit(&mut self) -> AppAction {
        let text = self.take_expanded_input();
        if !text.trim().is_empty() {
            self.record_history(&text);
        }
        let expanded = self.expand_skills_if_present(text);
        let attachments = self
            .composer
            .pending_attachments
            .drain(..)
            .map(|att| att.block)
            .collect();
        AppAction::Submit {
            text: expanded,
            attachments,
        }
    }

    fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if !self.is_busy() || self.composer.input.as_str().trim().is_empty() {
            return None;
        }
        let text = self.take_expanded_input();
        self.record_history(&text);
        let expanded = self.expand_skills_if_present(text);
        Some(AppAction::Steer {
            text: expanded,
            mode: SteeringMode::Interrupt,
        })
    }

    fn open_rewind_picker(&mut self, prefill: bool) {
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
        self.composer.active_trigger = None;
        self.composer.cached_trigger_files = None;
        self.fullscreen = Some(FullscreenMode::Rewind(RewindState {
            selected_turn: turn_count - 1,
            turn_count,
            prefill,
            saved_expanded: self.transcript.expanded,
            scroll: Cell::new(0),
            needs_scroll_to_selected: Cell::new(true),
        }));
    }

    fn execute_input_command(&mut self, command: CommandId) {
        match command {
            CommandId::InsertNewline => {
                self.composer.input.insert_char('\n');
                self.reset_history_browsing();
            }
            CommandId::Backspace => {
                self.backspace_at_cursor();
                self.reset_history_browsing();
            }
            CommandId::Delete => {
                self.delete_at_cursor();
                self.reset_history_browsing();
            }
            CommandId::MoveCursorLeft => self.composer.input.move_left(),
            CommandId::MoveCursorRight => self.composer.input.move_right(),
            CommandId::MoveCursorHome => self.composer.input.move_home(),
            CommandId::MoveCursorEnd => self.composer.input.move_end(),
            CommandId::MoveLineStart => self.composer.input.move_line_start(),
            CommandId::MoveLineEnd => self.composer.input.move_line_end(),
            CommandId::MoveWordLeft => self.composer.input.move_word_left(),
            CommandId::MoveWordRight => self.composer.input.move_word_right(),
            CommandId::KillToLineStart => {
                self.composer.input.kill_to_line_start();
                self.reset_history_browsing();
            }
            CommandId::KillToLineEnd => {
                self.composer.input.kill_to_line_end();
                self.reset_history_browsing();
            }
            CommandId::KillWordLeft => {
                self.composer.input.kill_word_left();
                self.reset_history_browsing();
            }
            CommandId::KillWordRight => {
                self.composer.input.kill_word_right();
                self.reset_history_browsing();
            }
            CommandId::Yank => {
                self.composer.input.yank();
                self.reset_history_browsing();
            }
            CommandId::Undo => {
                if self.composer.input.undo() {
                    self.reset_history_browsing();
                }
            }
            CommandId::Redo => {
                if self.composer.input.redo() {
                    self.reset_history_browsing();
                }
            }
            CommandId::HistoryPrev => {
                if !self.composer.input.move_up() {
                    self.history_prev();
                }
            }
            CommandId::HistoryNext => {
                if !self.composer.input.move_down() {
                    self.history_next();
                }
            }
            CommandId::ReverseSearch => self.open_reverse_search(),
            _ => {}
        }
    }

    fn backspace_at_cursor(&mut self) {
        if self.composer.input.cursor() == 0 && !self.composer.pending_attachments.is_empty() {
            self.composer.pending_attachments.pop();
            return;
        }
        if let Some((start, end)) = self
            .composer
            .paste_store
            .span_ending_at(self.composer.input.as_str(), self.composer.input.cursor())
        {
            self.composer.input.replace_range(start, end, "");
        } else {
            self.composer.input.backspace();
        }
    }

    fn delete_at_cursor(&mut self) {
        if let Some((start, end)) = self
            .composer
            .paste_store
            .span_starting_at(self.composer.input.as_str(), self.composer.input.cursor())
        {
            self.composer.input.replace_range(start, end, "");
        } else {
            self.composer.input.delete();
        }
    }

    fn history_prev(&mut self) {
        if self.composer.history.is_empty() {
            return;
        }
        match self.composer.history_index {
            None => {
                self.composer.history_draft = Some(self.composer.input.as_str().to_owned());
                let idx = self.composer.history.len() - 1;
                self.composer.history_index = Some(idx);
                self.composer
                    .input
                    .set_text(self.composer.history[idx].clone());
            }

            Some(0) => {}

            Some(idx) => {
                let prev = idx - 1;
                self.composer.history_index = Some(prev);
                self.composer
                    .input
                    .set_text(self.composer.history[prev].clone());
            }
        }
    }

    fn history_next(&mut self) {
        let Some(idx) = self.composer.history_index else {
            return;
        };
        if idx + 1 < self.composer.history.len() {
            let next = idx + 1;
            self.composer.history_index = Some(next);
            self.composer
                .input
                .set_text(self.composer.history[next].clone());
        } else {
            self.composer.history_index = None;
            let draft = self.composer.history_draft.take().unwrap_or_default();
            self.composer.input.set_text(draft);
        }
    }

    fn open_reverse_search(&mut self) {
        if self.composer.history.is_empty() {
            return;
        }
        let items: Vec<String> = self.composer.history.iter().rev().cloned().collect();
        self.open_overlay_with_kind(
            Overlay::select("Reverse search", items),
            OverlayKind::ReverseSearch,
        );
    }

    fn dispatch_command(&self, input: &str, prefix: char) -> Option<CommandEffect> {
        let ctx = self.command_context();
        self.commands.dispatch_with_prefix(input, prefix, &ctx)
    }

    fn command_context(&self) -> CommandContext<'_> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        CommandContext {
            entries: &self.transcript.entries,
            model: self.model_display_name(),
            session_id: self.session.session_id.as_deref(),
            cwd: self.session.cwd.as_deref().map(Path::new),
            keymap: &self.keymap,
            registry: &self.commands,
            now_secs,
        }
    }

    fn apply_command_effect(&mut self, effect: CommandEffect) -> Option<AppAction> {
        match effect {
            CommandEffect::Quit => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }

            CommandEffect::ClearTranscript => {
                self.clear_transcript();
                None
            }

            CommandEffect::ClearScreen(keep_turns) => {
                self.clear_screen(keep_turns);
                Some(AppAction::ClearScreen)
            }

            CommandEffect::ShowStats(range) => Some(AppAction::ShowStats(range)),

            CommandEffect::OpenPalette => {
                self.open_palette();
                None
            }

            CommandEffect::OpenResume(Some(session_id)) => self.guard_idle(
                "Cannot resume session while the agent is busy.",
                AppAction::SwitchSession(session_id),
            ),

            CommandEffect::OpenResume(None) => {
                self.open_resume_from_store();
                None
            }

            CommandEffect::OpenRewind { prefill } => {
                self.open_rewind_picker(prefill);
                None
            }

            CommandEffect::SystemMessage(msg) => {
                self.push_system_message(msg);
                None
            }

            CommandEffect::MarkdownMessage(md) => {
                self.push_markdown_message(md);
                None
            }

            CommandEffect::OpenOverlay(overlay) => {
                self.open_overlay(overlay);
                None
            }

            CommandEffect::SubmitPrompt(prompt) => self.guard_idle(
                "Cannot submit prompt while the agent is busy.",
                AppAction::Submit {
                    text: prompt,
                    attachments: Vec::new(),
                },
            ),

            CommandEffect::Fork(turn) => self.guard_idle(
                "Cannot fork while the agent is busy.",
                AppAction::Fork(turn),
            ),

            CommandEffect::Compact(focus) => self.guard_idle(
                "Cannot compact while the agent is busy.",
                AppAction::Compact(focus),
            ),

            CommandEffect::CopyToClipboard(text) => Some(AppAction::CopyToClipboard(text)),

            CommandEffect::OpenCodeBlockPicker(blocks) => {
                self.open_code_block_picker(blocks);
                None
            }

            CommandEffect::WriteFile { path, content } => {
                Some(AppAction::WriteFile { path, content })
            }

            CommandEffect::InvokePluginCommand {
                plugin,
                command,
                args,
            } => Some(AppAction::InvokePluginCommand {
                plugin,
                command,
                args,
            }),
        }
    }

    fn clear_transcript(&mut self) {
        if self.is_busy() {
            self.push_system_message("Cannot clear transcript while the agent is busy.");
            return;
        }
        self.transcript.entries.clear();
        self.transcript.visible_start = 0;
        self.transcript.hidden_turns = 0;
        self.transcript.messages.clear();
        self.usage.latest_context_tokens = 0;
        self.transcript.scroll = 0;
    }

    fn guard_idle(&mut self, busy_message: &str, action: AppAction) -> Option<AppAction> {
        if self.is_busy() {
            self.push_system_message(busy_message);
            None
        } else {
            Some(action)
        }
    }

    fn open_code_block_picker(&mut self, blocks: Vec<CodeBlockSnippet>) {
        let items: Vec<String> = blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| format_code_block_picker_item(idx + 1, block))
            .collect();
        self.open_overlay_with_kind(
            Overlay::select("Copy code block", items),
            OverlayKind::CopyCodeBlock { blocks },
        );
    }

    fn take_expanded_input(&mut self) -> String {
        let raw = self.composer.input.take_text();
        let expanded = self.composer.paste_store.expand_all(&raw);
        self.composer.paste_store.clear();
        expanded
    }

    fn expand_skills_if_present(&self, text: String) -> String {
        let Some(skills) = self.session.skills.as_deref() else {
            return text;
        };
        let trigger = self.tui_config.input.triggers.skill;
        expand_inline_skills(&text, trigger, skills)
    }

    fn record_history(&mut self, text: &str) {
        if self.composer.history.last().map(String::as_str) != Some(text) {
            self.composer.history.push(text.to_owned());
        }
        self.composer.history_index = None;
        self.composer.history_draft = None;
    }

    fn reset_history_browsing(&mut self) {
        self.composer.history_index = None;
        self.composer.history_draft = None;
    }
}

fn current_token_prefix(text: &str, cursor: usize) -> Option<char> {
    let (start, end) = current_token_range(text, cursor);
    text[start..end].chars().next()
}

fn format_code_block_picker_item(one_based: usize, block: &CodeBlockSnippet) -> String {
    let lang = if block.lang.is_empty() {
        "text"
    } else {
        block.lang.as_str()
    };
    let preview = block
        .code
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map_or_else(
            || "<empty>".to_owned(),
            |line| truncate_preview(line, CODE_PREVIEW_MAX_CHARS),
        );
    let line_count = if block.code.is_empty() {
        0
    } else {
        block.code.lines().count()
    };
    let line_word = if line_count == 1 { "line" } else { "lines" };
    format!("#{one_based}: [{lang}] {preview} ({line_count} {line_word})")
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn default_pasted_filename(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "clipboard.png",
        "image/jpeg" => "clipboard.jpg",
        "image/webp" => "clipboard.webp",
        "image/gif" => "clipboard.gif",
        _ => "clipboard.bin",
    }
}
