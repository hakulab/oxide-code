//! Wire-neutral core types, configuration, and streaming LLM clients for `oxide-code`.

use std::sync::{Mutex, MutexGuard, PoisonError};

pub mod agent;
pub mod attachments;
pub mod budget;
pub mod catalog;
pub mod client;
pub mod compaction;
pub mod config;
pub mod frontmatter;
pub mod fs;
pub mod hooks;
pub mod memory;
pub mod message;
pub mod plugin;
pub mod process;
pub mod prompt;
pub mod session;
pub mod skills;
pub(crate) mod sqlite;
pub mod state;
pub mod subagent;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tools;
pub mod trust;
pub mod xdg;

/// Acquires `mutex`, recovering the inner value if a previous holder panicked.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
