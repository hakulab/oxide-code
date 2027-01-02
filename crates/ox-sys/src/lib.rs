//! Unix OS primitives for `oxide-code`: environment helpers, filesystem helpers, process-group
//! lifecycle management, OS subprocess sandboxing, Unix domain socket helpers, synchronization
//! helpers, and XDG Base Directory resolution.

pub mod env;
pub mod fs;
pub mod process;
pub mod sandbox;
pub mod socket;
pub mod sync;
pub mod xdg;
