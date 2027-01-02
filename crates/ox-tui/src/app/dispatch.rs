//! Keyboard, paste, trigger, slash-command, and prompt-history dispatch for [`super::App`].

mod commands;
mod input;
mod keys;
mod overlay;
mod paste;
mod submit;
mod triggers;

pub(crate) use self::commands::{MAX_PLUGIN_COMMAND_RECURSION_DEPTH, is_plugin_allowed_action};
pub(super) use self::input::apply_text_input_command;
pub(super) use self::keys::is_help_shortcut;
