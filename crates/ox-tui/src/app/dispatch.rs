//! Keyboard, mouse, slash-command, and prompt-history dispatch for [`App`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};

use ox_core::agent::SteeringMode;
use ox_core::attachments::load_attachment_from_path;
use ox_core::message::ContentBlock;
use ox_core::session::is_user_turn;

use crate::input::command::{CommandContext, CommandEffect};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome, PaletteTarget};
use crate::input::paste::{PasteResult, parse_pasted_file_paths};
use crate::input::trigger::{
    TriggerContext, TriggerRouter, collect_workspace_files, expand_inline_skills,
};
use crate::render::markdown::CodeBlockSnippet;

use super::{
    App, AppAction, OverlayKind, PendingAttachment, PendingChord, format_attachment_label,
    message_text,
};

/// Number of lines scrolled by `PageUp` and `PageDown`.
const PAGE_SCROLL_STEP: u16 = 5;
/// Maximum character length of a user prompt preview in the `/rewind` picker.
const REWIND_PREVIEW_MAX_CHARS: usize = 60;
/// Maximum character length of a code preview line in the `/copy code` picker.
const CODE_PREVIEW_MAX_CHARS: usize = 50;

impl App {
    /// Handles a terminal bracketed-paste event, folding long pastes into placeholder chips.
    ///
    /// Paste events are ignored while an inline overlay is open.
    pub fn handle_paste(&mut self, text: String) {
        self.pending_chord = None;
        if self.overlay.is_some() {
            return;
        }
        let media_paths = parse_pasted_file_paths(&text);
        if !media_paths.is_empty() {
            self.attach_pasted_paths(media_paths);
            return;
        }
        let max_lines = self.tui_config.input.paste.fold_lines;
        let max_chars = self.tui_config.input.paste.fold_chars;
        let inserted = match self.paste_store.insert(text, max_lines, max_chars) {
            PasteResult::Inline(s) | PasteResult::Folded(s) => s,
        };
        self.input.insert_str(&inserted);
        self.reset_history_browsing();
        self.refresh_trigger();
        self.evaluate_hints();
    }

    fn attach_pasted_paths(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            match load_attachment_from_path(&path, self.attachment_max_bytes) {
                Ok(block) => {
                    let label = match &block {
                        ContentBlock::Attachment {
                            media_type,
                            filename,
                            ..
                        } => format_attachment_label(media_type, filename.as_deref()),
                        _ => format!("[{}]", path.display()),
                    };
                    self.pending_attachments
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
    /// Mouse wheel events are ignored while an inline overlay is open.
    pub const fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.overlay.is_some() {
            return;
        }
        let step = self.tui_config.input.mouse.scroll_lines;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll = self.scroll.saturating_add(step);
            }

            MouseEventKind::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(step);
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

        let timeout = Duration::from_millis(self.tui_config.input.chord_timeout_ms);
        if let Some(pending) = &self.pending_chord
            && now.saturating_duration_since(pending.started_at) >= timeout
        {
            self.pending_chord = None;
        }

        if self.keymap.resolve(&key) == Some(CommandId::Quit) {
            self.pending_chord = None;
            self.should_quit = true;
            return Some(AppAction::Quit);
        }

        if self.overlay.is_some() {
            self.pending_chord = None;
            return self.handle_overlay_key(key);
        }

        if self.active_trigger.is_some() {
            self.pending_chord = None;
            if self.handle_trigger_key(key) {
                return None;
            }
        }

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
                return action;
            }
            KeyMatch::ExactAndPrefix(CommandId::DismissOverlay) => {
                if !self.is_busy() && self.active_hint().is_some() {
                    self.dismiss_active_hint();
                }
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                return None;
            }
            KeyMatch::Prefix | KeyMatch::ExactAndPrefix(_) => {
                self.pending_chord = Some(PendingChord {
                    chords: candidate,
                    started_at: now,
                });
                return None;
            }
            KeyMatch::None => {
                if had_pending {
                    return self.handle_key_at(key, now);
                }
            }
        }

        if let KeyCode::Char(ch) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            self.input.insert_char(ch);
            self.reset_history_browsing();
            self.refresh_trigger();
        }

        None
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
            (OverlayKind::RewindPicker { prefill }, OverlayOutcome::Selected { index, .. }) => {
                self.apply_rewind(*index, prefill);
                Some(AppAction::Rewind {
                    turn_index: *index,
                    prefill,
                })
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

    fn handle_trigger_key(&mut self, key: KeyEvent) -> bool {
        let Some(trigger) = self.active_trigger.as_mut() else {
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
                self.active_trigger = None;
                self.cached_trigger_files = None;
                true
            }
            (KeyCode::Tab | KeyCode::Enter, KeyModifiers::NONE) => {
                let current_token = self
                    .input
                    .as_str()
                    .get(trigger.start_byte..trigger.end_byte);
                if key.code == KeyCode::Enter
                    && trigger
                        .selected_candidate()
                        .is_some_and(|c| current_token == Some(c.insert_text.as_str()))
                {
                    self.active_trigger = None;
                    self.cached_trigger_files = None;
                    return false;
                }
                let Some(trigger) = self.active_trigger.take() else {
                    return false;
                };
                self.cached_trigger_files = None;
                if let Some(candidate) = trigger.selected_candidate() {
                    let replacement = format!("{} ", candidate.insert_text);
                    self.input
                        .replace_range(trigger.start_byte, trigger.end_byte, &replacement);
                    self.reset_history_browsing();
                }
                true
            }
            _ => false,
        }
    }

    fn refresh_trigger(&mut self) {
        if self.overlay.is_some() {
            self.active_trigger = None;
            self.cached_trigger_files = None;
            return;
        }
        let triggers = self.tui_config.input.triggers;
        let router = TriggerRouter::from_config(&triggers);
        let text = self.input.as_str();
        let cursor = self.input.cursor();
        let token_prefix = current_token_prefix(text, cursor);
        if token_prefix == Some(triggers.file) {
            if self.cached_trigger_files.is_none()
                && let Some(cwd) = self.cwd.as_deref()
            {
                self.cached_trigger_files = Some(collect_workspace_files(Path::new(cwd)));
            }
        } else {
            self.cached_trigger_files = None;
        }
        let ctx = TriggerContext {
            commands: &self.commands,
            skills: self.skills.as_deref(),
            cwd: self.cwd.as_deref().map(Path::new),
            cached_files: self.cached_trigger_files.as_deref(),
        };
        let next = router.detect(text, cursor, &ctx);
        if next.as_ref().is_none_or(|t| t.prefix != triggers.file) {
            self.cached_trigger_files = None;
        }
        self.active_trigger = next;
    }

    fn execute_command_id(&mut self, command: CommandId) -> Option<AppAction> {
        match command {
            CommandId::Quit => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            CommandId::QuitIfEmpty => {
                if self.input.is_empty() && self.pending_attachments.is_empty() {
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
                self.expanded = !self.expanded;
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
            CommandId::OpenRewind => {
                self.open_rewind_picker(true);
                None
            }
            CommandId::ScrollUp => {
                self.scroll = self.scroll.saturating_add(1);
                None
            }
            CommandId::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(1);
                None
            }
            CommandId::PageUp => {
                self.scroll = self.scroll.saturating_add(PAGE_SCROLL_STEP);
                None
            }
            CommandId::PageDown => {
                self.scroll = self.scroll.saturating_sub(PAGE_SCROLL_STEP);
                None
            }
            other => {
                self.execute_input_command(other);
                None
            }
        }
    }

    fn execute_input_command(&mut self, command: CommandId) {
        match command {
            CommandId::InsertNewline => {
                self.input.insert_char('\n');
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
            CommandId::MoveCursorLeft => self.input.move_left(),
            CommandId::MoveCursorRight => self.input.move_right(),
            CommandId::MoveCursorHome => self.input.move_home(),
            CommandId::MoveCursorEnd => self.input.move_end(),
            CommandId::MoveLineStart => self.input.move_line_start(),
            CommandId::MoveLineEnd => self.input.move_line_end(),
            CommandId::MoveWordLeft => self.input.move_word_left(),
            CommandId::MoveWordRight => self.input.move_word_right(),
            CommandId::KillToLineStart => {
                self.input.kill_to_line_start();
                self.reset_history_browsing();
            }
            CommandId::KillToLineEnd => {
                self.input.kill_to_line_end();
                self.reset_history_browsing();
            }
            CommandId::KillWordLeft => {
                self.input.kill_word_left();
                self.reset_history_browsing();
            }
            CommandId::KillWordRight => {
                self.input.kill_word_right();
                self.reset_history_browsing();
            }
            CommandId::Yank => {
                self.input.yank();
                self.reset_history_browsing();
            }
            CommandId::HistoryPrev => self.history_prev(),
            CommandId::HistoryNext => self.history_next(),
            CommandId::ReverseSearch => self.open_reverse_search(),
            _ => {}
        }
    }

    fn backspace_at_cursor(&mut self) {
        if self.input.cursor() == 0 && !self.pending_attachments.is_empty() {
            self.pending_attachments.pop();
            return;
        }
        if let Some((start, end)) = self
            .paste_store
            .span_ending_at(self.input.as_str(), self.input.cursor())
        {
            self.input.replace_range(start, end, "");
        } else {
            self.input.backspace();
        }
    }

    fn delete_at_cursor(&mut self) {
        if let Some((start, end)) = self
            .paste_store
            .span_starting_at(self.input.as_str(), self.input.cursor())
        {
            self.input.replace_range(start, end, "");
        } else {
            self.input.delete();
        }
    }

    fn take_expanded_input(&mut self) -> String {
        let raw = self.input.take_text();
        let expanded = self.paste_store.expand_all(&raw);
        self.paste_store.clear();
        expanded
    }

    fn reset_history_browsing(&mut self) {
        self.history_index = None;
        self.history_draft = None;
    }

    fn expand_skills_if_present(&self, text: String) -> String {
        let Some(skills) = self.skills.as_deref() else {
            return text;
        };
        let trigger = self.tui_config.input.triggers.skill;
        expand_inline_skills(&text, trigger, skills)
    }

    fn handle_submit(&mut self) -> Option<AppAction> {
        self.active_trigger = None;
        self.cached_trigger_files = None;
        if self.input.as_str().trim().is_empty() && self.pending_attachments.is_empty() {
            return None;
        }

        let triggers = self.tui_config.input.triggers;
        let trimmed_start = self.input.as_str().trim_start();
        if let Some(after_first) = trimmed_start.strip_prefix(triggers.shell) {
            let (raw_cmd, inject) = match after_first.strip_prefix(triggers.shell) {
                Some(rest) => (rest.trim(), !triggers.shell_inject_default),
                None => (after_first.trim(), triggers.shell_inject_default),
            };
            if raw_cmd.is_empty() {
                return None;
            }
            let text = self.take_expanded_input();
            self.record_history(&text);
            let trimmed_expanded = text.trim_start();
            let command = trimmed_expanded
                .strip_prefix(triggers.shell)
                .and_then(|rest| rest.strip_prefix(triggers.shell).or(Some(rest)))
                .unwrap_or_default()
                .trim()
                .to_owned();
            return Some(AppAction::RunShell { command, inject });
        }

        if trimmed_start.starts_with(triggers.command) {
            let text = self.take_expanded_input();
            self.record_history(&text);
            if let Some(effect) = self.dispatch_command(&text, triggers.command) {
                return self.apply_command_effect(effect);
            }
            return None;
        }

        if self.is_busy() {
            if !self.pending_attachments.is_empty() {
                self.push_system_message("Cannot attach files while the agent is busy.");
                return None;
            }
            let text = self.take_expanded_input();
            self.record_history(&text);
            let expanded = self.expand_skills_if_present(text);
            return Some(AppAction::Steer {
                text: expanded,
                mode: SteeringMode::Queue,
            });
        }

        let text = self.take_expanded_input();
        if !text.trim().is_empty() {
            self.record_history(&text);
        }
        let expanded = self.expand_skills_if_present(text);
        let attachments = self
            .pending_attachments
            .drain(..)
            .map(|att| att.block)
            .collect();
        Some(AppAction::Submit {
            text: expanded,
            attachments,
        })
    }

    fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if !self.is_busy() || self.input.as_str().trim().is_empty() {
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
        let items: Vec<String> = self
            .messages
            .iter()
            .filter(|message| is_user_turn(message))
            .enumerate()
            .map(|(idx, message)| {
                let preview = truncate_rewind_preview(&message_text(message));
                format!("#{}: {preview}", idx + 1)
            })
            .collect();
        if items.is_empty() {
            self.push_system_message("no user turns to rewind to");
            return;
        }
        self.open_overlay_with_kind(
            Overlay::select("Rewind to turn", items),
            OverlayKind::RewindPicker { prefill },
        );
    }

    fn record_history(&mut self, text: &str) {
        if self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_owned());
        }
        self.history_index = None;
        self.history_draft = None;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_draft = Some(self.input.as_str().to_owned());
                let idx = self.history.len() - 1;
                self.history_index = Some(idx);
                self.input.set_text(self.history[idx].clone());
            }

            Some(0) => {}

            Some(idx) => {
                let prev = idx - 1;
                self.history_index = Some(prev);
                self.input.set_text(self.history[prev].clone());
            }
        }
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_index else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_index = Some(next);
            self.input.set_text(self.history[next].clone());
        } else {
            self.history_index = None;
            let draft = self.history_draft.take().unwrap_or_default();
            self.input.set_text(draft);
        }
    }

    fn open_reverse_search(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let items: Vec<String> = self.history.iter().rev().cloned().collect();
        self.open_overlay_with_kind(
            Overlay::select("Reverse search", items),
            OverlayKind::ReverseSearch,
        );
    }

    fn command_context(&self) -> CommandContext<'_> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        CommandContext {
            entries: &self.entries,
            model: self.model_display_name.as_deref().unwrap_or(&self.model),
            session_id: self.session_id.as_deref(),
            cwd: self.cwd.as_deref().map(Path::new),
            keymap: &self.keymap,
            registry: &self.commands,
            now_secs,
        }
    }

    fn dispatch_command(&self, input: &str, prefix: char) -> Option<CommandEffect> {
        let ctx = self.command_context();
        self.commands.dispatch_with_prefix(input, prefix, &ctx)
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

    fn apply_command_effect(&mut self, effect: CommandEffect) -> Option<AppAction> {
        match effect {
            CommandEffect::Quit => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }

            CommandEffect::ClearTranscript => {
                if self.is_busy() {
                    self.push_system_message("Cannot clear transcript while the agent is busy.");
                } else {
                    self.entries.clear();
                    self.visible_start = 0;
                    self.hidden_turns = 0;
                    self.messages.clear();
                    self.latest_context_tokens = 0;
                    self.scroll = 0;
                }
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

            CommandEffect::SubmitPrompt(prompt) => {
                if self.is_busy() {
                    self.push_system_message("Cannot submit prompt while the agent is busy.");
                    None
                } else {
                    Some(AppAction::Submit {
                        text: prompt,
                        attachments: Vec::new(),
                    })
                }
            }

            CommandEffect::Fork(turn) => {
                if self.is_busy() {
                    self.push_system_message("Cannot fork while the agent is busy.");
                    None
                } else {
                    Some(AppAction::Fork(turn))
                }
            }

            CommandEffect::Compact(focus) => {
                if self.is_busy() {
                    self.push_system_message("Cannot compact while the agent is busy.");
                    None
                } else {
                    Some(AppAction::Compact(focus))
                }
            }

            CommandEffect::CopyToClipboard(text) => Some(AppAction::CopyToClipboard(text)),

            CommandEffect::OpenCodeBlockPicker(blocks) => {
                let items: Vec<String> = blocks
                    .iter()
                    .enumerate()
                    .map(|(idx, block)| format_code_block_picker_item(idx + 1, block))
                    .collect();
                self.open_overlay_with_kind(
                    Overlay::select("Copy code block", items),
                    OverlayKind::CopyCodeBlock { blocks },
                );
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

fn truncate_rewind_preview(text: &str) -> String {
    truncate_preview(text, REWIND_PREVIEW_MAX_CHARS)
}

fn current_token_prefix(text: &str, cursor: usize) -> Option<char> {
    let mut end = cursor.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let before = &text[..end];
    let start = before
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    text[start..end].chars().next()
}
