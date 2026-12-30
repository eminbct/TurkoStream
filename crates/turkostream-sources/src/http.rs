//! What every request in this crate shares.

use std::time::Duration;

use reqwest::{header, redirect, Client, Response};

use crate::SourceError;

pub fn client(connect: Duration, total: Duration, redirects: redirect::Policy) -> Result<Client, SourceError> {
    Ok(Client::builder()
        .user_agent(concat!("TurkoStream/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(connect)
        .timeout(total)
        // Addresses hold keys: they must not travel on as a `Referer`.
        .referer(false)
        .redirect(redirects)
        .build()?)
}

/// `Retry-After` in seconds; the date form is not used by these services.
pub fn retry_after(res: &Response) -> Option<u64> {
    res.headers().get(header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()
}

/// The whole body, or `TooLarge` as soon as it passes `limit` bytes.
pub async fn body(mut res: Response, limit: usize) -> Result<Vec<u8>, SourceError> {
    if res.content_length().is_some_and(|n| n > limit as u64) {
        return Err(SourceError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(SourceError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
