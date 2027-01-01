//! Playable links, and the rows addons send that are not links.

use reqwest::header::{HeaderName, HeaderValue};
use serde_json::Value;

use super::meta::{link, subtitles, Subtitle};
use super::AddonUrl;
use crate::json::{flag, small, strings, text, whole};
use crate::Secret;

/// One answer, sorted into what can play and what only informs.
#[derive(Clone, Debug, Default)]
pub struct Streams {
    pub streams: Vec<Stream>,
    /// Errors, statistics and setup hints that addons dress up as streams.
    pub notices: Vec<Notice>,
    /// Rows of a kind TurkoStream does not play (YouTube, usenet, archives,
    /// web pages) or that are malformed.
    pub skipped: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub origin: Origin,
    /// Provider and quality, usually two short lines.
    pub name: String,
    /// Release details. `title` in older addons.
    pub description: String,
    pub cache: Cache,
    pub subtitles: Vec<Subtitle>,
    pub hints: Hints,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Opening it may start work on the user's debrid account, so it is not
    /// probed ahead of playback.
    Link(Secret),
    Torrent {
        /// 40 lower-case hex digits.
        info_hash: String,
        file_idx: Option<u32>,
        /// `tracker:` and `dht:` entries; private trackers put a key in them.
        sources: Vec<Secret>,
    },
}

/// Whether the debrid service already holds the file, as far as the addon says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cache {
    Ready,
    Missing,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hints {
    /// Same value on the next episode: the same release line.
    pub binge_group: Option<String>,
    pub filename: Option<String>,
    pub video_size: Option<u64>,
    /// `OpenSubtitles` hash.
    pub video_hash: Option<String>,
    pub not_web_ready: bool,
    pub structured_cache: bool,
    pub drm: bool,
    pub duration_s: Option<u64>,
    pub hls_vod: bool,
    pub range_hint: bool,
    /// Headers this link needs. They belong to this link's host only.
    pub request_headers: Vec<(String, Secret)>,
    /// What the link should be taken to answer with (`Content-Type`).
    pub response_headers: Vec<(String, Secret)>,
}

impl Streams {
    /// Reads the `streams` array of an answer.
    #[must_use]
    pub fn read(rows: &Value, from: &AddonUrl) -> Self {
        let mut out = Self::default();
        for row in rows.as_array().map_or(&[][..], Vec::as_slice) {
            let name = text(row, "name").unwrap_or_default();
            let description = text(row, "description").or_else(|| text(row, "title")).unwrap_or_default();
            if is_notice(row, &name, &description, from) {
                let text = [name.as_str(), description.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
                out.notices.push(Notice { text: from.clean(&text) });
                continue;
            }
            let Some(origin) = origin(row, from) else {
                out.skipped += 1;
                continue;
            };
            out.streams.push(Stream {
                cache: cache(row, &name, &origin),
                origin,
                name: from.clean(&name),
                description: from.clean(&description),
                subtitles: subtitles(row, from),
                hints: hints(row),
            });
        }
        out
    }
}

/// Rows that must never be played or opened. Comet's sync row, for one, starts
/// a job on the account when its link is fetched.
fn is_notice(row: &Value, name: &str, description: &str, from: &AddonUrl) -> bool {
    // AIOStreams labels its own.
    if let Some(kind) = row.get("streamData").and_then(|d| text(d, "type")) {
        if matches!(kind.as_str(), "error" | "statistic" | "info") {
            return true;
        }
    }
    // Comet: `[⚠️] Comet`, `[🔄] Comet`, `[TB🔄] Comet Sync`. AIOStreams: `[❌] …`.
    let tag = name.trim_start().strip_prefix('[').and_then(|r| r.split_once(']')).map_or("", |(t, _)| t);
    if tag.starts_with(['⚠', '🔄', '❌']) || matches!(tag, "WARN" | "INFO") || name.ends_with("Comet Sync") {
        return true;
    }
    // Torrentio: `Torrentio\nTB error`.
    if name.lines().last().and_then(|l| l.trim().strip_suffix(" error")).is_some_and(|s| (2..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_uppercase())) {
        return true;
    }
    let lower = format!("{name}\n{description}").to_lowercase();
    if lower.contains("please configure") || lower.contains("please reconfigure") {
        return true;
    }
    let Some(url) = text(row, "url").and_then(|u| reqwest::Url::parse(&u).ok()) else { return false };
    // A bare home page is no video; neither is the addon's own error clip.
    url.path().contains("/debrid-sync/")
        || (matches!(url.scheme(), "http" | "https") && url.path() == "/" && url.query().is_none())
        || (url.host_str() == from.manifest().host_str() && url.path().contains("/static/") && url.path().ends_with(".mp4"))
}

fn origin(row: &Value, from: &AddonUrl) -> Option<Origin> {
    let sources = |v: Vec<String>| v.into_iter().map(Secret::new).collect();
    if let Some(url) = text(row, "url") {
        if url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("magnet:?")) {
            let magnet = reqwest::Url::parse(&url).ok()?;
            let hash = magnet.query_pairs().find_map(|(k, v)| if k == "xt" { info_hash(v.strip_prefix("urn:btih:")?) } else { None })?;
            let trackers = magnet.query_pairs().filter(|(k, _)| k == "tr").map(|(_, v)| format!("tracker:{v}")).collect();
            return Some(Origin::Torrent { info_hash: hash, file_idx: small(row, "fileIdx"), sources: sources(trackers) });
        }
        link(&url, from)?;
        return Some(Origin::Link(Secret::new(url)));
    }
    Some(Origin::Torrent { info_hash: info_hash(&text(row, "infoHash")?)?, file_idx: small(row, "fileIdx"), sources: sources(strings(row, "sources").unwrap_or_default()) })
}

/// The 40 hex digits of a torrent, in lower case.
pub(crate) fn info_hash(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

fn cache(row: &Value, name: &str, origin: &Origin) -> Cache {
    let of = |ready| if ready { Cache::Ready } else { Cache::Missing };
    if let Some(cached) = row.get("streamData").and_then(|d| d.get("service")).and_then(|s| s.get("cached")).and_then(Value::as_bool) {
        return of(cached);
    }
    // A bare torrent says nothing about any debrid service.
    if matches!(origin, Origin::Torrent { .. }) {
        return Cache::Unknown;
    }
    // Torrentio: `[TB+] …`, `[TB download] …`.
    let tag = name.trim_start().strip_prefix('[').and_then(|r| r.split_once(']')).map_or("", |(t, _)| t);
    if tag.ends_with(" download") {
        return Cache::Missing;
    }
    if tag.len() > 1 && tag.ends_with('+') {
        return Cache::Ready;
    }
    // Comet `[TB⚡]` / `[TB⬇️]`, MediaFusion `TB ⚡️` / `TB ⏳`.
    if name.contains(['⬇', '⏳']) {
        Cache::Missing
    } else if name.contains('⚡') {
        Cache::Ready
    } else {
        Cache::Unknown
    }
}

fn hints(row: &Value) -> Hints {
    let h = &row["behaviorHints"];
    let data = &row["streamData"];
    let protected = |v: &Value| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !matches!(s.trim(), "" | "none" | "false"),
        Value::Object(map) => !map.is_empty(),
        Value::Array(list) => !list.is_empty(),
        _ => true,
    };
    let proxy = h.get("proxyHeaders").unwrap_or(&Value::Null);
    Hints {
        structured_cache: data["service"]["cached"].is_boolean(),
        drm: [row, h, data].iter().any(|v| protected(&v["drm"]) || protected(&v["drmScheme"]) || protected(&v["licenseUrl"])),
        duration_s: whole(h, "durationSeconds").or_else(|| whole(data, "durationSeconds")).filter(|n| (60..=86_400).contains(n)),
        hls_vod: flag(h, "hlsVod") || flag(data, "hlsVod"),
        range_hint: flag(h, "seekable")
            || proxy["response"]
                .as_object()
                .is_some_and(|headers| headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("accept-ranges") && v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("bytes")))),
        binge_group: text(h, "bingeGroup"),
        // A name, never a path.
        filename: text(h, "filename").and_then(|f| f.rsplit(['/', '\\']).next().map(str::to_owned)).filter(|f| !f.is_empty()),
        video_size: whole(h, "videoSize").filter(|s| *s > 0),
        video_hash: text(h, "videoHash").filter(|v| v.len() == 16 && v.bytes().all(|b| b.is_ascii_hexdigit())),
        not_web_ready: flag(h, "notWebReady"),
        request_headers: headers(proxy.get("request")),
        response_headers: headers(proxy.get("response")),
    }
}

/// Headers HTTP can carry. The ones that frame the connection stay ours.
fn headers(v: Option<&Value>) -> Vec<(String, Secret)> {
    let Some(map) = v.and_then(Value::as_object) else { return Vec::new() };
    map.iter()
        .filter_map(|(k, v)| {
            let name = HeaderName::from_bytes(k.trim().as_bytes()).ok()?;
            let value = v.as_str()?.trim();
            HeaderValue::from_str(value).ok()?;
            let framing = matches!(name.as_str(), "host" | "connection" | "content-length" | "transfer-encoding" | "te" | "trailer" | "upgrade" | "keep-alive" | "range" | "proxy-connection");
            (!framing && !value.is_empty()).then(|| (k.trim().to_owned(), Secret::new(value)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::hints;
    use serde_json::json;

    #[test]
    fn technical_evidence_preserves_its_origin() {
        let h = hints(&json!({"streamData":{"service":{"cached":true},"durationSeconds":2700},
            "behaviorHints":{"proxyHeaders":{"response":{"Accept-Ranges":"bytes"}}}}));
        assert!(h.structured_cache && h.range_hint && !h.drm);
        assert_eq!(h.duration_s, Some(2700));
        assert!(hints(&json!({"drm":{"type":"widevine"}})).drm);
        assert!(!hints(&json!({"drm":{}})).drm);
    }
}
