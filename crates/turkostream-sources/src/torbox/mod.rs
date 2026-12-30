//! TorBox, written from its public API description.
//!
//! Nothing here starts a download: a torrent TorBox does not already hold ends
//! in [`TorBoxError::NotCached`].

pub mod client;
pub mod resolve;
pub mod select;
pub mod types;

pub use client::TorBox;
pub use resolve::{Playable, Resolver, Source};
pub use select::{choose, episode_of, videos, Want};
pub use types::{Account, Cached, File, Item, Kind, Plan, TorBoxError};
