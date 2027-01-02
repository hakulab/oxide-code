//! Wire-neutral protocol DTOs and helpers for `ox-core`, `ox-tui`, and plugins.

pub mod budget;
pub mod display;
pub mod llm_json;
pub mod plugin;
pub mod prompt;
pub mod sandbox;
mod serde_util;
pub mod session;
pub mod text_edit;
pub mod tui;

#[cfg(test)]
mod schema_tests;
