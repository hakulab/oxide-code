//! Keyboard, paste, trigger, slash-command, and prompt-history dispatch for [`super::App`].

mod commands;
mod input;
mod keys;
mod overlay;
mod paste;
mod submit;
mod triggers;

pub(super) use self::input::apply_text_input_command;
pub(super) use self::keys::ChordStep;
