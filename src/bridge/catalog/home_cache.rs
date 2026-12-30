//! `home_rows.json`: light snapshot of the last completed home screen, so the
//! next launch fills the rows in the first frame while fresh `mainPage`
//! answers are still on their way (the same idea as `hero.json`).
//!
//! Only catalog card metadata and public poster URLs are written: no poster
//! headers, and no URL that looks like it carries a token, cookie or signature
//! (such items lose their poster, or are dropped when the item URL itself does).

use serde::{Deserialize, Serialize};
use std::path::Path;

/// A snapshot older than this is ignored.
pub const TTL_SECS: u64 = 24 * 3600;
pub const MAX_ROWS: usize = 40;
pub const MAX_ITEMS: usize = 30;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CItem {
    pub provider: String,
    pub url: String,
    pub title: String,
    pub poster: String,
    pub kind: String,
    pub year: Option<i64>,
    pub quality: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CRow {
    pub pi: usize,
    pub ord: usize,
    pub title: String,
    pub provider: String,
    pub items: Vec<CItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub saved: u64,
    pub rows: Vec<CRow>,
}

pub fn path() -> std::path::PathBuf {
    // A child's home page never starts from the rows of the other one.
    crate::brand::data_dir().join(if crate::services::metadata::kids::on() { "home_rows-kids.json" } else { "home_rows.json" })
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// True when a URL could carry a credential or a signature, or has userinfo.
pub fn sensitive(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    if let Some(rest) = l.split_once("://").map(|(_, r)| r) {
        if rest.split('/').next().is_some_and(|auth| auth.contains('@')) {
            return true;
        }
    }
    let Some((_, q)) = l.split_once('?') else { return false };
    const BAD: [&str; 14] = ["token", "sig", "signature", "expires", "key", "auth", "cookie", "session", "jwt", "x-amz", "policy", "secret", "pass", "hash"];
    q.split(['&', ';']).any(|kv| {
        let k = kv.split('=').next().unwrap_or("");
        BAD.iter().any(|b| k.contains(b))
    })
}

/// Hero snapshots are stricter than home rows: only anonymous HTTPS
/// artwork and an optional query-free Referer may survive a restart.
pub fn hero_safe(url: &str, poster: &str, art: &str, headers: &[(String, String)]) -> bool {
    let public = |s: &str| {
        !sensitive(s) && reqwest::Url::parse(s).is_ok_and(|u| {
            u.scheme() == "https" && u.query().is_none() && u.fragment().is_none()
                && u.username().is_empty() && u.password().is_none()
        })
    };
    public(url) && public(art) && (poster.is_empty() || public(poster))
        && headers.iter().all(|(k, v)| k.eq_ignore_ascii_case("referer") && public(v))
}

/// The cacheable form of an item; `None` when its URL is sensitive. The poster
/// is dropped when it is sensitive or needs request headers.
pub fn clean(mut it: CItem, has_poster_headers: bool) -> Option<CItem> {
    if it.url.is_empty() || it.title.is_empty() || sensitive(&it.url) {
        return None;
    }
    if has_poster_headers || sensitive(&it.poster) {
        it.poster.clear();
    }
    Some(it)
}

/// Rows of a completed home, capped; empty rows are left out.
pub fn build(rows: Vec<CRow>, now: u64) -> Snapshot {
    let rows = rows
        .into_iter()
        .filter_map(|mut r| {
            r.items.truncate(MAX_ITEMS);
            (!r.items.is_empty()).then_some(r)
        })
        .take(MAX_ROWS)
        .collect();
    Snapshot { saved: now, rows }
}

/// Parse `bytes`; stale, future-dated or corrupt snapshots yield `None`. Items
/// are screened again (a hand-edited file never gets past `sensitive`).
pub fn parse(bytes: &[u8], now: u64) -> Option<Snapshot> {
    let mut s: Snapshot = serde_json::from_slice(bytes).ok()?;
    if s.saved > now + 60 || now.saturating_sub(s.saved) > TTL_SECS {
        return None;
    }
    for r in &mut s.rows {
        r.items.retain(|i| !i.url.is_empty() && !i.title.is_empty() && !sensitive(&i.url));
        for i in &mut r.items {
            if sensitive(&i.poster) {
                i.poster.clear();
            }
        }
    }
    s.rows.retain(|r| !r.items.is_empty());
    (!s.rows.is_empty()).then_some(s)
}

pub fn read(path: &Path, now: u64) -> Option<Snapshot> {
    parse(&std::fs::read(path).ok()?, now)
}

/// Atomic write via `.part` + rename.
pub fn write(path: &Path, s: &Snapshot) {
    let Ok(bytes) = serde_json::to_vec(s) else { return };
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    let part = path.with_extension("json.part");
    if std::fs::write(&part, &bytes).is_err() {
        return;
    }
    if std::fs::rename(&part, path).is_err() {
        let _ = std::fs::remove_file(path);
        if std::fs::rename(&part, path).is_err() {
            let _ = std::fs::remove_file(&part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(url: &str, poster: &str) -> CItem {
        CItem { provider: "P".into(), url: url.into(), title: "T".into(), poster: poster.into(), kind: "Movie".into(), year: Some(2020), quality: String::new() }
    }
    fn row(n: usize) -> CRow {
        CRow { pi: 0, ord: n, title: format!("R{n}"), provider: "P".into(), items: vec![item("https://a.b/x", "https://img.b/p.jpg")] }
    }

    #[test]
    fn sensitive_urls_are_detected() {
        assert!(sensitive("https://a.b/v.m3u8?token=abc"));
        assert!(sensitive("https://a.b/v?Expires=1&Signature=x"));
        assert!(sensitive("https://u:p@a.b/x"));
        assert!(!sensitive("https://image.tmdb.org/t/p/w500/x.jpg"));
        assert!(!sensitive("https://a.b/film?id=7&page=2"));
    }

    #[test]
    fn clean_drops_credentials_but_keeps_card_metadata() {
        assert!(clean(item("https://a.b/x?token=1", ""), false).is_none());
        assert_eq!(clean(item("https://a.b/x", "https://i.b/p.jpg?sig=1"), false).unwrap().poster, "");
        assert_eq!(clean(item("https://a.b/x", "https://i.b/p.jpg"), true).unwrap().poster, "");
        assert_eq!(clean(item("https://a.b/x", "https://i.b/p.jpg"), false).unwrap().poster, "https://i.b/p.jpg");
    }

    #[test]
    fn snapshot_roundtrips_within_ttl_and_expires_after() {
        let dir = std::env::temp_dir().join(format!("ks-hr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("home_rows.json");
        let snap = build(vec![row(0), row(1)], 1_000_000);
        write(&p, &snap);
        assert_eq!(read(&p, 1_000_000 + 60), Some(snap.clone()));
        assert_eq!(read(&p, 1_000_000 + TTL_SECS + 1), None, "24 h TTL");
        assert!(std::fs::read_to_string(&p).unwrap().find("headers").is_none());
        std::fs::write(&p, b"{not json").unwrap();
        assert_eq!(read(&p, 1_000_000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_caps_and_skips_empty_rows() {
        let mut big = row(0);
        big.items = (0..100).map(|i| item(&format!("https://a.b/{i}"), "")).collect();
        let mut empty = row(1);
        empty.items.clear();
        let s = build(vec![big, empty], 5);
        assert_eq!(s.rows.len(), 1);
        assert_eq!(s.rows[0].items.len(), MAX_ITEMS);
    }

    #[test]
    fn parse_screens_hand_edited_files() {
        let mut r = row(0);
        r.items.push(item("https://a.b/y?token=1", ""));
        let bytes = serde_json::to_vec(&Snapshot { saved: 10, rows: vec![r] }).unwrap();
        let s = parse(&bytes, 10).unwrap();
        assert_eq!(s.rows[0].items.len(), 1);
    }
}
