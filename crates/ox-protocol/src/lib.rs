//! Wire-neutral protocol DTOs and shared helpers for `ox-core`, `ox-tui`, and out-of-process
//! plugins.

pub mod budget;
pub mod display;
pub mod llm_json;
pub mod plugin;
pub mod sandbox;
mod serde_util;
pub mod session;
pub mod tui;

#[cfg(test)]
mod schema_tests;
