//! Requests to addons.

use std::time::Duration;

use reqwest::{header, redirect, Client, StatusCode, Url};
use serde_json::Value;

use super::address::is_local;
use super::meta::{subtitles, Meta, MetaPreview, Subtitle};
use super::{AddonUrl, Manifest, Streams};
use crate::{http, Secret, SourceError};

/// Bounds of one request.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connect: Duration,
    /// Whole request. Stream addons search on demand and take their time.
    pub total: Duration,
    pub body: usize,
    pub redirects: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { connect: Duration::from_secs(8), total: Duration::from_secs(30), body: 8 << 20, redirects: 5 }
    }
}

/// What subtitle addons match on besides the video id.
#[derive(Clone, Debug, Default)]
pub struct SubtitleQuery {
    pub video_hash: Option<String>,
    pub video_size: Option<u64>,
    pub filename: Option<String>,
}

/// Where a stream link of an addon leads.
#[derive(Clone, Debug)]
pub struct Opened {
    pub url: Secret,
    /// The server honours `Range`.
    pub seekable: bool,
    /// The file is on another host than the link: sign-in headers meant for
    /// the first one must not go there.
    pub moved: bool,
}

#[derive(Clone, Debug)]
pub struct AddonClient {
    http: Client,
    body: usize,
}

impl AddonClient {
    /// # Errors
    /// The TLS stack could not be set up.
    pub fn new(limits: Limits) -> Result<Self, SourceError> {
        let http = http::client(
            limits.connect,
            limits.total,
            redirect::Policy::custom(move |to| {
                if to.previous().len() > limits.redirects || !may_follow(to.previous().last(), to.url()) {
                    to.error("redirect refused")
                } else {
                    to.follow()
                }
            }),
        )?;
        Ok(Self { http, body: limits.body })
    }

    /// # Errors
    /// See [`SourceError`]; `BadResponse` when it is not an addon.
    pub async fn manifest(&self, addon: &AddonUrl) -> Result<Manifest, SourceError> {
        Manifest::read(&self.get(addon.manifest()).await?, addon)
    }

    /// `extra` holds `search`, `genre` or `skip`; empty values are left out.
    ///
    /// # Errors
    /// See [`SourceError`].
    pub async fn catalog(&self, addon: &AddonUrl, kind: &str, id: &str, extra: &[(&str, &str)]) -> Result<Vec<MetaPreview>, SourceError> {
        let v = self.get(addon.resource("catalog", kind, id, extra)).await?;
        Ok(rows(&v, "metas")?.map_or_else(Vec::new, |m| m.iter().filter_map(|e| MetaPreview::read(e, addon)).collect()))
    }

    /// `None`: the addon does not know the title.
    ///
    /// # Errors
    /// See [`SourceError`].
    pub async fn meta(&self, addon: &AddonUrl, kind: &str, id: &str) -> Result<Option<Meta>, SourceError> {
        let v = match self.get(addon.resource("meta", kind, id, &[])).await {
            Err(SourceError::Status(404)) => return Ok(None),
            other => other?,
        };
        Ok(v.get("meta").and_then(|m| Meta::read(m, addon)))
    }

    /// # Errors
    /// See [`SourceError`].
    pub async fn streams(&self, addon: &AddonUrl, kind: &str, video_id: &str) -> Result<Streams, SourceError> {
        let v = self.get(addon.resource("stream", kind, video_id, &[])).await?;
        rows(&v, "streams")?;
        Ok(v.get("streams").map(|s| Streams::read(s, addon)).unwrap_or_default())
    }

    /// # Errors
    /// See [`SourceError`].
    pub async fn subtitles(&self, addon: &AddonUrl, kind: &str, video_id: &str, query: &SubtitleQuery) -> Result<Vec<Subtitle>, SourceError> {
        let size = query.video_size.map(|s| s.to_string()).unwrap_or_default();
        let extra = [("videoHash", query.video_hash.as_deref().unwrap_or_default()), ("videoSize", &size), ("filename", query.filename.as_deref().unwrap_or_default())];
        let v = self.get(addon.resource("subtitles", kind, video_id, &extra)).await?;
        rows(&v, "subtitles")?;
        Ok(subtitles(&v, addon))
    }

    /// Follows a stream link to the file, with one request for one byte. Such
    /// a link often holds the user's settings; the address behind it does not.
    ///
    /// # Errors
    /// See [`SourceError`]; `Placeholder` for a notice shown as a video.
    pub async fn open(&self, link: &Secret, headers: &[(String, Secret)]) -> Result<Opened, SourceError> {
        let from = Url::parse(link.expose()).map_err(|_| SourceError::BadAddress)?;
        let mut req = self.http.get(from.clone());
        for (name, value) in headers.iter().filter(|(n, _)| !n.eq_ignore_ascii_case("range")) {
            req = req.header(name, value.expose());
        }
        let res = req.header(header::RANGE, "bytes=0-0").send().await?;
        let status = res.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(SourceError::RateLimited { retry_after: http::retry_after(&res) });
        }
        if !status.is_success() {
            return Err(SourceError::Status(status.as_u16()));
        }
        let part = status == StatusCode::PARTIAL_CONTENT;
        let size = if part { res.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()?.rsplit('/').next()?.parse().ok()) } else { res.content_length() };
        let to = res.url();
        if is_notice(&from, to, size) {
            return Err(SourceError::Placeholder);
        }
        Ok(Opened { url: Secret::new(to.as_str()), seekable: part, moved: (from.host_str(), from.port_or_known_default()) != (to.host_str(), to.port_or_known_default()) })
    }

    async fn get(&self, url: Url) -> Result<Value, SourceError> {
        let res = self.http.get(url).header(reqwest::header::ACCEPT, "application/json").send().await?;
        let status = res.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(SourceError::RateLimited { retry_after: http::retry_after(&res) });
        }
        if !status.is_success() {
            return Err(SourceError::Status(status.as_u16()));
        }
        serde_json::from_slice(&http::body(res, self.body).await?).map_err(|_| SourceError::BadResponse)
    }
}

/// "Downloading", "not cached", "bad key": addons say it with a short clip
/// among their own static files.
fn is_notice(from: &Url, to: &Url, size: Option<u64>) -> bool {
    const CLIP: u64 = 64 << 20;
    let path = to.path().to_ascii_lowercase();
    from.host_str() == to.host_str() && from != to && path.ends_with(".mp4") && ["/static/", "/videos/", "/assets/"].iter().any(|d| path.contains(d)) && size.is_none_or(|s| s < CLIP)
}

/// The array under `key`. Missing or `null` means nothing was found; anything
/// that is not an addon answer at all is an error.
fn rows<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Vec<Value>>, SourceError> {
    match (v, v.get(key)) {
        (Value::Object(_), None | Some(Value::Null)) => Ok(None),
        (_, Some(Value::Array(a))) => Ok(Some(a)),
        _ => Err(SourceError::BadResponse),
    }
}

/// No step down from https, and none from the internet into the local network.
fn may_follow(from: Option<&Url>, to: &Url) -> bool {
    let from_local = from.is_some_and(is_local);
    match to.scheme() {
        "https" => from_local || !is_local(to),
        "http" => from_local && is_local(to) && from.is_some_and(|f| f.scheme() == "http"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_never_weaken_the_connection() {
        let ok = |a: &str, b: &str| may_follow(Some(&Url::parse(a).unwrap()), &Url::parse(b).unwrap());
        assert!(ok("https://a.io/u/x", "https://b.io/y"));
        assert!(ok("http://127.0.0.1:1/x", "http://192.168.1.2/y"));
        assert!(ok("http://127.0.0.1:1/x", "https://b.io/y"));
        assert!(!ok("https://a.io/x", "http://a.io/x"));
        assert!(!ok("https://a.io/x", "https://192.168.1.1/x"));
        assert!(!ok("https://a.io/x", "http://127.0.0.1/x"));
        assert!(!ok("http://127.0.0.1:1/x", "http://b.io/y"));
        assert!(!ok("https://127.0.0.1:1/x", "http://127.0.0.1:1/y"));
        assert!(!ok("https://a.io/x", "ftp://a.io/x"));
    }
}
