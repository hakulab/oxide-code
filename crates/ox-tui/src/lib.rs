//! Terminal user interface for `oxide-code` (clean-slate `0.2` placeholder).

/// Returns the crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
