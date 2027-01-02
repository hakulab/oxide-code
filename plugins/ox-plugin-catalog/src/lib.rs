//! Out-of-process dynamic model catalog sync and discovery plugin for `oxide-code`.
//!
//! Fetches model metadata from `models.dev` and optional configured provider `/v1/models`
//! endpoints, normalizes entries into `ox`'s TOML catalog schema, and writes them atomically to
//! `$XDG_CACHE_HOME/ox/catalog/models.toml` with `ETag` and TTL caching. Exposes `/models` for
//! browsing, inspecting, and syncing the catalog and refreshes stale caches in the background on
//! `SessionStart`.

mod cache;
mod commands;
mod config;
mod discovery;
mod models_dev;
mod normalize;
mod server;

pub use self::server::serve;
