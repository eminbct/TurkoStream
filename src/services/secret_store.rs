//! Addon addresses and the TorBox key on this computer: sealed to the Windows
//! user (DPAPI) and kept in `catalog.db`. The trait is in `turkostream-sources`,
//! which knows neither.

use turkostream_sources::secret::{SecretError, SecretStore};
use turkostream_sources::Secret;

use crate::bridge::catalog::plugin_settings::seal;
use crate::catalog::database::Database;

/// A key the user typed, sealed for `settings.json`. Empty input: empty, the
/// key is removed. `None`: no key by its form, or nothing here can encrypt it;
/// it is then not kept at all.
pub fn seal_key(input: &str) -> Option<Vec<u8>> {
    let key = input.trim();
    if key.is_empty() {
        return Some(Vec::new());
    }
    if key.len() > 512 || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    seal::seal(key.as_bytes()).filter(|b| !b.is_empty())
}

/// The key behind `seal_key`; empty when there is none or another Windows user
/// sealed it.
pub fn open_key(sealed: &[u8]) -> Secret {
    if sealed.is_empty() {
        return Secret::default();
    }
    seal::open(sealed).and_then(|b| String::from_utf8(b).ok()).map(Secret::new).unwrap_or_default()
}

pub struct SealedSecrets(pub Database);

impl SecretStore for SealedSecrets {
    fn get(&self, key: &str) -> Result<Option<Secret>, SecretError> {
        let Some(sealed) = self.0.source_secret(key).map_err(|_| SecretError::Storage)? else { return Ok(None) };
        // Another Windows user or computer, or a damaged file.
        let plain = seal::open(&sealed).and_then(|b| String::from_utf8(b).ok()).ok_or(SecretError::Unreadable)?;
        Ok(Some(Secret::new(plain)))
    }

    fn set(&self, key: &str, value: &Secret) -> Result<(), SecretError> {
        let sealed = seal::seal(value.expose().as_bytes()).ok_or(SecretError::Unsupported)?;
        self.0.set_source_secret(key, &sealed).map_err(|_| SecretError::Storage)
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.0.delete_source_secret(key).map_err(|_| SecretError::Storage)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    const KEY: &str = "7f3c9a51-55aa-4b1e-9d20-c0ffee123456";

    #[test]
    fn a_settings_key_is_sealed_and_comes_back() {
        let sealed = seal_key(&format!("  {KEY}\n")).unwrap();
        assert!(!sealed.windows(KEY.len()).any(|w| w == KEY.as_bytes()));
        let s = crate::services::settings::PlayerSettings { subsource_sealed: sealed.clone(), wyzie_sealed: sealed.clone(), ..Default::default() };
        assert!(!serde_json::to_string(&s).unwrap().contains(KEY));
        assert_eq!(open_key(&sealed).expose(), KEY);
        assert_eq!(seal_key("  "), Some(Vec::new()));
        assert!(seal_key("iki kelime").is_none() && seal_key("anahtarı").is_none() && seal_key(&"x".repeat(600)).is_none());
        assert!(open_key(&[]).is_empty() && open_key(KEY.as_bytes()).is_empty());
    }

    #[test]
    fn secrets_come_back_and_are_never_plain_on_disk() {
        let dir = std::env::temp_dir().join(format!("turkostream-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("catalog.db");
        {
            let store: &dyn SecretStore = &SealedSecrets(Database::new(path.clone()).unwrap());
            assert_eq!(store.get("torbox"), Ok(None));
            store.set("torbox", &Secret::new("eski")).unwrap();
            store.set("torbox", &Secret::new(KEY)).unwrap();
            store.set("addon:1", &Secret::new("https://h.io/ş/manifest.json")).unwrap();
            // Main file and write-ahead log, while both exist.
            let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
            assert!(files.len() > 1, "{files:?}");
            for f in files.iter().filter(|f| !f.to_string_lossy().ends_with("-shm")) {
                let bytes = std::fs::read(f).unwrap();
                assert!(!bytes.windows(KEY.len()).any(|w| w == KEY.as_bytes()), "{f:?}");
            }
        }
        let db = Database::new(path).unwrap();
        let store = SealedSecrets(db.clone());
        assert_eq!(store.get("torbox"), Ok(Some(Secret::new(KEY))));
        store.delete("torbox").unwrap();
        assert_eq!(store.get("torbox"), Ok(None));
        assert_eq!(store.get("addon:1").unwrap().unwrap().expose(), "https://h.io/ş/manifest.json");

        // A damaged value is an error, not an empty or a half-read key.
        let mut sealed = db.source_secret("addon:1").unwrap().unwrap();
        let middle = sealed.len() / 2;
        sealed[middle] ^= 0xff;
        for bad in [sealed, KEY.as_bytes().to_vec(), Vec::new()] {
            db.set_source_secret("torbox", &bad).unwrap();
            assert_eq!(store.get("torbox"), Err(SecretError::Unreadable));
        }
        drop((store, db));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
