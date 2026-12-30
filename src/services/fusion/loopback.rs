//! Loopback bridge for dub candidates that need their own HTTP context.
//!
//! mpv sends one header set (the playing video's) with every request,
//! `audio-add` included, and a dub CDN often wants its own Referer, Origin,
//! User-Agent or Cookie. Such a candidate is played from here instead: the
//! playing mpv's `audio-add` asks `http://127.0.0.1:<port>/<token>/<n>/<name>`,
//! and this bridge fetches the real resource with the candidate's own
//! headers. The video's headers reach 127.0.0.1 only and are dropped here.
//! The analysis readers (ffmpeg, the fingerprint mpv) send a context of
//! their own and read the candidate directly ([`upstream_headers`]), except
//! ffmpeg for an address or a header that holds a key ([`super::for_child`]).
//! - HTTP/1.1 keep-alive while an answer's length is known; bodies are
//!   passed as sent (no decompression); a transient upstream failure is
//!   tried again once, a cut body resumed once by range.
//!
//! - Bound to 127.0.0.1 on an ephemeral port; a `Host` other than that
//!   address is refused, and so is any request carrying an `Origin` other
//!   than the playing video's own (mpv sends the video's global headers,
//!   its `Origin` included, with `audio-add`; a browser page sends its own).
//!   No CORS header is ever sent.
//! - Every session has a random 256-bit path token (OS CSPRNG). Without it
//!   (or with an unknown one) the answer is 404.
//! - Only URLs the session was given or that its own playlists named can be
//!   fetched (`/<token>/<n>` indexes them): no open proxy.
//! - Upstream TLS is verified (reqwest + rustls defaults), redirects are
//!   bounded, credentials are dropped on a cross-host redirect by reqwest
//!   and never sent to another origin a playlist names.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::HttpCtx;
use crate::mpv::player::DEFAULT_USER_AGENT;

const MAX_HEAD: usize = 16 * 1024;
const MAX_PLAYLIST: usize = 4 << 20;
const MAX_SESSIONS: usize = 32;
const MAX_URLS: usize = 200_000;

pub mod boost;
mod tempo;
pub use tempo::Tempo;

struct Session {
    tempo: Option<Tempo>,
    /// The playing video itself, read over several connections if need be.
    boost: bool,
    /// The playing video's `Origin`, which mpv sends here with every
    /// request; any other `Origin` is a browser's and refused.
    origin: Option<String>,
    headers: BTreeMap<String, String>,
    urls: Vec<String>,
    index: HashMap<String, usize>,
}

impl Session {
    fn add(&mut self, url: &str) -> Option<usize> {
        if let Some(&n) = self.index.get(url) {
            return Some(n);
        }
        if self.urls.len() >= MAX_URLS {
            return None;
        }
        self.urls.push(url.to_owned());
        self.index.insert(url.to_owned(), self.urls.len() - 1);
        Some(self.urls.len() - 1)
    }
}

#[derive(Default)]
struct Table {
    sessions: HashMap<String, Session>,
    order: VecDeque<String>,
    /// Sessions of the playing video (never pushed out by dub candidates).
    boosted: Vec<String>,
}

struct Bridge {
    port: u16,
    table: Mutex<Table>,
    client: reqwest::Client,
}

static BRIDGE: OnceLock<Option<&'static Bridge>> = OnceLock::new();

/// 32 bytes from the OS CSPRNG, hex: the session's path token.
fn token() -> Option<String> {
    let mut b = [0u8; 32];
    #[cfg(windows)]
    {
        use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
        // SAFETY: a valid, writable buffer; no algorithm handle with the system RNG flag.
        unsafe { BCryptGenRandom(None, &mut b, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok().ok()?;
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut b).ok()?;
    }
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn bridge() -> Option<&'static Bridge> {
    *BRIDGE.get_or_init(|| {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
        std_listener.set_nonblocking(true).ok()?;
        let port = std_listener.local_addr().ok()?.port();
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(5))
            // A redirect keeps the candidate's own Referer; the automatic one
            // would hand the signed media URL to the next server.
            .referer(false)
            .pool_idle_timeout(Duration::from_secs(30))
            // Bytes as the upstream sent them: a decompressed body would no
            // longer match the Content-Length/Range passed on to mpv.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .http1_only()
            .build()
            .ok()?;
        let b: &'static Bridge = Box::leak(Box::new(Bridge { port, table: Mutex::default(), client }));
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("fusion-loopback".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                    let _ = tx.send(false);
                    return;
                };
                rt.block_on(async move {
                    let Ok(l) = TcpListener::from_std(std_listener) else {
                        let _ = tx.send(false);
                        return;
                    };
                    let _ = tx.send(true);
                    // Blocks in accept: no polling.
                    while let Ok((s, peer)) = l.accept().await {
                        if peer.ip().is_loopback() {
                            tokio::spawn(serve(b, s));
                        }
                    }
                });
            })
            .ok()?;
        rx.recv().ok().filter(|ok| *ok)?;
        tracing::info!(port, "fusion: loopback bridge listening on 127.0.0.1");
        Some(b)
    })
}

/// Whether `url` is one of this bridge's own addresses.
pub fn owns(url: &str) -> bool {
    let Some(b) = BRIDGE.get().copied().flatten() else { return false };
    let Some(rest) = url.strip_prefix(&format!("http://127.0.0.1:{}/", b.port)) else { return false };
    let tok = rest.split('/').next().unwrap_or("");
    b.table.lock().is_ok_and(|t| t.sessions.contains_key(tok))
}

/// Whether `audio` must be fetched with a context of its own: a remote track
/// that needs another header set than the video's (which is all mpv can send),
/// or one [`super::isolation`] refuses for credentials.
pub fn wanted(main: &HttpCtx, audio: &HttpCtx) -> bool {
    if !audio.is_http() || owns(&audio.url) {
        return false;
    }
    if super::isolation(main, audio).is_err() {
        return true;
    }
    // A missing User-Agent is the default one on every path.
    let differs = |a: &HttpCtx, b: &HttpCtx| {
        a.headers.iter().any(|(k, v)| b.header(k).or_else(|| k.eq_ignore_ascii_case("user-agent").then_some(DEFAULT_USER_AGENT)) != Some(v.as_str()))
    };
    // Same origin: only a header of the track's own. Elsewhere also one of the
    // video's that the track lacks (its Referer is another server's 403).
    differs(audio, main) || (!super::same_origin(&main.url, &audio.url) && differs(main, audio))
}

/// The headers the bridge sends upstream: on the video's origin its headers
/// under the candidate's own; elsewhere the candidate's own only.
pub fn upstream_headers(main: &HttpCtx, audio: &HttpCtx) -> BTreeMap<String, String> {
    if !super::same_origin(&main.url, &audio.url) {
        return audio.headers.clone();
    }
    let mut h: BTreeMap<String, String> = main.headers.iter().filter(|(k, _)| audio.header(k).is_none()).map(|(k, v)| (k.clone(), v.clone())).collect();
    h.extend(audio.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    h
}

/// Serve `audio` (with [`upstream_headers`]) through the bridge: the context
/// mpv and ffmpeg then use (no headers of its own). The same url and headers
/// keep their session. `None`: the bridge is unavailable.
pub fn register(main: &HttpCtx, audio: &HttpCtx) -> Option<HttpCtx> {
    register_with(main, audio, None)
}

pub fn register_with(main: &HttpCtx, audio: &HttpCtx, tempo: Option<Tempo>) -> Option<HttpCtx> {
    let b = bridge()?;
    let headers = upstream_headers(main, audio);
    let origin = main.headers.get("origin").map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let mut t = b.table.lock().ok()?;
    let existing = t.sessions.iter().find(|(_, s)| !s.boost && s.urls.first().is_some_and(|u| *u == audio.url) && s.headers == headers && s.tempo == tempo && s.origin == origin).map(|(k, _)| k.clone());
    let tok = match existing {
        // In use: the last to be pushed out.
        Some(k) => {
            t.order.retain(|o| *o != k);
            t.order.push_back(k.clone());
            k
        }
        None => {
            let k = token()?;
            while t.sessions.len() >= MAX_SESSIONS {
                let Some(old) = t.order.pop_front() else { break };
                t.sessions.remove(&old);
            }
            let mut s = Session { tempo, boost: false, origin, headers, urls: Vec::new(), index: HashMap::new() };
            s.add(&audio.url)?;
            t.sessions.insert(k.clone(), s);
            t.order.push_back(k.clone());
            k
        }
    };
    Some(HttpCtx { url: local_url(b.port, &tok, 0, if tempo.is_some() { "dub.wav" } else { &audio.url }), headers: BTreeMap::new() })
}

/// The upstream's last path segment, kept so format probing by extension
/// (mpv, ffmpeg's HLS extension checks) sees what it would have seen.
fn name_of(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    let s: String = last.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).take(80).collect();
    if s.is_empty() { "media".into() } else { s }
}

fn local_url(port: u16, tok: &str, n: usize, upstream: &str) -> String {
    format!("http://127.0.0.1:{port}/{tok}/{n}/{}", name_of(upstream))
}

/// Every URI of an HLS playlist (media lines and `URI="…"` attributes),
/// resolved against `base` and passed through `map`; one `map` refuses
/// (not http(s), table full) and the line is left as it was.
pub(crate) fn rewrite_playlist(body: &str, base: &str, map: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let base = reqwest::Url::parse(base).ok();
    let mut resolve = |u: &str| -> Option<String> {
        let abs = match &base {
            Some(b) => b.join(u).ok()?,
            None => reqwest::Url::parse(u).ok()?,
        };
        if !matches!(abs.scheme(), "http" | "https") {
            return None;
        }
        map(abs.as_str())
    };
    let mut out = String::with_capacity(body.len() + body.len() / 2);
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            out.push_str(line);
        } else if t.starts_with('#') {
            let mut rest = line;
            while let Some(i) = rest.find("URI=\"") {
                let start = i + 5;
                let Some(len) = rest[start..].find('"') else { break };
                out.push_str(&rest[..start]);
                let uri = &rest[start..start + len];
                out.push_str(&resolve(uri).unwrap_or_else(|| uri.to_owned()));
                rest = &rest[start + len..];
            }
            out.push_str(rest);
        } else {
            out.push_str(&resolve(t).unwrap_or_else(|| line.to_owned()));
        }
        out.push('\n');
    }
    out
}

struct Request {
    head: bool,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    range: Option<String>,
    /// The client asked to close after this answer.
    close: bool,
}

fn parse(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?;
    let path = first.next()?.to_owned();
    let http10 = first.next().is_some_and(|v| v.eq_ignore_ascii_case("HTTP/1.0"));
    let head = match method {
        "GET" => false,
        "HEAD" => true,
        _ => return None,
    };
    let mut r = Request { head, path, host: None, origin: None, range: None, close: http10 };
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => r.host = Some(v.to_owned()),
            "origin" => r.origin = Some(v.to_owned()),
            "range" if v.starts_with("bytes=") && v.len() < 64 => r.range = Some(v.to_owned()),
            "connection" => r.close = v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")),
            // A request with a body is none this bridge serves.
            "content-length" if v != "0" => return None,
            "transfer-encoding" => return None,
            _ => {}
        }
    }
    Some(r)
}

/// `Connection` for an answer the client may read to its end.
const fn conn(keep: bool) -> &'static str {
    if keep { "keep-alive" } else { "close" }
}

/// An empty answer; the connection stays only when `keep`.
async fn reply(s: &mut TcpStream, code: u16, text: &str, keep: bool) -> bool {
    s.write_all(format!("HTTP/1.1 {code} {text}\r\nContent-Length: 0\r\nConnection: {}\r\n\r\n", conn(keep)).as_bytes()).await.is_ok() && keep
}

fn starts_playlist(b: &[u8]) -> bool {
    let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(b);
    let i = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    b[i..].starts_with(b"#EXTM3U")
}

/// Idle time a kept connection waits for its next request.
const IDLE: Duration = Duration::from_secs(15);

/// One client connection: HTTP/1.1 requests in turn (keep-alive) while
/// every answer had a known length and was sent whole.
async fn serve(b: &'static Bridge, mut s: TcpStream) {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let mut first = true;
    loop {
        let head = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).into_owned();
                buf.drain(..i + 4);
                break head;
            }
            if buf.len() > MAX_HEAD {
                reply(&mut s, 431, "Request Header Fields Too Large", false).await;
                return;
            }
            let wait = if first { Duration::from_secs(10) } else { IDLE };
            let Ok(Ok(n)) = tokio::time::timeout(wait, s.read(&mut chunk)).await else { return };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        first = false;
        if !handle(b, &mut s, &head).await {
            return;
        }
    }
}

/// The byte range that resumes a body cut after `sent` bytes: the asked
/// range moved on (one range only; a suffix range cannot be resumed).
fn resume_range(asked: Option<&str>, sent: u64) -> Option<String> {
    let Some(r) = asked else { return Some(format!("bytes={sent}-")) };
    let spec = r.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let a: u64 = a.trim().parse().ok()?;
    let from = a.checked_add(sent)?;
    match b.trim() {
        "" => Some(format!("bytes={from}-")),
        b => {
            let b: u64 = b.parse().ok()?;
            (from <= b).then(|| format!("bytes={from}-{b}"))
        }
    }
}

/// One upstream request, tried again once after a transient failure
/// (connect, timeout, reset): a fresh request, same url and headers.
async fn fetch(b: &Bridge, url: &str, headers: &BTreeMap<String, String>, head: bool, range: Option<&str>) -> Result<reqwest::Response, reqwest::Error> {
    let send = || {
        let mut rq = if head { b.client.head(url) } else { b.client.get(url) };
        for (k, v) in headers {
            rq = rq.header(super::canonical(k), v);
        }
        if !headers.keys().any(|k| k.eq_ignore_ascii_case("user-agent")) {
            rq = rq.header("User-Agent", DEFAULT_USER_AGENT);
        }
        if let Some(r) = range {
            rq = rq.header("Range", r);
        }
        rq.send()
    };
    match send().await {
        Ok(r) => Ok(r),
        Err(e) if e.is_connect() || e.is_timeout() || e.is_request() => {
            tracing::debug!(host = %crate::services::stream_caps::host_of(url), "fusion loopback: upstream retried once");
            tokio::time::sleep(Duration::from_millis(250)).await;
            send().await
        }
        Err(e) => Err(e),
    }
}

/// Answers one request; `true`: the connection may serve the next.
async fn handle(b: &'static Bridge, s: &mut TcpStream, head: &str) -> bool {
    let Some(req) = parse(head) else { return reply(s, 405, "Method Not Allowed", false).await };
    if req.host.as_deref() != Some(format!("127.0.0.1:{}", b.port).as_str()) {
        return reply(s, 403, "Forbidden", false).await;
    }
    let keep = !req.close;
    let mut parts = req.path.trim_start_matches('/').split('/');
    let (tok, n) = (parts.next().unwrap_or(""), parts.next().and_then(|n| n.parse::<usize>().ok()));
    let found = b.table.lock().ok().and_then(|t| {
        let sess = t.sessions.get(tok)?;
        let url = sess.urls.get(n?)?.clone();
        // A playlist may name another server's address: the source's cookie
        // and keys go to the source's own origin only.
        let source = HttpCtx { url: sess.urls.first()?.clone(), headers: sess.headers.clone() };
        let headers = super::sync::headers_for(&source, &url);
        Some((url, headers, sess.tempo, sess.origin.clone(), sess.boost))
    });
    // An `Origin` passes only as the video's own (mpv repeating its global
    // headers); a browser's, or one without a session, never reaches upstream.
    if let Some(o) = req.origin.as_deref() {
        if found.as_ref().is_none_or(|f| f.3.as_deref() != Some(o)) {
            tracing::info!("fusion loopback: request with a foreign Origin refused");
            return reply(s, 403, "Forbidden", false).await;
        }
    }
    let Some((url, headers, tempo, _, boost)) = found else { return reply(s, 404, "Not Found", keep).await };

    if let Some(clock) = tempo {
        let _ = clock.serve(s, &req, HttpCtx { url, headers }).await;
        return false;
    }
    let mut resp = match fetch(b, &url, &headers, req.head, req.range.as_deref()).await {
        Ok(r) => r,
        Err(_) => {
            tracing::info!(host = %crate::services::stream_caps::host_of(&url), "fusion loopback: upstream failed");
            return reply(s, 502, "Bad Gateway", keep).await;
        }
    };
    let status = resp.status();
    let pick = |r: &reqwest::Response, k: &str| r.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (ctype, clen, crange, aranges) = (pick(&resp, "content-type"), pick(&resp, "content-length"), pick(&resp, "content-range"), pick(&resp, "accept-ranges"));
    // A playlist is rewritten whole; only a request from its start can be one.
    let from_start = req.range.as_deref().is_none_or(|r| r.starts_with("bytes=0-"));
    let first = if req.head || !status.is_success() { None } else { resp.chunk().await.ok().flatten() };
    if from_start && first.as_deref().is_some_and(starts_playlist) {
        let mut body = first.map(|c| c.to_vec()).unwrap_or_default();
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => body.extend_from_slice(&c),
                Ok(None) => break,
                // A cut playlist is not served in part.
                Err(_) => return reply(s, 502, "Bad Gateway", false).await,
            }
            if body.len() > MAX_PLAYLIST {
                return reply(s, 502, "Bad Gateway", false).await;
            }
        }
        let text = String::from_utf8_lossy(&body);
        let final_url = resp.url().to_string();
        let port = b.port;
        let out = b.table.lock().ok().and_then(|mut t| {
            let sess = t.sessions.get_mut(tok)?;
            Some(rewrite_playlist(&text, &final_url, &mut |u| sess.add(u).map(|n| local_url(port, tok, n, u))))
        });
        let Some(out) = out else { return reply(s, 404, "Not Found", keep).await };
        let h = format!("HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: {}\r\n\r\n", out.len(), conn(keep));
        return s.write_all(h.as_bytes()).await.is_ok() && s.write_all(out.as_bytes()).await.is_ok() && keep;
    }
    // Kept only with a known length: the client then knows where it ends.
    let total: Option<u64> = clen.as_deref().and_then(|v| v.trim().parse().ok());
    let keep = keep && (req.head || total.is_some());
    let crange_sent = crange.as_deref().and_then(crate::services::stream_caps::content_range);
    let mut h = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or(""));
    for (k, v) in [("Content-Type", ctype), ("Content-Length", clen), ("Content-Range", crange), ("Accept-Ranges", aranges.clone())] {
        if let Some(v) = v.filter(|v| !v.contains(['\r', '\n'])) {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    h.push_str(&format!("Connection: {}\r\n\r\n", conn(keep)));
    if s.write_all(h.as_bytes()).await.is_err() {
        return false;
    }
    if req.head {
        return keep;
    }
    // The body, resumed once from where it broke when the upstream serves
    // ranges and the length is known: a transient cut is not a short read.
    let resumable = status.is_success() && total.is_some() && (status == reqwest::StatusCode::PARTIAL_CONTENT || aranges.as_deref().is_some_and(|a| a.eq_ignore_ascii_case("bytes")));
    let mut sent: u64 = 0;
    if let Some(c) = first {
        if s.write_all(&c).await.is_err() {
            return false;
        }
        sent += c.len() as u64;
    }
    if let (true, true, Some(len)) = (boost, resumable, total) {
        // `(from, end, size)` of what this answer holds.
        let span = match status {
            reqwest::StatusCode::PARTIAL_CONTENT => crange_sent.and_then(|(a, z, size)| Some((a, z.checked_add(1)?, size?))).filter(|(a, z, _)| z - a == len),
            _ => Some((0, len, len)),
        };
        if let Some((from, end, size)) = span {
            return boost::body(b, s, &url, &headers, resp, from + sent, end, size).await && keep;
        }
    }
    let mut retried = false;
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                if s.write_all(&c).await.is_err() {
                    return false;
                }
                sent += c.len() as u64;
            }
            Ok(None) => break,
            Err(_) => {
                let range = (resumable && !retried && total.is_some_and(|t| sent < t)).then(|| resume_range(req.range.as_deref(), sent)).flatten();
                let Some(range) = range else {
                    tracing::info!(host = %crate::services::stream_caps::host_of(&url), sent, "fusion loopback: upstream body cut");
                    return false;
                };
                retried = true;
                let from = range.trim_start_matches("bytes=").split('-').next().unwrap_or("").to_owned();
                match fetch(b, &url, &headers, false, Some(&range)).await {
                    Ok(r) if r.status() == reqwest::StatusCode::PARTIAL_CONTENT && pick(&r, "content-range").is_some_and(|c| c.trim_start_matches("bytes ").starts_with(&format!("{from}-"))) => {
                        tracing::debug!(host = %crate::services::stream_caps::host_of(&url), sent, "fusion loopback: upstream body resumed");
                        resp = r;
                    }
                    _ => {
                        tracing::info!(host = %crate::services::stream_caps::host_of(&url), sent, "fusion loopback: upstream body cut, resume refused");
                        return false;
                    }
                }
            }
        }
    }
    keep && total.is_none_or(|t| t == sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(url: &str, h: &[(&str, &str)]) -> HttpCtx {
        HttpCtx::from_pairs(url, h.iter().map(|(k, v)| (k.to_string(), v.to_string())), None)
    }

    #[test]
    fn token_is_256_bit_hex_and_unique() {
        let (a, b) = (token().unwrap(), token().unwrap());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn wanted_only_for_differing_or_refused_contexts() {
        let plain = ctx("https://v.example/v.m3u8", &[("User-Agent", "ua")]);
        assert!(!wanted(&plain, &ctx("https://v.example/a.m3u8", &[])), "same origin, no own headers: the video's set");
        assert!(!wanted(&plain, &ctx("https://d.example/a.m3u8", &[("User-Agent", "ua")])));
        assert!(wanted(&plain, &ctx("https://d.example/a.m3u8", &[])), "elsewhere the video's User-Agent is not sent for it");
        assert!(wanted(&plain, &ctx("https://d.example/a.m3u8", &[("Referer", "https://dub.example/")])));
        let cred = ctx("https://v.example/v.m3u8", &[("Cookie", "s=1")]);
        assert!(wanted(&cred, &ctx("https://d.example/a.m3u8", &[])), "credential leak goes through the bridge");
        assert!(!wanted(&plain, &ctx("D:\\dub.mka", &[("Referer", "r")])), "local files never");
        // The video's credentials never go upstream to another origin.
        let h = upstream_headers(&cred, &ctx("https://d.example/a.m3u8", &[("Referer", "https://dub.example/")]));
        assert!(!h.contains_key("cookie"));
        assert_eq!(h["referer"], "https://dub.example/");
    }

    #[test]
    fn wanted_isolates_foreign_candidate_when_main_has_referer() {
        let main = ctx("https://v.example/v.m3u8", &[("Referer", "https://site.example/")]);
        let bare = ctx("https://d.example/a.m3u8", &[]);
        assert!(wanted(&main, &bare));
        // Nothing on either side but the default User-Agent: mpv's set fits.
        assert!(!wanted(&ctx("https://v.example/v.m3u8", &[]), &bare));
        assert!(!wanted(&ctx("https://v.example/v.m3u8", &[("User-Agent", DEFAULT_USER_AGENT)]), &bare));
    }

    #[test]
    fn upstream_headers_does_not_leak_main_referer_or_origin_to_foreign_host() {
        let main = ctx("https://v.example/v.m3u8", &[("Referer", "https://site.example/"), ("Origin", "https://site.example"), ("Sec-Fetch-Mode", "cors"), ("User-Agent", "main"), ("Cookie", "s=1")]);
        assert!(upstream_headers(&main, &ctx("https://d.example/a.m3u8", &[])).is_empty());
        let dub = ctx("https://d.example/a.m3u8", &[("Referer", "https://dub.example/")]);
        assert_eq!(upstream_headers(&main, &dub), dub.headers);
        // The video's own origin keeps the video's set.
        assert_eq!(upstream_headers(&main, &ctx("https://v.example/a.m3u8", &[])), main.headers);
    }

    #[test]
    fn playlist_uris_resolve_and_map() {
        let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"/init.mp4\"\nseg1.ts?x=1\n\nhttps://cdn2.example/seg2.ts\ndata:x\n";
        let mut seen = Vec::new();
        let out = rewrite_playlist(body, "https://d.example/a/list.m3u8", &mut |u| {
            seen.push(u.to_owned());
            Some(format!("L{}", seen.len() - 1))
        });
        assert_eq!(seen, ["https://d.example/a/key.bin", "https://d.example/init.mp4", "https://d.example/a/seg1.ts?x=1", "https://cdn2.example/seg2.ts"]);
        assert_eq!(out, "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"L0\"\n#EXT-X-MAP:URI=\"L1\"\nL2\n\nL3\ndata:x\n");
        assert_eq!(name_of("https://x/a/seg-1.ts?t=9"), "seg-1.ts");
        assert!(starts_playlist(b"\xEF\xBB\xBF  #EXTM3U\n"));
    }

    async fn get(port: u16, path: &str, host: Option<&str>, extra: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let host = host.map(str::to_owned).unwrap_or_else(|| format!("127.0.0.1:{port}"));
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{extra}\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out).await;
        out
    }

    /// A dub whose server wants its own Referer: tokenless, wrong-token,
    /// foreign-Host and browser (Origin) requests are refused before any
    /// upstream request; the session's URL is the only one it serves.
    #[tokio::test]
    async fn bridge_refuses_without_token() {
        let main = ctx("https://v.example/v.m3u8", &[("User-Agent", "ua")]);
        let dub = ctx("http://127.0.0.1:1/a.m3u8", &[("Referer", "https://dub.example/")]);
        assert!(wanted(&main, &dub));
        let local = register(&main, &dub).expect("bridge");
        assert!(local.headers.is_empty() && local.url.starts_with("http://127.0.0.1:"));
        assert!(owns(&local.url));
        assert_eq!(super::super::isolation(&main, &local), Ok(()));
        assert_eq!(register(&main, &dub).unwrap().url, local.url, "same context keeps its session");
        let port = BRIDGE.get().copied().flatten().unwrap().port;
        let tok = local.url.split('/').nth(3).unwrap().to_owned();
        assert_eq!(tok.len(), 64);
        assert!(get(port, "/", None, "").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, "/0/a.m3u8", None, "").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, &format!("/{}/0/a.m3u8", "0".repeat(64)), None, "").await.starts_with("HTTP/1.1 404"));
        assert!(get(port, &format!("/{tok}/1/x"), None, "").await.starts_with("HTTP/1.1 404"), "unknown index");
        assert!(get(port, &format!("/{tok}/0/a.m3u8"), Some("evil.example"), "").await.starts_with("HTTP/1.1 403"), "DNS rebinding");
        assert!(get(port, &format!("/{tok}/0/a.m3u8"), None, "Origin: https://evil.example\r\n").await.starts_with("HTTP/1.1 403"), "no CORS");
        let r = get(port, &format!("/{tok}/0/a.m3u8"), None, "").await;
        assert!(r.starts_with("HTTP/1.1 502"), "valid token reaches upstream (unroutable here): {r}");
        assert!(!r.to_ascii_lowercase().contains("access-control"));
    }

    /// Hata 1 (BigBullApp Premium): the video's context carries `Origin` and
    /// `Cookie`, and mpv repeats them (its one global header set) with the
    /// dub's `audio-add` to this bridge. The video's own `Origin` is let
    /// through, so the dub opens; its cookie never goes to the dub's origin;
    /// a browser's `Origin`, or one on a session made without it, is refused.
    #[tokio::test]
    async fn bridge_serves_the_videos_own_origin_and_refuses_others() {
        use std::sync::Arc;
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = up.accept().await else { return };
                let mut buf = Vec::new();
                let mut b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut b).await.unwrap_or(0);
                    if n == 0 { break; }
                    buf.extend_from_slice(&b[..n]);
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&buf).to_ascii_lowercase());
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                let _ = c.shutdown().await;
            }
        });
        let main = ctx("https://bigbull.example/hls/master.m3u8", &[("Origin", "https://bigbull.example"), ("Cookie", "sid=secret"), ("Referer", "https://bigbull.example/")]);
        let dub = ctx(&format!("http://127.0.0.1:{up_port}/dub.m4a"), &[]);
        assert_eq!(super::super::isolation(&main, &dub), Err(super::super::Refusal::CredentialLeak));
        assert!(wanted(&main, &dub), "the video's cookie must not reach the dub: bridge");
        let local = register(&main, &dub).expect("bridge");
        assert_eq!(super::super::isolation(&main, &local), Ok(()));
        let port = BRIDGE.get().copied().flatten().unwrap().port;
        let path = local.url.splitn(4, '/').nth(3).unwrap().to_owned();
        // Exactly what mpv sends for `audio-add` with the video's headers.
        let mpv = "Origin: https://bigbull.example\r\nCookie: sid=secret\r\nReferer: https://bigbull.example/\r\nUser-Agent: Mozilla/5.0\r\n";
        let r = get(port, &format!("/{path}"), None, mpv).await;
        assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("ok"), "the video's own Origin opens the dub: {r}");
        let up_seen = seen.lock().unwrap().clone();
        assert_eq!(up_seen.len(), 1);
        assert!(!up_seen[0].contains("sid=secret"), "the video's cookie stays with its origin: {}", up_seen[0]);
        assert!(get(port, &format!("/{path}"), None, "Origin: https://evil.example\r\n").await.starts_with("HTTP/1.1 403"), "a browser page");
        assert!(get(port, &format!("/{}/0/x", "0".repeat(64)), None, "Origin: https://bigbull.example\r\n").await.starts_with("HTTP/1.1 403"), "no session, no Origin");
        assert_eq!(seen.lock().unwrap().len(), 1, "refused requests never go upstream");
        // A session registered without an Origin admits none.
        let plain = ctx("https://v.example/v.m3u8", &[("Cookie", "sid=1")]);
        let other = register(&plain, &ctx(&format!("http://127.0.0.1:{up_port}/dub2.m4a"), &[])).unwrap();
        let path = other.url.splitn(4, '/').nth(3).unwrap().to_owned();
        assert!(get(port, &format!("/{path}"), None, "Origin: https://bigbull.example\r\n").await.starts_with("HTTP/1.1 403"));
        assert!(get(port, &format!("/{path}"), None, "").await.starts_with("HTTP/1.1 200"));
    }

    /// A playlist on one server names a rendition, a segment and a key on
    /// another: the source's cookie and keys stay with the source's server.
    #[tokio::test]
    async fn credentials_never_follow_a_playlist_to_another_origin() {
        use std::sync::Arc;
        type Log = Arc<Mutex<Vec<String>>>;
        async fn server(answer: impl Fn(&str) -> String + Send + Sync + 'static) -> (u16, Log) {
            let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (port, seen) = (up.local_addr().unwrap().port(), Log::default());
            let log = seen.clone();
            tokio::spawn(async move {
                while let Ok((mut c, _)) = up.accept().await {
                    let mut buf = Vec::new();
                    let mut b = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = c.read(&mut b).await.unwrap_or(0);
                        if n == 0 { break; }
                        buf.extend_from_slice(&b[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let body = answer(&head);
                    log.lock().unwrap().push(head);
                    let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                    let _ = c.shutdown().await;
                }
            });
            (port, seen)
        }
        let (other, other_seen) = server(|h| if h.contains(".m3u8") { "#EXTM3U\n#EXTINF:4,\ndeep.ts\n".into() } else { "x".into() }).await;
        let (own, own_seen) = server(move |h| {
            if h.contains("master.m3u8") {
                format!("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1:{other}/k.bin\"\n#EXTINF:4,\nhttp://127.0.0.1:{other}/a.ts\n#EXTINF:4,\nown.ts\nhttp://127.0.0.1:{other}/child.m3u8\n")
            } else { "x".into() }
        }).await;
        let src = ctx(&format!("http://127.0.0.1:{own}/master.m3u8"), &[("Cookie", "sid=secret"), ("Authorization", "Bearer secret"), ("X-Api-Key", "secret"), ("Referer", "https://site.example/")]);
        let port = bridge().unwrap().port;
        let path = |u: &str| format!("/{}", u.splitn(4, '/').nth(3).unwrap());
        let list = get(port, &path(&register(&src, &src).unwrap().url), None, "").await;
        let mut urls: Vec<String> = list.lines().filter_map(|l| l.split("URI=\"").nth(1).and_then(|r| r.split('"').next()).or_else(|| l.starts_with("http://").then_some(l))).map(str::to_owned).collect();
        assert_eq!(urls.len(), 4, "{list}");
        let child = get(port, &path(&urls.pop().unwrap()), None, "").await;
        urls.extend(child.lines().filter(|l| l.starts_with("http://")).map(str::to_owned));
        assert_eq!(urls.len(), 4);
        for u in &urls {
            assert!(owns(u) && get(port, &path(u), None, "").await.starts_with("HTTP/1.1 200"), "{u}");
        }
        let (own_seen, other_seen) = (own_seen.lock().unwrap().clone(), other_seen.lock().unwrap().clone());
        assert_eq!((own_seen.len(), other_seen.len()), (2, 4));
        assert!(own_seen.iter().all(|h| h.contains("cookie: sid=secret") && h.contains("bearer secret") && h.contains("x-api-key: secret")), "its own segment needs them");
        assert!(other_seen.iter().all(|h| !h.contains("secret") && h.contains("referer: https://site.example/")), "{other_seen:?}");
    }

    /// A redirected dub: the next server sees the candidate's own Referer,
    /// not the address (and its token) that redirected.
    #[tokio::test]
    async fn redirect_keeps_the_candidates_referer() {
        use std::sync::Arc;
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = up.accept().await else { return };
                let mut buf = Vec::new();
                let mut b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut b).await.unwrap_or(0);
                    if n == 0 { break; }
                    buf.extend_from_slice(&b[..n]);
                }
                let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                let out: &[u8] = if head.starts_with("get /a.m4a") {
                    b"HTTP/1.1 302 Found\r\nLocation: /b.m4a\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                };
                log.lock().unwrap().push(head);
                let _ = c.write_all(out).await;
                let _ = c.shutdown().await;
            }
        });
        let main = ctx("https://v.example/v.m3u8", &[("User-Agent", "ua")]);
        let dub = ctx(&format!("http://127.0.0.1:{up_port}/a.m4a?token=signed"), &[("Referer", "https://dub.example/")]);
        let local = register(&main, &dub).expect("bridge");
        let port = BRIDGE.get().copied().flatten().unwrap().port;
        let path = local.url.splitn(4, '/').nth(3).unwrap().to_owned();
        assert!(get(port, &format!("/{path}"), None, "").await.ends_with("ok"));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].contains("referer: https://dub.example/\r\n") && !seen[1].contains("signed"), "{}", seen[1]);
    }

    #[test]
    fn resume_moves_the_asked_range() {
        assert_eq!(resume_range(None, 4).as_deref(), Some("bytes=4-"));
        assert_eq!(resume_range(Some("bytes=100-"), 4).as_deref(), Some("bytes=104-"));
        assert_eq!(resume_range(Some("bytes=100-199"), 50).as_deref(), Some("bytes=150-199"));
        assert_eq!(resume_range(Some("bytes=100-199"), 100), None, "nothing left");
        assert_eq!(resume_range(Some("bytes=-500"), 4), None, "suffix range");
        assert_eq!(resume_range(Some("bytes=0-1,5-9"), 1), None, "multi range");
    }

    /// Reads one HTTP answer with a Content-Length from a kept connection.
    async fn read_answer(s: &mut TcpStream) -> (String, Vec<u8>) {
        let mut buf = Vec::new();
        let mut b = [0u8; 512];
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = s.read(&mut b).await.unwrap();
            assert!(n > 0, "closed before the head");
            buf.extend_from_slice(&b[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let len: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap();
        let mut body = buf[end..].to_vec();
        while body.len() < len {
            let n = s.read(&mut b).await.unwrap();
            assert!(n > 0, "closed inside the body");
            body.extend_from_slice(&b[..n]);
        }
        (head, body)
    }

    /// An upstream that cuts the first body after 4 of 10 bytes: the bridge
    /// resumes it by range, the client gets the whole body on a kept
    /// connection and its next request is served on it; no compressed
    /// encoding is asked upstream.
    #[tokio::test]
    async fn bridge_keeps_alive_and_resumes_a_cut_body() {
        use std::sync::Arc;
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = up.accept().await else { return };
                let mut buf = Vec::new();
                let mut b = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut b).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&b[..n]);
                }
                let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                let n = {
                    let mut l = log.lock().unwrap();
                    l.push(head.clone());
                    l.len()
                };
                let out: &[u8] = if n == 1 {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n0123"
                } else if head.contains("range: bytes=4-\r\n") {
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 4-9/10\r\nConnection: close\r\n\r\n456789"
                } else {
                    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\nContent-Range: bytes 0-1/10\r\nConnection: close\r\n\r\n01"
                };
                let _ = c.write_all(out).await;
                let _ = c.shutdown().await;
            }
        });
        let main = ctx("https://v.example/v.m3u8", &[("User-Agent", "ua")]);
        let dub = ctx(&format!("http://127.0.0.1:{up_port}/a.mka"), &[("Referer", "https://dub.example/")]);
        let local = register(&main, &dub).expect("bridge");
        let port = BRIDGE.get().copied().flatten().unwrap().port;
        let path = local.url.splitn(4, '/').nth(3).unwrap().to_owned();
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).await.unwrap();
        let (h1, b1) = read_answer(&mut s).await;
        assert!(h1.starts_with("HTTP/1.1 200") && h1.contains("Connection: keep-alive"), "{h1}");
        assert_eq!(b1, b"0123456789", "cut body resumed whole");
        s.write_all(format!("GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nRange: bytes=0-1\r\n\r\n").as_bytes()).await.unwrap();
        let (h2, b2) = read_answer(&mut s).await;
        assert!(h2.starts_with("HTTP/1.1 206"), "{h2}");
        assert_eq!(b2, b"01", "second request on the same connection");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(!seen[0].contains("range:") && seen[1].contains("range: bytes=4-") && seen[2].contains("range: bytes=0-1"));
        assert!(seen.iter().all(|h| h.contains("referer: https://dub.example/") && !h.contains("gzip") && !h.contains("deflate") && !h.contains(" br")));
    }
}
