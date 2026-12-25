//! Standalone statusline plugin crate for `oxide-code`.
//!
//! Renders configurable ANSI statuslines with layered color resolution, WCAG contrast
//! foreground selection, width truncation / drop priority, TTL-cached command segments, and
//! private stdio or shared Unix-socket JSON-RPC 2.0 daemon modes.

mod color;
mod commands;
mod config;
mod dir;
pub mod git;
pub mod protocol;
pub mod render;
pub mod server;
mod single_flight;
#[cfg(test)]
pub(crate) mod test_support;
