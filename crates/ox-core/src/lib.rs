//! Wire-neutral core types, configuration, and streaming LLM clients for `oxide-code`.

pub mod agent;
pub mod attachments;
pub mod catalog;
pub mod client;
pub mod compaction;
pub mod config;
pub mod frontmatter;
pub(crate) mod fs;
pub mod hooks;
pub mod memory;
pub mod message;
pub mod plugin;
pub mod prompt;
pub mod session;
pub mod skills;
pub mod state;
pub mod subagent;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tools;
pub mod trust;
pub mod xdg;
