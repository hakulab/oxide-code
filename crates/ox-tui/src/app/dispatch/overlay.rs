//! Overlay keyboard handling, inspector actions, and completion dispatch for [`App`].

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::hooks::PermissionDecision;
use ox_core::permissions::PermissionDecisionScope;

use crate::app::{App, AppAction, BUSY_COMMAND_NOTICE_KEY, OverlayKind};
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
        } else if let OverlayOutcome::PaletteSelected(target) = outcome {
            self.execute_palette_target(target.clone(), now)
        } else if let OverlayOutcome::HelpSelected(help_action) = outcome {
            self.execute_help_action(help_action.clone())
        } else {
            None
        };
        if self.overlay.is_none() && self.active_permission.is_none() {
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
            (OverlayKind::QuitConfirm, OverlayOutcome::Selected { index: 0, .. }) => {
                self.should_quit = true;
                Some(AppAction::Quit)
            }
            _ => None,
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
            PaletteTarget::SlashCommand(name) => {
                let ctx = self.command_context();
                self.commands
                    .dispatch_by_name(&name, "", &ctx)
                    .and_then(|effect| self.apply_command_effect(effect))
            }

            PaletteTarget::KeyAction(action) => self.execute_command_id(action, now),
        }
    }

    fn execute_help_action(&mut self, action: HelpAction) -> Option<AppAction> {
        match action {
            HelpAction::Prefill(text) => {
                self.set_input(text);
                None
            }
            HelpAction::RunCommand(name) => {
                let ctx = self.command_context();
                self.commands
                    .dispatch_by_name(&name, "", &ctx)
                    .and_then(|effect| self.apply_command_effect(effect))
            }
        }
    }
}
