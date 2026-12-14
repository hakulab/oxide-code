//! Keyboard, paste, trigger, slash-command, and prompt-history dispatch for [`App`].

use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ox_core::agent::{SteeringMessage, SteeringMode};
use ox_core::attachments::{attachment_from_bytes, load_attachment_from_path};
use ox_core::message::ContentBlock;
use ox_core::permissions::{AllowlistFilter, PermissionScope};

use super::{
    App, AppAction, FullscreenMode, OverlayKind, PendingChord, PendingQuit, QuitConfirmKey,
};
use crate::clipboard::is_remote_session;
use crate::input::command::{
    CommandContext, CommandEffect, PermissionsCmd, PluginCmd, SideChatCmd,
};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteTarget, PermissionChoice};
use crate::input::paste::{
    PasteResult, parse_missing_local_media_paths, parse_pasted_data_uri, parse_pasted_file_paths,
};
use crate::input::plain_char;
use crate::input::text_input::TextInput;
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
        self.pending_quit = None;
        if self.fullscreen.is_some() || self.overlay.is_some() {
            return;
        }
        if self.is_side_chat_focused() {
            self.handle_side_chat_paste(&text);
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
                     local workstation path). Paste a `data:image/...;base64,...` URI or copy the \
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
        self.composer.reset_history_browsing();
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
            Ok(block) => self
                .composer
                .push_attachment(block, || "[attachment]".to_owned()),
            Err(err) => self.push_system_message(format!("failed to attach image: {err}")),
        }
    }

    fn attach_pasted_paths(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            match load_attachment_from_path(&path, self.composer.attachment_max_bytes) {
                Ok(block) => self
                    .composer
                    .push_attachment(block, || format!("[{}]", path.display())),
                Err(err) => {
                    self.push_system_message(format!("failed to attach {}: {err}", path.display()));
                }
            }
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
        self.last_click = None;

        self.expire_pending_chord(now);
        self.expire_pending_quit(now);

        match self.keymap.resolve(&key) {
            Some(CommandId::Quit) => {
                self.pending_chord = None;
                self.pending_quit = None;
                self.should_quit = true;
                return Some(AppAction::Quit);
            }
            Some(CommandId::Interrupt) => {
                self.pending_chord = None;
                return self.handle_interrupt_key(now);
            }
            Some(CommandId::Suspend) => {
                self.pending_chord = None;
                self.pending_quit = None;
                return Some(AppAction::Suspend);
            }
            _ => {}
        }

        if self.fullscreen.is_some() {
            self.pending_chord = None;
            self.pending_quit = None;
            return self.handle_fullscreen_key(key);
        }

        if self.overlay.is_some() {
            self.pending_chord = None;
            self.pending_quit = None;
            return self.handle_overlay_key(key, now);
        }

        if self.is_side_chat_focused() {
            self.pending_chord = None;
            self.pending_quit = None;
            return self.handle_side_chat_key(key);
        }

        if self.composer.active_trigger.is_some() {
            self.pending_chord = None;
            self.pending_quit = None;
            if self.handle_trigger_key(key) {
                return None;
            }
        }

        if let ChordDispatch::Handled(action) = self.dispatch_chord_or_prefix(key, now) {
            return action;
        }

        self.pending_quit = None;
        self.insert_plain_char(key);
        None
    }

    fn handle_interrupt_key(&mut self, now: Instant) -> Option<AppAction> {
        if let Some(mode) = &self.fullscreen {
            self.pending_quit = None;
            match mode {
                FullscreenMode::Rewind(_) => self.cancel_rewind(),
                FullscreenMode::Resume(_) | FullscreenMode::PluginView(_) => {
                    self.fullscreen = None;
                    self.last_click = None;
                }
            }
            return None;
        }

        if self.overlay.is_some() {
            self.pending_quit = None;
            return self.complete_overlay(OverlayOutcome::Dismissed, now);
        }

        if self.is_side_chat_focused() {
            self.pending_quit = None;
            return self.handle_side_chat_interrupt();
        }

        if self.composer.active_trigger.is_some() {
            self.pending_quit = None;
            self.composer.clear_trigger();
            return None;
        }

        if self.is_busy() {
            self.pending_quit = None;
            self.interrupt_active_turn();
            return Some(AppAction::InterruptTurn);
        }

        if !self.composer.is_empty() {
            self.pending_quit = None;
            self.composer.clear_all();
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlC, now)
    }

    fn handle_delete_or_eof_key(&mut self, now: Instant) -> Option<AppAction> {
        if !self.composer.input.is_empty() {
            self.pending_quit = None;
            self.composer.delete_at_cursor();
            self.composer.reset_history_browsing();
            return None;
        }

        if self.is_busy() || !self.composer.pending_attachments.is_empty() {
            self.pending_quit = None;
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlD, now)
    }

    fn confirm_or_arm_quit(&mut self, key: QuitConfirmKey, now: Instant) -> Option<AppAction> {
        if let Some(pending) = self.pending_quit
            && pending.key == key
        {
            self.pending_quit = None;
            self.should_quit = true;
            return Some(AppAction::Quit);
        }
        self.pending_quit = Some(PendingQuit { key, armed_at: now });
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
            Some(FullscreenMode::PluginView(_)) => self.handle_plugin_view_key(key),
            None => None,
        }
    }

    pub(super) fn execute_transcript_viewport_command(&mut self, command: CommandId) -> bool {
        match command {
            CommandId::ToggleExpand => {
                self.transcript.expanded = !self.transcript.expanded;
            }
            CommandId::ScrollUp => self.adjust_active_transcript_scroll(1, true),
            CommandId::ScrollDown => self.adjust_active_transcript_scroll(1, false),
            CommandId::PageUp => {
                let step = self.page_scroll_step();
                self.adjust_active_transcript_scroll(step, true);
            }
            CommandId::PageDown => {
                let step = self.page_scroll_step();
                self.adjust_active_transcript_scroll(step, false);
            }
            _ => return false,
        }
        true
    }

    fn adjust_active_transcript_scroll(&mut self, lines: u16, up: bool) {
        if let Some(FullscreenMode::Rewind(state)) = &self.fullscreen {
            state.scroll_by(lines, up);
        } else {
            self.transcript.scroll_by(lines, up);
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        let outcome = self.overlay.as_mut()?.overlay.handle_key(key)?;
        if let OverlayOutcome::Copied(text) = outcome {
            self.last_overlay_outcome = Some(OverlayOutcome::Copied(text.clone()));
            return Some(AppAction::CopyToClipboard(text));
        }
        self.complete_overlay(outcome, now)
    }

    pub(super) fn complete_overlay(
        &mut self,
        outcome: OverlayOutcome,
        now: Instant,
    ) -> Option<AppAction> {
        self.last_click = None;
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
            (OverlayKind::SideQuestion, _) => Some(AppAction::CancelSideQuestion),
            (OverlayKind::SideChatList { session_ids }, OverlayOutcome::Selected { index, .. }) => {
                session_ids
                    .get(*index)
                    .cloned()
                    .map(|session_id| AppAction::OpenSideChat {
                        topic: None,
                        session_id: Some(session_id),
                    })
            }
            (OverlayKind::PermissionConfirm, outcome) => {
                let choice = match outcome {
                    OverlayOutcome::Permission(choice) => *choice,
                    OverlayOutcome::Confirmed(true) => PermissionChoice::AllowOnce,
                    _ => PermissionChoice::Deny,
                };
                self.resolve_active_permission_choice(choice);
                None
            }
            (OverlayKind::CompactionConfirm, outcome) => {
                let approved = matches!(outcome, OverlayOutcome::Confirmed(true));
                self.resolve_active_compaction_confirm(approved);
                None
            }
            _ => None,
        };
        self.last_overlay_outcome = Some(outcome);
        let result = if action.is_some() {
            action
        } else if let Some(target) = palette_target {
            self.execute_palette_target(target, now)
        } else {
            None
        };
        if self.overlay.is_none() && self.active_permission.is_none() {
            self.promote_next_permission();
        }
        if self.overlay.is_none() && self.active_compaction_confirm.is_none() {
            self.promote_next_compaction_confirm();
        }
        result
    }

    fn execute_palette_target(&mut self, target: PaletteTarget, now: Instant) -> Option<AppAction> {
        match target {
            PaletteTarget::SlashCommand(name) => {
                let ctx = self.command_context();
                self.commands
                    .dispatch_by_name(&name, "", &ctx)
                    .and_then(|effect| self.apply_command_effect(effect))
            }

            PaletteTarget::KeyAction(action) => self.execute_command_id(action, now),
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
                self.composer.clear_trigger();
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
                    self.composer.clear_trigger();
                    return false;
                }
                let selected = trigger.selected;
                self.accept_trigger_candidate(selected);
                true
            }
            _ => false,
        }
    }

    pub(super) fn accept_trigger_candidate(&mut self, candidate_idx: usize) {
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
            let replacement = format!("{} ", candidate.insert_text);
            self.composer
                .input
                .replace_range(trigger.start_byte, trigger.end_byte, &replacement);
            self.composer.reset_history_browsing();
        }
    }

    fn refresh_trigger(&mut self) {
        if self.fullscreen.is_some() || self.overlay.is_some() {
            self.composer.clear_trigger();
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
                if !matches!(command, CommandId::Interrupt | CommandId::DeleteOrEof) {
                    self.pending_quit = None;
                }
                let action = self.execute_command_id(command, now);
                self.refresh_trigger();
                ChordDispatch::Handled(action)
            }
            KeyMatch::ExactAndPrefix(CommandId::DismissOverlay) => {
                self.pending_quit = None;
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
                self.pending_quit = None;
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                ChordDispatch::Handled(None)
            }
            KeyMatch::None if had_pending => {
                self.pending_quit = None;
                ChordDispatch::Handled(self.handle_key_at(key, now))
            }
            KeyMatch::None => ChordDispatch::Unmatched,
        }
    }

    fn insert_plain_char(&mut self, key: KeyEvent) {
        if let Some(ch) = plain_char(key) {
            self.composer.input.insert_char(ch);
            self.composer.reset_history_browsing();
            self.refresh_trigger();
        }
    }

    fn execute_command_id(&mut self, command: CommandId, now: Instant) -> Option<AppAction> {
        match command {
            CommandId::Suspend => Some(AppAction::Suspend),
            CommandId::Interrupt => self.handle_interrupt_key(now),
            CommandId::DeleteOrEof => self.handle_delete_or_eof_key(now),
            CommandId::Quit => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            CommandId::DismissOverlay => {
                if !self.is_busy() && self.active_hint().is_some() {
                    self.dismiss_active_hint();
                }
                None
            }
            CommandId::ToggleExpand
            | CommandId::ScrollUp
            | CommandId::ScrollDown
            | CommandId::PageUp
            | CommandId::PageDown => {
                self.execute_transcript_viewport_command(command);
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
            CommandId::ToggleSideChat => self.toggle_side_chat(),
            other => {
                self.execute_input_command(other);
                None
            }
        }
    }

    fn handle_submit(&mut self) -> Option<AppAction> {
        self.composer.clear_trigger();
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
            return Some(self.handle_busy_submit());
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
        let text = self.composer.take_expanded_input();
        self.composer.record_history(&text);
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
        let text = self.composer.take_expanded_input();
        self.composer.record_history(&text);
        self.dispatch_command(&text, command_prefix)
            .and_then(|effect| self.apply_command_effect(effect))
    }

    fn take_composer_submission(&mut self) -> (String, Vec<ContentBlock>) {
        let text = self.composer.take_expanded_input();
        if !text.trim().is_empty() {
            self.composer.record_history(&text);
        }
        let expanded = self.expand_skills_if_present(text);
        let attachments = self
            .composer
            .pending_attachments
            .drain(..)
            .map(|att| att.block)
            .collect();
        (expanded, attachments)
    }

    fn handle_busy_submit(&mut self) -> AppAction {
        let (text, attachments) = self.take_composer_submission();
        AppAction::Steer {
            message: SteeringMessage::new(text, attachments),
            mode: SteeringMode::Queue,
        }
    }

    fn handle_prompt_submit(&mut self) -> AppAction {
        let (text, attachments) = self.take_composer_submission();
        AppAction::Submit { text, attachments }
    }

    fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if !self.is_busy()
            || (self.composer.input.as_str().trim().is_empty()
                && self.composer.pending_attachments.is_empty())
        {
            return None;
        }
        let (text, attachments) = self.take_composer_submission();
        Some(AppAction::Steer {
            message: SteeringMessage::new(text, attachments),
            mode: SteeringMode::Interrupt,
        })
    }

    fn recall_pending_steering(&mut self) -> bool {
        let Some(sender) = self.activity.active_steering() else {
            return false;
        };
        let Some((msg, _mode)) = sender.pop_last() else {
            return false;
        };
        self.composer.set_input(msg.text);
        for block in msg.attachments {
            self.composer
                .push_attachment(block, || "[attachment]".to_owned());
        }
        true
    }

    pub(super) fn execute_input_command(&mut self, command: CommandId) {
        match command {
            CommandId::Backspace => {
                self.composer.backspace_at_cursor();
                self.composer.reset_history_browsing();
            }
            CommandId::Delete => {
                self.composer.delete_at_cursor();
                self.composer.reset_history_browsing();
            }
            CommandId::HistoryPrev => {
                if self.composer.is_empty() && self.recall_pending_steering() {
                    return;
                }
                if !self.composer.input.move_up() {
                    self.composer.history_prev();
                }
            }
            CommandId::HistoryNext => {
                if !self.composer.input.move_down() {
                    self.composer.history_next();
                }
            }
            CommandId::ReverseSearch => self.open_reverse_search(),
            other => {
                if apply_text_input_command(&mut self.composer.input, other) {
                    self.composer.reset_history_browsing();
                }
            }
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
        self.commands.dispatch(input, prefix, &ctx)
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

            CommandEffect::OpenPalette => {
                self.open_palette();
                None
            }

            CommandEffect::ListPeers => Some(AppAction::ListPeers),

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

            CommandEffect::AskSideQuestion(question) => Some(AppAction::AskSideQuestion(question)),

            CommandEffect::Fork(turn) => self.guard_idle(
                "Cannot fork while the agent is busy.",
                AppAction::Fork(turn),
            ),

            CommandEffect::SideChat(cmd) => self.apply_side_chat_command(cmd),

            CommandEffect::Permissions(cmd) => {
                self.handle_permissions_cmd(cmd);
                None
            }

            CommandEffect::Plugin(PluginCmd::Reload) => self.guard_idle(
                "Cannot reload plugins while the agent is busy.",
                AppAction::ReloadPlugins,
            ),

            CommandEffect::Compact(focus) => self.guard_idle(
                "Cannot compact while the agent is busy.",
                AppAction::Compact(focus),
            ),

            CommandEffect::OpenContext => {
                self.open_context_overlay();
                None
            }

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

    fn apply_side_chat_command(&mut self, cmd: SideChatCmd) -> Option<AppAction> {
        match cmd {
            SideChatCmd::Open(None) => {
                if self.focus_side_chat() {
                    None
                } else {
                    Some(AppAction::OpenSideChat {
                        topic: None,
                        session_id: None,
                    })
                }
            }
            SideChatCmd::Open(Some(topic)) => Some(AppAction::OpenSideChat {
                topic: Some(topic),
                session_id: None,
            }),
            SideChatCmd::List => Some(AppAction::ListSideChats),
            SideChatCmd::Close => {
                self.close_side_chat();
                Some(AppAction::CancelSideChat)
            }
        }
    }

    fn open_context_overlay(&mut self) {
        let body = crate::render::context::format_context_breakdown_markdown(
            &self.session_context_snapshot(),
        );
        self.open_overlay(Overlay::info("Context Breakdown", body, false));
    }

    fn clear_transcript(&mut self) {
        if self.is_busy() {
            self.push_system_message("Cannot clear transcript while the agent is busy.");
            return;
        }
        self.transcript.clear();
        self.usage.reset_context();
    }

    fn handle_permissions_cmd(&mut self, cmd: PermissionsCmd) {
        match cmd {
            PermissionsCmd::List => self.list_permission_rules(),
            PermissionsCmd::ClearSession => self.clear_session_permission_rules(),
            PermissionsCmd::ClearProject => self.clear_project_permission_rules(),
            PermissionsCmd::ClearAll => self.clear_all_permission_rules(),
        }
    }

    fn list_permission_rules(&mut self) {
        let mut lines = Vec::new();

        if let Some(store) = self.session.state_store.as_ref() {
            let result = {
                let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
                guard.list_permission_allowlist(&AllowlistFilter::all())
            };
            match result {
                Ok(entries) => {
                    for entry in entries {
                        let scope_label = match &entry.scope {
                            PermissionScope::Session(id) => format!("session:{id}"),
                            PermissionScope::Project(path) => {
                                format!("project:{}", path.display())
                            }
                        };
                        let pattern = if entry.arg_pattern.is_empty() {
                            "*"
                        } else {
                            entry.arg_pattern.as_str()
                        };
                        lines.push(format!(
                            "- `[{scope_label}]` `{}` `{pattern}`",
                            entry.tool_name
                        ));
                    }
                }
                Err(err) => {
                    self.push_system_message(format!("Failed to list permission rules: {err}"));
                    return;
                }
            }
        }

        {
            let guard = self
                .ephemeral_allowlist
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut ephemeral: Vec<_> = guard.iter().collect();
            ephemeral.sort();
            for (tool, pattern) in ephemeral {
                let display_pattern = if pattern.is_empty() { "*" } else { pattern };
                lines.push(format!(
                    "- `[session:ephemeral]` `{tool}` `{display_pattern}`"
                ));
            }
        }

        if lines.is_empty() {
            self.push_system_message("No tool permission allowlist rules.");
        } else {
            let md = format!("## Permission Allowlist\n\n{}", lines.join("\n"));
            self.push_markdown_message(md);
        }
    }

    fn clear_session_permission_rules(&mut self) {
        let mut cleared = {
            let mut guard = self
                .ephemeral_allowlist
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let count = guard.len();
            guard.clear();
            count
        };

        if let (Some(session_id), Some(store)) = (
            self.session.session_id.as_deref(),
            self.session.state_store.as_ref(),
        ) {
            let filter =
                AllowlistFilter::all().with_scope(PermissionScope::Session(session_id.to_owned()));
            let result = {
                let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
                guard.clear_permission_allowlist(&filter)
            };
            match result {
                Ok(count) => cleared += count,
                Err(err) => {
                    self.push_system_message(format!(
                        "Failed to clear session permission rules: {err}"
                    ));
                    return;
                }
            }
        }

        self.push_system_message(format!("Cleared {cleared} session permission rule(s)."));
    }

    fn clear_project_permission_rules(&mut self) {
        let Some(cwd) = self.session.cwd.as_deref() else {
            self.push_system_message("No active project directory.");
            return;
        };
        let Some(store) = self.session.state_store.as_ref() else {
            self.push_system_message("State store is unavailable.");
            return;
        };
        let filter = AllowlistFilter::all().with_scope(PermissionScope::project(cwd));
        let result = {
            let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clear_permission_allowlist(&filter)
        };
        match result {
            Ok(cleared) => {
                self.push_system_message(format!("Cleared {cleared} project permission rule(s)."));
            }
            Err(err) => {
                self.push_system_message(format!(
                    "Failed to clear project permission rules: {err}"
                ));
            }
        }
    }

    fn clear_all_permission_rules(&mut self) {
        let mut cleared = {
            let mut guard = self
                .ephemeral_allowlist
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let count = guard.len();
            guard.clear();
            count
        };

        if let Some(store) = self.session.state_store.as_ref() {
            let result = {
                let guard = store.lock().unwrap_or_else(PoisonError::into_inner);
                guard.clear_permission_allowlist(&AllowlistFilter::all())
            };
            match result {
                Ok(count) => cleared += count,
                Err(err) => {
                    self.push_system_message(format!("Failed to clear permission rules: {err}"));
                    return;
                }
            }
        }

        self.push_system_message(format!("Cleared {cleared} permission rule(s)."));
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

    fn expand_skills_if_present(&self, text: String) -> String {
        let Some(skills) = self.session.skills.as_deref() else {
            return text;
        };
        let trigger = self.tui_config.input.triggers.skill;
        expand_inline_skills(&text, trigger, skills)
    }
}

/// Applies a pure [`TextInput`] cursor or editing command.
///
/// Returns `true` when the command may have mutated the buffer so callers that
/// track prompt history browsing can reset it.
pub(super) fn apply_text_input_command(input: &mut TextInput, command: CommandId) -> bool {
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
    let line_count = block.code.lines().count();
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
