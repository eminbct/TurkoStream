//! The Stremio addon protocol, written from its public documentation.

pub mod address;
pub mod client;
pub mod manifest;
pub mod meta;
pub mod stream;

pub(crate) use address::is_local;
pub use address::AddonUrl;
pub use client::{AddonClient, Limits, Opened, SubtitleQuery};
pub use manifest::{Catalog, Extra, Manifest, Resource};
pub use meta::{Meta, MetaPreview, Subtitle, Video};
pub(crate) use stream::info_hash;
pub use stream::{Cache, Hints, Notice, Origin, Stream, Streams};
