//! Sync between a user's own devices without an account.
//!
//! One random pairing code opens a vault. The code never leaves the devices:
//! the server is given an address and a token derived from it, and stores bytes
//! it cannot read. Every record carries the time it was last changed, so two
//! devices that were offline are brought together record by record.
//!
//! Nothing here knows the interface, the database or the operating system.

mod client;
mod code;
mod envelope;
mod link;
mod snapshot;

pub use client::{check_endpoint, sync, Client, Synced};
pub use code::{CodeError, PairingCode, VaultKeys};
pub use envelope::{SyncEnvelope, MAX_ENVELOPE};
pub use link::{link, read_link};
pub use snapshot::{
    order_with_missing, split_watched, watched_key, AddonRecord, Hidden, Kind, Local, Lww, ProfileRecord, State, SyncSnapshot, Times, WatchEntry, WatchlistEntry,
    SEP, TOMBSTONE_DAYS,
};

/// Texts are shown to the user as they are. None names the vault, the token,
/// the code or the server's address.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SyncError {
    #[error("Sunucu adresi geçersiz. https:// ile başlamalı, http yalnızca bu bilgisayar için kullanılabilir.")]
    BadEndpoint,
    #[error("Sunucuya ulaşılamadı. Bağlantıyı ve sunucu adresini denetleyin.")]
    Unreachable,
    #[error("Sunucu bu kodu kabul etmedi.")]
    Refused,
    #[error("Sunucu beklenmeyen bir yanıt verdi (HTTP {0}).")]
    Status(u16),
    #[error("Bu kodla henüz eşitleme yapılmamış. Önce kodu oluşturan cihazda eşitleyin, sunucu adresinin aynı olduğunu denetleyin.")]
    NoVault,
    #[error("Kasadaki veri bu kodla açılamadı ya da bozulmuş.")]
    Unreadable,
    #[error("Kasadaki veri daha yeni bir TurkoStream sürümüyle yazılmış. Uygulamayı güncelleyin.")]
    Newer,
    #[error("Eşitlenecek veri 2 MB sınırını aşıyor.")]
    TooLarge,
    #[error("Diğer cihazlar sürekli yazıyor, daha sonra yeniden denenecek.")]
    Busy,
    #[error("Bu bilgisayarda şifreleme kullanılamadı.")]
    Crypto,
}
