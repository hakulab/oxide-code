//! Composer prompt, shell, slash-command, and steer-interrupt submission for [`App`].

use ox_core::agent::{SteeringMessage, SteeringMode, SteeringSender};
use ox_core::message::{ContentBlock, MessageDisplay};

use crate::app::{App, AppAction};
use crate::hints::HINT_ID_SHELL_PREFIX;
use crate::input::command::CommandEffect;
use crate::input::trigger::TriggerRouter;

impl App {
    pub(super) fn handle_submit(&mut self) -> Option<AppAction> {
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

    pub(super) fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if !self.is_busy() || self.is_manual_compacting() {
            return None;
        }
        if self.composer.input.as_str().trim().is_empty() {
            if self
                .activity
                .active_steering()
                .is_some_and(SteeringSender::promote_user_interrupt)
            {
                self.activity.clear_typing();
            }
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
