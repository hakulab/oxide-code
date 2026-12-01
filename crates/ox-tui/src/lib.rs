//! Terminal user interface for `oxide-code`.

mod app;
mod runner;
mod ui;

pub use app::{App, AppAction, AppStatus, ToolCallStatus, TranscriptEntry};
pub use runner::run_tui;
pub use ui::render;

/// Returns the crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
