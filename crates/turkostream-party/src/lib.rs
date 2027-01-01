//! Watching the same title together, each member with a player of their own.
//!
//! One member hosts the lobby and the others connect to that member directly
//! (QUIC, end-to-end encrypted) or through a relay that sees no content. Only
//! what plays and where it stands is sent, never the picture. The lobby lives
//! on when the title changes.
//!
//! What may be shared is decided by [`SharedPublicSource`], on both ends:
//! nothing that belongs to an account gets through.
//!
//! Nothing here knows the interface, the player or the operating system.

mod code;
mod net;
mod proto;
mod room;
mod seat;
mod source;
mod sync;

pub use code::{CodeError, LobbyCode};
pub use net::{check_relay, host, join, Config, Party, PartyError};
pub use proto::{clean_name, LoadMedia, Member, PeerId, ReadyStatus, SyncState, MAX_CHAT};
pub use room::{Room, GATE_MS, MAX_MEMBERS};
pub use seat::{Command, Event, Reference, View, Why};
pub use source::{Offer, Refused, SharedPublicSource};
pub use sync::{correction, Correction, Follower};
