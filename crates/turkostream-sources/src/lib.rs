//! Online sources for TurkoStream: the Stremio addon protocol and TorBox.
//!
//! Addon addresses and stream links carry the user's keys. They live in
//! [`Secret`] or [`stremio::AddonUrl`], whose `Debug` shows nothing private,
//! and no error in this crate holds a URL.

pub mod error;
mod http;
pub mod identity;
mod json;
pub mod media_id;
pub mod redact;
pub mod secret;
mod signed;
pub mod stremio;
pub mod torbox;

pub use error::SourceError;
pub use identity::MediaIdentity;
pub use redact::redact;
pub use secret::{Secret, SecretStore};
pub use signed::is_sensitive_url;
