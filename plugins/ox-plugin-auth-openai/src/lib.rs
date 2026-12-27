//! Out-of-process OpenAI `ChatGPT` / Codex OAuth provider authentication plugin for `oxide-code`.

mod config;
mod device;
mod jwt;
mod oauth;
mod provider;
mod server;
mod store;

#[cfg(test)]
pub(crate) mod test_support;

pub use self::server::serve;
