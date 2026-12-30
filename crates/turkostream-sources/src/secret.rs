//! Private values and where they are kept.

use std::fmt;

/// A key, token or private link. `Debug` hides it, and there is no `Display`
/// or `Serialize`, so it cannot reach a log or a settings file by accident.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The plain value, for the one call that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() { "Secret(boş)" } else { "Secret(gizli)" })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("gizli bilgi bu sistemde şifrelenemiyor")]
    Unsupported,
    #[error("gizli bilgi okunamadı, yeniden girilmesi gerekiyor")]
    Unreadable,
    #[error("gizli bilgi deposuna erişilemedi")]
    Storage,
}

/// Encrypted storage supplied by the platform (DPAPI on Windows, Keychain on
/// iOS). There is no plain-text fallback: an implementation that cannot
/// encrypt returns [`SecretError::Unsupported`].
pub trait SecretStore: Send + Sync {
    /// # Errors
    /// The store cannot be reached, or the value cannot be decrypted.
    fn get(&self, key: &str) -> Result<Option<Secret>, SecretError>;
    /// # Errors
    /// The store cannot be reached, or the value cannot be encrypted.
    fn set(&self, key: &str, value: &Secret) -> Result<(), SecretError>;
    /// # Errors
    /// The store cannot be reached.
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_value() {
        let s = Secret::new("tb-key-123");
        assert_eq!(format!("{s:?} {:?}", Some(&s)), "Secret(gizli) Some(Secret(gizli))");
        assert_eq!(s.expose(), "tb-key-123");
        assert_eq!(format!("{:?}", Secret::default()), "Secret(boş)");
    }
}
