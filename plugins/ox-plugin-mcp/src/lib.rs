//! Out-of-process MCP bridge plugin for `oxide-code`.

pub mod bridge;
pub mod config;
pub mod mcp;
pub mod protocol;
#[cfg(test)]
pub(crate) mod test_support;
