//! Shared OAuth 2.0 / PKCE primitives, endpoint URL validation, loopback callback listener,
//! token refresh helpers, and file-locked JSON token store for `oxide-code` plugins.

pub mod callback;
pub mod endpoint;
pub mod pkce;
pub mod store;
pub mod token;

pub use callback::{CallbackError, LoopbackCallbackListener};
pub use endpoint::{is_loopback_host, is_loopback_url, validate_endpoint_url};
pub use pkce::{PkcePair, RandomError};
pub use store::{LockedJsonMapGuard, LockedJsonMapStore, StoreError};
