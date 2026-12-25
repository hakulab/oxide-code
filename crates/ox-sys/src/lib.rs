//! Unix OS primitives for `oxide-code`: filesystem helpers, process-group lifecycle management,
//! OS subprocess sandboxing, synchronization helpers, and XDG Base Directory resolution.

pub mod fs;
pub mod process;
pub mod sandbox;
pub mod sync;
pub mod xdg;
