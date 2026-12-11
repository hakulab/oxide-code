//! Out-of-process MCP bridge plugin for `oxide-code`.

mod bridge;
mod config;
mod mcp;
mod protocol;
#[cfg(test)]
mod test_support;

pub use crate::bridge::serve;
pub use crate::config::McpConfig;
