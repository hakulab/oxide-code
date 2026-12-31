//! Composer prompt, shell, slash-command, and steer-interrupt submission for [`App`].

use ox_core::agent::{SteeringMessage, SteeringMode, SteeringSender};
use ox_core::message::{ContentBlock, MessageDisplay};

use crate::app::{App, AppAction, BUSY_COMMAND_NOTICE_KEY, SessionTarget};
use crate::hints::HINT_ID_SHELL_PREFIX;
use crate::input::command::{CommandEffect, LocalEffect};
use crate::input::trigger::{TriggerRouter, parse_shell_prefix};
use crate::notices::NoticeSeverity;
use crate::style::config::TuiTriggerConfig;

const READ_ONLY_SESSION_NOTICE_KEY: &str = "session.read_only";
const SUBAGENT_ATTACHMENT_NOTICE_KEY: &str = "subagent.attachments";

pub(super) enum PromoteSteeringOutcome {
    NotQueued,
    Promoted(Option<AppAction>),
}

impl App {
    pub(super) fn handle_submit(&mut self) -> Option<AppAction> {
        self.active_session_mut().composer.clear_trigger();
        if self
            .active_session()
            .composer
            .input
            .as_str()
            .trim()
            .is_empty()
        {
            return None;
        }

        let triggers = self.tui_config.input.triggers;
        if let Some(parsed) =
            parse_shell_prefix(self.active_session().composer.input.as_str(), triggers)
        {
            if parsed.body.trim().is_empty() {
                return None;
            }
            if parsed.inject && self.is_focused_on_subagent() {
                let non_inject_hint = non_inject_shell_hint(triggers);
                self.push_notice(
                    "session.root_only",
                    NoticeSeverity::Info,
                    format!(
                        "Injected shell commands are only available in Root (use {non_inject_hint} for local shell or Esc to return)."
                    ),
                );
                return None;
            }
            if parsed.inject && self.active_session().is_read_only() {
                self.push_notice(
                    READ_ONLY_SESSION_NOTICE_KEY,
                    NoticeSeverity::Info,
                    "Session is read-only.",
                );
                return None;
            }
            if parsed.inject && self.is_busy() {
                let non_inject_hint = non_inject_shell_hint(triggers);
                self.push_notice(
                    BUSY_COMMAND_NOTICE_KEY,
                    NoticeSeverity::Warn,
                    format!(
                        "Cannot inject shell output while the agent is busy (use {non_inject_hint} to run without injecting)."
                    ),
                );
                return None;
            }
            return Some(self.take_shell_submission(parsed.body_offset, parsed.inject));
        }

        let trimmed_start = self.active_session().composer.input.as_str().trim_start();
        if trimmed_start.starts_with(triggers.command) {
            return self.handle_command_submit();
        }

        if let SessionTarget::Subagent(name) = self.focused_target().clone() {
            return self.handle_subagent_submit(name);
        }

        if self.active_session().is_read_only() {
            self.push_notice(
                READ_ONLY_SESSION_NOTICE_KEY,
                NoticeSeverity::Info,
                "Session is read-only.",
            );
            return None;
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

    fn take_shell_submission(&mut self, body_offset: usize, inject: bool) -> AppAction {
        self.active_session_mut().activity.clear_typing();
        self.mark_hint_feature_used(HINT_ID_SHELL_PREFIX);
        let text = self.active_session_mut().composer.take_input();
        self.record_prompt_history(&text, text.starts_with(' '));
        let command = text[body_offset..].trim().to_owned();
        AppAction::RunShell { command, inject }
    }

    fn handle_command_submit(&mut self) -> Option<AppAction> {
        self.active_session_mut().activity.clear_typing();
        let text = self.active_session_mut().composer.take_input();
        let effect = self.dispatch_command(&text);
        if !matches!(effect, Some(CommandEffect::Local(LocalEffect::History(_)))) {
            self.record_prompt_history(&text, text.starts_with(' '));
        }
        effect.and_then(|effect| self.apply_command_effect(effect))
    }

    pub(super) fn handle_steer_interrupt(&mut self) -> Option<AppAction> {
        if let SessionTarget::Subagent(name) = self.focused_target().clone() {
            if self.active_session().is_read_only() {
                return self.handle_subagent_submit(name);
            }
            if self
                .active_session()
                .composer
                .input
                .as_str()
                .trim()
                .is_empty()
            {
                return None;
            }
            return self.handle_subagent_submit(name);
        }
        if !self.is_busy() || self.is_manual_compacting() {
            return None;
        }

        if self.active_session().is_read_only() {
            self.push_notice(
                READ_ONLY_SESSION_NOTICE_KEY,
                NoticeSeverity::Info,
                "Session is read-only.",
            );
            return None;
        }
        if self
            .active_session()
            .composer
            .input
            .as_str()
            .trim()
            .is_empty()
        {
            return match self.try_promote_pending_steering() {
                PromoteSteeringOutcome::Promoted(action) => action,
                PromoteSteeringOutcome::NotQueued => None,
            };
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

    pub(super) fn try_promote_pending_steering(&mut self) -> PromoteSteeringOutcome {
        let session = self.active_session_mut();
        if session
            .activity
            .active_steering()
            .is_some_and(SteeringSender::promote_user_interrupt)
        {
            session.activity.clear_typing();
            return PromoteSteeringOutcome::Promoted(None);
        }
        if session.activity.has_daemon_pending_steering() {
            session.activity.clear_typing();
            return PromoteSteeringOutcome::Promoted(Some(AppAction::PromotePendingSteering));
        }
        PromoteSteeringOutcome::NotQueued
    }

    fn handle_subagent_submit(&mut self, name: String) -> Option<AppAction> {
        if self.active_session().is_read_only() {
            self.push_notice(
                READ_ONLY_SESSION_NOTICE_KEY,
                NoticeSeverity::Info,
                "Subagent is read-only. Press Esc to return to Root.",
            );
            return None;
        }
        if self.active_session().composer.has_non_text_attachments() {
            self.push_notice(
                SUBAGENT_ATTACHMENT_NOTICE_KEY,
                NoticeSeverity::Warn,
                "Attachments are not supported when messaging a subagent.",
            );
            return None;
        }
        let submission = self.take_composer_submission();
        let body = submission
            .content
            .into_iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let body = body.trim().to_owned();
        if body.is_empty() {
            return None;
        }
        Some(AppAction::SendSubagentMessage { to: name, body })
    }

    fn take_composer_submission(&mut self) -> ComposerSubmission {
        let mut resolved = {
            let session = self.active_session_mut();
            session.activity.clear_typing();
            session.composer.take_submission()
        };
        self.record_prompt_history(&resolved.history_text, resolved.has_leading_space);
        let (loaded_skills, display_content) = match self.env.skills.as_deref() {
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

fn non_inject_shell_hint(triggers: TuiTriggerConfig) -> String {
    let prefix = triggers.shell;
    if triggers.shell_inject_default {
        format!("{prefix}{prefix}cmd")
    } else {
        format!("{prefix}cmd")
    }
}
