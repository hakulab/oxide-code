//! Wire-neutral protocol DTOs shared between `ox-core`, `ox-tui`, and out-of-process plugins.

pub mod display;
pub mod plugin;
#[cfg(test)]
mod schema_tests;
pub mod tui;
