//! Top-level keyboard routing, chord resolution, and command-ID dispatch for [`App`].

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::submit::PromoteSteeringOutcome;
use crate::app::dock::{DOCK_RESIZE_STEP, DockSlot, PaneKind};
use crate::app::types::DETACH_CONFIRM_WINDOW;
use crate::app::{
    App, AppAction, BackgroundTaskRecord, FocusTarget, FullscreenMode, NormalFocus, OverlayKind,
    PendingChord, PendingQuit, QuitConfirmKey, SessionTarget, TaskId,
};
use crate::hints::{HINT_ID_COLLAPSED_TOOLS, HINT_ID_LONG_INPUT};
use crate::input::keymap::{CommandId, KeyChord, KeyMatch};
use crate::input::overlay::{Overlay, OverlayOutcome};
use crate::input::plain_char;
use crate::input::trigger::parse_shell_prefix;
use crate::notices::NoticeSeverity;

pub(in crate::app) enum ChordStep {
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
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let now = self.task_clock_now();
        self.handle_key_at(key, now)
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }
        if let Some((esc, ctrl_key)) = self.decompose_alt_ctrl_char(key, now) {
            let first = self.handle_key_at(esc, now);
            if self.should_quit {
                return first;
            }
            let queued_before_second = self.pending_actions.len();
            let second = self.handle_key_at(ctrl_key, now);
            return match (first, second) {
                (Some(first), Some(second)) => {
                    self.pending_actions.insert(queued_before_second, second);
                    Some(first)
                }
                (first, second) => first.or(second),
            };
        }
        self.last_click = None;
        let was_selecting = self.is_selecting_text();
        self.cancel_mouse_gesture();
        if was_selecting && key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE {
            return None;
        }

        let prior_quit = self.take_pending_quit_at(now);
        let (_, expired_action) = self.expire_pending_chord_at(now);
        if self.should_quit {
            return expired_action;
        }

        let key_action = self.dispatch_key_at(key, prior_quit, now);
        self.combine_actions(expired_action, key_action)
    }

    /// Splits an unbound `Alt+Ctrl+<char>` event into `Esc` followed by `Ctrl+<char>`.
    ///
    /// Without Kitty keyboard enhancement, legacy VT terminals send `0x1b` followed by a control
    /// byte for a rapid `Esc` then `Ctrl+<char>` sequence, which crossterm coalesces into a
    /// single `Alt+Ctrl+<char>` event.
    fn decompose_alt_ctrl_char(&self, key: KeyEvent, now: Instant) -> Option<(KeyEvent, KeyEvent)> {
        let KeyCode::Char(ch) = key.code else {
            return None;
        };
        if key.modifiers != (KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return None;
        }
        if self.keymap.resolve_sequence(&[KeyChord::from(&key)]) != KeyMatch::None {
            return None;
        }
        let continues_active_chord = self.pending_chord.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.started_at) < pending.timeout
        }) && self.continues_pending_chord(&key);
        if continues_active_chord {
            return None;
        }
        Some((
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL),
        ))
    }

    fn dispatch_key_at(
        &mut self,
        key: KeyEvent,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> Option<AppAction> {
        match self.keymap.resolve(&key) {
            Some(CommandId::Quit) => {
                self.clear_pending_chord_at(now);
                return self.request_quit();
            }
            Some(CommandId::Interrupt) => {
                self.clear_pending_chord_at(now);
                return self.handle_interrupt_key(prior_quit, now);
            }
            Some(CommandId::Suspend) => {
                self.clear_pending_chord_at(now);
                return Some(AppAction::Suspend);
            }
            Some(CommandId::ToggleMouseCapture) if !self.continues_pending_chord(&key) => {
                self.clear_pending_chord_at(now);
                return Some(AppAction::SetMouseCapture(!self.mouse_capture()));
            }
            _ => {}
        }

        match self.focus_target() {
            FocusTarget::Fullscreen => {
                self.clear_pending_chord_at(now);
                return self.handle_fullscreen_key(key, now);
            }
            FocusTarget::Overlay => {
                self.clear_pending_chord_at(now);
                return self.handle_overlay_key(key, now);
            }
            FocusTarget::Normal(NormalFocus::Dock(slot)) => {
                return self.handle_dock_key(slot, key, now);
            }
            FocusTarget::Normal(NormalFocus::TaskStrip) => {
                self.clear_pending_chord_at(now);
                return self.handle_task_strip_key(key);
            }
            FocusTarget::Normal(NormalFocus::Primary) => {}
        }

        if self.active_session().composer.active_trigger.is_some() {
            self.clear_pending_chord_at(now);
            if self.handle_trigger_key(key, now) {
                return None;
            }
        }

        if self
            .active_session()
            .composer
            .has_active_ghost(self.tui_config.input.triggers)
            && matches!(
                (key.code, key.modifiers),
                (KeyCode::Tab | KeyCode::Right, KeyModifiers::NONE)
            )
        {
            self.clear_pending_chord_at(now);
            self.accept_ghost_suggestion(now);
            return None;
        }

        if let ChordDispatch::Handled(action) = self.dispatch_chord_or_prefix(key, prior_quit, now)
        {
            return action;
        }

        self.insert_plain_char(key, now);
        None
    }

    pub(in crate::app) fn expire_pending_chord_at(
        &mut self,
        now: Instant,
    ) -> (bool, Option<AppAction>) {
        let expired = self.pending_chord.as_ref().is_some_and(|pending| {
            now.saturating_duration_since(pending.started_at) >= pending.timeout
        });
        if !expired {
            return (false, None);
        }
        let Some(pending) = self.pending_chord.take() else {
            return (false, None);
        };
        if pending.is_detach_confirm {
            _ = self.clear_pending_detach_notice_at(now);
        }
        let Some(fallback) = pending.fallback else {
            return (true, None);
        };
        if self.focus_target() != FocusTarget::Normal(NormalFocus::Primary)
            || self.active_session().composer.active_trigger.is_some()
        {
            return (true, None);
        }
        let action = self.execute_command_id(fallback, None, now);
        self.refresh_trigger();
        (true, action)
    }

    fn combine_actions(
        &mut self,
        first: Option<AppAction>,
        second: Option<AppAction>,
    ) -> Option<AppAction> {
        match (first, second) {
            (Some(first), Some(second)) => {
                self.pending_actions.push_back(second);
                Some(first)
            }
            (Some(action), None) | (None, Some(action)) => Some(action),
            (None, None) => None,
        }
    }

    pub(super) fn request_quit(&mut self) -> Option<AppAction> {
        let Some(summary) = self.unfinished_work_summary() else {
            self.should_quit = true;
            return Some(AppAction::Quit);
        };
        let message = format!("Unfinished work ({summary}). Cancel and exit?");
        self.open_overlay_with_kind(
            Overlay::confirm("Quit?", message).with_labels("[y] Cancel & exit", "[n] Stay"),
            OverlayKind::QuitConfirm,
        );
        None
    }

    fn handle_interrupt_key(
        &mut self,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> Option<AppAction> {
        match self.focus_target() {
            FocusTarget::Fullscreen => {
                match self.fullscreen.as_mut() {
                    Some(
                        FullscreenMode::Rewind(_)
                        | FullscreenMode::Resume(_)
                        | FullscreenMode::PluginView(_),
                    ) => {
                        _ = self.take_fullscreen();
                        self.last_click = None;
                    }
                    Some(FullscreenMode::TaskPreview(_)) => self.close_task_preview(),
                    Some(FullscreenMode::EntryViewer(_)) => self.close_entry_viewer(),
                    None => {}
                }
                return None;
            }
            FocusTarget::Overlay => {
                return self.complete_overlay(&OverlayOutcome::Dismissed, now);
            }
            FocusTarget::Normal(NormalFocus::Dock(slot)) => {
                return match self.dock.slot(slot).active {
                    Some(PaneKind::SideChat) => self.handle_side_chat_interrupt(),
                    Some(PaneKind::Diff) => self.handle_diff_pane_interrupt(),
                    Some(PaneKind::Agents) | None => {
                        self.set_normal_focus(NormalFocus::Primary);
                        None
                    }
                };
            }
            FocusTarget::Normal(NormalFocus::TaskStrip) => {
                self.unfocus_task_strip();
                return None;
            }
            FocusTarget::Normal(NormalFocus::Primary) => {}
        }

        if self.active_session().composer.active_trigger.is_some() {
            self.active_session_mut().composer.clear_trigger();
            return None;
        }

        if let SessionTarget::Subagent(name) = self.focused_target().clone() {
            if !self.active_session().composer.is_empty() {
                self.active_session_mut().composer.clear_all();
                return None;
            }
            let is_active = self
                .subagent_task(&name)
                .is_some_and(BackgroundTaskRecord::is_active);
            if is_active {
                return Some(AppAction::CancelTask(TaskId::Subagent(name)));
            }
            return self.confirm_or_arm_quit(QuitConfirmKey::CtrlC, prior_quit, now);
        }

        if self.is_busy() && !self.active_session().is_read_only() {
            self.interrupt_active_turn();
            return Some(AppAction::InterruptTurn);
        }

        if self.cancel_pending_submit() {
            return None;
        }

        if !self.active_session().composer.is_empty() {
            self.active_session_mut().composer.clear_all();
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlC, prior_quit, now)
    }

    fn confirm_or_arm_quit(
        &mut self,
        key: QuitConfirmKey,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> Option<AppAction> {
        if prior_quit.is_some_and(|pending| pending.key == key) {
            self.should_quit = true;
            return Some(AppAction::Quit);
        }
        self.arm_pending_quit(key, now);
        None
    }

    fn continues_pending_chord(&self, key: &KeyEvent) -> bool {
        let consumes_chords = matches!(
            self.focus_target(),
            FocusTarget::Normal(NormalFocus::Dock(_))
        ) || (self.focus_target()
            == FocusTarget::Normal(NormalFocus::Primary)
            && self.active_session().composer.active_trigger.is_none());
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

    fn handle_dock_key(
        &mut self,
        slot: DockSlot,
        key: KeyEvent,
        now: Instant,
    ) -> Option<AppAction> {
        let active_pane = self.dock.slot(slot).active;
        match self.resolve_chord_step(key, now) {
            ChordStep::Exact(CommandId::FocusPrevPane) => {
                self.cycle_focus(false);
                return None;
            }
            ChordStep::Exact(CommandId::FocusNextPane) => {
                self.cycle_focus(true);
                return None;
            }
            ChordStep::Exact(CommandId::ToggleAgentsPane) => {
                self.toggle_agents_pane();
                return None;
            }
            ChordStep::Exact(CommandId::ToggleDiffPane) => {
                return self.toggle_diff_pane();
            }
            ChordStep::Exact(CommandId::ToggleSideChat) => {
                return self.toggle_side_chat();
            }
            ChordStep::Exact(CommandId::ResizeDockShrink) => {
                _ = self.resize_active_dock(-DOCK_RESIZE_STEP);
                return None;
            }
            ChordStep::Exact(CommandId::ResizeDockGrow) => {
                _ = self.resize_active_dock(DOCK_RESIZE_STEP);
                return None;
            }
            ChordStep::Exact(CommandId::DetachTask) => {
                return self
                    .can_detach_running_task()
                    .then_some(AppAction::DetachRunningTask);
            }
            ChordStep::Prefix | ChordStep::Cancelled => return None,
            ChordStep::Exact(_) | ChordStep::ExactAndPrefix { .. } | ChordStep::None { .. } => {}
        }

        match active_pane {
            Some(PaneKind::SideChat) => self.handle_side_chat_key(key, now),
            Some(PaneKind::Diff) => self.handle_diff_pane_single_key(key),
            Some(PaneKind::Agents) => self.handle_agents_pane_single_key(slot, key),
            None => {
                self.set_normal_focus(NormalFocus::Primary);
                None
            }
        }
    }

    fn handle_fullscreen_key(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
        if !self.has_fullscreen_inline_prompt() {
            self.clear_fullscreen_notice();
        }
        match self.fullscreen {
            Some(FullscreenMode::Rewind(_)) => self.handle_rewind_key(key),
            Some(FullscreenMode::Resume(_)) => self.handle_resume_key(key, now),
            Some(FullscreenMode::PluginView(_)) => self.handle_plugin_view_key(key),
            Some(FullscreenMode::TaskPreview(_)) => self.handle_task_preview_key(key),
            Some(FullscreenMode::EntryViewer(_)) => self.handle_entry_viewer_key(key),
            None => None,
        }
    }

    const fn has_fullscreen_inline_prompt(&self) -> bool {
        match &self.fullscreen {
            Some(FullscreenMode::Resume(state)) => {
                state.confirm_delete.is_some() || state.renaming.is_some()
            }
            Some(
                FullscreenMode::Rewind(_)
                | FullscreenMode::TaskPreview(_)
                | FullscreenMode::PluginView(_)
                | FullscreenMode::EntryViewer(_),
            )
            | None => false,
        }
    }

    fn dispatch_chord_or_prefix(
        &mut self,
        key: KeyEvent,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> ChordDispatch {
        match self.resolve_chord_step(key, now) {
            ChordStep::Exact(command) => {
                let action = self.execute_command_id(command, prior_quit, now);
                self.refresh_trigger();
                ChordDispatch::Handled(action)
            }
            ChordStep::ExactAndPrefix {
                command: CommandId::DismissOverlay,
                chords,
            } => match self.handle_dismiss_overlay() {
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
            },
            ChordStep::ExactAndPrefix { command, chords } => {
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
            ChordStep::Prefix | ChordStep::Cancelled => ChordDispatch::Handled(None),
            ChordStep::None {
                had_pending: true,
                fallback,
            } => {
                let fallback_action = fallback.and_then(|command| {
                    let action = self.execute_command_id(command, None, now);
                    self.refresh_trigger();
                    action
                });
                if self.should_quit {
                    return ChordDispatch::Handled(fallback_action);
                }
                let next_action = self.handle_key_at(key, now);
                ChordDispatch::Handled(self.combine_actions(fallback_action, next_action))
            }
            ChordStep::None {
                had_pending: false, ..
            } => ChordDispatch::Unmatched,
        }
    }

    pub(in crate::app) fn resolve_chord_step(&mut self, key: KeyEvent, now: Instant) -> ChordStep {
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

    fn accept_ghost_suggestion(&mut self, now: Instant) {
        let triggers = self.tui_config.input.triggers;
        let session = self.active_session_mut();
        if session.composer.accept_ghost_suffix(triggers) {
            session.activity.record_typing(now);
            self.refresh_trigger();
        }
    }

    fn insert_plain_char(&mut self, key: KeyEvent, now: Instant) {
        if let Some(ch) = plain_char(key) {
            let session = self.active_session_mut();
            session.composer.input.insert_char(ch);
            session.composer.reset_history_browsing();
            session.activity.record_typing(now);
            self.refresh_trigger();
            self.active_session_mut().composer.recompute_local_ghost();
        }
    }

    pub(super) fn execute_command_id(
        &mut self,
        command: CommandId,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> Option<AppAction> {
        if self.is_focused_on_subagent() && is_root_only_key_command(command) {
            self.notify_root_only_action();
            return None;
        }
        match command {
            CommandId::Suspend => Some(AppAction::Suspend),
            CommandId::Interrupt => self.handle_interrupt_key(prior_quit, now),
            CommandId::DeleteOrEof => self.handle_delete_or_eof_key(prior_quit, now),
            CommandId::Quit => self.request_quit(),
            CommandId::DetachTask => self
                .can_detach_running_task()
                .then_some(AppAction::DetachRunningTask),
            CommandId::DismissOverlay => match self.handle_dismiss_overlay() {
                DismissOutcome::Consumed(action) => action,
                DismissOutcome::ContinueChord => None,
            },
            CommandId::ToggleExpand
            | CommandId::ToggleFocus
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
            CommandId::OpenPalette => self.dispatch_slash_command_by_name("palette"),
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
            CommandId::ToggleAgentsPane => {
                self.toggle_agents_pane();
                None
            }
            CommandId::FocusPrevPane => {
                self.cycle_focus(false);
                None
            }
            CommandId::FocusNextPane => {
                self.cycle_focus(true);
                None
            }
            CommandId::ResizeDockShrink => {
                _ = self.resize_active_dock(-DOCK_RESIZE_STEP);
                None
            }
            CommandId::ResizeDockGrow => {
                _ = self.resize_active_dock(DOCK_RESIZE_STEP);
                None
            }
            CommandId::ToggleMouseCapture => {
                Some(AppAction::SetMouseCapture(!self.mouse_capture()))
            }
            CommandId::SelectModel => {
                self.open_model_picker();
                None
            }
            CommandId::CycleEffort => self.cycle_reasoning_effort(),
            CommandId::CycleSessionMode => self.cycle_session_mode(),
            other => self.execute_input_command_at(other, now),
        }
    }

    pub(in crate::app) fn cycle_session_mode(&mut self) -> Option<AppAction> {
        if self.is_focused_on_subagent() {
            self.notify_root_only_action();
            return None;
        }
        if self.active_session().is_read_only() {
            self.push_notice(
                "read-only",
                NoticeSeverity::Warn,
                "Read-only observer mode: cannot change session mode.",
            );
            return None;
        }
        let meta = &self.active_session().meta;
        let next = meta
            .session_mode
            .next_for_classifier(meta.has_permission_classifier);
        Some(self.select_session_mode(next))
    }

    fn handle_delete_or_eof_key(
        &mut self,
        prior_quit: Option<PendingQuit>,
        now: Instant,
    ) -> Option<AppAction> {
        if !self.active_session().composer.input.is_empty() {
            let session = self.active_session_mut();
            session.composer.delete_at_cursor();
            session.composer.reset_history_browsing();
            session.activity.record_typing(now);
            return None;
        }

        if self.is_busy() {
            return None;
        }

        self.confirm_or_arm_quit(QuitConfirmKey::CtrlD, prior_quit, now)
    }

    fn handle_dismiss_overlay(&mut self) -> DismissOutcome {
        if self.is_focused_on_subagent() {
            if self.active_session().composer.is_empty() {
                _ = self.focus_session(SessionTarget::Root);
                return DismissOutcome::Consumed(None);
            }
            if parse_shell_prefix(
                self.active_session().composer.input.as_str(),
                self.tui_config.input.triggers,
            )
            .is_some_and(|prefix| prefix.body.is_empty())
            {
                self.active_session_mut().composer.clear_all();
                return DismissOutcome::Consumed(None);
            }
            let triggers = self.tui_config.input.triggers;
            if self.active_session_mut().composer.dismiss_ghost(triggers) {
                return DismissOutcome::Consumed(None);
            }
            _ = self.dismiss_active_hint();
            return DismissOutcome::Consumed(None);
        }
        if self.is_auth_logging_in() {
            return DismissOutcome::Consumed(Some(AppAction::CancelAuthLogin));
        }
        if self.is_manual_compacting() {
            self.interrupt_active_turn();
            return DismissOutcome::Consumed(Some(AppAction::InterruptTurn));
        }
        if self.cancel_pending_submit() || self.cancel_pending_compact() {
            return DismissOutcome::Consumed(None);
        }
        if !self.is_busy()
            && parse_shell_prefix(
                self.active_session().composer.input.as_str(),
                self.tui_config.input.triggers,
            )
            .is_some_and(|prefix| prefix.body.is_empty())
        {
            self.active_session_mut().composer.clear_all();
            return DismissOutcome::Consumed(None);
        }
        let triggers = self.tui_config.input.triggers;
        if self.active_session_mut().composer.dismiss_ghost(triggers) {
            return DismissOutcome::Consumed(None);
        }
        if self.is_busy()
            && !self.active_session().is_read_only()
            && self.active_session().composer.is_empty()
            && let PromoteSteeringOutcome::Promoted(action) = self.try_promote_pending_steering()
        {
            return DismissOutcome::Consumed(action);
        }
        _ = self.dismiss_active_hint();
        DismissOutcome::ContinueChord
    }

    pub(super) fn is_focused_on_subagent(&self) -> bool {
        matches!(self.focused_target(), SessionTarget::Subagent(_))
    }

    pub(super) fn notify_root_only_action(&mut self) {
        self.push_notice(
            "session.root_only",
            NoticeSeverity::Info,
            "Only available in the Root session. Press Esc to return to Root.",
        );
    }

    pub(in crate::app) fn execute_transcript_viewport_command(
        &mut self,
        command: CommandId,
    ) -> bool {
        match command {
            CommandId::ToggleExpand => {
                self.mark_hint_feature_used(HINT_ID_COLLAPSED_TOOLS);
                if let Some(FullscreenMode::Rewind(state)) = self.fullscreen.as_mut() {
                    state.expand.toggle_all();
                } else {
                    self.set_expanded(!self.expanded());
                }
            }
            CommandId::ToggleFocus => {
                if !matches!(self.fullscreen, Some(FullscreenMode::Rewind(_))) {
                    self.toggle_focus();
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
            self.active_session().transcript.scroll_by(lines, up);
        }
    }
}

const fn is_root_only_key_command(command: CommandId) -> bool {
    matches!(
        command,
        CommandId::DetachTask
            | CommandId::OpenRewind
            | CommandId::ToggleSideChat
            | CommandId::ToggleDiffPane
            | CommandId::SelectModel
            | CommandId::CycleEffort
            | CommandId::CycleSessionMode
    )
}
