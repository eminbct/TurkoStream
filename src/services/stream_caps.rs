//! What a network stream can do once mpv has it open: random access, seeking
//! only inside what is buffered, or nothing — and the reason, in words that
//! name the server's part and the player's part apart.
//!
//! Read from mpv's own view of the stream (`seekable`, `partially-seekable`,
//! `demuxer-via-network`, `demuxer-cache-state`); nothing is forced. A stream
//! the server will not serve at an offset stays non-seekable: seeking is then
//! offered only inside the range mpv already holds (`demuxer-seekable-cache`),
//! never faked with `force-seekable`.

/// Random-access ability of the open file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    /// Local file or a stream the server serves at any offset.
    Full,
    /// Only what mpv holds can be reached: the server answers every request
    /// from the start, or the stream is seekable only through the cache.
    CacheOnly,
}

impl Seek {
    /// mpv's flags for the current file. `partially-seekable` means "seekable
    /// only because the cache is active" (mpv manual): `seekable` is then
    /// `yes` too, but a target outside the cached ranges is not reachable.
    /// A local non-seekable input (pipe) behaves the same for the user.
    pub fn from_mpv(seekable: bool, partially: bool) -> Self {
        if seekable && !partially { Seek::Full } else { Seek::CacheOnly }
    }
}

/// Where a seek target lands relative to what can be reached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    /// Go there (directly, or inside the buffered range).
    Go(f64),
    /// Not reachable: the nearest reachable time and whether it was clamped.
    Clamped(f64),
    /// Nothing is buffered around: the seek cannot be served at all.
    No,
}

/// Plan a seek on a stream that is `Seek::CacheOnly`: `ranges` are mpv's
/// `seekable-ranges` (`start`, `end` in seconds), possibly several disjoint
/// ones after earlier cached seeks. A target inside any range is served from
/// memory; outside, it is pulled to the reachable edge nearest to it, in
/// whichever range that is.
pub fn plan_cached(target: f64, pos: f64, ranges: &[(f64, f64)]) -> Target {
    if ranges.iter().any(|(a, b)| target >= *a && target <= *b) {
        return Target::Go(target);
    }
    // Keep a margin off a live edge so the demuxer is not starved at once.
    let edge = |(a, b): (f64, f64)| if target > b { (b - 1.0).max(a) } else { a };
    let Some(edge) = ranges.iter().copied().map(edge).min_by(|x, y| (x - target).abs().total_cmp(&(y - target).abs())) else {
        return Target::No;
    };
    if (edge - pos).abs() < 0.5 {
        Target::No
    } else {
        Target::Clamped(edge)
    }
}

/// The one seek decision, for a user's seek and for a resume alike: a stream
/// served at any offset goes to `target`; one served only from the start is
/// planned inside what mpv holds (`plan_cached`). Nothing is forced.
pub fn plan(cap: Seek, target: f64, pos: f64, ranges: &[(f64, f64)]) -> Target {
    match cap {
        Seek::Full => Target::Go(target),
        Seek::CacheOnly => plan_cached(target, pos, ranges),
    }
}

/// Short Turkish note for the player/source list. `None` = nothing to say.
pub fn note(s: Seek) -> Option<&'static str> {
    match s {
        Seek::Full => None,
        Seek::CacheOnly => Some("Sunucu aralık isteğini desteklemiyor: yalnızca yüklenen kısımda sarılabilir"),
    }
}

/// How far an open got, from what mpv reports for the entry being opened.
/// Every step is its own failure: an empty track list is not an audio-only
/// file, and a decoded size without an output frame of this entry is not a
/// started video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Startup {
    /// The file has not loaded (HTTP, stream or demuxer open).
    Demux,
    /// Loaded, but no video or audio track to play.
    NoTracks,
    /// Tracks exist, none of the kind to play is selected (mpv deselects a
    /// video track whose decoder failed to start).
    TrackSelection,
    /// A video track is selected but no picture was decoded.
    Decoder,
    /// Decoded, but no frame of this entry reached the output.
    VideoOut,
    /// Output started, the playback clock has not moved since.
    Pts,
    /// Playing: a frame of this entry is out (or a real audio-only file
    /// started) and the clock moves.
    Ready,
}

/// The startup stage. `track_list` is mpv's `track-list` JSON;
/// `decoded_w` `video-params/w`, `out_w` `video-out-params/w`; `restarted`
/// whether this entry's own `playback-restart` came; `pts_moved` whether
/// `time-pos` advanced since it (pass `true` when paused on purpose).
pub fn startup(loaded: bool, track_list: &str, decoded_w: f64, out_w: f64, restarted: bool, pts_moved: bool) -> Startup {
    use serde_json::Value;
    if !loaded {
        return Startup::Demux;
    }
    let tracks = serde_json::from_str::<Value>(track_list).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    // Cover art is a picture, not a video to wait for.
    let is = |t: &Value, k: &str| t.get("type").and_then(Value::as_str) == Some(k) && !t.get("albumart").and_then(Value::as_bool).unwrap_or(false);
    let selected = |k: &str| tracks.iter().any(|t| is(t, k) && t.get("selected").and_then(Value::as_bool).unwrap_or(false));
    let (video, audio) = (tracks.iter().any(|t| is(t, "video")), tracks.iter().any(|t| is(t, "audio")));
    if !video && !audio {
        return Startup::NoTracks;
    }
    if video {
        if !selected("video") {
            return Startup::TrackSelection;
        }
        if decoded_w <= 0.0 {
            return Startup::Decoder;
        }
        if !restarted || out_w <= 0.0 {
            return Startup::VideoOut;
        }
    } else if !selected("audio") {
        return Startup::TrackSelection;
    }
    if !restarted || !pts_moved {
        return Startup::Pts;
    }
    Startup::Ready
}

/// The kind of transport failure an mpv/ffmpeg log line names. URLs are
/// never part of the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The server answered with this HTTP status.
    Http(u16),
    /// The body is not media (an HTML page, an error text).
    NotMedia,
    /// The server answered a range it was not asked for.
    BadRange,
    /// The connection closed before the length the server announced.
    EarlyEof,
    /// No answer at all (refused, reset, timed out, name not resolved).
    Net,
}

/// The fault an `END_FILE` error code names by itself (mpv's client API
/// codes): an unknown format is a body that is not media (an HTML page);
/// a loading failure needs the log line to say more.
pub fn fault_of_end(code: i32) -> Option<Fault> {
    (code == -17).then_some(Fault::NotMedia)
}

/// Reads one log line (`[prefix] text`) for a transport failure.
pub fn fault_of(line: &str) -> Option<Fault> {
    let l = line.to_ascii_lowercase();
    let code_after = |key: &str| {
        let i = l.find(key)? + key.len();
        l[i..].trim_start().get(..3)?.parse::<u16>().ok().filter(|c| (400..600).contains(c))
    };
    if let Some(c) = code_after("http error").or_else(|| code_after("server returned")) {
        return Some(Fault::Http(c));
    }
    if l.contains("server returned 4xx") {
        return Some(Fault::Http(400));
    }
    if l.contains("server returned 5xx") {
        return Some(Fault::Http(500));
    }
    // ffmpeg's http and mpv's curl stream word it differently.
    if l.contains("stream ends prematurely")
        || l.contains("transferred a partial file")
        || l.contains("no data at offset")
        || l.contains("empty reply from server")
    {
        return Some(Fault::EarlyEof);
    }
    if l.contains("unexpected reply with offset")
        || l.contains("ignored range request")
        || l.contains("content-range")
        || l.contains("range not satisfiable")
        || l.contains("unexpected range")
    {
        return Some(Fault::BadRange);
    }
    if l.contains("failed to recognize file format") || l.contains("invalid data found when processing input") {
        return Some(Fault::NotMedia);
    }
    if [
        "connection refused",
        "connection reset",
        "timed out",
        "timeout was reached",
        "failed to resolve",
        "could not resolve",
        "couldn't connect",
        "network is unreachable",
        "failure when receiving data",
        "failure when sending",
        "ssl connect error",
        "transfer failed",
    ]
    .iter()
    .any(|k| l.contains(k))
    {
        return Some(Fault::Net);
    }
    None
}

/// Parses `seekable-ranges` out of mpv's `demuxer-cache-state` JSON.
pub fn ranges(cache_state: &str) -> Vec<(f64, f64)> {
    serde_json::from_str::<serde_json::Value>(cache_state)
        .ok()
        .and_then(|v| v.get("seekable-ranges").and_then(serde_json::Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| Some((r.get("start")?.as_f64()?, r.get("end")?.as_f64()?)))
        .collect()
}

/// A provider url made valid for mpv's HTTP layer. Plugins hand over file
/// names as they appear on the site, spaces and brackets included
/// (`…/Film (2023) 2160p.mkv`); curl refuses those ("URL using bad/illegal
/// format") while browsers and reqwest quietly escape them. Only bytes that may
/// never appear raw in a url are escaped; existing `%XX` escapes, reserved
/// characters and the query are left as they are, so a signed url keeps its
/// signature.
pub fn normalize_url(url: &str) -> std::borrow::Cow<'_, str> {
    let bad = |b: u8| b <= 0x20 || b >= 0x7f || matches!(b, b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'|' | b'\\' | b'^');
    if !url.bytes().any(bad) {
        return url.into();
    }
    let mut out = String::with_capacity(url.len() + 16);
    for b in url.bytes() {
        if bad(b) {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(b as char);
        }
    }
    out.into()
}

/// A url reduced to what may be logged or shown: scheme and host. Paths and
/// query strings of stream urls routinely carry tokens and signatures.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Credentials in the authority are never kept either.
    host.rsplit_once('@').map_or(host, |(_, h)| h).to_string()
}

/// A provider link's HTTP context made safe to hand on: header lines
/// (`Name: value`) that HTTP can carry, the referrer once, and the names of
/// headers that could not be used (never their values).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LinkHeaders {
    pub lines: Vec<String>,
    pub referer: Option<String>,
    pub rejected: Vec<String>,
}

fn header_name_ok(k: &str) -> bool {
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// The plugin's `headers` map and `referer` field, as CloudStream combines
/// them (`ExtractorLink.getAllHeaders`): a `Referer` in the map wins over the
/// field. The referrer is returned on its own so it is sent once (mpv's
/// `referrer` option and a header line would both go out). Numbers and
/// booleans are sent as text; a name HTTP does not allow, a value with a line
/// break or NUL, or a non-scalar value is left out and named in `rejected`.
pub fn link_headers(map: Option<&serde_json::Map<String, serde_json::Value>>, referer: &str) -> LinkHeaders {
    let mut out = LinkHeaders::default();
    let mut map_referer = None;
    for (k, v) in map.into_iter().flatten() {
        let k = k.trim();
        let v = match v {
            serde_json::Value::String(s) => s.trim().to_owned(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => {
                out.rejected.push(k.to_owned());
                continue;
            }
        };
        if !header_name_ok(k) || v.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            out.rejected.push(k.to_owned());
            continue;
        }
        if k.eq_ignore_ascii_case("referer") {
            map_referer = Some(v).filter(|v| !v.is_empty());
            continue;
        }
        out.lines.push(format!("{k}: {v}"));
    }
    let field = referer.trim();
    out.referer = map_referer.or_else(|| (!field.is_empty() && !field.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))).then(|| field.to_owned()));
    out
}

/// Why a link check failed, kept apart: the request could not be built (a
/// header), the network, a redirect loop, an HTTP status, a page instead of
/// media, or a partial answer for bytes other than the ones asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    Header(String),
    Net { timeout: bool, host: String },
    Redirect(String),
    Http(u16, String),
    NotMedia(String, String),
    BadRange(String),
    /// No body where media was due (`204`, an empty answer).
    Empty(String),
    /// The connection closed before the bytes it announced.
    EarlyEof(String),
    /// The file's download allowance is used up (the server says so itself):
    /// final until it resets, on this or any other player.
    Quota(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Header(name) => write!(f, "geçersiz başlık: {name}"),
            Self::Net { timeout, host } => write!(f, "bağlanılamadı: {} ({host})", if *timeout { "zaman aşımı" } else { "ağ hatası" }),
            Self::Redirect(host) => write!(f, "yönlendirme döngüsü ({host})"),
            Self::Http(code, host) => write!(f, "HTTP {code} ({host})"),
            Self::NotMedia(ctype, host) => write!(f, "medya değil: {ctype} ({host})"),
            Self::BadRange(host) => write!(f, "hatalı Content-Range ({host})"),
            Self::Empty(host) => write!(f, "boş yanıt ({host})"),
            Self::EarlyEof(host) => write!(f, "yanıt erken kesildi ({host})"),
            Self::Quota(host) => write!(f, "indirme kotası dolmuş ({host})"),
        }
    }
}

/// `Content-Range: bytes a-b/total` → `(a, b, total)`; `total` may be `*`.
pub fn content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let r = v.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = r.split_once('/')?;
    let (a, b) = span.trim().split_once('-')?;
    let (a, b) = (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?);
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    (a <= b && total.is_none_or(|t| b < t)).then_some((a, b, total))
}

/// How a link answered that is media: a single file served with byte ranges
/// (`206` with a `Content-Range` from byte 0), a single file served whole
/// (`200`: the server ignores ranges), or an HLS playlist, to which single-
/// file range rules do not apply (its segments are separate requests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    Ranges,
    Whole,
    Playlist,
}

/// Bytes asked for: enough to tell a page or a playlist from media.
const PROBE_BYTES: u64 = 16;

/// Strip an optional UTF-8 BOM and leading ASCII whitespace.
fn trim_head(head: &[u8]) -> &[u8] {
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let i = head.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(head.len());
    &head[i..]
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_mpd_open(slice: &[u8]) -> bool {
    starts_with_ignore_ascii_case(slice, b"<mpd") && slice.get(4).is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

fn contains_mpd_tag(head: &[u8]) -> bool {
    head.windows(4).enumerate().any(|(i, _)| is_mpd_open(&head[i..]))
}

/// Whether `trimmed` (BOM/whitespace already stripped) is a valid DASH manifest
/// prefix (direct `<MPD`, or `<?xml ...?>` with `<MPD` or DASH content-type / `.mpd`).
fn is_dash_head(trimmed: &[u8], ctype: &str, mpd_ext: bool, complete: bool) -> bool {
    if is_mpd_open(trimmed) {
        return true;
    }
    if !starts_with_ignore_ascii_case(trimmed, b"<?xml") {
        return false;
    }
    if contains_mpd_tag(trimmed) {
        return true;
    }
    if complete {
        return false;
    }
    if let Some(end) = trimmed.windows(2).position(|w| w == b"?>") {
        let mut after = trim_head(&trimmed[end + 2..]);
        while let Some(rest) = after.strip_prefix(b"<!--") {
            let Some(close) = rest.windows(3).position(|w| w == b"-->") else { break };
            after = trim_head(&rest[close + 3..]);
        }
        if !after.is_empty() && !after.starts_with(b"<!--") && !is_mpd_open(after) {
            let partial_mpd = after.len() < 4 && b"<mpd".starts_with(&after.to_ascii_lowercase());
            if !partial_mpd {
                return false;
            }
        }
    }
    ctype.contains("dash+xml") || (mpd_ext && !ctype.starts_with("text/html") && !ctype.starts_with("application/json"))
}

/// Whether the answer's first bytes are a page rather than media.
fn looks_like_page(head: &[u8]) -> bool {
    let t: Vec<u8> = trim_head(head).iter().copied().take(9).map(|b| b.to_ascii_lowercase()).collect();
    t.starts_with(b"<!doctype") || t.starts_with(b"<html") || t.starts_with(b"<?xml") || t.starts_with(b"{\"")
}

/// The one verdict on an answer to a `bytes=0-15` read, for every reader
/// (the link check, preload; mpv applies the same rules to the stream it
/// plays): `204` and an empty or cut-short body are not media, nor is a page;
/// a `206` must be the range asked for and carry the bytes it announces; an
/// HLS/DASH manifest is told apart, never judged as a ranged file.
pub fn classify(status: u16, ctype: &str, crange: Option<&str>, url_path: &str, head: &[u8], complete: bool, host: &str) -> Result<Served, LinkError> {
    let host = host.to_owned();
    if !(200..300).contains(&status) {
        return Err(LinkError::Http(status, host));
    }
    let ctype = ctype.to_ascii_lowercase();
    if status == 204 || status == 205 {
        return Err(LinkError::Empty(host));
    }
    let trimmed = trim_head(head);
    let path_lower = url_path.to_ascii_lowercase();
    let playlist = ctype.contains("mpegurl") || trimmed.starts_with(b"#EXTM3U") || path_lower.ends_with(".m3u8");
    if playlist {
        // A playlist with a page in it is still a page.
        return if trimmed.starts_with(b"#EXTM3U") || (head.is_empty() && !complete) { Ok(Served::Playlist) } else if head.is_empty() { Err(LinkError::Empty(host)) } else { Err(LinkError::NotMedia(ctype, host)) };
    }
    let mpd_ext = path_lower.ends_with(".mpd");
    let dash = ctype.contains("dash+xml") || mpd_ext || is_dash_head(trimmed, &ctype, mpd_ext, complete);
    if dash {
        return if is_dash_head(trimmed, &ctype, mpd_ext, complete) || (head.is_empty() && !complete) { Ok(Served::Playlist) } else if head.is_empty() { Err(LinkError::Empty(host)) } else { Err(LinkError::NotMedia(ctype, host)) };
    }
    if ctype.starts_with("text/html") || ctype.starts_with("application/json") || looks_like_page(head) {
        return Err(LinkError::NotMedia(ctype, host));
    }
    if head.is_empty() {
        // The server closed before the first byte it announced.
        return Err(if complete { LinkError::Empty(host) } else { LinkError::EarlyEof(host) });
    }
    if status != 206 {
        return Ok(Served::Whole);
    }
    match crange.and_then(content_range) {
        Some((0, b, _)) => {
            // Fewer bytes than the range it announced, before the end.
            let want = (b + 1).min(PROBE_BYTES) as usize;
            if head.len() < want && !complete {
                return Err(LinkError::EarlyEof(host));
            }
            Ok(Served::Ranges)
        }
        _ => Err(LinkError::BadRange(host)),
    }
}

/// Whether a link still answers like a media stream: the first 16 bytes
/// asked for, with the link's own headers, TLS verified as everywhere else.
/// Redirects are followed by hand (at most 10, a loop refused); a hop to
/// another origin keeps describing headers (Referer, User-Agent, …) but never
/// the link's credentials (`fusion::sensitive`), as for added tracks. Reads
/// at most those bytes, whatever the server sends.
#[cfg(test)]
pub async fn check_link(url: &str, headers: &[String], referer: Option<&str>) -> Result<Served, LinkError> {
    let a = range_get(url, headers, referer, &format!("bytes=0-{}", PROBE_BYTES - 1), PROBE_BYTES as usize, None).await?;
    classify(a.status, &a.ctype, a.crange.as_deref(), &a.path, &a.head, a.complete, &a.host)
}

/// Short-lived Fusion evidence only. Require a real byte range and bind
/// the sampled prefix to the resource length. Never persist either value.
pub(crate) async fn fusion_version(ctx: &crate::services::fusion::HttpCtx) -> Option<(u64, u64)> {
    use std::hash::{Hash, Hasher};
    if !ctx.is_http() { return None; }
    let headers = ctx.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>();
    let cap = if crate::services::fusion::sync::hls_master_candidate(ctx) { 256 * 1024 } else { 16384 };
    let range = format!("bytes=0-{}", cap-1);
    let a = range_get(&ctx.url, &headers, None, &range, cap, Some(std::time::Duration::from_secs(3))).await.ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    a.head.hash(&mut h);
    // Only complete VOD playlists are stable enough to reuse a probe.
    // A zero length signals a complete VOD manifest instead of a file.
    if trim_head(&a.head).starts_with(b"#EXTM3U") {
        let full = (a.status == 200 && a.complete) || (a.status == 206
            && a.crange.as_deref().and_then(content_range).is_some_and(|(start,end,len)|
                start == 0 && end.checked_add(1) == Some(a.head.len() as u64) && len == Some(a.head.len() as u64)));
        return (full && std::str::from_utf8(&a.head).ok()?.lines().any(|l| l.trim() == "#EXT-X-ENDLIST"))
            .then(|| (0, h.finish()));
    }
    let (0, 16383, Some(len)) = content_range(a.crange.as_deref()?)? else { return None };
    if a.status != 206 || a.head.len() != 16384 || len <= 16384
        || a.ctype.to_ascii_lowercase().contains("mpegurl") || trim_head(&a.head).starts_with(b"#EXTM3U")
        || looks_like_page(&a.head) || a.path.to_ascii_lowercase().ends_with(".mpd") { return None; }
    Some((len, h.finish()))
}

/// A nonzero range on the actual playing object. A 200, a different
/// length, or a short/incorrect response cannot enable a remote seek.
pub(crate) async fn fusion_tail_range(ctx: &crate::services::fusion::HttpCtx, size: u64) -> bool {
    if !ctx.is_http() || size < 32768 { return false; }
    let start = size - 1024;
    let headers = ctx.headers.iter().map(|(k,v)| format!("{k}: {v}")).collect::<Vec<_>>();
    let Ok(a) = range_get(&ctx.url,&headers,None,&format!("bytes={start}-{}",
        size-1),1024,Some(std::time::Duration::from_millis(1500))).await else { return false };
    a.status == 206 && a.head.len() == 1024 && !looks_like_page(&a.head)
        && a.crange.as_deref().and_then(content_range) == Some((start,size-1,Some(size)))
}

/// One answer to a ranged GET, with at most `body_max` bytes of its body read.
fn playlist_seek(head: &[u8], complete: bool) -> Option<bool> {
    let text = std::str::from_utf8(head).ok()?;
    let has = |tag: &str| text.lines().any(|line| line.trim() == tag);
    if has("#EXT-X-ENDLIST") || has("#EXT-X-PLAYLIST-TYPE:VOD") { Some(true) }
    else if complete && text.lines().any(|line| line.starts_with("#EXTINF:")) { Some(false) }
    else { None }
}

/// A refusal whose body says why, and that no other request will change: the
/// file's download allowance is used up, or the file is gone.
fn final_refusal(a: &Answer) -> Option<LinkError> {
    if a.status != 403 { return None; }
    let body = String::from_utf8_lossy(&a.head).to_ascii_lowercase();
    if body.contains("quotaexceeded") {
        Some(LinkError::Quota(a.host.clone()))
    } else if body.contains("\"notfound\"") {
        Some(LinkError::Http(404, a.host.clone()))
    } else {
        None
    }
}

/// Whether `url` itself is known to be served in bounded requests only.
pub(crate) fn bounded_only(url: &str) -> bool {
    with_transport(|m| m.get(normalize_url(url).as_ref()).copied().flatten().is_some())
}

/// Asks for the file the way mpv will (`bytes=0-`, of which only the first
/// bytes are read), then for a distant part, which must agree with the first.
/// A server that refuses the open-ended request but serves bounded ones is
/// remembered (`note_transport`), so mpv opens it right the first time
/// instead of failing there. The caller limits total time. `doubt` is set at
/// the first refusal, while the other ways are still being asked.
pub(crate) async fn probe_seek(url: &str, headers: &[String], referer: Option<&str>, doubt: &std::sync::atomic::AtomicBool) -> Result<Option<bool>, LinkError> {
    let mut a = range_get(url, headers, referer, "bytes=0-", 8192, None).await?;
    let mut limit = None;
    if let Some(e) = final_refusal(&a) {
        // Nothing left to learn about it: a failed open is not probed again.
        note_transport(url, Transport::Refused);
        return Err(e);
    }
    if matches!(a.status, 400 | 403 | 416) {
        doubt.store(true, std::sync::atomic::Ordering::Release);
        for n in [REQUEST_SIZE, REQUEST_SIZE_FALLBACK] {
            let b = range_get(url, headers, referer, &format!("bytes=0-{}", n - 1), 8192, None).await?;
            if b.status == 206 {
                (a, limit) = (b, Some(n));
                break;
            }
        }
    }
    let cr = a.crange.as_deref();
    match classify(a.status, &a.ctype, cr, &a.path, &a.head, a.complete, &a.host) {
        Ok(Served::Playlist) => Ok(playlist_seek(&a.head, a.complete)),
        Ok(Served::Whole) | Err(LinkError::BadRange(_)) => Ok(Some(false)),
        Err(e) => Err(e),
        Ok(Served::Ranges) => {
            let Some((0, last, Some(total))) = cr.and_then(content_range) else { return Ok(None) };
            if a.status != 206 || last + 1 != limit.unwrap_or(total).min(total) || (a.head.len() as u64) < total.min(8192) { return Ok(None) }
            let Some(mid) = mid_offset(total).filter(|&m| m >= 8192) else { return Ok(None) };
            let end = mid + PROBE_BYTES - 1;
            let b = range_get(url, headers, referer, &format!("bytes={mid}-{end}"), PROBE_BYTES as usize, None).await?;
            let far = !looks_like_page(&b.head) && bounded_answer(b.status, b.crange.as_deref(), b.head.len(), mid, end, Some(total)).is_some();
            if let (true, Some(max_request)) = (far, limit) {
                note_transport(url, Transport::Bounded { size: total, max_request });
                tracing::info!(host = %host_of(url), max_request, "transport: the host needs bounded requests, known before opening");
            }
            if far && limit.is_none() {
                crate::services::fusion::loopback::boost::note_ranged(url, total);
            }
            Ok(Some(far))
        }
    }
}

/// Bytes per second `url` really gives over its first 4 MiB. `None` = it does
/// not serve them.
pub(crate) async fn measured_rate(url: &str, headers: &[String], referer: Option<&str>) -> Option<f64> {
    let t = std::time::Instant::now();
    let a = range_get(url, headers, referer, &format!("bytes=0-{}", REQUEST_SIZE_FALLBACK - 1), REQUEST_SIZE_FALLBACK as usize, None).await.ok()?;
    (a.status == 206 && !looks_like_page(&a.head) && !a.head.is_empty()).then(|| a.head.len() as f64 / t.elapsed().as_secs_f64().max(0.001))
}

/// The status (or failure) of one range request and, for a refusal, the
/// reason word its body names. For the live matrix.
#[cfg(test)]
pub async fn status_of(url: &str, headers: &[String], referer: Option<&str>, range: &str) -> (String, String) {
    let client = crate::util::http::client();
    let mut req = client.get(normalize_url(url).as_ref()).header("Range", range).timeout(std::time::Duration::from_secs(8));
    for h in headers {
        if let Some((k, v)) = h.split_once(':') { req = req.header(k.trim(), v.trim()); }
    }
    if let Some(r) = referer { req = req.header("Referer", r); }
    match req.send().await {
        Ok(r) if r.status().is_success() => (r.status().as_u16().to_string(), String::new()),
        Ok(r) => {
            let st = r.status().as_u16().to_string();
            let body = r.text().await.unwrap_or_default();
            let low = body.to_ascii_lowercase();
            let hit: Vec<&str> = ["downloadquotaexceeded", "userratelimitexceeded", "ratelimitexceeded", "dailylimitexceeded", "quota", "insufficient", "sharingratelimit", "cloudflare", "captcha", "1015", "expired", "country", "forbidden"]
                .into_iter().filter(|w| low.contains(w)).collect();
            let reason = body.split("\"reason\"").nth(1).and_then(|r| r.split('"').nth(1)).filter(|r| r.len() < 40 && r.chars().all(char::is_alphanumeric)).unwrap_or("");
            (st, format!("len={} {hit:?} {reason}", body.len()))
        }
        Err(e) => (if e.is_timeout() { "timeout" } else { "net" }.into(), String::new()),
    }
}

struct Answer {
    status: u16,
    ctype: String,
    crange: Option<String>,
    path: String,
    head: Vec<u8>,
    complete: bool,
    host: String,
}

/// A GET with `Range: <range>` and the link's own headers, TLS verified;
/// redirects followed by hand (see `check_link`). Reads at most `body_max`
/// bytes of the body, whatever the server sends; `0` reads none (the
/// connection is dropped after the headers).
async fn range_get(url: &str, headers: &[String], referer: Option<&str>, range: &str, body_max: usize, timeout: Option<std::time::Duration>) -> Result<Answer, LinkError> {
    use reqwest::header::{HeaderName, HeaderValue};
    let client = crate::util::http::no_redirect();
    let mut parsed: Vec<(HeaderName, HeaderValue)> = Vec::new();
    for h in headers {
        let Some((k, v)) = h.split_once(':') else { return Err(LinkError::Header(h.chars().take(40).collect())) };
        let k = k.trim();
        let (Ok(name), Ok(value)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v.trim())) else {
            return Err(LinkError::Header(k.to_owned()));
        };
        parsed.push((name, value));
    }
    if let Some(r) = referer.filter(|r| !r.is_empty()) {
        let Ok(value) = HeaderValue::from_str(r) else { return Err(LinkError::Header("Referer".into())) };
        parsed.push((reqwest::header::REFERER, value));
    }
    let first = crate::services::fusion::origin(&normalize_url(url));
    let mut at = reqwest::Url::parse(normalize_url(url).as_ref()).map_err(|_| LinkError::Net { timeout: false, host: host_of(url) })?;
    let mut seen = std::collections::HashSet::new();
    let mut resp = None;
    for _ in 0..=10 {
        if !seen.insert(at.to_string()) {
            return Err(LinkError::Redirect(host_of(at.as_str())));
        }
        let same = crate::services::fusion::origin(at.as_str()) == first;
        let mut req = client.get(at.clone()).header(reqwest::header::RANGE, range);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        for (k, v) in &parsed {
            if same || !crate::services::fusion::sensitive(k.as_str()) {
                req = req.header(k.clone(), v.clone());
            }
        }
        let r = req.send().await.map_err(|e| if e.is_builder() { LinkError::Header("?".into()) } else { LinkError::Net { timeout: e.is_timeout(), host: host_of(at.as_str()) } })?;
        if r.status().is_redirection() {
            let next = r.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).and_then(|l| at.join(l).ok());
            match next {
                // Never down from https to http.
                Some(n) if matches!(n.scheme(), "http" | "https") && !(at.scheme() == "https" && n.scheme() == "http") => {
                    at = n;
                    continue;
                }
                _ => return Err(LinkError::Redirect(host_of(at.as_str()))),
            }
        }
        resp = Some(r);
        break;
    }
    let Some(mut resp) = resp else { return Err(LinkError::Redirect(host_of(at.as_str()))) };
    // Named by where the answer came from: a redirect may end elsewhere.
    let host = host_of(resp.url().as_str());
    let status = resp.status().as_u16();
    let hv = |n: reqwest::header::HeaderName| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (ctype, crange) = (hv(reqwest::header::CONTENT_TYPE).unwrap_or_default(), hv(reqwest::header::CONTENT_RANGE));
    let path = resp.url().path().to_owned();
    let mut head = Vec::new();
    let mut complete = false;
    if ((200..300).contains(&status) || status == 403) && body_max > 0 {
        // At most `body_max`: a server that ignores the range would
        // otherwise send the whole file.
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    head.extend_from_slice(&c[..c.len().min(body_max - head.len())]);
                    if head.len() >= body_max {
                        break;
                    }
                }
                Ok(None) => {
                    complete = true;
                    break;
                }
                // Cut before the announced length (or a reset).
                Err(_) => break,
            }
        }
    }
    Ok(Answer { status, ctype, crange, path, head, complete, host })
}

/// How a link's server serves a single file, as far as the player's transport
/// is concerned. Decided from the answers alone, never from a host or
/// provider name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Open-ended requests are answered: mpv's own transport, unchanged.
    Open,
    /// Open-ended requests are refused, but bounded ranges are served at the
    /// start and in the middle, each exactly as asked, with one total size.
    /// mpv may read it with requests of at most `max_request` bytes.
    Bounded { size: u64, max_request: u64 },
    /// Neither: a refusal (access, quota), a page, or answers that disagree.
    /// Nothing more is tried; the caller fails over.
    Refused,
}

/// Default bounded request size for `Transport::Bounded` (mpv `curl-max-request-size`).
pub const REQUEST_SIZE: u64 = 8 * 1024 * 1024;
/// Fallback bounded request size when a server rejects 8 MiB range requests.
pub const REQUEST_SIZE_FALLBACK: u64 = 4 * 1024 * 1024;

/// Probe budget: each request within `PROBE_TIMEOUT`, at most `2 * PROBE_BYTES`
/// body bytes read in all.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a host learned to need bounded requests keeps that hint in memory.
const BOUNDED_HOST_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// Consecutive failures on a cached bounded host before clearing its hint.
const BOUNDED_HOST_MAX_FAILURES: u8 = 2;

/// The total size a bounded-range answer proves, or `None`: it must be a
/// `206` for exactly `start..=end` (the bytes it announces present), and its
/// total must be known and, when `size` is given, the same.
pub fn bounded_answer(status: u16, crange: Option<&str>, got: usize, start: u64, end: u64, size: Option<u64>) -> Option<u64> {
    if status != 206 {
        return None;
    }
    let (a, b, total) = crange.and_then(content_range)?;
    let total = total?;
    (a == start && b == end && got as u64 == end - start + 1 && size.is_none_or(|s| s == total)).then_some(total)
}

/// The middle offset a random-access probe reads (`PROBE_BYTES` long): past
/// the first read, inside the file.
pub fn mid_offset(size: u64) -> Option<u64> {
    let m = (size / 2) & !0xFFF;
    (m >= PROBE_BYTES && m + PROBE_BYTES <= size).then_some(m)
}

/// Asked only after mpv failed on a link (a normal source never pays for
/// it): whether the server refuses open-ended requests yet serves bounded
/// ranges anywhere in the file. When mpv already failed with `Fault::Http(403)`,
/// the open-ended `bytes=0-` step is skipped and bounded ranges are probed
/// directly (`bytes=0-15` + middle). A header-only range check decides between `REQUEST_SIZE` (8 MiB) and
/// `REQUEST_SIZE_FALLBACK` (4 MiB). A refusal of a bounded range is final
/// (`Refused`): it is never asked again, on this or another connection.
pub async fn probe_transport(url: &str, headers: &[String], referer: Option<&str>, fault: Option<Fault>) -> Transport {
    let t = Some(PROBE_TIMEOUT);
    if fault != Some(Fault::Http(403)) {
        match range_get(url, headers, referer, "bytes=0-", 0, t).await {
            Ok(a) if (200..300).contains(&a.status) => return Transport::Open,
            Ok(a) if (400..500).contains(&a.status) => {}
            _ => return Transport::Refused,
        }
    }
    let end = PROBE_BYTES - 1;
    let size = match range_get(url, headers, referer, &format!("bytes=0-{end}"), PROBE_BYTES as usize, t).await {
        Ok(a) if !looks_like_page(&a.head) => bounded_answer(a.status, a.crange.as_deref(), a.head.len(), 0, end, None),
        _ => None,
    };
    let Some(size) = size else { return Transport::Refused };
    let Some(m) = mid_offset(size) else { return Transport::Refused };
    let end = m + PROBE_BYTES - 1;
    let mid_ok = match range_get(url, headers, referer, &format!("bytes={m}-{end}"), PROBE_BYTES as usize, t).await {
        Ok(a) => bounded_answer(a.status, a.crange.as_deref(), a.head.len(), m, end, Some(size)).is_some(),
        _ => false,
    };
    if !mid_ok {
        return Transport::Refused;
    }
    // A file over its quota still gives a few bytes: the size playback will ask
    // for must be served as well.
    for max_request in [REQUEST_SIZE, REQUEST_SIZE_FALLBACK] {
        let last = max_request.min(size) - 1;
        if range_get(url, headers, referer, &format!("bytes=0-{last}"), 0, t).await.is_ok_and(|a| a.status == 206) {
            return Transport::Bounded { size, max_request };
        }
    }
    Transport::Refused
}

/// Links probed after a failure, by url (this process only, never stored):
/// `Some(n)` = open with requests of at most `n` bytes. Present = probed;
/// a link is never probed twice.
static TRANSPORT: std::sync::Mutex<Option<std::collections::HashMap<String, Option<u64>>>> = std::sync::Mutex::new(None);

#[derive(Clone, Copy)]
struct BoundedHost {
    max_request: u64,
    at: std::time::Instant,
    failures: u8,
}

/// Hosts/origins learned to need bounded requests (this process only, 30 min
/// TTL): subsequent links on the same origin open directly with
/// `curl-max-request-size` without paying for a failed open + probe first.
static BOUNDED_HOSTS: std::sync::Mutex<Option<std::collections::HashMap<String, BoundedHost>>> = std::sync::Mutex::new(None);

fn with_transport<R>(f: impl FnOnce(&mut std::collections::HashMap<String, Option<u64>>) -> R) -> R {
    let mut g = TRANSPORT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(g.get_or_insert_with(Default::default))
}

fn with_bounded_hosts<R>(f: impl FnOnce(&mut std::collections::HashMap<String, BoundedHost>) -> R) -> R {
    let mut g = BOUNDED_HOSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    f(g.get_or_insert_with(Default::default))
}

fn transport_origin(url: &str) -> Option<String> {
    let norm = normalize_url(url);
    let (scheme, rest) = norm.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.rsplit_once('@').map_or(auth, |(_, h)| h).trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(format!("{}://{host}", scheme.to_ascii_lowercase()))
}

/// Records a probe's verdict for `url`. `true` = a bounded transport was
/// learned (the link is worth opening again with it).
pub fn note_transport(url: &str, t: Transport) -> bool {
    let n = match t {
        Transport::Bounded { max_request, .. } => Some(max_request),
        Transport::Open | Transport::Refused => None,
    };
    with_transport(|m| {
        if m.len() >= 64 {
            m.clear();
        }
        m.insert(normalize_url(url).into_owned(), n);
    });
    if let Some(origin) = transport_origin(url) {
        with_bounded_hosts(|h| {
            h.retain(|_, v| v.at.elapsed() < BOUNDED_HOST_TTL);
            match t {
                Transport::Bounded { max_request, .. } => {
                    if h.len() >= 64 {
                        h.clear();
                    }
                    h.insert(origin, BoundedHost { max_request, at: std::time::Instant::now(), failures: 0 });
                }
                Transport::Open => {
                    h.remove(&origin);
                }
                Transport::Refused => {}
            }
        });
    }
    n.is_some()
}

/// Records a successful load for `url`: if it opened open-ended (`!bounded`),
/// clears any host-level bounded cache for its origin; if it opened bounded,
/// resets consecutive failures and refreshes the TTL.
pub fn note_transport_loaded(url: &str, bounded: bool) {
    let Some(origin) = transport_origin(url) else { return };
    with_bounded_hosts(|h| {
        if !bounded {
            h.remove(&origin);
        } else if let Some(entry) = h.get_mut(&origin) {
            entry.failures = 0;
            entry.at = std::time::Instant::now();
        }
    });
}

/// Records a failure on `url`: after `BOUNDED_HOST_MAX_FAILURES` consecutive
/// failures on a cached bounded origin, clears the host-level cache.
pub fn note_transport_failed(url: &str) {
    let Some(origin) = transport_origin(url) else { return };
    with_bounded_hosts(|h| {
        let clear = if let Some(entry) = h.get_mut(&origin) {
            entry.failures = entry.failures.saturating_add(1);
            entry.failures >= BOUNDED_HOST_MAX_FAILURES
        } else {
            false
        };
        if clear {
            h.remove(&origin);
        }
    });
}

/// Whether `url` was already probed (it is not probed again).
pub fn transport_probed(url: &str) -> bool {
    with_transport(|m| m.contains_key(normalize_url(url).as_ref()))
}

/// The per-file `loadfile` options for `url`: `curl-max-request-size` for a
/// link (or its cached origin within `BOUNDED_HOST_TTL`) learned to need
/// bounded requests, else none (mpv's own transport).
pub fn file_options(url: &str) -> Option<String> {
    let norm = normalize_url(url);
    if let Some(exact) = with_transport(|m| m.get(norm.as_ref()).copied()) {
        return exact.map(|n| format!("curl-max-request-size={n}"));
    }
    let origin = transport_origin(url)?;
    let max_req = with_bounded_hosts(|h| {
        let hit = h.get(&origin).copied();
        match hit {
            Some(entry) if entry.at.elapsed() < BOUNDED_HOST_TTL => Some(entry.max_request),
            Some(_) => {
                h.remove(&origin);
                None
            }
            None => None,
        }
    });
    max_req.map(|n| format!("curl-max-request-size={n}"))
}

pub use turkostream_sources::is_sensitive_url;

/// What files on each stream host were seen to do, as a ranking hint for links
/// not opened yet. Never the verdict: the open file's ability always comes
/// from mpv (`Seek::from_mpv`), and a link opened in this episode is ranked by
/// its own measurement. A score, not a flag: one file without ranges (a cut
/// transfer, one odd endpoint) does not mark a whole host; two in a row do,
/// and one file served with ranges clears it. Host names only
/// (`stream_caps.json` in the data folder); no path, query or header is stored.
static HOSTS: std::sync::Mutex<Option<std::collections::HashMap<String, i8>>> = std::sync::Mutex::new(None);

/// Score bounds: `known` says "no ranges" at `NO_AT` and below.
const SCORE_MAX: i8 = 3;
const NO_AT: i8 = -2;

fn hosts_path() -> std::path::PathBuf {
    crate::brand::data_dir().join("stream_caps.json")
}

fn with_hosts<R>(f: impl FnOnce(&mut std::collections::HashMap<String, i8>) -> R) -> R {
    let mut g = HOSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let map = g.get_or_insert_with(|| std::fs::read(hosts_path()).ok().map(|b| parse_hosts(&b)).unwrap_or_default());
    f(map)
}

/// Reads the file; the older one-flag form counts as a single observation.
fn parse_hosts(b: &[u8]) -> std::collections::HashMap<String, i8> {
    serde_json::from_slice(b).unwrap_or_else(|_| {
        serde_json::from_slice::<std::collections::HashMap<String, bool>>(b)
            .unwrap_or_default()
            .into_iter()
            .map(|(h, r)| (h, if r { 1 } else { -1 }))
            .collect()
    })
}

/// The score after one more observation of a file on the host.
fn next_score(old: i8, ranged: bool) -> i8 {
    if ranged {
        (old.max(0) + 1).min(SCORE_MAX)
    } else if old > 0 {
        0
    } else {
        (old - 1).max(-SCORE_MAX)
    }
}

/// Host scores waiting to be written, newest only, and the lock that keeps
/// writes in order.
static HOSTS_PENDING: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);
static HOSTS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Writes the newest pending host scores (a later call finds nothing left).
fn flush_hosts() {
    let _w = HOSTS_WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = HOSTS_PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(bytes) = bytes {
        let _ = std::fs::write(hosts_path(), bytes);
    }
}

/// Records one opened file on `host`: served ranges (`true`) or not. Written
/// only on change, off the calling thread (it runs while the first frame is
/// due).
pub fn remember(host: &str, ranged: bool) {
    if host.is_empty() {
        return;
    }
    let changed = with_hosts(|m| {
        let old = m.get(host).copied().unwrap_or(0);
        let new = next_score(old, ranged);
        if m.contains_key(host) && old == new {
            return None;
        }
        // Bounded: hosts come and go with providers.
        if m.len() >= 256 {
            m.clear();
        }
        m.insert(host.to_string(), new);
        serde_json::to_vec(m).ok()
    });
    if let Some(bytes) = changed {
        *HOSTS_PENDING.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bytes);
        crate::bridge::runtime().spawn_blocking(flush_hosts);
    }
}

fn verdict(score: i8) -> Option<bool> {
    if score > 0 {
        Some(true)
    } else if score <= NO_AT {
        Some(false)
    } else {
        None
    }
}

/// `Some(false)` = files on this host repeatedly came without ranges (seek
/// only in buffer); `None` = not known or not settled.
pub fn known(host: &str) -> Option<bool> {
    with_hosts(|m| m.get(host).copied().and_then(verdict))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_headers_follow_cloudstream_and_drop_what_http_cannot_carry() {
        let m: serde_json::Value = serde_json::json!({
            "User-Agent": "UA/1", "referer": "https://map.example/", "X-Num": 5,
            "Bad Name": "x", "X-Inject": "a\r\nHost: evil", "X-Obj": {"a": 1}
        });
        let h = link_headers(m.as_object(), "https://field.example/");
        assert_eq!(h.referer.as_deref(), Some("https://map.example/"), "the map's Referer wins");
        assert!(h.lines.contains(&"User-Agent: UA/1".to_owned()) && h.lines.contains(&"X-Num: 5".to_owned()));
        assert!(!h.lines.iter().any(|l| l.to_ascii_lowercase().starts_with("referer")), "the referrer goes out once");
        let mut r = h.rejected;
        r.sort();
        assert_eq!(r, ["Bad Name", "X-Inject", "X-Obj"]);
        assert_eq!(link_headers(None, " https://field.example/ ").referer.as_deref(), Some("https://field.example/"));
        assert_eq!(link_headers(None, "").referer, None);
    }

    #[test]
    fn op109b_playlist_and_fake_range() {
        assert_eq!(playlist_seek(b"#EXTM3U\n#EXTINF:4,\n", true), Some(false));
        assert_eq!(playlist_seek(b"#EXTM3U\n#EXTINF:4,\n", false), None);
        assert_eq!(playlist_seek(b"#EXTM3U\n#EXT-X-ENDLIST\n", true), Some(true));
        assert_eq!(playlist_seek(b"#EXTM3U\n#EXT-X-STREAM-INF:", true), None);
        assert!(bounded_answer(206, Some("bytes 0-15/32768"), 16, 16384, 16399, Some(32768)).is_none());
    }

    #[test]
    fn content_range_is_parsed_strictly() {
        assert_eq!(content_range("bytes 0-0/1234"), Some((0, 0, Some(1234))));
        assert_eq!(content_range("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(content_range("bytes 5-1/10"), None);
        assert_eq!(content_range("bytes 0-10/10"), None);
        assert_eq!(content_range("items 0-0/10"), None);
        assert_eq!(content_range(""), None);
    }

    #[test]
    fn one_seek_decision_for_resume_and_user_seek() {
        assert_eq!(plan(Seek::Full, 600.0, 0.0, &[]), Target::Go(600.0));
        // Seekable only through the cache: no pretend seek out of the buffer.
        let partial = Seek::from_mpv(true, true);
        assert_eq!(plan(partial, 600.0, 0.0, &[(0.0, 20.0)]), Target::Clamped(19.0));
        assert_eq!(plan(partial, 10.0, 0.0, &[(0.0, 20.0)]), Target::Go(10.0));
        // Served only from the start: a resume far ahead is not sent anywhere
        // reachable-looking; inside the buffer it goes.
        assert_eq!(plan(Seek::CacheOnly, 600.0, 0.0, &[(0.0, 20.0)]), Target::Clamped(19.0));
        assert_eq!(plan(Seek::CacheOnly, 600.0, 0.0, &[]), Target::No);
        assert_eq!(plan(Seek::CacheOnly, 10.0, 0.0, &[(0.0, 20.0)]), Target::Go(10.0));
    }

    /// One-shot HTTP answers by path, for `check_link`.
    fn fixture() -> String {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let mut rd = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                let _ = rd.read_line(&mut line);
                let mut hdrs = String::new();
                loop {
                    let mut h = String::new();
                    if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                        break;
                    }
                    hdrs.push_str(&h.to_ascii_lowercase());
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let resp = match path.as_str() {
                    "/ok206" => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nContent-Range: bytes 0-0/1000\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    "/norange" => "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    "/badrange" => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 500-500/1000\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    "/forbidden" => "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: 4\r\n\r\nnope".to_owned(),
                    "/html" => "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 6\r\n\r\n<html>".to_owned(),
                    "/redir" => "HTTP/1.1 302 Found\r\nLocation: /ok206\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    "/loop" => "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    "/nocontent" => "HTTP/1.1 204 No Content\r\n\r\n".to_owned(),
                    "/short206" => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-15/1000\r\nContent-Length: 16\r\n\r\nxy".to_owned(),
                    "/page206" => "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 0-15/1000\r\nContent-Length: 16\r\n\r\n<!DOCTYPE html>x".to_owned(),
                    "/hls.m3u8" => "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: 8\r\n\r\n#EXTM3U\n".to_owned(),
                    "/bom-hls.m3u8" => "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: 11\r\n\r\n\u{FEFF}#EXTM3U\n".to_owned(),
                    "/dash.mpd" => "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: 78\r\n\r\n<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">".to_owned(),
                    // Another origin (same host, other port is not needed:
                    // `localhost` is another origin than `127.0.0.1`).
                    "/xorigin" => format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/xdest\r\nContent-Length: 0\r\n\r\n"),
                    "/xdest" if !hdrs.contains("authorization") && hdrs.contains("referer: https://site.example/") => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-0/9\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    "/creds" if hdrs.contains("authorization: bearer s3cr3t") => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-0/9\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    // Only with the referrer the link was given (sent once).
                    "/needs-ref" if hdrs.matches("referer: https://site.example/").count() == 1 => "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-0/9\r\nContent-Length: 1\r\n\r\nx".to_owned(),
                    _ => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned(),
                };
                let resp = resp.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1);
                let mut w = c;
                let _ = w.write_all(resp.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn check_link_tells_failures_apart() {
        let base = fixture();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let chk = |p: &str, h: &[String], r: Option<&str>| rt.block_on(check_link(&format!("{base}{p}"), h, r));
        assert_eq!(chk("/ok206", &[], None), Ok(Served::Ranges));
        assert_eq!(chk("/norange", &[], None), Ok(Served::Whole));
        assert_eq!(chk("/redir", &[], None), Ok(Served::Ranges), "a redirect is followed to the media");
        assert!(matches!(chk("/nocontent", &[], None), Err(LinkError::Empty(_))), "204 is not media");
        assert!(matches!(chk("/short206", &[], None), Err(LinkError::EarlyEof(_))), "cut before the announced bytes");
        assert!(matches!(chk("/page206", &[], None), Err(LinkError::NotMedia(_, _))), "a page served as a range");
        assert_eq!(chk("/hls.m3u8", &[], None), Ok(Served::Playlist), "HLS is not judged by single-file ranges");
        assert_eq!(chk("/bom-hls.m3u8", &[], None), Ok(Served::Playlist), "HLS with UTF-8 BOM is recognised");
        assert_eq!(chk("/dash.mpd", &[], None), Ok(Served::Playlist), "DASH MPD manifest is recognised");
        assert!(matches!(chk("/badrange", &[], None), Err(LinkError::BadRange(_))));
        assert!(matches!(chk("/forbidden", &[], None), Err(LinkError::Http(403, _))));
        assert!(matches!(chk("/html", &[], None), Err(LinkError::NotMedia(_, _))));
        assert!(matches!(chk("/loop", &[], None), Err(LinkError::Redirect(_))));
        assert!(matches!(chk("/ok206", &["Bad Name: x".to_owned()], None), Err(LinkError::Header(n)) if n == "Bad Name"));
        assert!(matches!(chk("/ok206", &["noColon".to_owned()], None), Err(LinkError::Header(_))));
        // The link's referrer, once: from the map when it has one.
        let m = serde_json::json!({"Referer": "https://site.example/"});
        let h = link_headers(m.as_object(), "https://other.example/");
        assert_eq!(chk("/needs-ref", &h.lines, h.referer.as_deref()), Ok(Served::Ranges));
        // A hop to another origin keeps the referrer, never a credential.
        let creds = vec!["Authorization: Bearer s3cr3t".to_owned()];
        assert_eq!(chk("/xorigin", &creds, Some("https://site.example/")), Ok(Served::Ranges));
        assert_eq!(chk("/creds", &creds, None), Ok(Served::Ranges), "same origin: the link's own credential goes");
        assert!(matches!(chk("/needs-ref", &[], None), Err(LinkError::Http(403, _))));
        // Errors name hosts only.
        let e = chk("/forbidden?token=s3cr3t", &[], None).unwrap_err().to_string();
        assert!(!e.contains("s3cr3t") && !e.contains("forbidden"), "{e}");
    }

    #[test]
    fn classify_accepts_bom_hls_and_valid_dash_while_rejecting_xml_errors() {
        // HLS with UTF-8 BOM and/or leading whitespace.
        assert_eq!(classify(200, "application/vnd.apple.mpegurl", None, "/a.m3u8", b"\xEF\xBB\xBF#EXTM3U\n", true, "h"), Ok(Served::Playlist));
        assert_eq!(classify(200, "text/plain", None, "/stream", b"  \r\n#EXTM3U\n", true, "h"), Ok(Served::Playlist));
        assert_eq!(classify(200, "application/octet-stream", None, "/stream", b"\xEF\xBB\xBF \n#EXTM3U\n", true, "h"), Ok(Served::Playlist));
        // Valid DASH manifests (16-byte XML prolog probe, full XML + <MPD>, direct <MPD>, BOM + <MPD>).
        assert_eq!(classify(200, "application/dash+xml", None, "/manifest.mpd", b"<?xml version=\"1", false, "h"), Ok(Served::Playlist));
        assert_eq!(classify(200, "application/dash+xml; charset=utf-8", None, "/stream", b"<?xml version=\"1", false, "h"), Ok(Served::Playlist));
        assert_eq!(
            classify(200, "application/xml", None, "/manifest.mpd", b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">", true, "h"),
            Ok(Served::Playlist),
        );
        assert_eq!(classify(200, "application/xml", None, "/stream", b"\xEF\xBB\xBF<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\">", true, "h"), Ok(Served::Playlist));
        // Non-media pages and XML error pages must still be rejected.
        assert!(matches!(classify(200, "application/xml", None, "/v.mp4", b"<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code></Error>", true, "h"), Err(LinkError::NotMedia(_, _))));
        assert!(matches!(classify(200, "application/xml", None, "/m.mpd", b"<?xml version=\"1.0\"?><Error>nope</Error>", true, "h"), Err(LinkError::NotMedia(_, _))));
        assert!(matches!(classify(200, "application/dash+xml", None, "/m.mpd", b"<!DOCTYPE html><html>", true, "h"), Err(LinkError::NotMedia(_, _))));
        assert!(matches!(classify(200, "application/vnd.apple.mpegurl", None, "/a.m3u8", b"\xEF\xBB\xBF<html>nope</html>", true, "h"), Err(LinkError::NotMedia(_, _))));
        assert!(matches!(classify(200, "application/octet-stream", None, "/v.mp4", b"\xEF\xBB\xBF<!DOCTYPE html>", true, "h"), Err(LinkError::NotMedia(_, _))));
    }

    /// A ranged file server with a behaviour per first path segment, counting
    /// requests per path: `open` serves any range, `bounded` refuses
    /// open-ended (and missing) ranges, `denied` refuses everything, `quota`
    /// serves only the first bounded read, `liar` answers the middle with the
    /// start, `resize` answers the middle with another total size.
    fn range_server(file: Option<std::path::PathBuf>) -> (String, std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>) {
        use std::io::{BufRead, BufReader, Read, Seek as _, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::<String, usize>::new()));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (file, hits) = (file.clone(), h2.clone());
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(c.try_clone().unwrap());
                    let mut w = c;
                    loop {
                        let mut line = String::new();
                        if rd.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut range = None;
                        loop {
                            let mut h = String::new();
                            if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                                break;
                            }
                            if let Some(v) = h.to_ascii_lowercase().strip_prefix("range:") {
                                range = Some(v.trim().to_owned());
                            }
                        }
                        let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        let mode = path.trim_start_matches('/').split('/').next().unwrap_or("").to_owned();
                        *hits.lock().unwrap().entry(path.clone()).or_default() += 1;
                        let size = file.as_ref().map_or(100_000, |f| std::fs::metadata(f).unwrap().len());
                        let span = range.as_deref().and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')).and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok())));
                        let refuse = match (mode.as_str(), span) {
                            ("open", Some(_)) => false,
                            ("bounded" | "liar" | "resize", Some((_, Some(_)))) => false,
                            // A few bytes anywhere, never what a player asks for.
                            ("quota", Some((a, Some(b)))) => b - a >= PROBE_BYTES,
                            _ => true,
                        };
                        if refuse {
                            let _ = w.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                            continue;
                        }
                        let (a, b) = span.unwrap();
                        let b = b.unwrap_or(size - 1).min(size - 1);
                        let (shown_a, shown_b, total) = match mode.as_str() {
                            "liar" if a > 0 => (0, b - a, size),
                            "resize" if a > 0 => (a, b, size + 1),
                            _ => (a, b, size),
                        };
                        let len = b - a + 1;
                        let head = format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {shown_a}-{shown_b}/{total}\r\nContent-Length: {len}\r\n\r\n");
                        if w.write_all(head.as_bytes()).is_err() {
                            return;
                        }
                        match &file {
                            Some(f) => {
                                let mut f = std::fs::File::open(f).unwrap();
                                f.seek(std::io::SeekFrom::Start(a)).unwrap();
                                let mut left = len;
                                let mut buf = vec![0u8; 256 * 1024];
                                while left > 0 {
                                    let k = f.read(&mut buf[..left.min(256 * 1024) as usize]).unwrap();
                                    if k == 0 || w.write_all(&buf[..k]).is_err() {
                                        return;
                                    }
                                    left -= k as u64;
                                }
                            }
                            None => {
                                if w.write_all(&vec![7u8; len as usize]).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), hits)
    }

    #[test]
    fn bounded_answers_are_checked_exactly() {
        let ok = Some("bytes 0-15/1000");
        assert_eq!(bounded_answer(206, ok, 16, 0, 15, None), Some(1000));
        assert_eq!(bounded_answer(200, ok, 16, 0, 15, None), None, "a 200 is not a range");
        assert_eq!(bounded_answer(206, None, 16, 0, 15, None), None, "no Content-Range");
        assert_eq!(bounded_answer(206, Some("bytes 0-15/*"), 16, 0, 15, None), None, "unknown total");
        assert_eq!(bounded_answer(206, ok, 15, 0, 15, None), None, "fewer bytes than announced");
        assert_eq!(bounded_answer(206, Some("bytes 0-15/1000"), 16, 500, 515, Some(1000)), None, "another span than asked");
        assert_eq!(bounded_answer(206, Some("bytes 500-515/1001"), 16, 500, 515, Some(1000)), None, "another total");
        assert_eq!(bounded_answer(206, Some("bytes 500-515/1000"), 16, 500, 515, Some(1000)), Some(1000));
        assert_eq!(mid_offset(100_000), Some(49_152));
        assert_eq!(mid_offset(16), None, "no middle in a tiny file");
    }

    #[test]
    fn transport_is_classified_by_answers_with_a_small_budget() {
        let (base, hits) = range_server(None);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let probe = |p: &str| rt.block_on(probe_transport(&format!("{base}{p}"), &[], None, None));
        assert_eq!(probe("/open/a.mkv"), Transport::Open);
        assert_eq!(probe("/bounded/a.mkv"), Transport::Bounded { size: 100_000, max_request: REQUEST_SIZE });
        assert_eq!(probe("/denied/a.mkv"), Transport::Refused, "a refused bounded range is final");
        assert_eq!(probe("/quota/a.mkv"), Transport::Refused, "a few bytes are not enough: a playback-sized range must be served too");
        assert_eq!(probe("/liar/a.mkv"), Transport::Refused, "the middle must be the span asked");
        assert_eq!(probe("/resize/a.mkv"), Transport::Refused, "one total size");
        let h = hits.lock().unwrap().clone();
        assert_eq!(h["/open/a.mkv"], 1, "a server that serves open-ended requests costs one request");
        assert_eq!(h["/denied/a.mkv"], 2, "no retry after a refusal");
        assert!(h.values().all(|n| *n <= 5), "at most five requests: {h:?}");
    }

    #[test]
    fn the_race_learns_a_bounded_host_before_mpv_opens_it() {
        let (base, hits) = range_server(None);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let ask = |p: &str| rt.block_on(probe_seek(&format!("{base}{p}"), &[], None, &Default::default()));
        assert_eq!(ask("/open/race.mkv").unwrap(), Some(true));
        assert_eq!(hits.lock().unwrap()["/open/race.mkv"], 2, "a normal server costs what it did");
        assert_eq!(file_options(&format!("{base}/open/race.mkv")), None);
        assert!(ask("/denied/race.mkv").is_err(), "refused every way");
        assert_eq!(file_options(&format!("{base}/denied/race.mkv")), None);
        assert_eq!(ask("/bounded/race.mkv").unwrap(), Some(true));
        assert_eq!(file_options(&format!("{base}/bounded/race.mkv")), Some(format!("curl-max-request-size={REQUEST_SIZE}")));
    }

    #[test]
    fn a_used_up_allowance_is_named_and_not_asked_again() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/spent.mkv", l.local_addr().unwrap());
        let gone = url.replace("spent", "gone");
        std::thread::spawn(move || for mut c in l.incoming().flatten() {
            let mut b = [0; 4096];
            let n = c.read(&mut b).unwrap_or(0);
            let reason = if b[..n].starts_with(b"GET /gone") { "notFound" } else { "downloadQuotaExceeded" };
            let body = format!(r#"{{"error":{{"errors":[{{"reason":"{reason}"}}],"code":403}}}}"#);
            let _ = write!(c, "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        });
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(matches!(rt.block_on(probe_seek(&url, &[], None, &Default::default())), Err(LinkError::Quota(_))));
        assert!(matches!(rt.block_on(probe_seek(&gone, &[], None, &Default::default())), Err(LinkError::Http(404, _))), "a deleted file behind a 403");
        assert!(transport_probed(&url) && !bounded_only(&url) && file_options(&url).is_none());
    }

    #[test]
    fn probe_after_http_403_skips_open_ended_step_and_negotiates_chunk_size() {
        let (base, hits) = range_server(None);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let tr = rt.block_on(probe_transport(&format!("{base}/bounded/fast403.mkv"), &[], None, Some(Fault::Http(403))));
        assert_eq!(tr, Transport::Bounded { size: 100_000, max_request: REQUEST_SIZE });
        assert_eq!(hits.lock().unwrap()["/bounded/fast403.mkv"], 3, "open-ended bytes=0- step is skipped after Http(403)");

        // Large file (> 4 MiB) where 8 MiB range is rejected -> falls back to 4 MiB;
        // and where 8 MiB range is accepted -> keeps 8 MiB.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let reqs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reqs_srv = reqs.clone();
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            let total: u64 = 16 * 1024 * 1024;
            for c in l.incoming().flatten() {
                let reqs = reqs_srv.clone();
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(c.try_clone().unwrap());
                    let mut w = c;
                    loop {
                        let mut line = String::new();
                        if rd.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut range = String::new();
                        loop {
                            let mut h = String::new();
                            if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                                break;
                            }
                            if let Some(v) = h.to_ascii_lowercase().strip_prefix("range:") {
                                range = v.trim().to_owned();
                            }
                        }
                        let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        reqs.lock().unwrap().push(format!("{path} {range}"));
                        let span = range.strip_prefix("bytes=").and_then(|r| r.split_once('-')).and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)));
                        let Some((a, b)) = span else {
                            let _ = w.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                            continue;
                        };
                        let len = b - a + 1;
                        if path.starts_with("/cap4m") && len > REQUEST_SIZE_FALLBACK || path.starts_with("/quota") && len > 1024 {
                            let _ = w.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                            continue;
                        }
                        let head = format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {a}-{b}/{total}\r\nContent-Length: {len}\r\n\r\n");
                        if w.write_all(head.as_bytes()).is_err() {
                            return;
                        }
                        if len <= 64 {
                            let _ = w.write_all(&vec![7u8; len as usize]);
                        }
                    }
                });
            }
        });
        let base_lg = format!("http://127.0.0.1:{port}");
        assert_eq!(
            rt.block_on(probe_transport(&format!("{base_lg}/cap4m/v.mkv"), &[], None, Some(Fault::Http(403)))),
            Transport::Bounded { size: 16 * 1024 * 1024, max_request: REQUEST_SIZE_FALLBACK }
        );
        assert_eq!(
            rt.block_on(probe_transport(&format!("{base_lg}/cap8m/v.mkv"), &[], None, Some(Fault::Http(403)))),
            Transport::Bounded { size: 16 * 1024 * 1024, max_request: REQUEST_SIZE }
        );
        assert_eq!(rt.block_on(probe_transport(&format!("{base_lg}/quota/v.mkv"), &[], None, Some(Fault::Http(403)))), Transport::Refused);
        let seen = reqs.lock().unwrap();
        assert!(!seen.iter().any(|r| r.ends_with("bytes=0-")), "403 shortcut never sent open-ended bytes=0-: {seen:?}");
    }

    #[test]
    fn bounded_requests_only_for_links_learned_to_need_them() {
        let (b, o, r) = ("https://t.example/b.mkv?x=1", "https://t.example/o.mkv", "https://t.example/r.mkv");
        assert!(!transport_probed(b));
        assert_eq!(file_options(b), None, "never probed: mpv's own transport");
        assert!(note_transport(b, Transport::Bounded { size: 9, max_request: REQUEST_SIZE }));
        assert!(!note_transport(o, Transport::Open));
        assert!(!note_transport(r, Transport::Refused));
        assert_eq!(file_options(b).as_deref(), Some("curl-max-request-size=8388608"));
        assert_eq!(file_options(o), None, "open-ended links keep their transport");
        assert_eq!(file_options(r), None);
        assert!(transport_probed(o) && transport_probed(r), "a link is probed once");
    }

    #[test]
    fn bounded_host_cache_applies_to_sibling_links_and_clears_on_open_or_failures() {
        let ep1 = "https://bounded-cache.example/ep1.mkv";
        let ep2 = "https://bounded-cache.example/ep2.mkv";
        let ep3 = "https://bounded-cache.example/ep3.mkv";
        let other = "https://other-cache.example/ep1.mkv";

        assert_eq!(file_options(ep2), None);
        assert!(note_transport(ep1, Transport::Bounded { size: 100_000, max_request: REQUEST_SIZE }));
        assert!(!transport_probed(ep2), "sibling link is not marked probed");
        assert_eq!(file_options(ep2).as_deref(), Some("curl-max-request-size=8388608"), "sibling link inherits host bounded size");
        assert_eq!(file_options(other), None, "unrelated origin is unaffected");

        // One failure keeps the host cache; a bounded load resets the counter.
        note_transport_failed(ep2);
        assert_eq!(file_options(ep2).as_deref(), Some("curl-max-request-size=8388608"));
        note_transport_loaded(ep2, true);
        note_transport_failed(ep2);
        assert_eq!(file_options(ep2).as_deref(), Some("curl-max-request-size=8388608"), "counter was reset by bounded load");

        // Two consecutive failures clear the host cache.
        note_transport_failed(ep2);
        assert_eq!(file_options(ep2), None, "consecutive failures clear host cache");

        // Re-learn with 4 MiB fallback, then verify open-ended success clears immediately.
        assert!(note_transport(ep1, Transport::Bounded { size: 100_000, max_request: REQUEST_SIZE_FALLBACK }));
        assert_eq!(file_options(ep3).as_deref(), Some("curl-max-request-size=4194304"));
        note_transport_loaded(ep3, false);
        assert_eq!(file_options(ep3), None, "open-ended success clears host cache");

        // Expired TTL (> 30 min) is evicted.
        assert!(note_transport(ep1, Transport::Bounded { size: 100_000, max_request: REQUEST_SIZE }));
        with_bounded_hosts(|h| {
            if let Some(v) = h.get_mut("https://bounded-cache.example") {
                v.at = std::time::Instant::now() - BOUNDED_HOST_TTL - std::time::Duration::from_secs(1);
            }
        });
        assert_eq!(file_options(ep3), None, "expired host cache entry is ignored");
    }

    #[tokio::test]
    async fn b21_only_exact_distant_ranges_permit_verification() {
        let (base,_) = range_server(None);
        for mode in ["open","bounded","liar","resize","refuse"] {
            let ctx = crate::services::fusion::HttpCtx::from_pairs(&format!("{base}/{mode}/x"),[],None);
            assert_eq!(fusion_tail_range(&ctx,100_000).await,matches!(mode,"open"|"bounded"),"{mode}");
        }
    }

    /// libmpv (the shipped build, libcurl backend) against a server that
    /// refuses open-ended ranges: opened as is it fails; with the per-file
    /// option it plays and seeks out of the buffer both ways; the option does
    /// not outlive the file, and a normal ranged file still opens open-ended.
    #[test]
    #[ignore = "needs libmpv next to the test exe and ffmpeg; local HTTP"]
    fn live_bounded_range_transport() {
        use crate::mpv::player::MpvPlayer;
        use std::time::{Duration, Instant};
        let file = crate::services::fusion::live::media().join("main.mkv");
        let (base, hits) = range_server(Some(file));
        let m = MpvPlayer::new(None).expect("libmpv");
        for (k, v) in [("vo", "null"), ("ao", "null"), ("demuxer-max-bytes", "2MiB"), ("demuxer-max-back-bytes", "1MiB")] {
            m.set::<&str>(k, v).unwrap();
        }
        let started = |url: &str, opts: Option<&str>| -> bool {
            match opts {
                Some(o) => m.command(&["loadfile", url, "replace", "-1", o]).unwrap(),
                None => m.command(&["loadfile", url, "replace"]).unwrap(),
            }
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(15) {
                let _ = m.wait_event(0.05);
                if m.get::<f64>("time-pos").unwrap_or(0.0) > 0.3 {
                    return true;
                }
                if m.get_property_string("idle-active").is_ok_and(|v| v == "yes") && t.elapsed() > Duration::from_secs(2) {
                    return false;
                }
            }
            false
        };
        let landed = |target: f64| {
            m.command(&["seek", &target.to_string(), "absolute"]).unwrap();
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(10) {
                let _ = m.wait_event(0.05);
                let p = m.get::<f64>("time-pos").unwrap_or(-1.0);
                if (p - target).abs() < 3.0 && p > target + 0.2 {
                    return (p, t.elapsed().as_secs_f64());
                }
            }
            (m.get::<f64>("time-pos").unwrap_or(-1.0), 99.0)
        };
        let dur = |m: &MpvPlayer| m.get::<f64>("duration").unwrap_or(0.0);
        assert!(!started(&format!("{base}/bounded/main.mkv"), None), "open-ended request refused: no playback");
        let url = format!("{base}/bounded/main.mkv?2");
        assert!(note_transport(&url, Transport::Bounded { size: 1, max_request: REQUEST_SIZE }));
        let o = file_options(&url).unwrap();
        assert!(started(&url, Some(&o)), "bounded requests play");
        assert_eq!(m.get_property_string("curl-max-request-size").unwrap(), REQUEST_SIZE.to_string());
        assert_eq!(m.get_property_string("seekable").unwrap(), "yes");
        let far = (dur(&m) * 0.8).floor();
        let (at, s) = landed(far);
        println!("bounded: seek {far} -> {at:.2} in {s:.2}s");
        assert!((at - far).abs() < 3.0, "far seek out of the buffer lands: {at}");
        let (at, s) = landed(5.0);
        println!("bounded: seek back 5 -> {at:.2} in {s:.2}s");
        assert!((at - 5.0).abs() < 3.0, "back seek out of the buffer lands: {at}");
        assert!(started(&format!("{base}/open/main.mkv"), None), "a normal ranged file opens");
        assert_eq!(m.get_property_string("curl-max-request-size").unwrap(), "0", "the option ended with its file");
        m.command(&["stop"]).ok();
        let h = hits.lock().unwrap().clone();
        println!("requests: {h:?}");
    }

    #[test]
    fn one_file_does_not_mark_a_host() {
        // A host is "no ranges" only after two such files in a row.
        let s1 = next_score(0, false);
        assert_eq!(verdict(s1), None);
        let s2 = next_score(s1, false);
        assert_eq!(verdict(s2), Some(false));
        // One file served with ranges clears it at once.
        assert_eq!(verdict(next_score(s2, true)), Some(true));
        // A ranged host is not condemned by one odd file.
        assert_eq!(verdict(next_score(next_score(0, true), false)), None);
        // Bounded both ways.
        assert_eq!((0..10).fold(0, |s, _| next_score(s, false)), -SCORE_MAX);
        assert_eq!((0..10).fold(0, |s, _| next_score(s, true)), SCORE_MAX);
        // Older file: one flag = one observation.
        let m = parse_hosts(br#"{"a":false,"b":true}"#);
        assert_eq!(verdict(m["a"]), None);
        assert_eq!(verdict(m["b"]), Some(true));
    }

    #[test]
    fn mpv_flags_map_to_seek_ability() {
        assert_eq!(Seek::from_mpv(true, false), Seek::Full);
        assert_eq!(Seek::from_mpv(true, true), Seek::CacheOnly, "partially-seekable is cache access only");
        assert_eq!(Seek::from_mpv(false, false), Seek::CacheOnly);
    }

    #[test]
    fn cache_only_seeks_stay_inside_the_buffer() {
        let r = [(0.0, 300.0)];
        assert_eq!(plan_cached(120.0, 200.0, &r), Target::Go(120.0));
        assert_eq!(plan_cached(900.0, 200.0, &r), Target::Clamped(299.0));
        assert_eq!(plan_cached(-5.0, 200.0, &r), Target::Clamped(0.0));
        // Already at the edge: nothing to do, and no pretend seek.
        assert_eq!(plan_cached(900.0, 299.2, &r), Target::No);
        assert_eq!(plan_cached(10.0, 0.0, &[]), Target::No);
        // Disjoint ranges (after an earlier cached seek): any of them is
        // reachable, and the edge nearest the target wins.
        let r2 = [(0.0, 60.0), (100.0, 200.0)];
        assert_eq!(plan_cached(500.0, 150.0, &r2), Target::Clamped(199.0));
        assert_eq!(plan_cached(30.0, 150.0, &r2), Target::Go(30.0));
        assert_eq!(plan_cached(500.0, 30.0, &r2), Target::Clamped(199.0));
        assert_eq!(plan_cached(85.0, 30.0, &r2), Target::Clamped(100.0));
        assert_eq!(plan_cached(70.0, 30.0, &r2), Target::Clamped(59.0));
    }

    #[test]
    fn sensitive_urls_are_recognised() {
        assert!(is_sensitive_url("https://play2.example.top/m.m3u8?token=abc&x=1"));
        assert!(is_sensitive_url("https://cdn.example/v.mp4?X-Amz-Signature=1&X-Amz-Credential=2"));
        assert!(is_sensitive_url("https://user:pw@host.example/v.mkv"));
        assert!(is_sensitive_url("https://h.example/v.mp4?st=abc&e=123"));
        assert!(!is_sensitive_url("https://pixeldrain.dev/api/file/abc"));
        assert!(!is_sensitive_url("https://h.example/v.mp4?quality=1080"));
        assert!(!is_sensitive_url("local/a?token=1.mkv"));
    }

    #[test]
    fn host_only_is_kept() {
        assert_eq!(host_of("https://user:pw@cdn.example.com:8443/a/b.mkv?token=x"), "cdn.example.com:8443");
        assert_eq!(host_of("https://x.example/p?sig=1"), "x.example");
        assert_eq!(host_of("C:/v.mkv"), "C:");
    }

    #[test]
    fn urls_with_raw_spaces_are_escaped_once() {
        assert_eq!(normalize_url("https://w.example/x/Film (2023) [DDP 5.1].mkv"), "https://w.example/x/Film%20(2023)%20[DDP%205.1].mkv");
        // Already valid: untouched, escapes and query kept byte for byte.
        let ok = "https://cdn.example/a%20b.mkv?token=a%2Fb&x=1";
        assert!(matches!(normalize_url(ok), std::borrow::Cow::Borrowed(_)));
        assert_eq!(normalize_url("https://x.example/ç.mkv"), "https://x.example/%C3%A7.mkv");
    }

    #[test]
    fn transport_faults_are_told_apart() {
        // Lines as libmpv's curl stream and ffmpeg log them (seen live in
        // `live_startup_faults`).
        assert_eq!(fault_of("[curl] HTTP error 403"), Some(Fault::Http(403)));
        assert_eq!(fault_of("[ffmpeg] http: HTTP error 404 Not Found"), Some(Fault::Http(404)));
        assert_eq!(fault_of("[ffmpeg] Server returned 403 Forbidden (access denied)"), Some(Fault::Http(403)));
        assert_eq!(fault_of("[curl] Server sent back unexpected reply with offset 7371843 (expected 7371844)"), Some(Fault::BadRange));
        assert_eq!(fault_of("[curl] transfer failed: Transferred a partial file"), Some(Fault::EarlyEof));
        assert_eq!(fault_of("[curl] Server sent back no data at offset 4194304"), Some(Fault::EarlyEof));
        assert_eq!(fault_of("[curl] transfer failed: Empty reply from server"), Some(Fault::EarlyEof));
        assert_eq!(fault_of("[curl] Server ignored range request at offset 4194304"), Some(Fault::BadRange));
        assert_eq!(fault_of("[curl] transfer failed: Failure when receiving data from the peer"), Some(Fault::Net));
        assert_eq!(fault_of("[curl] transfer failed: Timeout was reached"), Some(Fault::Net));
        assert_eq!(fault_of("[ffmpeg] http: Stream ends prematurely at 100, should be 200"), Some(Fault::EarlyEof));
        assert_eq!(fault_of("[cplayer] Failed to recognize file format."), Some(Fault::NotMedia));
        assert_eq!(fault_of("[curl] transfer failed: Couldn't connect to server: Connection refused"), Some(Fault::Net));
        // A demuxer's own "partial file" on a linear stream is not the server
        // closing early.
        assert_eq!(fault_of("[ffmpeg/demuxer] mov: stream 0, offset 0x2c: partial file"), None);
        assert_eq!(fault_of("[ytdl_hook] youtube-dl failed: not found"), None);
        assert_eq!(fault_of_end(-17), Some(Fault::NotMedia));
        assert_eq!(fault_of_end(-13), None);
    }

    #[test]
    fn ranges_parse() {
        let s = r#"{"seekable-ranges":[{"start":1.5,"end":40.0}],"eof-cached":false}"#;
        assert_eq!(ranges(s), vec![(1.5, 40.0)]);
        assert!(ranges("x").is_empty());
    }

    /// OP05H.2 live: libmpv over the fixture server. A server that answers
    /// ranges with 206 is `Full` and a far seek lands there; one that ignores
    /// ranges (always 200 from byte 0) is not `Full` (mpv reports it unseekable
    /// or only partially seekable) and is planned inside the cache only.
    #[test]
    #[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
    fn live_seek_ability_206_and_no_range() {
        use crate::mpv::player::MpvPlayer;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::time::{Duration, Instant};
        let ranged = crate::services::fusion::live::server().url("main.mkv");
        let file = crate::services::fusion::live::media().join("main.mkv");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let plain = format!("http://127.0.0.1:{}/main.mkv", l.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let file = file.clone();
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(c.try_clone().unwrap());
                    loop {
                        let mut h = String::new();
                        if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                            break;
                        }
                    }
                    let mut f = std::fs::File::open(&file).unwrap();
                    let len = f.metadata().unwrap().len();
                    let mut w = c;
                    let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").as_bytes());
                    let mut buf = vec![0u8; 64 * 1024];
                    // ~4 MB/s: the cache fills, but not all at once.
                    while let Ok(n) = f.read(&mut buf) {
                        if n == 0 || w.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                });
            }
        });
        let m = MpvPlayer::new(None).expect("libmpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        let yes = |p: &str| m.get_property_string(p).is_ok_and(|v| v == "yes");
        let open = |url: &str| {
            m.command(&["loadfile", url, "replace"]).unwrap();
            let t = Instant::now();
            while m.get::<f64>("time-pos").unwrap_or(0.0) <= 0.3 {
                let _ = m.wait_event(0.05);
                assert!(t.elapsed() < Duration::from_secs(20), "did not start");
            }
        };
        // Paused: the reading is where the seek landed, not where playback
        // drifted to while waiting.
        let landed = |target: f64| {
            m.set::<&str>("pause", "yes").unwrap();
            m.command(&["seek", &target.to_string(), "absolute"]).unwrap();
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                let _ = m.wait_event(0.05);
            }
            m.get::<f64>("time-pos").unwrap_or(-1.0)
        };
        open(&ranged);
        let cap = Seek::from_mpv(yes("seekable"), yes("partially-seekable"));
        println!("206 server: seekable={} partially={} -> {cap:?}", yes("seekable"), yes("partially-seekable"));
        assert_eq!(cap, Seek::Full);
        assert_eq!(plan(cap, 100.0, 1.0, &[]), Target::Go(100.0));
        let at = landed(100.0);
        println!("206 seek to 100 -> {at:.2}");
        assert!((at - 100.0).abs() < 6.0, "a real ranged seek lands: {at}");

        m.set::<&str>("pause", "no").unwrap();
        open(&plain);
        std::thread::sleep(Duration::from_secs(2));
        let cap = Seek::from_mpv(yes("seekable"), yes("partially-seekable"));
        let r = ranges(&m.get_property_string("demuxer-cache-state").unwrap_or_default());
        let pos = m.get::<f64>("time-pos").unwrap_or(0.0);
        println!("no-range server: seekable={} partially={} -> {cap:?}; at {pos:.1}, ranges {r:?}", yes("seekable"), yes("partially-seekable"));
        assert_eq!(cap, Seek::CacheOnly, "seekable only through the cache");
        let end = r.iter().map(|x| x.1).fold(0.0, f64::max);
        assert!(end < 140.0, "the fixture must not be fully cached yet: {end}");
        // Out of the buffer: never sent to mpv as is.
        assert!(matches!(plan(cap, 140.0, pos, &r), Target::Clamped(t) if t <= end) || plan(cap, 140.0, pos, &r) == Target::No);
        // Inside the buffer: served from memory.
        let inside = (pos + end) / 2.0;
        assert_eq!(plan(cap, inside, pos, &r), Target::Go(inside));
        let at = landed(inside);
        println!("cached seek to {inside:.1} -> {at:.2}");
        assert!((at - inside).abs() < 3.0);
        m.command(&["stop"]).ok();
    }

    /// Live diagnosis of a provider's links (not run by default): resolves one
    /// title through the sandboxed engine, then for every link asks the server
    /// for a mid-file byte range and opens it headless in mpv to read its seek
    /// flags and try a seek. Only hosts are printed.
    ///
    /// `TURKOSTREAM_PROBE_DATA` = a data dir holding `plugins/<file>.cs3`,
    /// `TURKOSTREAM_PROBE_PLUGIN` = that file name, `TURKOSTREAM_PROBE_Q`
    /// = search text, optional `TURKOSTREAM_PROBE_ITEM` = result index.
    #[test]
    #[ignore = "live: provider, network and libmpv"]
    fn live_link_probe() {
        use crate::mpv::player::MpvPlayer;
        use serde_json::{json, Value};
        use std::time::{Duration, Instant};
        let data = std::path::PathBuf::from(std::env::var("TURKOSTREAM_PROBE_DATA").unwrap());
        let plugin = data.join("plugins").join(std::env::var("TURKOSTREAM_PROBE_PLUGIN").unwrap());
        let q = std::env::var("TURKOSTREAM_PROBE_Q").unwrap();
        let item: usize = std::env::var("TURKOSTREAM_PROBE_ITEM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let links: Vec<Value> = rt.block_on(async {
            let eng = crate::engine::Engine::new(&data);
            let info = eng.plugin_info(&plugin).await.expect("plugin");
            let prov = info["providers"][0]["name"].as_str().unwrap().to_string();
            let t = |extra: Value| {
                let mut b = json!({ "provider": prov, "plugin": plugin.to_string_lossy() });
                b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                b
            };
            let s = eng.call(Some(&plugin), "search", t(json!({ "query": q, "page": 1 }))).await.expect("search");
            let it = &s["items"][item];
            println!("item: {} ({})", it["name"], it["type"]);
            let url = it["url"].as_str().unwrap().to_string();
            let d = eng.call(Some(&plugin), "load", t(json!({ "url": url }))).await.expect("load");
            let data = match std::env::var("TURKOSTREAM_PROBE_EP").ok().and_then(|v| v.parse::<usize>().ok()) {
                Some(i) => {
                    let e = &d["episodes"][i];
                    println!("episode[{i}]: name={} season={} episode={} (of {})", e["name"], e["season"], e["episode"], d["episodes"].as_array().map_or(0, Vec::len));
                    e["data"].as_str().expect("episode data").to_string()
                }
                None => crate::bridge::health::links_data(&d, &url).expect("links data"),
            };
            let l = eng.call(Some(&plugin), "loadLinks", t(json!({ "data": data, "timeoutMs": 30000 }))).await.expect("links");
            eng.shutdown().await;
            l["links"].as_array().cloned().unwrap_or_default()
        });
        println!("{} links", links.len());
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(10)).timeout(Duration::from_secs(20)).build().unwrap();
        let m = MpvPlayer::new(None).expect("mpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.request_log_messages("warn").ok();
        let only: Option<Vec<usize>> = std::env::var("TURKOSTREAM_PROBE_ONLY").ok().map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect());
        for (i, l) in links.iter().enumerate() {
            if only.as_ref().is_some_and(|o| !o.contains(&i)) {
                continue;
            }
            if std::env::var("TURKOSTREAM_PROBE_NAME").is_ok_and(|n| !l["name"].as_str().unwrap_or("").contains(&n)) {
                continue;
            }
            let url = l["url"].as_str().unwrap_or_default();
            let hdrs: Vec<(String, String)> = l["headers"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
            let referer = l["referer"].as_str().unwrap_or_default();
            println!("\n#{i} {} | src={} q={} type={} host={} hdr-keys={:?} referer-host={}", l["name"], l["source"], l["quality"], l["type"], host_of(url), hdrs.iter().map(|h| &h.0).collect::<Vec<_>>(), host_of(referer));
            if !url.starts_with("http") {
                continue;
            }
            // TURKOSTREAM_PROBE_SEQ = ordered requests on this one link, e.g. `r:bytes=0-15,c:bytes=0-15,m`
            // (r = reqwest, c = curl.exe, m = mpv open; range `none` = plain GET; headers only are read).
            let seq = std::env::var("TURKOSTREAM_PROBE_SEQ").ok();
            if let Some(seq) = &seq {
                for step in seq.split(',') {
                    let (kind, rest) = step.split_once(':').unwrap_or((step, ""));
                    // Optional `@user-agent` after the range.
                    let (range, ua) = rest.split_once('@').map_or((rest, None), |(r, u)| (r, Some(u)));
                    if kind == "m" {
                        break;
                    }
                    let t = Instant::now();
                    let line = if kind == "r" {
                        rt.block_on(async {
                            let mut rq = client.get(normalize_url(url).as_ref());
                            if let Some(u) = ua {
                                rq = rq.header("User-Agent", u);
                            }
                            if range != "none" {
                                rq = rq.header("Range", range);
                            }
                            for (k, v) in &hdrs {
                                rq = rq.header(k, v);
                            }
                            if !referer.is_empty() {
                                rq = rq.header("Referer", referer);
                            }
                            match rq.send().await {
                                Ok(r) => format!("status={} content-range={:?} len={:?} accept-ranges={:?}", r.status().as_u16(), r.headers().get("content-range").and_then(|v| v.to_str().ok()), r.content_length(), r.headers().get("accept-ranges").and_then(|v| v.to_str().ok())),
                                Err(e) => format!("ERR {}", e.without_url()),
                            }
                        })
                    } else {
                        let mut c = std::process::Command::new("curl.exe");
                        c.args(["-s", "-L", "-m", "8", "-D", "-", "-o", "NUL"]);
                        if range != "none" {
                            c.args(["-H", &format!("Range: {range}")]);
                        }
                        if let Some(u) = ua {
                            c.args(["-A", u]);
                        }
                        for (k, v) in &hdrs {
                            c.args(["-H", &format!("{k}: {v}")]);
                        }
                        if !referer.is_empty() {
                            c.args(["-e", referer]);
                        }
                        c.arg(normalize_url(url).as_ref());
                        match c.output() {
                            Ok(o) => {
                                let h = String::from_utf8_lossy(&o.stdout);
                                let st = h.lines().rev().find(|l| l.starts_with("HTTP/")).unwrap_or("-").to_string();
                                let cr = h.lines().rev().find(|l| l.to_lowercase().starts_with("content-range")).unwrap_or("").trim().to_string();
                                format!("{st} {cr} (curl exit {})", o.status.code().unwrap_or(-1))
                            }
                            Err(e) => format!("ERR {e}"),
                        }
                    };
                    println!("  seq {step}: {line} [{:.1}s]", t.elapsed().as_secs_f32());
                }
                if !seq.split(',').any(|x| x == "m") {
                    continue;
                }
            }
            if seq.is_none() {
            // HTTP: first byte, then a byte in the middle.
            let (st0, len, ar, ct, fin) = rt.block_on(async {
                let mut rq = client.get(url).header("Range", "bytes=0-0");
                for (k, v) in &hdrs {
                    rq = rq.header(k, v);
                }
                if !referer.is_empty() {
                    rq = rq.header("Referer", referer);
                }
                match rq.send().await {
                    Ok(r) => {
                        let h = r.headers();
                        let g = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        let total = g("content-range").rsplit('/').next().and_then(|x| x.parse::<u64>().ok());
                        let (st, fin) = (r.status().as_u16(), host_of(r.url().as_str()));
                        let (ar, ct) = (g("accept-ranges"), g("content-type"));
                        if st >= 400 {
                            let body = r.text().await.unwrap_or_default();
                            let txt: String = body.split('<').map(|x| x.split_once('>').map_or(x, |(_, t)| t)).collect::<Vec<_>>().join(" ").split_whitespace().filter(|w| !w.contains("://")).collect::<Vec<_>>().join(" ");
                            println!("  body: {}", txt.chars().take(240).collect::<String>());
                        }
                        (st, total, ar, ct, fin)
                    }
                    Err(e) => (0, None, String::new(), format!("ERR {}", e.without_url()), String::new()),
                }
            });
            println!("  http range0: status={st0} total={len:?} accept-ranges={ar:?} ct={ct:?} final-host={fin}");
            if let Some(n) = len {
                let mid = n / 2;
                let st = rt.block_on(async {
                    let mut rq = client.get(url).header("Range", format!("bytes={mid}-{}", mid + 1));
                    for (k, v) in &hdrs {
                        rq = rq.header(k, v);
                    }
                    if !referer.is_empty() {
                        rq = rq.header("Referer", referer);
                    }
                    rq.send().await.map(|r| (r.status().as_u16(), r.headers().get("content-range").and_then(|v| v.to_str().ok()).unwrap_or("").to_string())).unwrap_or((0, String::new()))
                });
                println!("  http mid-range: {st:?}");
            }
            }
            // mpv.
            m.command(&["change-list", "http-header-fields", "clr", ""]).ok();
            for (k, v) in &hdrs {
                m.command(&["change-list", "http-header-fields", "append", &format!("{k}: {v}")]).ok();
            }
            m.set::<&str>("referrer", referer).ok();
            m.command(&["loadfile", &normalize_url(url), "replace"]).unwrap();
            let t0 = Instant::now();
            let mut loaded = false;
            let mut failed = false;
            while t0.elapsed() < Duration::from_secs(45) {
                let ev = m.wait_event(0.25);
                match ev.event_id {
                    crate::mpv::types::MPV_EVENT_FILE_LOADED => {
                        loaded = true;
                        break;
                    }
                    crate::mpv::types::MPV_EVENT_END_FILE => {
                        let ef = unsafe { &*(ev.data as *const crate::mpv::types::MpvEventEndFile) };
                        if ef.reason == crate::mpv::types::MPV_END_FILE_REASON_ERROR {
                            println!("  mpv end-file error {}", ef.error);
                            failed = true;
                            break;
                        }
                    }
                    crate::mpv::types::MPV_EVENT_LOG_MESSAGE => {
                        let lm = unsafe { &*(ev.data as *const crate::mpv::types::MpvEventLogMessage) };
                        let txt = unsafe { std::ffi::CStr::from_ptr(lm.text) }.to_string_lossy();
                        let pre = unsafe { std::ffi::CStr::from_ptr(lm.prefix) }.to_string_lossy();
                        let txt: String = txt.split_whitespace().map(|w| if w.contains("://") { host_of(w) } else { w.to_string() }).collect::<Vec<_>>().join(" ");
                        println!("  mpv[{pre}] {txt}");
                    }
                    _ => {}
                }
            }
            if !loaded {
                println!("  mpv: not loaded after {:?} (failed={failed})", t0.elapsed());
                continue;
            }
            let p = |k: &str| m.get_property_string(k).unwrap_or_else(|_| "-".into());
            println!(
                "  mpv loaded in {:?}: seekable={} partially={} via-network={} format={} duration={} vcodec={} {}x{}",
                t0.elapsed(),
                p("seekable"),
                p("partially-seekable"),
                p("demuxer-via-network"),
                p("file-format"),
                p("duration"),
                p("video-codec"),
                p("video-params/w"),
                p("video-params/h")
            );
            std::thread::sleep(Duration::from_secs(4));
            // What a cache dump for a preview costs the main player (it holds mpv's core).
            {
                let pos: f64 = p("time-pos").parse().unwrap_or(0.0);
                let f = std::env::temp_dir().join(format!("ks-thumb-{}.mkv", std::process::id()));
                let t = Instant::now();
                let dumped = m.command(&["dump-cache", &format!("{:.2}", pos + 5.0), &format!("{:.2}", pos + 9.0), &f.to_string_lossy()]);
                let size = std::fs::metadata(&f).map(|x| x.len()).unwrap_or(0);
                println!("  thumb(cache dump): ok={:?} held={:?} size={size}", dumped.is_ok(), t.elapsed());
                let _ = std::fs::remove_file(&f);
            }
            if p("seekable") == "no" {
                // Do demuxer limits apply at runtime? Shrink the forward cache and watch.
                let fw0 = p("demuxer-cache-state");
                m.set::<&str>("demuxer-max-bytes", "8MiB").ok();
                std::thread::sleep(Duration::from_secs(3));
                let fwb = |s: &str| serde_json::from_str::<Value>(s).ok().and_then(|v| v["fw-bytes"].as_u64()).unwrap_or(0);
                println!("  runtime limit: fw-bytes {} -> {}", fwb(&fw0), fwb(&p("demuxer-cache-state")));
                m.set::<&str>("demuxer-max-bytes", "150MiB").ok();
                // Back buffer: shrink at runtime, play on, see whether the start of the range is pruned.
                let r0 = ranges(&p("demuxer-cache-state"));
                m.set::<&str>("demuxer-max-back-bytes", "1MiB").ok();
                std::thread::sleep(Duration::from_secs(8));
                println!("  back 1MiB: ranges {r0:?} -> {:?} at {}", ranges(&p("demuxer-cache-state")), p("time-pos"));
                m.set::<&str>("demuxer-max-back-bytes", "768MiB").ok();
                let r1 = ranges(&p("demuxer-cache-state"));
                std::thread::sleep(Duration::from_secs(8));
                println!("  back 768MiB: ranges {r1:?} -> {:?} at {}", ranges(&p("demuxer-cache-state")), p("time-pos"));
                let r = ranges(&p("demuxer-cache-state"));
                let pos: f64 = p("time-pos").parse().unwrap_or(0.0);
                if let Some((_, b)) = r.first() {
                    let tgt = (pos + b) / 2.0;
                    m.command(&["seek", &format!("{tgt:.1}"), "absolute"]).ok();
                    std::thread::sleep(Duration::from_millis(800));
                    println!("  cached seek {pos:.1} -> {tgt:.1}: now {}", p("time-pos"));
                }
            }
            let dur: f64 = p("duration").parse().unwrap_or(0.0);
            let before: f64 = p("time-pos").parse().unwrap_or(0.0);
            let target = if dur > 0.0 { dur * 0.5 } else { before + 600.0 };
            let r = m.command(&["seek", &format!("{target:.1}"), "absolute+keyframes"]);
            let t1 = Instant::now();
            let mut restarted = false;
            while t1.elapsed() < Duration::from_secs(20) {
                let ev = m.wait_event(0.25);
                if ev.event_id == crate::mpv::types::MPV_EVENT_PLAYBACK_RESTART {
                    restarted = true;
                    break;
                }
                if ev.event_id == crate::mpv::types::MPV_EVENT_LOG_MESSAGE {
                    let lm = unsafe { &*(ev.data as *const crate::mpv::types::MpvEventLogMessage) };
                    let txt = unsafe { std::ffi::CStr::from_ptr(lm.text) }.to_string_lossy();
                    if !txt.contains("://") {
                        println!("  mpv: {}", txt.trim());
                    }
                }
            }
            println!("  seek {before:.1} -> {target:.1}: cmd={:?} restart={restarted} in {:?}, now {} cache={}", r.is_ok(), t1.elapsed(), p("time-pos"), p("demuxer-cache-state").chars().take(160).collect::<String>());
        }
        m.command(&["stop"]).ok();
    }

    /// OP05H.2 live: what libmpv itself reports when an open fails at the
    /// HTTP, demux or stream level, from a local fixture (not a provider).
    /// Each case's error line, end code and the startup stage must tell the
    /// failures apart without an extra request of our own.
    #[test]
    #[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
    fn live_startup_faults() {
        use crate::mpv::player::MpvPlayer;
        use crate::mpv::types::{MpvEventEndFile, MpvEventLogMessage, MpvEventStartFile, MPV_EVENT_END_FILE, MPV_EVENT_LOG_MESSAGE, MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_START_FILE};
        use std::io::{BufRead, BufReader, Write};
        use std::time::{Duration, Instant};
        let media = crate::services::fusion::live::media();
        let video = std::fs::read(media.join("main.mkv")).unwrap();
        let audio = std::fs::read(media.join("dub_offset.m4a")).unwrap();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (video, audio) = (video.clone(), audio.clone());
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(c.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = rd.read_line(&mut line);
                    loop {
                        let mut h = String::new();
                        if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
                            break;
                        }
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let mut w = c;
                    let head = |status: &str, ty: &str, extra: &str, len: usize| format!("HTTP/1.1 {status}\r\nContent-Type: {ty}\r\nContent-Length: {len}\r\n{extra}Connection: close\r\n\r\n");
                    match path.as_str() {
                        "/forbidden" => {
                            let body = "<html>denied</html>";
                            let _ = w.write_all((head("403 Forbidden", "text/html", "", body.len()) + body).as_bytes());
                        }
                        "/html" => {
                            let body = "<!DOCTYPE html><html><head><title>x</title></head><body>not a video</body></html>".repeat(40);
                            let _ = w.write_all((head("200 OK", "text/html; charset=utf-8", "", body.len()) + &body).as_bytes());
                        }
                        // Claims bytes from the middle, sends the file's start.
                        "/badrange.mkv" => {
                            let n = video.len();
                            let _ = w.write_all(head("206 Partial Content", "video/x-matroska", &format!("Content-Range: bytes {}-{}/{n}\r\n", n / 2, n - 1), n - n / 2).as_bytes());
                            let _ = w.write_all(&video[..n - n / 2]);
                        }
                        // Promises the whole file, closes after the first 15%.
                        "/early.mkv" => {
                            let _ = w.write_all(head("200 OK", "video/x-matroska", "", video.len()).as_bytes());
                            let _ = w.write_all(&video[..video.len() * 15 / 100]);
                        }
                        "/audio_linear.m4a" => {
                            let _ = w.write_all(head("200 OK", "audio/mp4", "", audio.len()).as_bytes());
                            let _ = w.write_all(&audio);
                        }
                        "/ok.mkv" => {
                            let _ = w.write_all(head("200 OK", "video/x-matroska", "", video.len()).as_bytes());
                            let _ = w.write_all(&video);
                        }
                        _ => {
                            let _ = w.write_all(head("404 Not Found", "text/plain", "", 0).as_bytes());
                        }
                    }
                });
            }
        });
        let m = MpvPlayer::new(None).expect("libmpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.request_log_messages("warn").unwrap();
        let g = |p: &str| m.get_property_string(p).unwrap_or_default();
        let mut seen = vec![];
        // The audio-only file from the ranged fixture: a linear 200 m4a with its
        // index at the end cannot start at all.
        let audio_url = crate::services::fusion::live::server().url("dub_offset.m4a");
        for case in ["forbidden", "html", "badrange.mkv", "early.mkv", "audio.m4a", "ok.mkv"] {
            let url = if case == "audio.m4a" { audio_url.clone() } else { format!("http://127.0.0.1:{port}/{case}") };
            m.command(&["loadfile", &url, "replace"]).unwrap();
            let (t, mut lines, mut end, mut restart_pts, mut entry) = (Instant::now(), vec![], None, None, -1);
            while t.elapsed() < Duration::from_secs(6) && end.is_none() {
                let e = m.wait_event(0.05);
                match e.event_id {
                    MPV_EVENT_START_FILE if !e.data.is_null() => entry = unsafe { (*(e.data as *const MpvEventStartFile)).playlist_entry_id },
                    // Lines before this case's start belong to the one before.
                    MPV_EVENT_LOG_MESSAGE if !e.data.is_null() && entry >= 0 => {
                        let lm = unsafe { &*(e.data as *const MpvEventLogMessage) };
                        let s = |p: *const std::ffi::c_char| unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().trim().to_owned();
                        lines.push(format!("{} [{}] {}", s(lm.level), s(lm.prefix), s(lm.text)));
                    }
                    MPV_EVENT_PLAYBACK_RESTART if restart_pts.is_none() && entry >= 0 => restart_pts = m.get::<f64>("time-pos").ok(),
                    MPV_EVENT_END_FILE if !e.data.is_null() => {
                        let ef = unsafe { &*(e.data as *const MpvEventEndFile) };
                        if ef.playlist_entry_id == entry {
                            end = Some((ef.reason, ef.error));
                        }
                    }
                    _ => {}
                }
                if case.starts_with("ok") || case.starts_with("audio") {
                    if restart_pts.is_some() && m.get::<f64>("time-pos").unwrap_or(0.0) > restart_pts.unwrap() + 0.5 {
                        break;
                    }
                }
            }
            let pts_moved = restart_pts.is_some_and(|p| m.get::<f64>("time-pos").unwrap_or(p) > p + 0.04);
            let stage = startup(end.is_none() && !g("track-list").is_empty(), &g("track-list"), m.get::<f64>("video-params/w").unwrap_or(0.0), m.get::<f64>("video-out-params/w").unwrap_or(0.0), restart_pts.is_some(), pts_moved);
            let fault = lines.iter().find_map(|l| fault_of(l)).or_else(|| end.and_then(|(_, code)| fault_of_end(code)));
            println!("{case}: end={end:?} stage={stage:?} fault={fault:?} entry={entry} restart_pts={restart_pts:?} pos={} vparams={} vout={} pause={}", g("time-pos"), g("video-params/w"), g("video-out-params/w"), g("pause"));
            for l in &lines {
                println!("    {}", crate::bridge::health::redact(l));
            }
            seen.push((case, end, stage, fault));
        }
        let by = |c: &str| seen.iter().find(|s| s.0 == c).unwrap().clone();
        assert_eq!(by("forbidden").3, Some(Fault::Http(403)));
        assert_eq!(by("html").3, Some(Fault::NotMedia));
        assert_eq!(by("badrange.mkv").3, Some(Fault::BadRange));
        assert_eq!(by("early.mkv").3, Some(Fault::EarlyEof));
        assert_eq!(by("audio.m4a").2, Startup::Ready, "a real audio-only file starts");
        assert_eq!(by("ok.mkv").2, Startup::Ready);
        m.command(&["stop"]).ok();
    }
}
