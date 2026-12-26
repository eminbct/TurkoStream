//! Subtitles that a provider hands over next to its video links.
//!
//! Handing mpv a bare URL (`sub-files`) loses the subtitle's language, and mpv
//! has one global `http-header-fields`: the *video's* headers (Referer, Origin,
//! cookies, tokens) would be sent to the subtitle host. So each subtitle is
//! fetched here with only the headers its own provider listed for it, decoded
//! to clean UTF-8 (handling Turkish Windows-1254 and HLS WebVTT playlists
//! `#EXTM3U`), and added as a local file with its language.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Semaphore;

use crate::services::subtitle_extract::{decode_subtitle_bytes, join_hls_vtt_segments, parse_hls_sub_playlist};

/// A subtitle is text; anything bigger is not one.
const MAX_BYTES: usize = 4 * 1024 * 1024;
const HLS_MAX_SEGMENTS: usize = 400;
const HLS_CONCURRENCY: usize = 4;

/// Plain subtitle cache subfolders under `sub_cache/`.
const CACHE_SUBDIRS: &[&str] = &["auto_tr", "auto_tr_trans", "preload", "downloads"];
/// Cached downloads and preloaded subtitles expire after 24 hours.
const CACHE_TTL_SECS: u64 = 24 * 3600;

pub fn cache_dir() -> PathBuf {
    let dir = crate::brand::data_dir().join("sub_cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn cache_files(root: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let mut out = Vec::new();
    let collect = |dir: PathBuf, out: &mut Vec<(PathBuf, std::fs::Metadata)>| {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if let Ok(m) = e.metadata() {
                    if m.is_file() {
                        out.push((e.path(), m));
                    }
                }
            }
        }
    };
    collect(root.to_path_buf(), &mut out);
    for d in CACHE_SUBDIRS {
        collect(root.join(d), &mut out);
    }
    out
}

fn sweep_cache_in(root: &Path, ttl_secs: u64) {
    for (path, m) in cache_files(root) {
        if m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > ttl_secs) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Remove cached subtitle files older than 24h once per session.
pub fn sweep_cache_once() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_cache_in(&cache_dir(), CACHE_TTL_SECS));
}

pub fn cache_size_bytes() -> u64 {
    sweep_cache_once();
    cache_files(&cache_dir()).into_iter().map(|(_, m)| m.len()).sum()
}

pub fn clear_cache() {
    clear_cache_in(&cache_dir());
}

fn clear_cache_in(root: &Path) {
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_file()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    for d in CACHE_SUBDIRS {
        let _ = std::fs::remove_dir_all(root.join(d));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubItem {
    pub url: String,
    /// As the provider spelled it ("Türkçe", "Turkish", "tr" …); may be empty.
    pub lang: String,
    pub name: String,
    pub headers: Vec<(String, String)>,
}

/// The `subtitles` array of a `loadLinks` answer. Entries without an http(s)
/// url are dropped; the same url is kept once.
pub fn parse_subs(v: Option<&Value>) -> Vec<SubItem> {
    let mut out: Vec<SubItem> = Vec::new();
    for e in v.and_then(Value::as_array).into_iter().flatten() {
        let url = e.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if !(url.starts_with("https://") || url.starts_with("http://")) || out.iter().any(|o| o.url == url) {
            continue;
        }
        let text = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let headers = e
            .get("headers")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
            .unwrap_or_default();
        out.push(SubItem { url, lang: text("lang"), name: text("name"), headers });
    }
    out
}

/// File extension by content, so mpv picks the right demuxer whatever the URL
/// looked like.
fn ext_of(bytes: &[u8]) -> &'static str {
    let head: String = String::from_utf8_lossy(&bytes[..bytes.len().min(512)])
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_string();
    if head.starts_with("WEBVTT") || head.starts_with("#EXTM3U") {
        "vtt"
    } else if head.contains("[Script Info]") || head.contains("[V4+ Styles]") {
        "ass"
    } else {
        "srt"
    }
}

/// Whether the body is plausibly subtitle text rather than an error page.
fn looks_like_subtitle(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)])
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_lowercase();
    !bytes.is_empty() && !head.starts_with("<!doctype") && !head.starts_with("<html") && !head.starts_with('{')
}

/// Redirects are followed by hand (`get_bytes`), so the client must not.
fn client() -> &'static reqwest::Client {
    crate::util::http::no_redirect()
}

/// Scheme + host + port: provider headers go only where they were meant to.
fn origin(u: &reqwest::Url) -> (String, Option<String>, Option<u16>) {
    (u.scheme().to_owned(), u.host_str().map(str::to_ascii_lowercase), u.port_or_known_default())
}

/// Stable FNV-1a 64-bit hash (deterministic across restarts, unlike `DefaultHasher`).
fn name_of(url: &str) -> String {
    let h = url
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

/// GET with the provider's headers sent only to `header_origin`'s own origin:
/// a cross-origin redirect or HLS segment gets none, and HTTPS never
/// downgrades to HTTP. The body is read with a hard size cap.
pub(crate) async fn get_bytes(url: &str, headers: &[(String, String)], header_origin: &str) -> Result<Vec<u8>, String> {
    let resp = send(url, headers, header_origin, None).await?;
    if resp.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
        return Err("altyazı çok büyük".into());
    }
    let bytes = body(resp, MAX_BYTES).await?;
    if bytes.len() > MAX_BYTES {
        return Err("altyazı çok büyük".into());
    }
    Ok(bytes)
}

/// Up to `len` bytes of a remote file from `at`, by the same rules. A server
/// that ignores the range is refused before its body is read.
pub(crate) async fn get_range(url: &str, headers: &[(String, String)], at: u64, len: usize) -> Result<Vec<u8>, String> {
    let resp = send(url, headers, url, Some(format!("bytes={at}-{}", at.saturating_add(len as u64).saturating_sub(1)))).await?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err("sunucu aralık okutmuyor".into());
    }
    let from = resp.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
    if !from.is_some_and(|r| r.starts_with(&format!("bytes {at}-"))) {
        return Err("sunucu başka aralık verdi".into());
    }
    let mut bytes = body(resp, len).await?;
    bytes.truncate(len);
    Ok(bytes)
}

/// Several byte runs of a remote file in one request, joined. `Err`: the
/// server does not answer them all at once (nothing much is read then).
pub(crate) async fn get_ranges(url: &str, headers: &[(String, String)], runs: &[(u64, usize)]) -> Result<Vec<u8>, String> {
    let list: Vec<String> = runs.iter().map(|&(at, len)| format!("{at}-{}", at.saturating_add(len as u64).saturating_sub(1))).collect();
    let resp = send(url, headers, url, Some(format!("bytes={}", list.join(",")))).await?;
    let boundary = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).and_then(boundary_of);
    let (reqwest::StatusCode::PARTIAL_CONTENT, Some(boundary)) = (resp.status(), boundary) else {
        return Err("sunucu çoklu aralık okutmuyor".into());
    };
    let max = runs.iter().map(|r| r.1 + 512).sum::<usize>() + 512;
    join_parts(&body(resp, max).await?, &boundary, runs).ok_or_else(|| "sunucu başka aralıklar verdi".into())
}

fn boundary_of(content_type: &str) -> Option<String> {
    let (kind, rest) = content_type.split_once(';')?;
    if !kind.trim().eq_ignore_ascii_case("multipart/byteranges") { return None; }
    let b = rest.split(';').find_map(|p| p.trim().split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case("boundary")))?.1.trim_matches('"');
    (!b.is_empty()).then(|| b.to_owned())
}

/// The parts' bytes, only if they are exactly `runs` in order.
fn join_parts(mut b: &[u8], boundary: &str, runs: &[(u64, usize)]) -> Option<Vec<u8>> {
    let find = |b: &[u8], what: &[u8]| b.windows(what.len()).position(|w| w == what);
    let mark = format!("--{boundary}");
    let mut out = Vec::new();
    for &(at, len) in runs {
        b = &b[find(b, mark.as_bytes())? + mark.len()..];
        let head = find(b, b"\r\n\r\n")?;
        let text = String::from_utf8_lossy(&b[..head]).to_ascii_lowercase();
        let want = format!("bytes {at}-{}/", at + len as u64 - 1);
        text.lines().find_map(|l| l.strip_prefix("content-range:")).filter(|v| v.trim().starts_with(&want))?;
        out.extend_from_slice(b.get(head + 4..head + 4 + len)?);
        b = &b[head + 4 + len..];
    }
    Some(out)
}

/// The body, read until it ends or exceeds `max`.
async fn body(mut resp: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(c) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        bytes.extend_from_slice(&c);
        if bytes.len() > max {
            break;
        }
    }
    Ok(bytes)
}

async fn send(url: &str, headers: &[(String, String)], header_origin: &str, range: Option<String>) -> Result<reqwest::Response, String> {
    let owner = reqwest::Url::parse(header_origin).ok().map(|u| origin(&u));
    let mut at = reqwest::Url::parse(url).map_err(|_| "geçersiz altyazı adresi".to_string())?;
    let mut hops = 0;
    let resp = loop {
        if !matches!(at.scheme(), "https" | "http") {
            return Err("desteklenmeyen altyazı adresi".into());
        }
        let mut req = client().get(at.clone()).timeout(Duration::from_secs(15));
        let own = owner.as_ref() == Some(&origin(&at));
        if !(own && headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent"))) {
            req = req.header(reqwest::header::USER_AGENT, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) TurkoStream");
        }
        if own {
            for (k, v) in headers {
                if range.is_none() || !k.eq_ignore_ascii_case("range") {
                    req = req.header(k.as_str(), v.as_str());
                }
            }
        }
        if let Some(range) = &range {
            req = req.header(reqwest::header::RANGE, range);
        }
        let r = req.send().await.map_err(|e| e.without_url().to_string())?;
        if !r.status().is_redirection() {
            break r;
        }
        hops += 1;
        let next = r
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|l| at.join(l).ok())
            .ok_or("geçersiz yönlendirme")?;
        if hops > 5 || (at.scheme() == "https" && next.scheme() != "https") {
            return Err("altyazı yönlendirmesi reddedildi".into());
        }
        at = next;
    };
    resp.error_for_status().map_err(|e| e.without_url().to_string())
}

/// Download one subtitle into `dir`, using only that subtitle's own headers.
/// Automatically stitches HLS `#EXTM3U` WebVTT playlists and normalizes
/// legacy Turkish `Windows-1254` bytes into clean UTF-8.
pub async fn fetch(item: &SubItem, dir: &Path) -> Result<PathBuf, String> {
    let _ = tokio::fs::create_dir_all(dir).await;
    let bytes = get_bytes(&item.url, &item.headers, &item.url).await?;
    if !looks_like_subtitle(&bytes) {
        return Err("altyazı dosyası değil".into());
    }
    let is_tr = crate::util::lang_code(&item.lang).as_deref() == Some("tr")
        || crate::util::lang_code(&item.name).as_deref() == Some("tr");

    let text_head = String::from_utf8_lossy(&bytes[..bytes.len().min(64)]);
    if text_head.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") {
        let playlist = decode_subtitle_bytes(&bytes, "", is_tr);
        let segs = parse_hls_sub_playlist(&playlist, &item.url).ok_or("geçersiz HLS altyazı listesi")?;
        let sem = Arc::new(Semaphore::new(HLS_CONCURRENCY));
        // All segments together are still one subtitle's worth of text.
        let total = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(segs.len().min(HLS_MAX_SEGMENTS));
        if segs.len()>HLS_MAX_SEGMENTS {return Err("HLS altyazı sınırı aşıldı".into());}
        for seg in segs.iter().cloned() {
            let sem_c = sem.clone();
            let headers = item.headers.clone();
            let owner = item.url.clone();
            let total = total.clone();
            handles.push(tokio::spawn(async move {
                let _p = sem_c.acquire_owned().await.ok();
                if total.load(std::sync::atomic::Ordering::Relaxed) > MAX_BYTES * 2 {
                    return None;
                }
                let b = get_bytes(&seg.url, &headers, &owner).await.ok()?;
                if total.fetch_add(b.len(), std::sync::atomic::Ordering::Relaxed) + b.len() > MAX_BYTES * 2 {
                    return None;
                }
                Some(decode_subtitle_bytes(&b, "", is_tr))
            }));
        }
        let mut seg_texts = Vec::new();
        for h in handles {
            if let Ok(Some(t)) = h.await {
                seg_texts.push(t);
            }
        }
        if seg_texts.is_empty() {
            return Err("HLS altyazı parçaları indirilemedi".into());
        }
        let doc = join_hls_vtt_segments(&segs,&seg_texts).ok_or("HLS zamanlaması doğrulanamadı")?;
        let path = dir.join(format!("{}.vtt", name_of(&item.url)));
        doc.write_atomic(&path)?;
        return Ok(path);
    }

    let ext = ext_of(&bytes);
    let normalized = decode_subtitle_bytes(&bytes, "", is_tr);
    let path = dir.join(format!("{}.{ext}", name_of(&item.url)));
    tokio::fs::write(&path, normalized.as_bytes()).await.map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn several_ranges_are_joined_only_when_all_came_in_order() {
        assert_eq!(boundary_of("multipart/byteranges; boundary=\"ab\"").as_deref(), Some("ab"));
        assert!(boundary_of("video/mp4").is_none());
        let b = b"\r\n--ab\r\nContent-Type: x\r\nContent-Range: bytes 5-7/99\r\n\r\n--a\r\n--ab\r\ncontent-range: bytes 20-21/99\r\n\r\nxy\r\n--ab--\r\n";
        assert_eq!(join_parts(b, "ab", &[(5, 3), (20, 2)]).as_deref(), Some(&b"--axy"[..]));
        assert!(join_parts(b, "ab", &[(20, 2), (5, 3)]).is_none());
        assert!(join_parts(b, "ab", &[(5, 3)]).is_some());
        assert!(join_parts(&b[..60], "ab", &[(5, 3), (20, 2)]).is_none());
    }

    #[test]
    fn parse_keeps_language_and_own_headers_and_drops_junk() {
        let v = json!([
            { "lang": "Turkish", "url": "https://s.example/tr.vtt", "headers": null },
            { "lang": "Türkçe", "url": "https://other.example/a.srt", "headers": { "Referer": "https://other.example/", "X-N": 1 } },
            { "lang": "English", "url": "https://s.example/tr.vtt" },
            { "lang": "x", "url": "file:///c:/secret.srt" },
            { "lang": "y" }
        ]);
        let subs = parse_subs(Some(&v));
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].lang, "Turkish");
        assert!(subs[0].headers.is_empty());
        assert_eq!(subs[1].headers, vec![("Referer".to_string(), "https://other.example/".to_string())]);
        assert!(parse_subs(None).is_empty());
    }

    #[test]
    fn extension_follows_content() {
        assert_eq!(ext_of(b"WEBVTT\n\n00:01.000 --> 00:02.000\nhi"), "vtt");
        assert_eq!(ext_of("\u{feff}WEBVTT".as_bytes()), "vtt");
        assert_eq!(ext_of(b"#EXTM3U\n#EXTINF:6,\nseg.vtt"), "vtt");
        assert_eq!(ext_of(b"[Script Info]\nTitle: x"), "ass");
        assert_eq!(ext_of(b"1\n00:00:01,000 --> 00:00:02,000\nhi"), "srt");
    }

    #[test]
    fn error_pages_are_not_subtitles() {
        assert!(!looks_like_subtitle(b"<!DOCTYPE html><html>"));
        assert!(!looks_like_subtitle(b"{\"error\":1}"));
        assert!(!looks_like_subtitle(b""));
        assert!(looks_like_subtitle(b"1\n00:00:01,000 --> 00:00:02,000\nhi"));
    }

    #[test]
    fn name_of_is_deterministic() {
        assert_eq!(name_of("https://a.example/sub.srt"), name_of("https://a.example/sub.srt"));
        assert_ne!(name_of("https://a.example/1.srt"), name_of("https://a.example/2.srt"));
    }

    #[test]
    fn plain_cache_counts_and_clears_owned_subdirs() {
        let dir = std::env::temp_dir().join(format!("ks-subcache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("auto_tr")).unwrap();
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        std::fs::write(dir.join("synced_a.srt"), b"hello").unwrap();
        std::fs::write(dir.join("auto_tr/a.srt"), b"123456").unwrap();
        std::fs::write(dir.join("downloads/b.srt"), b"7890").unwrap();
        let total: u64 = cache_files(&dir).into_iter().map(|(_, m)| m.len()).sum();
        assert_eq!(total, 15);
        clear_cache_in(&dir);
        assert_eq!(cache_files(&dir).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
