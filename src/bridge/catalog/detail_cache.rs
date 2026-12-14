//! `detail_cache/`: validated `load` answers (detail + episode list) on disk,
//! so a title opened again shows its episodes at once while a fresh `load`
//! refreshes it in the background (the `home_cache` idea, per title).
//!
//! Catalog metadata only. Header/cookie fields are removed; artwork with a
//! credential-looking URL loses it; an answer whose other text carries a
//! token, signature, cookie or userinfo URL is not written at all (episode
//! `data` must stay usable, so it is never rewritten). One file per title,
//! bounded in count and size, oldest dropped first.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

use super::home_cache::sensitive;

/// An answer older than this is not used.
pub const TTL_SECS: u64 = 2 * 3600;
/// Titles kept; the least recently used go first.
pub const MAX_ENTRIES: usize = 64;
/// One answer larger than this (a huge episode list) is not kept.
pub const MAX_BYTES: usize = 1 << 20;

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    provider: String,
    url: String,
    saved: u64,
    answer: Value,
}

pub fn dir() -> PathBuf {
    crate::brand::data_dir().join("detail_cache")
}

/// Stable (FNV-1a) file name of a title.
fn file_of(dir: &Path, provider: &str, url: &str) -> PathBuf {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in provider.bytes().chain([0u8]).chain(url.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    dir.join(format!("{h:016x}.json"))
}

/// Keys that carry request context, never cached.
fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["header", "cookie", "token", "auth", "password", "secret"].iter().any(|b| k.contains(b))
}

/// Artwork keys: a sensitive URL there is dropped, not a reason to refuse.
fn art_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["poster", "logo", "image", "thumb", "still", "banner", "backdrop", "background"].iter().any(|b| k.contains(b))
}

/// Whether free text (a URL, or JSON `data` with URLs inside) carries a
/// credential: any embedded http(s) URL is screened, and cookie/authorization
/// fields inside JSON text are refused too.
fn text_sensitive(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    if ["\"cookie", "set-cookie", "\"authorization", "bearer "].iter().any(|b| l.contains(b)) {
        return true;
    }
    let mut rest = l.as_str();
    while let Some(i) = rest.find("http") {
        let tail = &rest[i..];
        let end = tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | ',' | '}' | ']')).unwrap_or(tail.len());
        let url = &tail[..end];
        if url.contains("://") && sensitive(url) {
            return true;
        }
        rest = &tail[end.max(4)..];
    }
    false
}

/// The cacheable form of a `load` answer, or `None` when it cannot be kept
/// without a credential.
pub fn scrub(v: &Value) -> Option<Value> {
    fn walk(v: &mut Value) -> bool {
        match v {
            Value::Object(m) => {
                m.retain(|k, _| !secret_key(k));
                for (k, x) in m.iter_mut() {
                    if let Value::String(s) = x {
                        if text_sensitive(s) {
                            if art_key(k) {
                                s.clear();
                                continue;
                            }
                            return false;
                        }
                    } else if !walk(x) {
                        return false;
                    }
                }
                true
            }
            Value::Array(a) => a.iter_mut().all(walk),
            Value::String(s) => !text_sensitive(s),
            _ => true,
        }
    }
    let mut out = v.clone();
    walk(&mut out).then_some(out)
}

/// The kept answer for (provider, url), if fresh. Screened again on read.
pub fn get(dir: &Path, provider: &str, url: &str, now: u64) -> Option<Value> {
    let p = file_of(dir, provider, url);
    let bytes = std::fs::read(&p).ok()?;
    let e: Entry = serde_json::from_slice(&bytes).ok()?;
    if e.provider != provider || e.url != url || e.saved > now + 60 || now.saturating_sub(e.saved) > TTL_SECS {
        let _ = std::fs::remove_file(&p);
        return None;
    }
    // Recently used: kept longer by `put`'s eviction.
    if let Ok(f) = std::fs::File::options().write(true).open(&p) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
    scrub(&e.answer)
}

/// Keeps a validated answer (atomic `.part` + rename); oversize or
/// credential-carrying answers are skipped. Returns whether it was written.
pub fn put(dir: &Path, provider: &str, url: &str, answer: &Value, now: u64) -> bool {
    let Some(answer) = scrub(answer) else { return false };
    let e = Entry { provider: provider.to_owned(), url: url.to_owned(), saved: now, answer };
    let Ok(bytes) = serde_json::to_vec(&e) else { return false };
    if bytes.len() > MAX_BYTES || std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let p = file_of(dir, provider, url);
    let part = p.with_extension("json.part");
    if std::fs::write(&part, &bytes).is_err() || std::fs::rename(&part, &p).is_err() {
        let _ = std::fs::remove_file(&part);
        return false;
    }
    evict(dir, MAX_ENTRIES);
    true
}

/// Drops the least recently used files beyond `max`.
fn evict(dir: &Path, max: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= max {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    for (_, p) in files.iter().take(files.len() - max) {
        let _ = std::fs::remove_file(p);
    }
}

/// A short signature of an answer's episode list, to tell whether a fresh
/// `load` changed what the page shows.
pub fn episodes_sig(v: &Value) -> (usize, String) {
    let a = v.get("episodes").and_then(Value::as_array);
    let last = a.and_then(|a| a.last()).and_then(|e| e.get("data")).and_then(Value::as_str).unwrap_or("").to_owned();
    (a.map_or(0, Vec::len), last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ks-dc-{tag}-{}-{}", std::process::id(), super::super::home_cache::now_secs()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn answer() -> Value {
        json!({
            "name": "Show (2011) Season 1 1080p",
            "posterUrl": "https://img.x/p.jpg",
            "posterHeaders": { "Referer": "https://x.tv" },
            "episodes": [{ "name": "Episode 1", "data": "https://x.tv/show/s1e1" }, { "name": "Episode 2", "data": "{\"id\":7,\"url\":\"https://x.tv/e/2\"}" }]
        })
    }

    #[test]
    fn hit_miss_and_ttl() {
        let d = tmp("hit");
        assert!(get(&d, "P", "https://x.tv/show", 1000).is_none(), "miss before put");
        assert!(put(&d, "P", "https://x.tv/show", &answer(), 1000));
        let got = get(&d, "P", "https://x.tv/show", 1000 + 60).expect("hit");
        assert_eq!(got["episodes"].as_array().unwrap().len(), 2);
        assert!(got.get("posterHeaders").is_none(), "headers never kept");
        assert!(get(&d, "Q", "https://x.tv/show", 1060).is_none(), "other provider");
        assert!(get(&d, "P", "https://x.tv/show", 1000 + TTL_SECS + 1).is_none(), "2 h TTL");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn security_filter_refuses_credentials() {
        let mut a = answer();
        a["episodes"][0]["data"] = json!("https://cdn.x/v.m3u8?token=abc");
        assert!(scrub(&a).is_none(), "signed media URL in data");
        let mut a = answer();
        a["episodes"][1]["data"] = json!("{\"url\":\"https://x.tv/e\",\"Cookie\":\"sid=1\"}");
        assert!(scrub(&a).is_none(), "cookie inside JSON data");
        let mut a = answer();
        a["plot"] = json!("see https://u:p@x.tv/a");
        assert!(scrub(&a).is_none(), "userinfo URL");
        let mut a = answer();
        a["posterUrl"] = json!("https://img.x/p.jpg?sig=1");
        assert_eq!(scrub(&a).unwrap()["posterUrl"], "", "artwork loses a signed URL");
        let d = tmp("sec");
        let mut a = answer();
        a["episodes"][0]["data"] = json!("https://cdn.x/v?Expires=1&Signature=x");
        assert!(!put(&d, "P", "u", &a, 5));
        assert!(get(&d, "P", "u", 5).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bounded_lru() {
        let d = tmp("lru");
        for i in 0..5 {
            assert!(put(&d, "P", &format!("https://x.tv/{i}"), &answer(), 10));
        }
        evict(&d, 3);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn signature_tracks_episode_changes() {
        let a = answer();
        let mut b = answer();
        assert_eq!(episodes_sig(&a), episodes_sig(&b));
        b["episodes"].as_array_mut().unwrap().push(json!({ "data": "e3" }));
        assert_ne!(episodes_sig(&a), episodes_sig(&b));
    }
}
