//! Keyboard, paste, trigger, slash-command, and prompt-history dispatch for [`App`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ox_core::agent::{SteeringMessage, SteeringMode};
use ox_core::attachments::{attachment_from_bytes, load_attachment_from_path};
use ox_core::client::format_reasoning_effort_unsupported;
use ox_core::config::MODEL_SWITCHING_UNAVAILABLE_MESSAGE;
use ox_core::context::format_context_breakdown_markdown;
use ox_core::hooks::PermissionDecision;
use ox_core::message::{ContentBlock, MessageDisplay};
use ox_core::permissions::{PermissionDecisionScope, SessionMode};

use super::types::DETACH_CONFIRM_WINDOW;
use super::{
    App, AppAction, BUSY_COMMAND_NOTICE_KEY, EFFORT_SWITCH_NOTICE_KEY, FocusTarget, FullscreenMode,
    MODEL_NOTICE_TTL, MODEL_SWITCH_NOTICE_KEY, NormalFocus, OverlayKind, PendingChord,
    QuitConfirmKey, SESSION_ARCHIVE_NOTICE_KEY, with_session_store,
};
use crate::clipboard::is_remote_session;
use crate::hints::{
    HINT_ID_CLEAR_INPUT, HINT_ID_COLLAPSED_TOOLS, HINT_ID_LONG_INPUT, HINT_ID_SHELL_PREFIX,
};
use crate::input::command::{
    CommandContext, CommandEffect, DiffPaneCmd, HistoryCmd, MouseCaptureCmd, PluginCmd, SideChatCmd,
};
use crate::input::history::format_history_preview;
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteTarget};
use crate::input::paste::{
    normalize_pasted_text, parse_missing_local_media_paths, parse_pasted_data_uri,
    parse_pasted_file_paths,
};
use crate::input::plain_char;
use crate::input::text_input::TextInput;
use crate::input::trigger::{TriggerContext, TriggerRouter};
use crate::notices::{Notice, NoticeSeverity};
use crate::render::markdown::CodeBlockSnippet;
use crate::render::wrapping::truncate_to_width;

const CODE_PREVIEW_MAX_WIDTH: usize = 50;

pub(super) enum ChordStep {
    Exact(CommandId),
    ExactAndPrefix {
        command: CommandId,
        chords: Vec<KeyChord>,
    },
    Prefix,
    Cancelled,
    None {
        had_pending: bool,
        fallback: Option<CommandId>,
    },
}

enum ChordDispatch {
    Handled(Option<AppAction>),
    Unmatched,
}

enum DismissOutcome {
    Consumed(Option<AppAction>),
    ContinueChord,
}

impl App {
    /// Folds long composer pastes into placeholder chips, flattens newlines in `TaskPreview`
    /// drafts, extends an active permission guard on non-empty overlay pastes while ignoring the
    /// text, and ignores pastes in other fullscreen modes, `TaskStrip`, and `DiffPane`.
    pub fn handle_paste(&mut self, text: String) {
        let now = self.task_clock_now();
        self.handle_paste_at(text, now);
    }

    pub fn handle_paste_at(&mut self, text: String, now: Instant) {
        self.handle_paste_with_remote_at(text, is_remote_session(), now);
    }

    #[cfg(test)]
    pub(crate) fn handle_paste_with_remote(&mut self, text: String, is_remote: bool) {
        let now = self.task_clock_now();
        self.handle_paste_with_remote_at(text, is_remote, now);
    }

    fn handle_paste_with_remote_at(&mut self, text: String, is_remote: bool, now: Instant) {
        self.clear_pending_chord_at(now);
        self.cancel_mouse_gesture();
        _ = self.clear_pending_quit_at(now);
        match self.focus_target() {
            FocusTarget::Fullscreen => {
                if let Some(FullscreenMode::TaskPreview(state)) = self.fullscreen.as_mut()
                    && let Some(draft) = state.message_draft.as_mut()
                {
                    let flattened =
                        crate::input::paste::normalize_pasted_text(text).replace('\n', " ");
                    let cursor = draft.floor_char_boundary(state.message_cursor.min(draft.len()));
                    draft.insert_str(cursor, &flattened);
                    state.message_cursor = cursor + flattened.len();
                    if !flattened.is_empty() {
                        self.activity.record_typing(now);
                    }
                }
                return;
            }
            FocusTarget::Overlay => {
                if !text.is_empty() {
                    self.extend_permission_guard(now);
                }
                return;
            }
            FocusTarget::Normal(NormalFocus::TaskStrip | NormalFocus::DiffPane) => return,
            FocusTarget::Normal(NormalFocus::SideChat) => {
                self.handle_side_chat_paste(text, now);
                return;
            }
            FocusTarget::Normal(NormalFocus::Composer) => {}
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
        let normalized = normalize_pasted_text(text);
        let triggers = self.tui_config.input.triggers;
        let trimmed_input = self.composer.input.as_str().trim_start();
        let trimmed_paste = normalized.trim_start();
        let inline_prefix_mode = trimmed_input.starts_with(triggers.shell)
            || trimmed_input.starts_with(triggers.command)
            || (trimmed_input.is_empty()
                && (trimmed_paste.starts_with(triggers.shell)
                    || trimmed_paste.starts_with(triggers.command)));
        let max_lines = self.tui_config.input.paste.fold_lines;
        let max_chars = self.tui_config.input.paste.fold_chars;
        let line_count = normalized.lines().count();
        let char_count = normalized.chars().count();
        if inline_prefix_mode || (line_count <= max_lines && char_count <= max_chars) {
            self.composer.input.insert_str(&normalized);
            if !normalized.is_empty() {
                self.activity.record_typing(now);
            }
            self.composer.reset_history_browsing();
        } else {
            match self
                .composer
                .insert_pasted_text(&normalized, &self.tui_config.glyphs)
            {
                Ok(()) => self.activity.record_typing(now),
                Err(err) => {
                    self.push_system_message(format!("failed to attach pasted text: {err}"));
                }
            }
        }
        self.refresh_trigger();
        self.evaluate_hints();
    }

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
                self.composer
                    .insert_attachments([block], &self.tui_config.glyphs);
                self.refresh_trigger();
                self.evaluate_hints();
            }
            Err(err) => self.push_system_message(format!("failed to attach image: {err}")),
        }
    }

    fn attach_pasted_paths(&mut self, paths: Vec<PathBuf>) {
        let mut blocks = Vec::new();
        for path in paths {
            match load_attachment_from_path(&path, self.composer.attachment_max_bytes) {
                Ok(block) => blocks.push(block),
                Err(err) => {
                    self.push_system_message(format!("failed to attach {}: {err}", path.display()));
                }
            }
        }
        if !blocks.is_empty() {
            self.composer
                .insert_attachments(blocks, &self.tui_config.glyphs);
            self.refresh_trigger();
            self.evaluate_hints();
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let now = self.task_clock_now();
        self.handle_key_at(key, now)
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        self.last_click = None;
        let was_selecting = self.is_selecting_text();
        self.cancel_mouse_gesture();
        if was_selecting && key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE {
            return None;
        }

        if let Some(action) = self.expire_pending_chord(now) {
            return Some(action);
        }
        self.expire_pending_quit(now);

        match self.keymap.resolve(&key) {
            Some(CommandId::Quit) => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return self.request_quit();
            }
            Some(CommandId::Interrupt) => {
                self.clear_pending_chord_at(now);
                return self.handle_interrupt_key(now);
            }
            Some(CommandId::Suspend) => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return Some(AppAction::Suspend);
            }
            Some(CommandId::ToggleMouseCapture) if !self.continues_pending_chord(&key) => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return Some(AppAction::SetMouseCapture(!self.mouse_capture()));
            }
            _ => {}
        }

        match self.focus_target() {
            FocusTarget::Fullscreen => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return self.handle_fullscreen_key(key, now);
            }
            FocusTarget::Overlay => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return self.handle_overlay_key(key, now);
            }
            FocusTarget::Normal(NormalFocus::SideChat) => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return self.handle_side_chat_key(key, now);
            }
            FocusTarget::Normal(NormalFocus::DiffPane) => {
                _ = self.clear_pending_quit_at(now);
                return self.handle_diff_pane_key(key, now);
            }
            FocusTarget::Normal(NormalFocus::TaskStrip) => {
                self.clear_pending_chord_at(now);
                _ = self.clear_pending_quit_at(now);
                return self.handle_task_strip_key(key);
            }
            FocusTarget::Normal(NormalFocus::Composer) => {}
        }

        if self.composer.active_trigger.is_some() {
            self.clear_pending_chord_at(now);
            _ = self.clear_pending_quit_at(now);
            if self.handle_trigger_key(key, now) {
                return None;
            }
        }

        if let ChordDispatch::Handled(action) = self.dispatch_chord_or_prefix(key, now) {
            return action;
        }

        _ = self.clear_pending_quit_at(now);
        self.insert_plain_char(key, now);
        None
    }

    fn expire_pending_chord(&mut self, now: Instant) -> Option<AppAction> {
        let expired = self.pending_chord.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.started_at) >= pending.timeout
        });
        if !expired {
            return None;
        }
        let pending = self.pending_chord.take()?;
        if pending.is_detach_confirm {
            _ = self.clear_pending_detach_notice_at(now);
        }
        let fallback = pending.fallback?;
        let action = self.execute_command_id(fallback, now);
        self.refresh_trigger();
        action
    }

    fn request_quit(&mut self) -> Option<AppAction> {
        let active_tasks = self.active_task_count();
        if active_tasks == 0 {
            self.should_quit = true;
            return Some(AppAction::Quit);
        }
        let (noun, pronoun) = if active_tasks == 1 {
            ("task", "it")
        } else {
            ("tasks", "them")
        };
        let title =
            format!("{active_tasks} background {noun} still running. Cancel {pronoun} and exit?");
        self.open_overlay_with_kind(
            Overlay::select(title, vec!["Cancel & exit".to_owned(), "Stay".to_owned()]),
            OverlayKind::QuitRunningTasksConfirm,
        );
        None
    }

    fn handle_interrupt_key(&mut self, now: Instant) -> Option<AppAction> {
        match self.focus_target() {
            FocusTarget::Fullscreen => {
                _ = self.clear_pending_quit_at(now);
                match self.fullscreen.as_mut() {
                    Some(
                        FullscreenMode::Rewind(_)
                        | FullscreenMode::Resume(_)
                        | FullscreenMode::PluginView(_),
                    ) => {
                        _ = self.take_fullscreen();
                        self.last_click = None;
                    }
                    Some(FullscreenMode::TaskPreview(state)) => {
                        if state.message_draft.is_some() {
                            state.message_draft = None;
                            state.message_cursor = 0;
                        } else {
                            self.close_task_preview();
                        }
                    }
                    Some(FullscreenMode::EntryViewer(_)) => self.close_entry_viewer(),
                    None => {}
                }
                return None;
            }
            FocusTarget::Overlay => {
                _ = self.clear_pending_quit_at(now);
                return self.complete_overlay(&OverlayOutcome::Dismissed, now);
            }
            FocusTarget::Normal(NormalFocus::SideChat) => {
                _ = self.clear_pending_quit_at(now);
                return self.handle_side_chat_interrupt();
            }
            FocusTarget::Normal(NormalFocus::DiffPane) => {
                _ = self.clear_pending_quit_at(now);
                return self.handle_diff_pane_interrupt();
            }
            FocusTarget::Normal(NormalFocus::TaskStrip) => {
                _ = self.clear_pending_quit_at(now);
                self.unfocus_task_strip();
                return None;
            }
            FocusTarget::Normal(NormalFocus::Composer) => {}
        }

        if self.composer.active_trigger.is_some() {
            _ = self.clear_pending_quit_at(now);
            self.composer.clear_trigger();
            return None;
        }

        if self.is_busy() {
            _ = self.clear_pending_quit_at(now);
            self.interrupt_active_turn();
            return Some(AppAction::InterruptTurn);
        }

        if self.cancel_pending_submit() {
            _ = self.clear_pending_quit_at(now);
            return None;
        }

        if !self.composer.is_empty() {
            _ = self.clear_pending_quit_at(now);
            self.composer.clear_all();
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlC, now)
    }

    fn confirm_or_arm_quit(&mut self, key: QuitConfirmKey, now: Instant) -> Option<AppAction> {
        if let Some(pending) = self.pending_quit
            && pending.key == key
        {
            _ = self.clear_pending_quit_at(now);
            self.should_quit = true;
            return Some(AppAction::Quit);
        }
        self.arm_pending_quit(key, now);
        None
    }

    fn continues_pending_chord(&self, key: &KeyEvent) -> bool {
        let consumes_chords = matches!(
            self.focus_target(),
            FocusTarget::Normal(NormalFocus::DiffPane)
        ) || (self.focus_target()
            == FocusTarget::Normal(NormalFocus::Composer)
            && self.composer.active_trigger.is_none());
        if !consumes_chords {
            return false;
        }
        let Some(pending) = &self.pending_chord else {
            return false;
        };
        let mut candidate = Vec::with_capacity(pending.chords.len() + 1);
        candidate.extend_from_slice(&pending.chords);
        candidate.push(KeyChord::from(key));
        self.keymap.resolve_sequence(&candidate) != KeyMatch::None
    }

    fn handle_fullscreen_key(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if !self.has_fullscreen_inline_prompt() {
            self.clear_fullscreen_notice();
        }
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_key(key),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_key(key, now),
            Some(FullscreenMode::PluginView(_)) => self.handle_plugin_view_key(key),
            Some(FullscreenMode::TaskPreview(_)) => self.handle_task_preview_key(key, now),
            Some(FullscreenMode::EntryViewer(_)) => self.handle_entry_viewer_key(key),
            None => None,
        }
    }

    const fn has_fullscreen_inline_prompt(&self) -> bool {
        match &self.fullscreen {
            Some(FullscreenMode::Resume(state)) => {
                state.confirm_delete.is_some() || state.renaming.is_some()
            }
            Some(FullscreenMode::TaskPreview(state)) => state.message_draft.is_some(),
            Some(
                FullscreenMode::Rewind(_)
                | FullscreenMode::PluginView(_)
                | FullscreenMode::EntryViewer(_),
            )
            | None => false,
        }
    }

    pub(super) fn execute_transcript_viewport_command(&mut self, command: CommandId) -> bool {
        match command {
            CommandId::ToggleExpand => {
                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                if let Some(FullscreenMode::Rewind(state)) = self.fullscreen.as_mut() {
                    state.expand.toggle_all();
                } else {
                    self.set_expanded(!self.expanded());
                }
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
        if self.consume_guarded_permission_key(key, now) {
            return None;
        }
        if matches!(
            (key.code, key.modifiers),
            (KeyCode::Tab, KeyModifiers::NONE)
        ) && self.toggle_reverse_search_scope()
        {
            return None;
        }
        let Some(outcome) = self.overlay.as_mut()?.overlay.handle_key(key) else {
            self.sync_theme_preview();
            return None;
        };
        if let OverlayOutcome::Copied(text) = outcome {
            #[cfg(test)]
            {
                self.last_overlay_outcome = Some(OverlayOutcome::Copied(text.clone()));
            }
            return Some(AppAction::CopyToClipboard(text));
        }
        if let OverlayOutcome::InspectorAction { action_id, item_id } = outcome {
            #[cfg(test)]
            {
                self.last_overlay_outcome = Some(OverlayOutcome::InspectorAction {
                    action_id,
                    item_id: item_id.clone(),
                });
            }
            return self.handle_inspector_action(action_id, item_id.as_deref());
        }
        self.complete_overlay(&outcome, now)
    }

    fn handle_inspector_action(
        &mut self,
        action_id: &'static str,
        item_id: Option<&str>,
    ) -> Option<AppAction> {
        let requires_idle = match self.overlay() {
            Some(Overlay::Inspector(state)) => {
                if let Some(id) = item_id {
                    state
                        .items
                        .iter()
                        .find(|item| item.id == id)
                        .and_then(|item| item.actions.iter().find(|a| a.id == action_id))
                        .is_some_and(|a| a.requires_idle)
                } else {
                    state
                        .global_actions
                        .iter()
                        .find(|a| a.id == action_id)
                        .is_some_and(|a| a.requires_idle)
                }
            }
            _ => false,
        };
        if requires_idle && self.is_busy() {
            let busy_msg = match action_id {
                "reload_all" => "Cannot reload plugins while the agent is busy.",
                "restart" if item_id.is_some_and(|id| id.starts_with("service:")) => {
                    "Cannot restart plugin services while the agent is busy."
                }
                "restart" => "Cannot restart plugins while the agent is busy.",
                _ => "Cannot run this action while the agent is busy.",
            };
            self.push_notice(BUSY_COMMAND_NOTICE_KEY, NoticeSeverity::Warn, busy_msg);
            return None;
        }

        match action_id {
            "copy" => {
                let Overlay::Inspector(state) = self.overlay()? else {
                    return None;
                };
                state
                    .format_selected_copy_text()
                    .map(AppAction::CopyToClipboard)
            }

            "reload_all" => Some(AppAction::ReloadPlugins),

            "rerun" => self.rerun_doctor_overlay(),

            "restart" => {
                let id = item_id?;
                if let Some(plugin) = id.strip_prefix("plugin:") {
                    return Some(AppAction::ReloadPlugin(plugin.to_owned()));
                }
                if let Some(rest) = id.strip_prefix("service:")
                    && let Some((plugin, service)) = rest.split_once(':')
                {
                    return Some(AppAction::RestartPluginService {
                        plugin: plugin.to_owned(),
                        service: service.to_owned(),
                    });
                }
                None
            }

            _ => None,
        }
    }

    pub(super) fn complete_overlay(
        &mut self,
        outcome: &OverlayOutcome,
        now: Instant,
    ) -> Option<AppAction> {
        self.last_click = None;
        let kind = self.overlay.take()?.kind;
        let palette_target = match outcome {
            OverlayOutcome::PaletteSelected(target) => Some(target.clone()),
            _ => None,
        };
        let action = match (kind, outcome) {
            (
                OverlayKind::ReverseSearch { raw_entries, .. },
                OverlayOutcome::Selected { index, .. },
            ) => {
                if let Some(raw) = raw_entries.get(*index) {
                    self.set_input(raw.clone());
                }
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
            (OverlayKind::ModelPicker { model_keys }, OverlayOutcome::Selected { index, .. }) => {
                model_keys.get(*index).cloned().map(AppAction::SwitchModel)
            }
            (OverlayKind::EffortPicker { levels }, OverlayOutcome::Selected { index, .. }) => {
                levels
                    .get(*index)
                    .copied()
                    .map(AppAction::SetReasoningEffort)
            }
            (
                OverlayKind::ThemePicker {
                    entries, previous, ..
                },
                OverlayOutcome::Selected { index, .. },
            ) => {
                self.commit_theme_selection(&entries, *index, *previous);
                None
            }
            (OverlayKind::ThemePicker { previous, .. }, _) => {
                self.restore_theme(*previous);
                None
            }
            (OverlayKind::SessionModeSelect { modes }, OverlayOutcome::Selected { index, .. }) => {
                modes
                    .get(*index)
                    .copied()
                    .and_then(|mode| self.request_session_mode(mode))
            }
            (
                OverlayKind::RewindModeSelect {
                    turn_index,
                    prefill,
                    plan,
                },
                OverlayOutcome::Selected { index, .. },
            ) => self.complete_rewind_mode_overlay(turn_index, prefill, &plan, *index),
            (
                OverlayKind::RewindConflictConfirm {
                    turn_index,
                    prefill,
                    mode,
                },
                OverlayOutcome::Selected { index, .. },
            ) => Self::complete_rewind_conflict_overlay(turn_index, prefill, mode, *index),
            (OverlayKind::PermissionConfirm { .. }, outcome) => {
                self.complete_permission_overlay(outcome, now);
                None
            }
            (OverlayKind::QuitRunningTasksConfirm, OverlayOutcome::Selected { index: 0, .. }) => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            _ => None,
        };
        #[cfg(test)]
        {
            self.last_overlay_outcome = Some(outcome.clone());
        }
        let result = if action.is_some() {
            action
        } else if let Some(target) = palette_target {
            self.execute_palette_target(target, now)
        } else {
            None
        };
        if self.overlay.is_none() && self.active_permission.is_none() {
            self.promote_next_permission_at(now);
        }
        result
    }

    fn complete_permission_overlay(&mut self, outcome: &OverlayOutcome, now: Instant) {
        let (decision, scope) = match outcome {
            OverlayOutcome::Permission(choice) => (choice.decision(), choice.scope()),
            OverlayOutcome::Confirmed(true) => {
                (PermissionDecision::Allow, PermissionDecisionScope::Once)
            }
            _ => (PermissionDecision::Deny, PermissionDecisionScope::Once),
        };
        self.resolve_active_permission_at(decision, scope, now);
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

    fn handle_trigger_key(&mut self, key: KeyEvent, now: Instant) -> bool {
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

    pub(super) fn accept_trigger_candidate(&mut self, candidate_idx: usize, now: Instant) {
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

    fn refresh_trigger(&mut self) {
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

    fn dispatch_chord_or_prefix(&mut self, key: KeyEvent, now: Instant) -> ChordDispatch {
        match self.resolve_chord_step(key, now) {
            ChordStep::Exact(command) => {
                if !matches!(command, CommandId::Interrupt | CommandId::DeleteOrEof) {
                    _ = self.clear_pending_quit_at(now);
                }
                let action = self.execute_command_id(command, now);
                self.refresh_trigger();
                ChordDispatch::Handled(action)
            }
            ChordStep::ExactAndPrefix {
                command: CommandId::DismissOverlay,
                chords,
            } => {
                _ = self.clear_pending_quit_at(now);
                match self.handle_dismiss_overlay() {
                    DismissOutcome::Consumed(action) => ChordDispatch::Handled(action),
                    DismissOutcome::ContinueChord => {
                        let timeout = Duration::from_millis(self.tui_config.input.chord_timeout_ms);
                        self.pending_chord = Some(PendingChord {
                            chords,
                            started_at: now,
                            timeout,
                            fallback: None,
                            is_detach_confirm: false,
                        });
                        ChordDispatch::Handled(None)
                    }
                }
            }
            ChordStep::ExactAndPrefix { command, chords } => {
                _ = self.clear_pending_quit_at(now);
                let timeout = Duration::from_millis(self.tui_config.input.chord_timeout_ms);
                self.pending_chord = Some(PendingChord {
                    chords,
                    started_at: now,
                    timeout,
                    fallback: Some(command),
                    is_detach_confirm: false,
                });
                ChordDispatch::Handled(None)
            }
            ChordStep::Prefix | ChordStep::Cancelled => {
                _ = self.clear_pending_quit_at(now);
                ChordDispatch::Handled(None)
            }
            ChordStep::None {
                had_pending: true,
                fallback,
            } => {
                _ = self.clear_pending_quit_at(now);
                if let Some(command) = fallback {
                    let action = self.execute_command_id(command, now);
                    self.refresh_trigger();
                    if action.is_some() {
                        return ChordDispatch::Handled(action);
                    }
                }
                ChordDispatch::Handled(self.handle_key_at(key, now))
            }
            ChordStep::None {
                had_pending: false, ..
            } => ChordDispatch::Unmatched,
        }
    }

    pub(super) fn resolve_chord_step(&mut self, key: KeyEvent, now: Instant) -> ChordStep {
        let chord = KeyChord::from(&key);
        let (had_pending, was_detach_confirm, fallback, mut candidate) =
            match self.pending_chord.take() {
                Some(pending) => {
                    if pending.is_detach_confirm {
                        _ = self.clear_pending_detach_notice_at(now);
                    }
                    (
                        true,
                        pending.is_detach_confirm,
                        pending.fallback,
                        pending.chords,
                    )
                }
                None => (false, false, None, Vec::new()),
            };
        candidate.push(chord);

        match self.keymap.resolve_sequence(&candidate) {
            KeyMatch::Exact(command) => ChordStep::Exact(command),
            KeyMatch::ExactAndPrefix(command) => ChordStep::ExactAndPrefix {
                command,
                chords: candidate,
            },
            KeyMatch::Prefix => {
                let next_detach_chord = self
                    .can_detach_running_task()
                    .then(|| {
                        self.keymap
                            .next_chord_for_prefix(&candidate, CommandId::DetachTask)
                    })
                    .flatten();
                let is_detach_confirm = next_detach_chord.is_some();
                let timeout = if let Some(next_chord) = next_detach_chord {
                    let mut esc_probe = candidate.clone();
                    esc_probe.push(KeyChord::plain(KeyCode::Esc));
                    let esc_cancels =
                        matches!(self.keymap.resolve_sequence(&esc_probe), KeyMatch::None);
                    self.arm_pending_detach_notice(chord, next_chord, esc_cancels, now);
                    DETACH_CONFIRM_WINDOW
                } else {
                    Duration::from_millis(self.tui_config.input.chord_timeout_ms)
                };
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                    timeout,
                    fallback: None,
                    is_detach_confirm,
                });
                ChordStep::Prefix
            }
            KeyMatch::None if was_detach_confirm && chord == KeyChord::plain(KeyCode::Esc) => {
                ChordStep::Cancelled
            }
            KeyMatch::None => ChordStep::None {
                had_pending,
                fallback,
            },
        }
    }

    fn insert_plain_char(&mut self, key: KeyEvent, now: Instant) {
        if let Some(ch) = plain_char(key) {
            self.composer.input.insert_char(ch);
            self.composer.reset_history_browsing();
            self.activity.record_typing(now);
            self.refresh_trigger();
        }
    }

    fn execute_command_id(&mut self, command: CommandId, now: Instant) -> Option<AppAction> {
        match command {
            CommandId::Suspend => Some(AppAction::Suspend),
            CommandId::Interrupt => self.handle_interrupt_key(now),
            CommandId::DeleteOrEof => self.handle_delete_or_eof_key(now),
            CommandId::Quit => self.request_quit(),
            CommandId::DetachTask => self
                .can_detach_running_task()
                .then_some(AppAction::DetachRunningTask),
            CommandId::DismissOverlay => match self.handle_dismiss_overlay() {
                DismissOutcome::Consumed(action) => action,
                DismissOutcome::ContinueChord => None,
            },
            CommandId::ToggleExpand
            | CommandId::ScrollUp
            | CommandId::ScrollDown
            | CommandId::PageUp
            | CommandId::PageDown => {
                _ = self.execute_transcript_viewport_command(command);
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
            CommandId::OpenEditor => {
                if self.is_busy() {
                    None
                } else {
                    self.mark_hint_feature_used(HINT_ID_LONG_INPUT);
                    Some(AppAction::OpenEditor)
                }
            }
            CommandId::PasteClipboard => Some(AppAction::PasteClipboard),
            CommandId::OpenRewind => {
                self.open_rewind_picker(true);
                None
            }
            CommandId::ToggleSideChat => self.toggle_side_chat(),
            CommandId::ToggleDiffPane => self.toggle_diff_pane(),
            CommandId::ToggleMouseCapture => {
                Some(AppAction::SetMouseCapture(!self.mouse_capture()))
            }
            CommandId::SelectModel => {
                self.open_model_picker();
                None
            }
            CommandId::CycleEffort => self.cycle_reasoning_effort(),
            CommandId::CycleSessionMode => {
                let next = self
                    .session
                    .session_mode
                    .next_for_classifier(self.session.has_permission_classifier);
                Some(self.select_session_mode(next))
            }
            other => {
                self.execute_input_command_at(other, now);
                None
            }
        }
    }

    fn handle_dismiss_overlay(&mut self) -> DismissOutcome {
        if self.is_manual_compacting() {
            self.interrupt_active_turn();
            return DismissOutcome::Consumed(Some(AppAction::InterruptTurn));
        }
        if self.cancel_pending_submit() || self.cancel_pending_compact() {
            return DismissOutcome::Consumed(None);
        }
        _ = self.dismiss_active_hint();
        DismissOutcome::ContinueChord
    }

    fn handle_delete_or_eof_key(&mut self, now: Instant) -> Option<AppAction> {
        if !self.composer.input.is_empty() {
            _ = self.clear_pending_quit_at(now);
            self.composer.delete_at_cursor();
            self.composer.reset_history_browsing();
            self.activity.record_typing(now);
            return None;
        }

        if self.is_busy() {
            _ = self.clear_pending_quit_at(now);
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlD, now)
    }

    fn handle_submit(&mut self) -> Option<AppAction> {
        self.composer.clear_trigger();
        if self.composer.input.as_str().trim().is_empty() {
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

        let submission = self.take_composer_submission();
        if submission.content.is_empty() {
            return None;
        }

        if self.is_manual_compacting() {
            self.queue_pending_submit(
                submission.content,
                submission.loaded_skills,
                submission.display_content,
            );
            return None;
        }

        if self.is_busy() {
            return Some(AppAction::Steer {
                message: submission.into_steering_message(),
                mode: SteeringMode::Queue,
            });
        }

        Some(AppAction::Submit {
            content: submission.content,
            loaded_skills: submission.loaded_skills,
            display_content: submission.display_content,
        })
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
        self.activity.clear_typing();
        self.mark_hint_feature_used(HINT_ID_SHELL_PREFIX);
        let text = self.composer.take_input();
        self.record_prompt_history(&text, text.starts_with(' '));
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
        self.activity.clear_typing();
        let text = self.composer.take_input();
        let effect = self.dispatch_command(&text, command_prefix);
        if !matches!(effect, Some(CommandEffect::History(_))) {
            self.record_prompt_history(&text, text.starts_with(' '));
        }
        effect.and_then(|effect| self.apply_command_effect(effect))
    }

    fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if !self.is_busy()
            || self.is_manual_compacting()
            || self.composer.input.as_str().trim().is_empty()
        {
            return None;
        }
        let submission = self.take_composer_submission();
        if submission.content.is_empty() {
            return None;
        }
        Some(AppAction::Steer {
            message: submission.into_steering_message(),
            mode: SteeringMode::Interrupt,
        })
    }

    fn take_composer_submission(&mut self) -> ComposerSubmission {
        self.activity.clear_typing();
        let mut resolved = self.composer.take_submission();
        self.record_prompt_history(&resolved.history_text, resolved.has_leading_space);
        let (loaded_skills, display_content) = match self.session.skills.as_deref() {
            Some(skills) => {
                let router = TriggerRouter::from_config(&self.tui_config.input.triggers);
                router.expand_inline_skills_in_blocks(&mut resolved.content, skills)
            }
            None => (Vec::new(), None),
        };
        ComposerSubmission {
            content: resolved.content,
            loaded_skills,
            display_content,
        }
    }

    fn record_prompt_history(&mut self, text: &str, has_leading_space: bool) {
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
        self.composer
            .history
            .push(trimmed.to_owned(), cfg.max_entries);
        let cwd = self.normalized_cwd();
        if let (Some(store), Some(cwd)) = (self.session.history_store.as_mut(), cwd.as_deref()) {
            store.append(cwd, trimmed, &cfg);
        }
    }

    #[cfg(test)]
    pub(super) fn execute_input_command(&mut self, command: CommandId) {
        let now = self.task_clock_now();
        self.execute_input_command_at(command, now);
    }

    fn execute_input_command_at(&mut self, command: CommandId, now: Instant) {
        match command {
            CommandId::Backspace => {
                self.composer.backspace_at_cursor();
                self.composer.reset_history_browsing();
                self.activity.record_typing(now);
            }
            CommandId::Delete => {
                self.composer.delete_at_cursor();
                self.composer.reset_history_browsing();
                self.activity.record_typing(now);
            }
            CommandId::MoveCursorLeft => self.composer.move_left(),
            CommandId::MoveCursorRight => self.composer.move_right(),
            CommandId::MoveWordLeft => self.composer.move_word_left(),
            CommandId::MoveWordRight => self.composer.move_word_right(),
            CommandId::KillWordLeft => {
                self.composer.kill_word_left();
                self.composer.reset_history_browsing();
                self.activity.record_typing(now);
            }
            CommandId::KillWordRight => {
                self.composer.kill_word_right();
                self.composer.reset_history_browsing();
                self.activity.record_typing(now);
            }
            CommandId::ClearInput => {
                self.mark_hint_feature_used(HINT_ID_CLEAR_INPUT);
                if !self.composer.is_empty() {
                    self.composer.clear_all();
                    self.activity.record_typing(now);
                }
            }
            CommandId::KillToLineStart | CommandId::KillToLineEnd => {
                let was_multiline = self.composer.input.as_str().contains('\n');
                let before_len = self.composer.input.as_str().len();
                if apply_text_input_command(&mut self.composer.input, command) {
                    self.composer.reset_history_browsing();
                    self.activity.record_typing(now);
                }
                if was_multiline
                    && self.composer.input.as_str().len() < before_len
                    && !self.composer.is_empty()
                {
                    self.trigger_partial_line_kill_hint();
                }
            }
            CommandId::HistoryPrev => {
                if self.composer.is_empty() && self.recall_pending_steering() {
                    return;
                }
                if !self.composer.move_up() {
                    self.composer.history_prev();
                }
            }
            CommandId::HistoryNext => {
                if !self.composer.move_down() && !self.composer.history_next() {
                    _ = self.focus_task_strip();
                }
            }
            CommandId::ReverseSearch => self.open_reverse_search(),
            other => {
                if apply_text_input_command(&mut self.composer.input, other) {
                    self.composer.reset_history_browsing();
                    self.activity.record_typing(now);
                }
            }
        }
    }

    fn recall_pending_steering(&mut self) -> bool {
        let Some(sender) = self.activity.active_steering() else {
            return false;
        };
        let Some((msg, _mode)) = sender.pop_last_user() else {
            return false;
        };
        self.composer
            .load_blocks(msg.into_display_content(), &self.tui_config.glyphs);
        true
    }

    fn open_reverse_search(&mut self) {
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

    fn toggle_reverse_search_scope(&mut self) -> bool {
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
                list.items = next_items;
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
        self.composer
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
        let store = self.session.history_store.as_ref()?;
        let mut entries = store.load_all(cfg.max_entries);
        entries.reverse();
        Some(entries)
    }

    fn dispatch_command(&self, input: &str, prefix: char) -> Option<CommandEffect> {
        let ctx = self.command_context();
        self.commands.dispatch(input, prefix, &ctx)
    }

    fn command_context(&self) -> CommandContext<'_> {
        let now_secs = u64::try_from(self.wall_clock_now_ms() / 1_000).unwrap_or(0);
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
            CommandEffect::Quit => self.request_quit(),

            CommandEffect::ArchiveSession => self.guard_idle(
                "Cannot archive session while the agent is busy.",
                AppAction::ArchiveSession,
            ),

            CommandEffect::UnarchiveSession => {
                self.unarchive_current_session();
                None
            }

            CommandEffect::ClearTranscript => self.guard_idle(
                "Cannot clear transcript while the agent is busy.",
                AppAction::Clear,
            ),

            CommandEffect::ClearScreen(keep_turns) => {
                self.clear_screen(keep_turns);
                Some(AppAction::ClearScreen)
            }

            CommandEffect::OpenPalette
            | CommandEffect::History(_)
            | CommandEffect::OpenRewind { .. }
            | CommandEffect::SystemMessage(_)
            | CommandEffect::MarkdownMessage(_)
            | CommandEffect::OpenOverlay(_)
            | CommandEffect::OpenContext
            | CommandEffect::OpenModePicker
            | CommandEffect::OpenCodeBlockPicker(_) => {
                self.apply_local_command_effect(effect);
                None
            }

            CommandEffect::ListPeers => Some(AppAction::ListPeers),

            CommandEffect::OpenResume(session_id) => self.apply_resume_command(session_id),

            CommandEffect::SubmitPrompt {
                text,
                loaded_skills,
            } => self.guard_idle(
                "Cannot submit prompt while the agent is busy.",
                AppAction::Submit {
                    content: vec![ContentBlock::Text { text }],
                    loaded_skills,
                    display_content: None,
                },
            ),

            CommandEffect::AskSideQuestion(question) => Some(AppAction::AskSideQuestion(question)),

            CommandEffect::Fork(turn_index) => self.guard_idle(
                "Cannot fork session while the agent is busy.",
                AppAction::Fork {
                    turn_index,
                    prefill: None,
                },
            ),

            CommandEffect::SideChat(cmd) => self.apply_side_chat_command(cmd),

            CommandEffect::DiffPane(cmd) => self.apply_diff_pane_command(cmd),

            CommandEffect::MouseCapture(cmd) => Some(self.apply_mouse_capture_command(cmd)),

            CommandEffect::OpenDoctor => Some(self.open_doctor_overlay()),

            CommandEffect::Plugin(cmd) => self.apply_plugin_command(cmd),

            CommandEffect::Compact(focus) => self.apply_compact_command(focus),

            CommandEffect::Recap => self.apply_recap_command(),

            CommandEffect::Model(target) => self.apply_model_command(target),

            CommandEffect::Theme(target) => self.apply_theme_command(target),

            CommandEffect::Effort(level) => self.apply_effort_command(level),

            CommandEffect::SetSessionMode(mode) => self.request_session_mode(mode),

            CommandEffect::CopyToClipboard(text) => Some(AppAction::CopyToClipboard(text)),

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

    fn apply_local_command_effect(&mut self, effect: CommandEffect) {
        match effect {
            CommandEffect::OpenPalette => self.open_palette(),
            CommandEffect::History(cmd) => self.apply_history_command(cmd),
            CommandEffect::OpenRewind { prefill } => self.open_rewind_picker(prefill),
            CommandEffect::SystemMessage(msg) => self.push_system_message(msg),
            CommandEffect::MarkdownMessage(md) => self.push_markdown_message(md),
            CommandEffect::OpenOverlay(overlay) => self.open_overlay(overlay),
            CommandEffect::OpenContext => self.open_context_overlay(),
            CommandEffect::OpenModePicker => self.open_mode_picker(),
            CommandEffect::OpenCodeBlockPicker(blocks) => self.open_code_block_picker(blocks),
            _ => {}
        }
    }

    fn apply_history_command(&mut self, cmd: HistoryCmd) {
        match cmd {
            HistoryCmd::Search => {
                self.open_reverse_search();
                if self.overlay().is_none() {
                    self.push_system_message("Prompt history is empty.");
                }
            }
            HistoryCmd::ClearProject => {
                self.composer.history.clear();
                let cwd = self.normalized_cwd();
                if let (Some(store), Some(cwd)) =
                    (self.session.history_store.as_mut(), cwd.as_deref())
                {
                    store.clear_project(cwd);
                }
                self.push_system_message("Cleared prompt history for this project.");
            }
            HistoryCmd::ClearAll => {
                self.composer.history.clear();
                if let Some(store) = self.session.history_store.as_mut() {
                    store.clear_all();
                }
                self.push_system_message("Cleared prompt history for all projects.");
            }
        }
    }

    fn apply_mouse_capture_command(&self, cmd: MouseCaptureCmd) -> AppAction {
        AppAction::SetMouseCapture(match cmd {
            MouseCaptureCmd::Toggle => !self.mouse_capture(),
            MouseCaptureCmd::Enable => true,
            MouseCaptureCmd::Disable => false,
        })
    }

    fn guard_idle(&mut self, busy_message: &str, action: AppAction) -> Option<AppAction> {
        if self.is_busy() {
            self.push_notice(BUSY_COMMAND_NOTICE_KEY, NoticeSeverity::Warn, busy_message);
            None
        } else {
            Some(action)
        }
    }

    fn unarchive_current_session(&mut self) {
        if self.is_busy() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Cannot unarchive session while the agent is busy.",
            );
            return;
        }
        let (Some(store), Some(session_id)) = (
            self.session_store().cloned(),
            self.session.session_id.as_deref().map(str::to_owned),
        ) else {
            self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Warn,
                "No persisted session to unarchive.",
            );
            return;
        };

        let result = with_session_store(&store, |s| {
            let Some(record) = s.get_session(&session_id)? else {
                return Ok::<_, ox_core::session::SessionError>(None);
            };
            if record.archived_at.is_none() {
                return Ok(Some(false));
            }
            s.unarchive_session(&session_id)?;
            Ok(Some(true))
        });

        match result {
            Ok(Some(true)) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Info,
                "Unarchived current session.",
            ),
            Ok(Some(false)) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Info,
                "Current session is already active.",
            ),
            Ok(None) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Warn,
                "No persisted session to unarchive.",
            ),
            Err(err) => self.push_notice(
                SESSION_ARCHIVE_NOTICE_KEY,
                NoticeSeverity::Error,
                format!("Failed to unarchive session: {err}"),
            ),
        }
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.clear_pending_compact();
        self.transcript.clear();
        self.clear_copied_code_block_for(super::CodeBlockSurface::Transcript);
        self.usage.reset_context();
    }

    fn apply_resume_command(&mut self, session_id: Option<String>) -> Option<AppAction> {
        if let Some(id) = session_id {
            self.guard_idle(
                "Cannot resume session while the agent is busy.",
                AppAction::SwitchSession(id),
            )
        } else {
            self.open_resume_from_store();
            None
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

    fn apply_diff_pane_command(&mut self, cmd: DiffPaneCmd) -> Option<AppAction> {
        match cmd {
            DiffPaneCmd::Toggle => self.toggle_diff_pane(),
            DiffPaneCmd::Close => {
                self.close_diff_pane();
                None
            }
            DiffPaneCmd::Refresh => {
                if self.diff_pane.visible {
                    Some(self.request_diff_refresh(true))
                } else {
                    Some(self.open_diff_pane(true))
                }
            }
        }
    }

    fn apply_plugin_command(&mut self, cmd: PluginCmd) -> Option<AppAction> {
        match cmd {
            PluginCmd::Status => {
                self.open_plugin_status_overlay();
                None
            }
            PluginCmd::Reload => self.guard_idle(
                "Cannot reload plugins while the agent is busy.",
                AppAction::ReloadPlugins,
            ),
        }
    }

    fn apply_compact_command(&mut self, focus: Option<String>) -> Option<AppAction> {
        if self.is_manual_compacting() {
            self.push_notice(
                BUSY_COMMAND_NOTICE_KEY,
                crate::notices::NoticeSeverity::Warn,
                "Compaction is already in progress.",
            );
            None
        } else if self.is_busy() {
            self.queue_pending_compact(focus);
            None
        } else {
            Some(AppAction::Compact(focus))
        }
    }

    fn apply_recap_command(&mut self) -> Option<AppAction> {
        if self.transcript.messages.is_empty() {
            self.push_system_message("Nothing to recap yet.");
            None
        } else {
            Some(AppAction::RequestRecap { manual: true })
        }
    }

    pub(super) fn open_context_overlay(&mut self) {
        let body = format_context_breakdown_markdown(&self.session_context_snapshot());
        self.open_overlay_with_kind(
            Overlay::info("Context Breakdown", body, false),
            OverlayKind::ContextBreakdown,
        );
    }

    fn apply_model_command(&mut self, target: Option<String>) -> Option<AppAction> {
        if let Some(target) = target {
            Some(AppAction::SwitchModel(target))
        } else {
            self.open_model_picker();
            None
        }
    }

    fn open_model_picker(&mut self) {
        let Some(resolver) = self.model_resolver() else {
            self.queue_model_warning(MODEL_SWITCH_NOTICE_KEY, MODEL_SWITCHING_UNAVAILABLE_MESSAGE);
            return;
        };

        let models = resolver.models();
        if models.is_empty() {
            self.queue_model_warning(
                MODEL_SWITCH_NOTICE_KEY,
                "No configured models in config.toml (use /model <name>)",
            );
            return;
        }

        let active_key = self.session.active_model_key.as_deref();
        let active_wire_model = self.session.model.as_str();
        let mut items = Vec::with_capacity(models.len());
        let mut model_keys = Vec::with_capacity(models.len());
        let mut selected = 0;

        for (idx, (key, cfg)) in models.iter().enumerate() {
            let is_active = match active_key {
                Some(active) => active == key,
                None => cfg.model == active_wire_model,
            };
            if is_active {
                selected = idx;
            }
            let suffix = if is_active { " (active)" } else { "" };
            let provider = &cfg.provider;
            let model = &cfg.model;
            let label = if key == model {
                format!("{key} ({provider}){suffix}")
            } else {
                format!("{key} - {model} ({provider}){suffix}")
            };
            items.push(label);
            model_keys.push(key.clone());
        }

        self.open_overlay_with_kind(
            Overlay::select_with_selected("Switch model", items, selected),
            OverlayKind::ModelPicker { model_keys },
        );
    }

    fn apply_effort_command(
        &mut self,
        level: Option<ox_core::client::ReasoningEffort>,
    ) -> Option<AppAction> {
        if let Some(level) = level {
            Some(AppAction::SetReasoningEffort(level))
        } else {
            self.open_effort_picker();
            None
        }
    }

    fn open_effort_picker(&mut self) {
        let Some(levels) = self.supported_efforts_or_warn() else {
            return;
        };

        let current = self.session.reasoning_effort;
        let selected = current
            .and_then(|effort| levels.iter().position(|&item| item == effort))
            .unwrap_or(0);
        let items: Vec<String> = levels
            .iter()
            .map(|&level| {
                if current == Some(level) {
                    format!("{level} (active)")
                } else {
                    level.to_string()
                }
            })
            .collect();

        self.open_overlay_with_kind(
            Overlay::select_with_selected("Reasoning effort", items, selected),
            OverlayKind::EffortPicker { levels },
        );
    }

    fn cycle_reasoning_effort(&mut self) -> Option<AppAction> {
        let levels = self.supported_efforts_or_warn()?;
        let next = match self.session.reasoning_effort {
            Some(current) => match levels.iter().position(|&level| level == current) {
                Some(idx) => levels[(idx + 1) % levels.len()],
                None => levels[0],
            },
            None => levels[0],
        };
        Some(AppAction::SetReasoningEffort(next))
    }

    fn supported_efforts_or_warn(&mut self) -> Option<Vec<ox_core::client::ReasoningEffort>> {
        let entry = match &self.model_resolver {
            Some(slot) => slot.0.catalog_model_for(
                self.session.active_model_key.as_deref(),
                &self.session.model,
            ),
            None => self.model_catalog().get(&self.session.model),
        };
        let levels = match entry {
            Some(model) => model.effective_supported_efforts(),
            None => ox_core::client::ReasoningEffort::ALL.to_vec(),
        };
        if levels.is_empty() {
            let model = self.model_display_name().to_owned();
            self.queue_model_warning(
                EFFORT_SWITCH_NOTICE_KEY,
                format_reasoning_effort_unsupported(&model),
            );
            return None;
        }
        Some(levels)
    }

    fn queue_model_warning(&mut self, key: &str, message: impl Into<String>) {
        self.upsert_notice(
            Notice::new(key, NoticeSeverity::Warn, message).queued_for(MODEL_NOTICE_TTL),
        );
    }

    fn request_session_mode(&mut self, mode: SessionMode) -> Option<AppAction> {
        if mode == SessionMode::Auto && !self.session.has_permission_classifier {
            self.notify_auto_mode_requires_classifier();
            return None;
        }
        Some(self.select_session_mode(mode))
    }

    fn select_session_mode(&mut self, mode: SessionMode) -> AppAction {
        self.mark_user_selected_session_mode();
        self.set_session_mode(mode);
        AppAction::SetSessionMode(mode)
    }

    pub(super) fn apply_session_mode(&mut self, mode: SessionMode) {
        self.set_session_mode(mode);
        self.push_system_message(format!("Session mode: {}", mode.display_name()));
    }

    fn open_code_block_picker(&mut self, blocks: Vec<CodeBlockSnippet>) {
        let ascii = self.tui_config.glyphs.is_ascii();
        let items: Vec<String> = blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| format_code_block_picker_item(idx + 1, block, ascii))
            .collect();
        self.open_overlay_with_kind(
            Overlay::select("Copy code block", items),
            OverlayKind::CopyCodeBlock { blocks },
        );
    }
}

/// Returns `true` when the command may have mutated the buffer.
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

fn format_code_block_picker_item(
    one_based: usize,
    block: &CodeBlockSnippet,
    ascii: bool,
) -> String {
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
            |line| truncate_preview(line, CODE_PREVIEW_MAX_WIDTH, ascii),
        );
    let line_count = block.code.lines().count();
    let line_word = crate::pluralize(line_count, "line", "lines");
    format!("#{one_based}: [{lang}] {preview} ({line_count} {line_word})")
}

fn reverse_search_title(all_projects: bool) -> &'static str {
    if all_projects {
        "Reverse search (all projects)"
    } else {
        "Reverse search"
    }
}

fn history_previews(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| format_history_preview(entry))
        .collect()
}

fn truncate_preview(text: &str, max_width: usize, ascii: bool) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_to_width(&collapsed, max_width, ascii)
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

struct ComposerSubmission {
    content: Vec<ContentBlock>,
    loaded_skills: Vec<String>,
    display_content: Option<Vec<ContentBlock>>,
}

impl ComposerSubmission {
    fn into_steering_message(self) -> SteeringMessage {
        let mut message =
            SteeringMessage::blocks(self.content).with_loaded_skills(self.loaded_skills);
        if let Some(content) = self.display_content {
            message = message.with_display(MessageDisplay::UserPrompt { content });
        }
        message
    }
}
