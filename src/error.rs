use thiserror::Error;

/// Log a discarded `Result`'s error (with a short context tag) instead of
/// swallowing it silently. Many mpv/IO calls are fire-and-forget — we don't act
/// on the failure, but a dropped error should still be diagnosable in the logs
/// rather than vanishing. Replaces the bare `let _ = …;` at those call sites.
pub trait LogErr {
    /// Log at `warn` level if this is an `Err`; do nothing on `Ok`.
    fn log_err(self, context: &str);
}

impl<T, E: std::fmt::Display> LogErr for Result<T, E> {
    fn log_err(self, context: &str) {
        if let Err(e) = self {
            // Errors can quote what failed (a url, a header): hosts only.
            tracing::warn!(error = %crate::bridge::health::redact(&e.to_string()), "{context}");
        }
    }
}

/// An mpv command as it may appear in an error or a log: urls cut to their
/// host, and the value of a header/cookie/referrer option never shown (its
/// name is kept, `Cookie: <gizli>`).
pub fn redact_command(args: &[&str]) -> String {
    let secret = args.iter().take(2).any(|a| {
        let a = a.to_ascii_lowercase();
        a.contains("header") || a.contains("cookie") || a.contains("referrer") || a.contains("user-agent")
    });
    let last = args.len().saturating_sub(1);
    let shown: Vec<String> = args
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if secret && i == last && i >= 2 && !a.is_empty() {
                a.split_once(':').map_or_else(|| "<gizli>".to_owned(), |(k, _)| format!("{}: <gizli>", k.trim()))
            } else {
                crate::bridge::health::redact(a)
            }
        })
        .collect();
    format!("{shown:?}")
}

/// Application-level error. Rendered to a string for the UI (toast / panel).
#[derive(Debug, Error)]
pub enum AppError {
    #[error("mpv: {0}")]
    Mpv(#[from] MpvError),

    #[error("IO: {0}")]
    Io(#[from] std::io::Error),

    #[error("config: {0}")]
    Config(String),
}

/// mpv-specific errors with structured context.
#[derive(Debug, Error)]
pub enum MpvError {
    #[error("not initialized")]
    NotInitialized,

    #[error("library not loaded: {0}")]
    LibraryLoad(String),

    #[error("symbol '{name}': {detail}")]
    Symbol { name: String, detail: String },

    #[error("error {code}: {context}")]
    Api { code: i32, context: String },

    #[error("invalid C string")]
    NulString(#[from] std::ffi::NulError),
}

impl MpvError {
    /// Create an API error with context.
    pub fn api(code: i32, context: &str) -> Self {
        Self::Api { code, context: context.to_string() }
    }

    /// Create a symbol-not-found error.
    pub fn symbol(name: &str, detail: impl std::fmt::Display) -> Self {
        Self::Symbol { name: name.to_string(), detail: detail.to_string() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_errors_carry_no_secret() {
        let h = redact_command(&["change-list", "http-header-fields", "append", "Cookie: sid=abc123"]);
        assert!(!h.contains("abc123") && h.contains("Cookie: <gizli>"), "{h}");
        let r = redact_command(&["set", "referrer", "https://site.example/watch?t=tok"]);
        assert!(!r.contains("tok") && !r.contains("site.example"), "{r}");
        let u = redact_command(&["loadfile", "https://cdn.example/v/file.mkv?token=s3cr3t", "replace"]);
        assert!(!u.contains("s3cr3t") && !u.contains("/v/") && u.contains("cdn.example") && u.contains("replace"), "{u}");
        let e = MpvError::api(-13, &redact_command(&["loadfile", "https://u:p@cdn.example/a?sig=x"]));
        assert!(!e.to_string().contains("sig=x") && !e.to_string().contains("u:p"), "{e}");
        assert_eq!(redact_command(&["seek", "12.5", "absolute"]), r#"["seek", "12.5", "absolute"]"#);
    }
}
