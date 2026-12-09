//! Standalone statusline plugin crate for `oxide-code`.
//!
//! Renders configurable ANSI statuslines (see [`config::StatusLineStyle`]) with 3-layer color
//! resolution, WCAG contrast foreground selection, width truncation / drop priority, TTL-cached
//! command segments, and private stdio or shared Unix-socket JSON-RPC 2.0 daemon modes.

pub mod color;
pub mod commands;
pub mod config;
pub mod protocol;
pub mod render;
pub mod server;
