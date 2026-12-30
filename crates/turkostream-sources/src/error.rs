//! Failures of online sources. None of them holds a URL.

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("adres geçersiz")]
    BadAddress,
    #[error("internet adresleri https ile başlamalı")]
    Insecure,
    #[error("sunucu zamanında yanıt vermedi")]
    Timeout,
    /// The cause as the network stack words it, with links removed.
    #[error("sunucuya bağlanılamadı: {0}")]
    Connect(String),
    #[error("sunucu izin verilmeyen bir adrese yönlendirdi")]
    Redirect,
    #[error("çok fazla istek gönderildi")]
    RateLimited { retry_after: Option<u64> },
    #[error("sunucu hata döndürdü (HTTP {0})")]
    Status(u16),
    #[error("yanıt çok büyük")]
    TooLarge,
    #[error("yanıt anlaşılamadı")]
    BadResponse,
    /// A short notice video came in place of the film.
    #[error("eklenti film yerine bir uyarı videosu gönderdi, kaynak hazır değil")]
    Placeholder,
}

impl From<reqwest::Error> for SourceError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            return Self::Timeout;
        }
        if e.is_redirect() {
            return Self::Redirect;
        }
        if e.is_builder() {
            return Self::BadAddress;
        }
        // The innermost cause says what went wrong (DNS, refused, certificate).
        let e = e.without_url();
        let mut cause: &dyn std::error::Error = &e;
        while let Some(next) = cause.source() {
            cause = next;
        }
        Self::Connect(crate::redact(&cause.to_string()))
    }
}
