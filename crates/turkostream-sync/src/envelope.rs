//! The encrypted form of a snapshot: all that ever leaves the device.

use std::io::{Read, Write};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::snapshot::FORMAT;
use crate::{SyncError, SyncSnapshot, VaultKeys};

const VERSION: u32 = 1;
/// Largest envelope the server takes.
pub const MAX_ENVELOPE: usize = 2 * 1024 * 1024;
/// Largest snapshot unpacked; a small envelope must not fill the memory.
const MAX_PLAIN: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEnvelope {
    pub version: u32,
    pub rev: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// The vault and revision a ciphertext belongs to. Moving it to another vault or
/// presenting an old one as new makes it unreadable.
fn bound_to(keys: &VaultKeys, rev: u64) -> Vec<u8> {
    [keys.vault_id.as_bytes(), &rev.to_be_bytes()].concat()
}

impl SyncEnvelope {
    /// # Errors
    /// The result is over [`MAX_ENVELOPE`], or the system has no randomness.
    pub fn seal(keys: &VaultKeys, rev: u64, snapshot: &SyncSnapshot) -> Result<Self, SyncError> {
        let json = Zeroizing::new(serde_json::to_vec(snapshot).map_err(|_| SyncError::Crypto)?);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&json).map_err(|_| SyncError::Crypto)?;
        let packed = Zeroizing::new(gz.finish().map_err(|_| SyncError::Crypto)?);
        let mut nonce = [0; 24];
        getrandom::fill(&mut nonce).map_err(|_| SyncError::Crypto)?;
        let sealed = XChaCha20Poly1305::new(&keys.enc_key.into())
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: &packed, aad: &bound_to(keys, rev) })
            .map_err(|_| SyncError::Crypto)?;
        let me = Self { version: VERSION, rev, nonce_b64: STANDARD.encode(nonce), ciphertext_b64: STANDARD.encode(sealed) };
        if me.ciphertext_b64.len() + 256 > MAX_ENVELOPE {
            return Err(SyncError::TooLarge);
        }
        Ok(me)
    }

    /// # Errors
    /// It was not sealed with these keys for this revision, or by a newer build.
    pub fn open(&self, keys: &VaultKeys) -> Result<SyncSnapshot, SyncError> {
        if self.version > VERSION {
            return Err(SyncError::Newer);
        }
        let nonce = STANDARD.decode(&self.nonce_b64).ok().filter(|n| n.len() == 24).ok_or(SyncError::Unreadable)?;
        let sealed = STANDARD.decode(&self.ciphertext_b64).map_err(|_| SyncError::Unreadable)?;
        let packed = XChaCha20Poly1305::new(&keys.enc_key.into())
            .decrypt(XNonce::from_slice(&nonce), Payload { msg: &sealed, aad: &bound_to(keys, self.rev) })
            .map(Zeroizing::new)
            .map_err(|_| SyncError::Unreadable)?;
        let mut json = Zeroizing::new(Vec::new());
        GzDecoder::new(packed.as_slice()).take(MAX_PLAIN).read_to_end(&mut json).map_err(|_| SyncError::Unreadable)?;
        // The format comes first: a newer one need not parse as this one.
        #[derive(Deserialize)]
        struct Head {
            #[serde(default)]
            format: u32,
        }
        let head: Head = serde_json::from_slice(&json).map_err(|_| SyncError::Unreadable)?;
        if head.format > FORMAT {
            return Err(SyncError::Newer);
        }
        serde_json::from_slice(&json).map_err(|_| SyncError::Unreadable)
    }
}

#[cfg(test)]
mod tests {
    use super::{SyncEnvelope, STANDARD};
    use crate::{Hidden, Lww, PairingCode, SyncError, SyncSnapshot, WatchEntry};
    use base64::Engine;

    fn snapshot() -> SyncSnapshot {
        let w = WatchEntry { title: "Kış Uykusu".into(), provider_id: "Gizli Eklenti".into(), ..WatchEntry::default() };
        SyncSnapshot {
            format: 1,
            watch_history: [("default\u{1f}https://film.example/kis\u{1f}0\u{1f}0".to_owned(), Lww { at: 5, v: Some(w) })].into(),
            secrets: [("torbox".to_owned(), Lww { at: 6, v: Some(Hidden("tb-key-7f3c9a51".into())) })].into(),
            ..SyncSnapshot::default()
        }
    }

    #[test]
    fn nothing_readable_leaves_the_device() {
        let code = PairingCode::generate().unwrap();
        let keys = code.keys().unwrap();
        let e = SyncEnvelope::seal(&keys, 3, &snapshot()).unwrap();
        let wire = serde_json::to_string(&e).unwrap();
        let raw = STANDARD.decode(&e.ciphertext_b64).unwrap();
        let text = String::from_utf8_lossy(&raw);
        for s in ["Kış", "Uykusu", "Gizli Eklenti", "film.example", "tb-key", "torbox", "watch_history", "default", &code.text(), &keys.vault_id, &keys.auth_token] {
            assert!(!wire.contains(s) && !text.contains(s), "{s}");
        }
        assert_ne!(e, SyncEnvelope::seal(&keys, 3, &snapshot()).unwrap(), "a new nonce each time");
        assert_eq!(e.open(&keys).unwrap(), snapshot());
    }

    #[test]
    fn a_swapped_replayed_or_changed_envelope_is_refused() {
        let keys = PairingCode::generate().unwrap().keys().unwrap();
        let e = SyncEnvelope::seal(&keys, 3, &snapshot()).unwrap();
        let bad = Err(SyncError::Unreadable);
        assert_eq!(SyncEnvelope { rev: 4, ..e.clone() }.open(&keys), bad, "an old one shown as new");
        assert_eq!(e.open(&PairingCode::generate().unwrap().keys().unwrap()), bad, "another vault");
        let mut raw = STANDARD.decode(&e.ciphertext_b64).unwrap();
        raw[10] ^= 1;
        assert_eq!(SyncEnvelope { ciphertext_b64: STANDARD.encode(raw), ..e.clone() }.open(&keys), bad);
        for nonce in ["", "AAAA", "%%"] {
            assert_eq!(SyncEnvelope { nonce_b64: nonce.into(), ..e.clone() }.open(&keys), bad);
        }
        assert_eq!(SyncEnvelope { version: 2, ..e }.open(&keys), Err(SyncError::Newer));
        let newer = SyncSnapshot { format: 2, ..SyncSnapshot::default() };
        assert_eq!(SyncEnvelope::seal(&keys, 1, &newer).unwrap().open(&keys), Err(SyncError::Newer));
    }

    #[test]
    fn a_year_of_watching_fits() {
        let mut s = SyncSnapshot { format: 1, ..SyncSnapshot::default() };
        for i in 0..5000_i64 {
            let w = WatchEntry {
                title: format!("Dizi {}", i / 40),
                provider_id: "Sağlayıcı".into(),
                poster_url: Some(format!("https://image.example/t/p/w500/{:x}.jpg", i.wrapping_mul(0x1E37_79B9_7F4A_7C15) >> 7)),
                episode_name: Some(format!("Bölüm {i}")),
                position_ms: i * 7919,
                duration_ms: 2_700_000 + i * 31,
                last_watched_at: 1_798_000_000 + i * 3571,
                is_completed: i % 3 == 0,
            };
            s.watch_history.insert(format!("default\u{1f}https://site.example/dizi/{}\u{1f}{}\u{1f}{}", i / 40, i / 10, i % 10), Lww { at: w.last_watched_at * 1000, v: Some(w) });
        }
        let keys = PairingCode::generate().unwrap().keys().unwrap();
        let size = serde_json::to_vec(&SyncEnvelope::seal(&keys, 1, &s).unwrap()).unwrap().len();
        assert!(size < 700_000, "{size} bytes for 5000 episodes");
    }
}
