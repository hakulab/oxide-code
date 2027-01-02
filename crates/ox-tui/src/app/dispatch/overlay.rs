//! Overlay keyboard handling, inspector actions, and completion dispatch for [`App`].

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;
use ox_protocol::plugin::HostSelectResult;
use tokio::sync::oneshot;

use crate::app::{
    App, AppAction, BUSY_COMMAND_NOTICE_KEY, OverlayKind, PROFILE_SWITCH_BUSY_MESSAGE,
    PROFILE_SWITCH_NOTICE_KEY,
};
use crate::input::inspector::InspectorActionKind;
use crate::input::overlay::{HelpAction, Overlay, OverlayOutcome, PaletteTarget};
use crate::notices::NoticeSeverity;

impl App {
    pub(super) fn handle_overlay_key(&mut self, key: KeyEvent, now: Instant) -> Option<AppAction> {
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
        if let OverlayOutcome::InspectorAction(kind) = outcome {
            #[cfg(test)]
            {
                self.last_overlay_outcome = Some(OverlayOutcome::InspectorAction(kind.clone()));
            }
            return self.handle_inspector_action(kind);
        }
        self.complete_overlay(&outcome, now)
    }

    fn handle_inspector_action(&mut self, kind: InspectorActionKind) -> Option<AppAction> {
        if self.is_busy()
            && let Some(message) = kind.busy_message()
        {
            self.push_notice(BUSY_COMMAND_NOTICE_KEY, NoticeSeverity::Warn, message);
            return None;
        }

        match kind {
            InspectorActionKind::CopySelected => {
                let Overlay::Inspector(state) = self.overlay()? else {
                    return None;
                };
                state
                    .format_selected_copy_text()
                    .map(AppAction::CopyToClipboard)
            }

            InspectorActionKind::ReloadAllPlugins => Some(AppAction::ReloadPlugins),

            InspectorActionKind::ReloadPlugin(plugin) => Some(AppAction::ReloadPlugin(plugin)),

            InspectorActionKind::RestartPluginService { plugin, service } => {
                Some(AppAction::RestartPluginService { plugin, service })
            }

            InspectorActionKind::RerunDoctor => self.rerun_doctor_overlay(),
        }
    }

    pub(in crate::app) fn complete_overlay(
        &mut self,
        outcome: &OverlayOutcome,
        now: Instant,
    ) -> Option<AppAction> {
        self.last_click = None;
        let kind = self.overlay.take()?.kind;
        let action = self.complete_overlay_kind(kind, outcome, now);
        #[cfg(test)]
        {
            self.last_overlay_outcome = Some(outcome.clone());
        }
        let result = if action.is_some() {
            action
        } else if let OverlayOutcome::HelpSelected(help_action) = outcome {
            self.execute_help_action(help_action.clone())
        } else {
            None
        };
        if self.overlay.is_none() && self.permissions.active.is_none() {
            self.promote_next_permission_at(now);
        }
        result
    }

    fn complete_overlay_kind(
        &mut self,
        kind: OverlayKind,
        outcome: &OverlayOutcome,
        now: Instant,
    ) -> Option<AppAction> {
        match (kind, outcome) {
            (OverlayKind::Palette { targets }, OverlayOutcome::Selected { index, .. }) => targets
                .get(*index)
                .cloned()
                .and_then(|target| self.execute_palette_target(target, now)),
            (OverlayKind::HostSelect { item_ids, reply_tx }, outcome) => {
                Self::complete_host_select_overlay(&item_ids, reply_tx, outcome);
                None
            }
            (
                OverlayKind::ReverseSearch { raw_entries, .. },
                OverlayOutcome::Selected { index, .. },
            ) => {
                if let Some(raw) = raw_entries.get(*index) {
                    self.prefill_composer(raw.clone());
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
            (
                OverlayKind::ProfilePicker { profile_names },
                OverlayOutcome::Selected { index, .. },
            ) => self.complete_profile_picker_overlay(&profile_names, *index),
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
            (OverlayKind::QuitConfirm, OverlayOutcome::Confirmed(true)) => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            _ => None,
        }
    }

    fn complete_host_select_overlay(
        item_ids: &[String],
        reply_tx: oneshot::Sender<HostSelectResult>,
        outcome: &OverlayOutcome,
    ) {
        let result = match outcome {
            OverlayOutcome::Selected { index, .. } => match item_ids.get(*index) {
                Some(id) => HostSelectResult {
                    selected_id: Some(id.clone()),
                    custom_value: None,
                    cancelled: false,
                    unsupported: false,
                },
                None => HostSelectResult::cancelled(),
            },
            OverlayOutcome::CustomSubmitted(value) => HostSelectResult {
                selected_id: None,
                custom_value: Some(value.clone()),
                cancelled: false,
                unsupported: false,
            },
            _ => HostSelectResult::cancelled(),
        };
        _ = reply_tx.send(result);
    }

    fn complete_profile_picker_overlay(
        &mut self,
        profile_names: &[Option<String>],
        index: usize,
    ) -> Option<AppAction> {
        if self.is_busy() {
            self.queue_model_warning(PROFILE_SWITCH_NOTICE_KEY, PROFILE_SWITCH_BUSY_MESSAGE);
            None
        } else {
            profile_names
                .get(index)
                .cloned()
                .map(AppAction::SwitchProfile)
        }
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
            PaletteTarget::SlashCommand(name) => self.dispatch_slash_command_by_name(&name),

            PaletteTarget::Prefill(text) => {
                self.prefill_composer(text);
                None
            }

            PaletteTarget::KeyAction(action) => self.execute_command_id(action, None, now),
        }
    }

    fn execute_help_action(&mut self, action: HelpAction) -> Option<AppAction> {
        match action {
            HelpAction::Prefill(text) => {
                self.prefill_composer(text);
                None
            }
            HelpAction::RunCommand(name) => self.dispatch_slash_command_by_name(&name),
        }
    }

    fn prefill_composer(&mut self, text: String) {
        self.set_input(text);
        self.focus_composer();
    }

    pub(super) fn dispatch_slash_command_by_name(&mut self, name: &str) -> Option<AppAction> {
        let ctx = self.command_context();
        self.commands
            .dispatch_by_name(name, "", &ctx)
            .and_then(|effect| self.apply_command_effect(effect))
    }
}
