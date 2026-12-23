//! Out-of-process MCP bridge plugin for `oxide-code`.

mod auth;
mod bridge;
mod config;
mod mcp;
mod protocol;
#[cfg(test)]
mod test_support;

pub use crate::bridge::{authenticate_server_cli, serve};
pub use crate::config::McpConfig;
