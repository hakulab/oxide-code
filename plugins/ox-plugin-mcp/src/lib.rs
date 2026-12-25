//! Out-of-process MCP bridge plugin for `oxide-code`.

mod auth;
mod bridge;
mod config;
mod mcp;
mod protocol;
#[cfg(test)]
pub(crate) mod test_support;

pub use self::bridge::{authenticate_server_cli, serve};
pub use self::config::McpConfig;
