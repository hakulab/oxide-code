//! Wire-neutral protocol DTOs and shared helpers for `ox-core`, `ox-tui`, and out-of-process
//! plugins.

pub mod budget;
pub mod display;
pub mod plugin;
pub mod sandbox;
pub mod tui;

#[cfg(test)]
mod schema_tests;
