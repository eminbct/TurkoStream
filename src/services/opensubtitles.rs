//! Online subtitle discovery (OpenSubtitles v3 Stremio keyless addon),
//! ranking, ZIP season-pack extraction, and UTF-8/Turkish normalization.
//!
//! OpenSubtitles v3 and season-pack ZIP selection logic are adapted from
//! `references/skystream` (GPL-3.0; see `THIRD_PARTY.md`).

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

use crate::services::sub_providers;
use crate::services::subtitle_extract::{decode_subtitle_bytes, looks_healthy_turkish, SubDoc};

const USER_AGENT: &str = "TurkoStream/1.0";
const TIMEOUT: Duration = Duration::from_secs(12);
const HASH_CHUNK: u64 = 65536;
const MAX_RESULTS: usize = 60;
const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
const MIN_SUB_BYTES: u64 = 1024;
const MAX_ARCHIVE_ENTRIES: usize = 2000;

/// Online subtitle candidate from OpenSubtitles or an optional provider
/// (`sub_providers`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SubResult {
    #[serde(default, alias = "SubFileName")]
    pub name: String,
    #[serde(default, alias = "SubLanguageID")]
    pub lang: String,
    #[serde(default, alias = "SubDownloadLink")]
    pub download_link: String,
    #[serde(default, alias = "SubDownloadsCnt")]
    pub downloads: String,
    #[serde(default, alias = "MatchedBy")]
    pub matched_by: String,
    #[serde(default, alias = "MovieReleaseName")]
    pub release: String,
    /// Every release the uploader says this file fits (SubSource, SubDL, Wyzie);
    /// `rank` keeps the best fitting one in `release`.
    #[serde(default)]
    pub releases: Vec<String>,
    #[serde(default, alias = "MovieFPS")]
    pub fps: String,
    #[serde(default, alias = "SeriesSeason")]
    pub season: String,
    #[serde(default, alias = "SeriesEpisode")]
    pub episode: String,
    #[serde(default, alias = "SubLastTS")]
    pub last_ts: String,
    /// Provider display tag (`OpenSubtitles`, `SubSource`, `SubDL`, `Wyzie`).
    /// It also picks the hosts a download may come from.
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub hearing_impaired: bool,
    /// Provider `releaseGroup` (lowercase), empty when not reported.
    #[serde(default)]
    pub group: String,
    /// Provider `releaseFormat` (`DVD`, `HDTV`, `WEB`, `BluRay`), empty when not reported.
    #[serde(default)]
    pub format: String,
    /// Provider `SubEncoding` (`CP1254`, `UTF-8`...), used only as a decode hint.
    #[serde(default)]
    pub encoding: String,
    /// Computed match quality score (higher is better).
    #[serde(default)]
    pub score: i32,
}

/// What is known about the playing video, for search & ranking.
#[derive(Debug, Clone, Default)]
pub struct Fit {
    pub season: u32,
    pub episode: u32,
    /// Release/file name (`Show.S01E02.1080p.WEB-DL.x264-GRP`).
    pub release: String,
    pub fps: f64,
    pub duration: f64,
    /// IMDb ID (`tt0944947`), if known from catalog `Detail.ids` or `resolve_title`.
    pub imdb_id: String,
    pub series: bool,
    pub year: i32,
    /// The user allowed the release/file name to go with a hash search
    /// (`smart_sub.share_filename`); off: only hash and size.
    pub share_filename: bool,
}

/// The bare release name for a provider: no URL (host, signed query), no
/// folders, at most 200 characters; empty when nothing safe is left.
pub fn shareable_name(release: &str) -> String {
    let r = release.trim();
    let r = r.split(['?', '#']).next().unwrap_or("");
    let base = r.rsplit(['/', '\\']).next().unwrap_or("");
    if base.contains(':') || base.contains('@') {
        return String::new();
    }
    base.chars().filter(|c| !matches!(c, '&' | '=' | '%' | '+')).take(200).collect::<String>().trim().to_string()
}

fn http() -> &'static Client {
    crate::util::http::client()
}

const HOSTS: &[&str] = &["strem.io", "opensubtitles.org", "opensubtitles.com"];

/// HTTPS on its usual port, without credentials, on one of `hosts` or below it.
pub(crate) fn https_on(u: &reqwest::Url, hosts: &[&str]) -> bool {
    u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str().is_some_and(|h| {
            let h = h.to_ascii_lowercase();
            hosts.iter().any(|d| h == *d || h.strip_suffix(*d).is_some_and(|rest| rest.ends_with('.')))
        })
}

/// Download links come from provider JSON: accept only HTTPS on that
/// provider's own hosts, so a response cannot point the downloader anywhere
/// else, another provider included.
fn allowed_download(provider: &str, link: &str) -> bool {
    reqwest::Url::parse(link).is_ok_and(|u| https_on(&u, sub_providers::hosts(provider).unwrap_or(HOSTS)))
}

const MAX_REDIRECTS: usize = 5;

/// Resolves one redirect hop; the target must itself be an allowed download.
fn redirect_target(provider: &str, base: &reqwest::Url, location: Option<&str>) -> Result<reqwest::Url, String> {
    let next = location.and_then(|loc| base.join(loc).ok()).ok_or("Altyazı yönlendirmesi geçersiz")?;
    if !allowed_download(provider, next.as_str()) {
        return Err("Altyazı yönlendirmesi güvenilir bir sağlayıcıya ait değil".into());
    }
    Ok(next)
}

/// Normalize language tag to 3-letter code (`tur`, `eng`, ...) for uniform UI & ranking.
pub fn norm_lang3(s: &str) -> String {
    match crate::util::lang_code(s).as_deref() {
        Some("tr") => "tur".into(),
        Some("en") => "eng".into(),
        Some("pt") => "por".into(),
        Some("es") => "spa".into(),
        Some("fr") => "fre".into(),
        Some("de") => "ger".into(),
        Some("it") => "ita".into(),
        Some("ru") => "rus".into(),
        Some("ja") => "jpn".into(),
        Some("ko") => "kor".into(),
        Some("zh") => "chi".into(),
        Some("ar") => "ara".into(),
        Some("hi") => "hin".into(),
        Some(other) => other.to_string(),
        None => {
            let l = s.trim().to_ascii_lowercase();
            if l.len() == 3 { l } else { s.trim().to_string() }
        }
    }
}

pub(crate) fn lang_matches_filter(item_lang: &str, filter: &str) -> bool {
    if filter.trim().is_empty() {
        return true;
    }
    let want = norm_lang3(filter);
    let got = norm_lang3(item_lang);
    want == got || crate::util::same_language(item_lang, filter)
}

pub(crate) fn clean_imdb(id: &str) -> Option<String> {
    let s = id.trim();
    if s.is_empty() {
        return None;
    }
    let digits = s.strip_prefix("tt").unwrap_or(s);
    if !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    if digits.len() >= 6 { Some(format!("tt{digits}")) } else { None }
}

/// Strip `S01E02` / `1x02` tail from a query to obtain the bare show title.
fn clean_title_query(query: &str) -> String {
    let mut out = Vec::new();
    for tok in query.split_whitespace() {
        let low = tok.to_ascii_lowercase();
        let is_ep = (low.starts_with('s') && low.contains('e') && low[1..].chars().all(|c| c.is_ascii_digit() || c == 'e'))
            || (low.contains('x') && low.split('x').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())));
        if is_ep {
            break;
        }
        out.push(tok);
    }
    let joined = out.join(" ");
    if joined.trim().is_empty() { query.trim().to_string() } else { joined }
}

// ---------------------------------------------------------------------------
// Provider 1: OpenSubtitles v3 (Stremio Public Keyless Addon)
// ---------------------------------------------------------------------------

/// Stremio addon URL; with a file hash the optional extra segment
/// (`videoHash`/`videoSize`/`filename`) lets the provider return hash matches.
fn v3_url(kind: &str, id: &str, hash: Option<&(String, u64)>, release: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse("https://opensubtitles-v3.strem.io/subtitles").map_err(|e| e.to_string())?;
    {
        let mut seg = url.path_segments_mut().map_err(|_| "URL".to_string())?;
        seg.push(kind);
        match hash {
            Some((h, size)) if *size > 0 && h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                seg.push(id);
                let file = shareable_name(release);
                let mut extra = format!("videoHash={h}&videoSize={size}");
                if !file.trim().is_empty() {
                    extra.push_str(&format!("&filename={}", file.trim()));
                }
                seg.push(&format!("{extra}.json"));
            }
            _ => {
                seg.push(&format!("{id}.json"));
            }
        }
    }
    Ok(url)
}

pub const MISSING_ID: &str = "IMDb kimliği çözülemedi.";
pub const MISSING_EP: &str = "Sezon veya bölüm doğrulanamadı.";
pub const ARCHIVE_ERROR: &str = "Altyazı arşivi açılamadı veya bölüm eşleşmedi.";

fn request_id(fit: &Fit) -> Result<(&'static str, String), String> {
    let imdb = clean_imdb(&fit.imdb_id).ok_or(MISSING_ID)?;
    if fit.series || fit.season != 0 || fit.episode != 0 {
        if fit.season == 0 || fit.episode == 0 { return Err(MISSING_EP.into()); }
        Ok(("series", format!("{imdb}:{}:{}", fit.season, fit.episode)))
    } else {
        Ok(("movie", imdb))
    }
}

async fn search_opensubtitles_v3(fit: &Fit, lang_filter: &str, hash: Option<&(String, u64)>) -> Result<SearchBundle, String> {
    let (kind, id) = request_id(fit)?;
    let url = v3_url(kind, &id, hash, if fit.share_filename { &fit.release } else { "" })?;
    let resp = http()
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("OpenSubtitles v3: {}", e.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("OpenSubtitles v3: HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| format!("OpenSubtitles v3 parse: {}", e.without_url()))?;
    parse_v3(&body, lang_filter)
}

/// The answer holds every language: it is counted whole, then filtered.
fn parse_v3(body: &Value, lang_filter: &str) -> Result<SearchBundle, String> {
    let items = body.get("subtitles").and_then(Value::as_array).ok_or("OpenSubtitles yanıtı geçersiz.")?;
    let mut results = merge(items.iter().filter_map(|i| parse_v3_item(i, "")));
    let mut lang_counts = HashMap::new();
    count_languages(&mut lang_counts, results.iter());
    results.retain(|r| lang_matches_filter(&r.lang, lang_filter));
    Ok(SearchBundle { results, lang_counts })
}

fn count_languages<'a>(counts: &mut HashMap<String, usize>, items: impl Iterator<Item = &'a SubResult>) {
    for r in items.filter(|r| !r.lang.is_empty()) {
        *counts.entry(r.lang.clone()).or_default() += 1;
    }
}

fn parse_v3_item(item: &Value, lang_filter: &str) -> Option<SubResult> {
    let link = item.get("url").and_then(Value::as_str).unwrap_or("").trim();
    let raw_lang = item.get("lang").and_then(Value::as_str).unwrap_or("");
    if link.is_empty() || !lang_matches_filter(raw_lang, lang_filter) {
        return None;
    }
    let lang = norm_lang3(raw_lang);
    let id_str = item.get("id").and_then(Value::as_str).unwrap_or("sub");
    let text = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let num = |k: &str| item.get(k).and_then(|v| v.as_u64().or_else(||v.as_str()?.parse().ok())).map(|n| n.to_string()).unwrap_or_default();
    let mut name = text("subtitleFileName");
    if name.is_empty() {
        name = format!("OpenSubtitles ({id_str}).srt");
    }
    let fps = item
        .get("fpsMilli")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| format!("{:.3}", n as f64 / 1000.0))
        .unwrap_or_default();
    let other = text("releaseOther").to_lowercase();
    Some(SubResult {
        name,
        lang,
        download_link: link.to_string(),
        downloads: String::new(),
        // `m`: "h" = matched by file hash, otherwise by IMDb id.
        matched_by: if item.get("m").and_then(Value::as_str) == Some("h") { "moviehash" } else { "imdb" }.into(),
        release: text("movieReleaseName"),
        releases: Vec::new(),
        fps,
        season: num("season"),
        episode: num("episode"),
        last_ts: String::new(),
        provider: "OpenSubtitles".into(),
        hearing_impaired: other.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| matches!(w, "hi" | "sdh" | "hearing")),
        group: text("releaseGroup").to_lowercase(),
        format: text("releaseFormat"),
        encoding: text("SubEncoding"),
        score: 0,
    })
}

// ---------------------------------------------------------------------------
// Discovery & Ranking
// ---------------------------------------------------------------------------

const SEARCH_TTL: Duration = Duration::from_mins(10);
const SEARCH_CACHE_MAX: usize = 64;
/// The optional providers, on top of the time OpenSubtitles itself takes.
const EXTRA_WAIT: Duration = Duration::from_secs(6);
/// The same once OpenSubtitles has a usable Turkish file.
const EXTRA_GRACE: Duration = Duration::from_millis(1500);

/// Complete answers of recent searches, in memory only. Unranked: the same
/// answer is ranked again for the release that plays.
struct SearchCache(Vec<(String, Instant, SearchBundle)>);

static SEARCHES: Mutex<SearchCache> = Mutex::new(SearchCache(Vec::new()));

impl SearchCache {
    fn get(&mut self, key: &str, now: Instant) -> Option<SearchBundle> {
        self.0.retain(|(_, at, _)| now.saturating_duration_since(*at) < SEARCH_TTL);
        self.0.iter().find(|(k, ..)| k == key).map(|(.., v)| v.clone())
    }

    fn put(&mut self, key: String, now: Instant, v: SearchBundle) {
        self.0.retain(|(k, ..)| *k != key);
        // Oldest first.
        if self.0.len() >= SEARCH_CACHE_MAX {
            self.0.remove(0);
        }
        self.0.push((key, now, v));
    }
}

/// All that changes the answer of the providers. Nothing used only for the
/// ranking (FPS, duration, the release that plays).
fn search_key(hash: Option<&(String, u64)>, query: &str, lang: &str, fit: &Fit, providers: &str) -> String {
    let title = clean_imdb(&fit.imdb_id).unwrap_or_else(|| format!("{}|{}", clean_title_query(query).to_lowercase(), fit.year));
    let hash = hash.map_or_else(String::new, |(h, size)| {
        let name = if fit.share_filename { shareable_name(&fit.release) } else { String::new() };
        format!("{h}:{size}:{name}")
    });
    format!("{title}|{}|{}|{}|{}|{hash}|{providers}", fit.series, fit.season, fit.episode, lang.trim().to_lowercase())
}

/// What a search found.
#[derive(Clone, Debug, Default)]
pub struct SearchBundle {
    pub results: Vec<SubResult>,
    /// Files per language (`tur`, `eng`...), before the `MAX_RESULTS` limit.
    /// From OpenSubtitles every language, whatever was searched for; from the
    /// optional providers only the languages they were asked for.
    pub lang_counts: HashMap<String, usize>,
}

/// `search_with_counts` without the counts.
pub async fn search(
    file_hash: Option<(String, u64)>,
    query: &str,
    lang: &str,
    fit: &Fit,
) -> Result<Vec<SubResult>, String> {
    Ok(search_with_counts(file_hash, query, lang, fit).await?.results)
}

/// Search OpenSubtitles v3 and, with the user's own keys, SubSource, SubDL and
/// Wyzie (`sub_providers`): one pool, ranked together. Resolves missing IMDb ID
/// automatically via `smartskip::online::resolve_title` when `fit.imdb_id` is
/// empty. The same search within ten minutes makes no request.
pub async fn search_with_counts(
    file_hash: Option<(String, u64)>,
    query: &str,
    lang: &str,
    fit: &Fit,
) -> Result<SearchBundle, String> {
    if (fit.series || fit.season != 0 || fit.episode != 0) && (fit.season == 0 || fit.episode == 0) {
        return Err(MISSING_EP.into());
    }
    let key = search_key(file_hash.as_ref(), query, lang, fit, &sub_providers::state_tag());
    let held = SEARCHES.lock().ok().and_then(|mut c| c.get(&key, Instant::now()));
    let mut found = if let Some(v) = held {
        v
    } else {
        let (v, complete) = Box::pin(search_all(file_hash.as_ref(), query, lang, fit)).await?;
        // A provider that failed is asked again the next time.
        if complete {
            if let Ok(mut c) = SEARCHES.lock() {
                c.put(key, Instant::now(), v.clone());
            }
        }
        v
    };
    rank(&mut found.results, fit);
    found.results.truncate(MAX_RESULTS);
    Ok(found)
}

/// The merged answers, and whether every provider in use gave one.
async fn search_all(hash: Option<&(String, u64)>, query: &str, lang: &str, fit: &Fit) -> Result<(SearchBundle, bool), String> {
    let mut eff_fit = fit.clone();
    if clean_imdb(&eff_fit.imdb_id).is_none() && !query.trim().is_empty() {
        let title = clean_title_query(query);
        let year = (eff_fit.year > 1900).then_some(eff_fit.year);
        let is_series = eff_fit.series || eff_fit.season > 0 || eff_fit.episode > 0;
        if let (Some(imdb), _) = crate::services::smartskip::online::resolve_title(&title, year, is_series).await {
            eff_fit.imdb_id = imdb;
        }
    }
    request_id(&eff_fit)?;

    let extras = sub_providers::search(&eff_fit, lang);
    tokio::pin!(extras);
    let mut extra = None;
    let main = {
        let main = search_opensubtitles_v3(&eff_fit, lang, hash);
        tokio::pin!(main);
        loop {
            tokio::select! {
                r = &mut main => break r,
                e = &mut extras, if extra.is_none() => extra = Some(e),
            }
        }
    };
    let (extra, extra_complete) = if let Some(e) = extra {
        e
    } else {
        let usable = main.as_ref().is_ok_and(|v| v.results.iter().any(|r| base_eligible(r, &eff_fit) && !unfit_copy(r, &eff_fit)));
        tokio::time::timeout(if usable { EXTRA_GRACE } else { EXTRA_WAIT }, extras).await.unwrap_or_default()
    };
    let complete = main.is_ok() && extra_complete;
    let SearchBundle { results, mut lang_counts } = match main {
        Ok(v) => v,
        // Another provider answered: its files are better than an error.
        Err(e) if extra.is_empty() => return Err(e),
        Err(e) => {
            tracing::info!("subtitle search: {e}");
            SearchBundle::default()
        }
    };
    let results = merge(results.into_iter().chain(extra));
    count_languages(&mut lang_counts, results.iter().filter(|r| r.provider != "OpenSubtitles"));
    Ok((SearchBundle { results, lang_counts }, complete))
}

fn merge(items: impl Iterator<Item = SubResult>) -> Vec<SubResult> {
    let mut seen = std::collections::HashSet::new();
    let mut seen_content = std::collections::HashSet::new();
    items
        .filter(|i| !i.download_link.is_empty() && seen.insert(i.download_link.clone()) && seen_content.insert(content_key(i)))
        .collect()
}

/// Same upload mirrored under several ids: identical language, file name,
/// release, FPS and episode. Dropped before ranking so it is never downloaded
/// twice. Copies under other names are found by `content_fingerprint`. The
/// optional providers give no file name, so there only the link tells them apart.
fn content_key(r: &SubResult) -> String {
    let file = if r.releases.is_empty() { r.name.to_lowercase() } else { r.download_link.clone() };
    format!("{}|{}|{}|{}|{}|{}", r.lang, file, r.release.to_lowercase(), r.fps, r.season, r.episode)
}

/// Order: another episode's subtitle last; then Turkish (nothing to translate),
/// English (best source for translation), the rest; within each, by rich
/// Bazarr/Subliminal-style fit score (hash, release group, source class, FPS,
/// duration fit, non-HI, non-forced, non-AI). Leaks and split halves go after
/// every clean file of their language.
fn rank(v: &mut [SubResult], fit: &Fit) {
    for r in v.iter_mut() {
        best_release(r, fit);
        r.score = fit_score(r, fit);
    }
    v.sort_by_cached_key(|r| {
        let lang_tier = match r.lang.as_str() {
            "tur" | "tr" => 0,
            "eng" | "en" => 1,
            _ => 2,
        };
        (other_episode(r, fit), lang_tier, unfit_copy(r, fit), -r.score)
    });
}

/// One file can be made for several releases: the one closest to the video
/// speaks for it.
fn best_release(r: &mut SubResult, fit: &Fit) {
    let mut best = None;
    for name in std::mem::take(&mut r.releases) {
        r.release.clone_from(&name);
        let key = (other_episode(r, fit), unfit_copy(r, fit), -fit_score(r, fit));
        if best.as_ref().is_none_or(|(k, _)| key < *k) {
            best = Some((key, name.clone()));
        }
        r.releases.push(name);
    }
    if let Some((_, name)) = best {
        if r.name.is_empty() {
            r.name.clone_from(&name);
        }
        r.release = name;
    }
}

fn full_dialogue(r: &SubResult) -> bool {
    !format!("{} {}", r.release, r.name).to_lowercase().split(|c: char| !c.is_alphanumeric())
        .any(|w| matches!(w, "forced" | "signs" | "zorunlu" | "songs" | "lyrics" | "commentary" | "yorum"))
}

fn other_episode(r: &SubResult, fit: &Fit) -> bool {
    let n = |s: &str| s.trim().parse::<u32>().unwrap_or(0);
    if fit.season > 0 && fit.episode > 0 {
        let (rs, re) = (n(&r.season), n(&r.episode));
        if (!r.season.is_empty() && rs != fit.season) || (!r.episode.is_empty() && re != fit.episode) {
            return true;
        }
        if let Some(tag) = episode_tag_of(&format!("{} {}", r.release, r.name)) {
            let text = format!("{} {}", r.release, r.name);
            if tag.season.is_some_and(|s| s != fit.season) || (tag.episode != fit.episode && !double_ep_covers(&text, fit.episode)) {
                return true;
            }
        }
    }
    false
}

fn base_eligible(r: &SubResult, fit: &Fit) -> bool {
    r.lang == "tur" && full_dialogue(r) && !other_episode(r, fit)
        && (!fit.series || (fit.season > 0 && fit.episode > 0
            && !double_ep_covers(&fit.release, fit.episode)
            && [&r.release, &r.name].iter().all(|n| {
                !double_ep_covers(n, fit.episode)
                    && episode_tag_of(n).is_none_or(|t| t.season.is_none_or(|s| s == fit.season) && t.episode == fit.episode)
            })))
}

/// A full-dialogue subtitle of this episode, in any language but Turkish: a
/// source for machine translation.
pub fn translation_source(r: &SubResult, fit: &Fit) -> bool {
    norm_lang3(&r.lang) != "tur" && full_dialogue(r) && !other_episode(r, fit)
}

pub fn eligible(r: &SubResult, fit: &Fit) -> bool {
    r.score >= -15 && base_eligible(r, fit) && !unfit_copy(r, fit)
}

/// Pure fallback over `results`: when no TR candidate meets the `-15` score floor,
/// returns the single best-scoring TR candidate that still passes `full_dialogue`,
/// `!other_episode`, and series episode checks; a leak or a split half only when
/// there is nothing else. Callers MUST NOT auto-apply a
/// relaxed pick unsynced — it is only kept if `sub_sync` returns a verified plan.
pub fn pick_relaxed_tr<'a>(results: &'a [SubResult], fit: &Fit) -> Option<&'a SubResult> {
    if results.iter().any(|r| eligible(r, fit)) {
        return None;
    }
    results
        .iter()
        .filter(|r| base_eligible(r, fit))
        .max_by_key(|r| (!unfit_copy(r, fit), r.score))
}

/// Single auto-select decision for Turkish subtitles (coordinator + preload).
/// `results` is already ranked. A candidate is rejected only on a definite
/// episode contradiction (`other_episode`); missing season/episode info is
/// not a contradiction and stays eligible.
#[cfg(test)]
pub fn pick_auto_tr<'a>(results: &'a [SubResult], fit: &Fit) -> Option<&'a SubResult> {
    results
        .iter()
        .find(|r| eligible(r, fit))
}

/// Even a hash match can fail to download, parse, activate or align.
pub struct AutoPick<'a> {
    pub best: &'a SubResult,
    pub alternates: Vec<&'a SubResult>,
    /// True when no candidate met the `-15` score floor and `best` is the single
    /// relaxed fallback: must only be applied after `sub_sync` verifies it.
    pub relaxed: bool,
}

pub fn pick_auto_tr_with_alternates<'a>(results: &'a [SubResult], fit: &Fit) -> Option<AutoPick<'a>> {
    let mut seen = std::collections::HashSet::new();
    let mut matches = results.iter().filter(|r| eligible(r, fit) && seen.insert(content_key(r)));
    if let Some(best) = matches.next() {
        return Some(AutoPick { best, alternates: matches.take(2).collect(), relaxed: false });
    }
    let best = pick_relaxed_tr(results, fit)?;
    Some(AutoPick { best, alternates: Vec::new(), relaxed: true })
}

fn source_class(tags: &[String]) -> Option<&'static str> {
    if tags.iter().any(|t| matches!(t.as_str(), "web" | "webdl" | "webrip" | "amzn" | "nf" | "dsnp" | "hmax" | "atvp" | "hulu")) {
        Some("web")
    } else if tags.iter().any(|t| matches!(t.as_str(), "bluray" | "bdrip" | "brrip" | "remux")) {
        Some("bluray")
    } else if tags.iter().any(|t| t == "hdtv") {
        Some("hdtv")
    } else if tags.iter().any(|t| t == "dvdrip") {
        Some("dvd")
    } else {
        None
    }
}

const KNOWN_TAGS: &[&str] = &[
    "web", "webdl", "webrip", "bluray", "bdrip", "brrip", "hdtv", "dvdrip",
    "amzn", "nf", "dsnp", "hmax", "atvp", "hulu", "720p", "1080p", "2160p",
    "remux", "x264", "x265", "h264", "h265", "hevc", "proper", "repack",
];

/// Technical and language words that stand after a hyphen (`WEB-DL`,
/// `DTS-HD`, `HEVC-10bit`) and name no release group.
const NOT_A_GROUP: &[&str] = &[
    "dl", "rip", "x264", "x265", "hevc", "h264", "h265", "264", "265", "avc", "av1", "xvid", "divx",
    "hdr", "hdr10", "dv", "dovi", "sdr", "uhd", "hd", "ddp", "ddp5", "dd", "dd5", "aac", "aac2", "ac3", "eac3", "dts",
    "ma", "es", "hra", "truehd", "atmos", "flac", "opus", "8bit", "10bit", "12bit",
    "web", "webdl", "webrip", "bluray", "ray", "bdrip", "brrip", "hdtv", "dvd", "dvdrip", "remux",
    "proper", "repack", "multi", "dual", "sub", "subs", "dub", "dubbed", "forced", "sdh", "hi", "cc",
    "tr", "tur", "turkish", "en", "eng", "english", "srt", "ass", "ssa", "vtt", "mkv", "mp4", "avi",
];

/// Lowercase words of a release name, hyphenated source tags joined.
fn release_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace("web-dl", "webdl")
        .replace("web-rip", "webrip")
        .replace("blu-ray", "bluray")
        .replace("h.264", "h264")
        .replace("h.265", "h265")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn is_year(w: &str) -> bool {
    w.len() == 4 && (w.starts_with("19") || w.starts_with("20")) && w.bytes().all(|b| b.is_ascii_digit())
}

/// `s01`, `e05`, `s01e05`, `1x05`.
fn is_episode_word(w: &str) -> bool {
    w.contains(['s', 'e', 'x']) && w.starts_with(|c: char| matches!(c, 's' | 'e') || c.is_ascii_digit())
        && w.ends_with(|c: char| c.is_ascii_digit())
        && w.chars().all(|c| c.is_ascii_digit() || matches!(c, 's' | 'e' | 'x'))
}

/// A word only the technical part of a release name has.
fn is_release_word(w: &str) -> bool {
    is_year(w) || is_episode_word(w) || KNOWN_TAGS.contains(&w)
}

/// The release group: the word right after the last hyphen. Not a technical
/// word (`WEB-DL.x264`), a number or an episode, and not the second half of a
/// title (`Spider-Man.2002.1080p`): the technical part stands before it.
fn release_group(s: &str) -> Option<String> {
    let base = s.rsplit(['/', '\\']).next().unwrap_or(s);
    let (head, tail) = base.rsplit_once('-')?;
    if tail.starts_with(char::is_whitespace) || !release_words(head).iter().any(|w| is_release_word(w)) {
        return None;
    }
    let mut words = release_words(tail).into_iter();
    let group = words.next().filter(|g| {
        g.len() >= 2
            && g.is_ascii()
            && !g.bytes().all(|b| b.is_ascii_digit())
            && !is_episode_word(g)
            && !KNOWN_TAGS.contains(&g.as_str())
            && !NOT_A_GROUP.contains(&g.as_str())
    })?;
    // `-GRP.repack.tr.srt` is fine, `-Man.2002.1080p` is a title.
    words.all(|w| matches!(w.as_str(), "proper" | "repack") || !is_release_word(&w)).then_some(group)
}

fn release_tags(s: &str) -> Vec<String> {
    let mut tags: Vec<String> = release_words(s).into_iter().filter(|w| KNOWN_TAGS.contains(&w.as_str())).collect();
    tags.extend(release_group(s).map(|g| format!("grp:{g}")));
    tags
}

/// A copy made from a cinema or a leak, by its kind. `sure` words are enough
/// on their own; the short ones are also titles and file extensions.
fn leak_kind(w: &str, sure: bool) -> Option<&'static str> {
    Some(match w {
        "hdcam" | "camrip" | "hqcam" | "hdcamrip" => "cam",
        "telesync" | "hdts" | "hqts" | "hdtsrip" | "tsrip" => "ts",
        "telecine" | "hdtc" | "hdtcrip" => "tc",
        "screener" | "dvdscr" | "bdscr" | "webscr" | "dvdscreener" => "scr",
        "workprint" => "workprint",
        "cam" if !sure => "cam",
        "ts" if !sure => "ts",
        "tc" if !sure => "tc",
        "scr" if !sure => "scr",
        "r5" if !sure => "r5",
        _ => return None,
    })
}

/// A short word counts only outside the title: not first, and with no year or
/// episode after it (`Cam.2018.1080p`, `Spy.Cam.S01E02`). `ts` next to a clean
/// source is the container (`WEB-DL.ts`).
fn leak_of(name: &str) -> Option<&'static str> {
    let words = release_words(name);
    words.iter().enumerate().find_map(|(i, w)| {
        leak_kind(w, true).or_else(|| {
            let title = i == 0 || words[i + 1..].iter().any(|w| is_year(w) || is_episode_word(w));
            leak_kind(w, false).filter(|k| !title && (*k != "ts" || source_class(&words).is_none()))
        })
    })
}

/// The number in `CD1`, `Disc 2`, `PART1` at word `i`.
fn split_number(words: &[String], i: usize, prefixes: &[&str]) -> Option<(u32, bool)> {
    let one = |d: &str| (d.len() == 1).then(|| d.parse::<u32>().ok()).flatten().filter(|n| *n > 0);
    prefixes.iter().find_map(|p| {
        let rest = words[i].strip_prefix(*p)?;
        if rest.is_empty() { words.get(i + 1).and_then(|n| one(n)).map(|n| (n, false)) } else { one(rest).map(|n| (n, true)) }
    })
}

/// This file covers only one half of a split video. `Part 1` is part of many
/// film titles: it counts apart only behind the technical part, and never for
/// a series, where it is in the episode titles.
fn split_of(name: &str, series: bool) -> Option<u32> {
    let words = release_words(name);
    (0..words.len()).find_map(|i| {
        if let Some((n, _)) = split_number(&words, i, &["cd", "disc", "disk"]) {
            return Some(n);
        }
        let (n, joined) = split_number(&words, i, &["part", "pt"]).filter(|_| !series)?;
        let behind = words[..i].iter().any(|w| is_release_word(w));
        let title = words[i + 1..].iter().any(|w| is_year(w));
        (!title && (behind || joined)).then_some(n)
    })
}

/// Timed to another kind of copy than the video: a cinema recording, a leak or
/// one half of a split file. Never taken on its own while a clean file exists.
/// A video of the same kind is no reason against it.
fn unfit_copy(r: &SubResult, fit: &Fit) -> bool {
    // The `.ts` of a recording or a stream is a container, not a telesync.
    let video = fit.release.trim();
    let video = video.strip_suffix(".ts").unwrap_or(video);
    let mine = leak_of(video);
    let format = r.format.to_lowercase();
    if [leak_of(&r.release), leak_of(&r.name), leak_kind(&format, false)].into_iter().flatten().any(|k| mine != Some(k)) {
        return true;
    }
    let series = fit.series || fit.episode > 0;
    [&r.release, &r.name].into_iter().filter_map(|n| split_of(n, series)).any(|n| {
        let words = release_words(video);
        !(0..words.len()).any(|i| split_number(&words, i, &["cd", "disc", "disk", "part", "pt"]).is_some_and(|(m, _)| m == n))
    })
}

fn secs_of(ts: &str) -> f64 {
    let p: Vec<f64> = ts.split([':', ',', '.']).take(3).filter_map(|x| x.trim().parse().ok()).collect();
    if p.len() == 3 { p[0] * 3600.0 + p[1] * 60.0 + p[2] } else { 0.0 }
}

pub fn fit_score(r: &SubResult, fit: &Fit) -> i32 {
    let mut s = 0;
    if r.matched_by == "moviehash" {
        s += 100;
    } else if r.matched_by == "imdb" {
        s += 15;
    }
    let fps: f64 = r.fps.trim().parse().unwrap_or(0.0);
    if fit.fps > 1.0 && fps > 1.0 {
        // An FPS mismatch is a linear drift auto-sync recovers; a subtitle
        // running past the video (another cut) is not, so it costs more.
        s += if (fps - fit.fps).abs() < 0.05 { 15 } else { -20 };
    }
    let last = secs_of(&r.last_ts);
    if fit.duration > 0.0 && last > fit.duration + 30.0 {
        s -= 25;
    }
    let text_low = format!("{} {}", r.release, r.name).to_lowercase();
    if !fit.release.is_empty() {
        let mine = release_tags(&fit.release);
        let mut theirs = release_tags(&r.release);
        theirs.extend(release_tags(&r.name));
        if !r.group.is_empty() {
            theirs.push(format!("grp:{}", r.group));
        }
        match r.format.to_ascii_lowercase().as_str() {
            "dvd" | "dvdrip" => theirs.push("dvdrip".into()),
            "hdtv" => theirs.push("hdtv".into()),
            "bluray" | "blu-ray" | "bdrip" | "brrip" => theirs.push("bluray".into()),
            f if f.starts_with("web") => theirs.push("web".into()),
            _ => {}
        }
        // Release group match (+40)
        if mine.iter().any(|t| t.starts_with("grp:") && theirs.contains(t)) {
            s += 40;
        }
        // Source class match (+25) or mismatch (-40 for HDTV vs WEB/BluRay)
        if let (Some(mc), Some(tc)) = (source_class(&mine), source_class(&theirs)) {
            if mc == tc {
                s += 25;
            } else if mc == "hdtv" || tc == "hdtv" {
                s -= 40;
            } else {
                s -= 10;
            }
        }
        s += (mine.iter().filter(|t| !t.starts_with("grp:") && theirs.contains(t)).count().min(3) as i32) * 5;
    }
    if r.hearing_impaired || text_low.contains("sdh") || text_low.contains(".hi.") {
        s -= 20;
    }
    if text_low.contains("forced") || text_low.contains("signs") {
        s -= 25;
    }
    if text_low.contains("machine") || text_low.contains("auto-trans") || text_low.contains("google translate") {
        s -= 35;
    }
    if let Ok(dl) = r.downloads.trim().parse::<u64>() {
        if dl > 0 {
            s += ((dl as f64).log10() * 4.0) as i32;
        }
    }
    if unfit_copy(r, fit) {
        s -= 200;
    }
    s
}

// ---------------------------------------------------------------------------
// Season-Pack ZIP / GZIP / Raw Download + Turkish UTF-8 Normalization
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpTag {
    pub season: Option<u32>,
    pub episode: u32,
}

/// Multi-episode names (`S01E05E06`, `S01E05-E06`, `E05-06`, `1x05-06`): true
/// when `episode` lies inside a short first..last range.
pub fn double_ep_covers(name: &str, episode: u32) -> bool {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_ascii_lowercase();
    let b = base.as_bytes();
    let digits = |mut k: usize| {
        let st = k;
        while k < b.len() && b[k].is_ascii_digit() && k - st < 3 {
            k += 1;
        }
        (st, k)
    };
    for i in 0..b.len() {
        let starts = (b[i] == b'e' && (i == 0 || b[i - 1].is_ascii_digit() || !b[i - 1].is_ascii_alphanumeric()))
            || (b[i] == b'x' && i > 0 && b[i - 1].is_ascii_digit());
        if !starts {
            continue;
        }
        let (a0, a1) = digits(i + 1);
        if a1 == a0 || b.get(a1).is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let mut k = a1;
        let sep0 = k;
        while k < b.len() && matches!(b[k], b'-' | b'_' | b'+' | b'&') {
            k += 1;
        }
        let had_sep = k > sep0;
        let had_e = b.get(k) == Some(&b'e');
        if had_e {
            k += 1;
        }
        if !had_sep && !had_e {
            continue;
        }
        let (c0, c1) = digits(k);
        if c1 == c0 || b.get(c1).is_some_and(u8::is_ascii_digit) {
            continue;
        }
        if let (Ok(first), Ok(last)) = (base[a0..a1].parse::<u32>(), base[c0..c1].parse::<u32>()) {
            if first <= episode && episode <= last && last - first <= 3 {
                return true;
            }
        }
    }
    false
}

/// Extracts `(season, episode)` from release or archive entry names
/// (`S01E07`, `1x07`, `Episode 7`, `E07`, leading `07 `).
pub fn episode_tag_of(name: &str) -> Option<EpTag> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_ascii_lowercase();
    let bytes = base.as_bytes();

    // S01E07 / s1.ep07
    for i in 0..bytes.len() {
        if bytes[i] == b's' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i + 1;
            let s_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() && j - s_start < 2 {
                j += 1;
            }
            if j > s_start {
                let s_num: u32 = base[s_start..j].parse().ok()?;
                let mut k = j;
                while k < bytes.len() && matches!(bytes[k], b'.' | b'_' | b'-' | b' ') {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'e' {
                    k += 1;
                    if base[k..].starts_with("pisode") {
                        k += 6;
                    } else if base[k..].starts_with('p') {
                        k += 1;
                    }
                    while k < bytes.len() && matches!(bytes[k], b'.' | b'_' | b'-' | b' ') {
                        k += 1;
                    }
                    let e_start = k;
                    while k < bytes.len() && bytes[k].is_ascii_digit() && k - e_start < 3 {
                        k += 1;
                    }
                    if k > e_start && !bytes.get(k).is_some_and(u8::is_ascii_digit) {
                        let e_num: u32 = base[e_start..k].parse().ok()?;
                        return Some(EpTag { season: Some(s_num), episode: e_num });
                    }
                }
            }
        }
    }

    // 1x07
    for i in 0..bytes.len() {
        if bytes[i] == b'x' && i > 0 && bytes[i - 1].is_ascii_digit() {
            let mut s_start = i;
            while s_start > 0 && bytes[s_start - 1].is_ascii_digit() {
                s_start -= 1;
            }
            if s_start > 0 && bytes[s_start - 1].is_ascii_alphanumeric() {
                continue;
            }
            let mut e_end = i + 1;
            while e_end < bytes.len() && bytes[e_end].is_ascii_digit() {
                e_end += 1;
            }
            if i - s_start <= 2 && e_end > i + 1 && e_end - (i + 1) <= 3 {
                if let (Ok(sn), Ok(en)) = (base[s_start..i].parse::<u32>(), base[i + 1..e_end].parse::<u32>()) {
                    return Some(EpTag { season: Some(sn), episode: en });
                }
            }
        }
    }

    // Bare E07 / ep07
    for i in 0..bytes.len() {
        if bytes[i] == b'e' && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut k = i + 1;
            if base[k..].starts_with("pisode") {
                k += 6;
            } else if base[k..].starts_with('p') {
                k += 1;
            }
            while k < bytes.len() && matches!(bytes[k], b'.' | b'_' | b'-' | b' ') {
                k += 1;
            }
            let e_start = k;
            while k < bytes.len() && bytes[k].is_ascii_digit() && k - e_start < 3 {
                k += 1;
            }
            if k > e_start && !bytes.get(k).is_some_and(u8::is_ascii_digit) {
                if let Ok(en) = base[e_start..k].parse::<u32>() {
                    return Some(EpTag { season: None, episode: en });
                }
            }
        }
    }

    // Leading `07 ` as season packs often name files
    let digits: String = base.chars().take_while(char::is_ascii_digit).collect();
    if (1..=3).contains(&digits.len()) && base[digits.len()..].starts_with([' ', '.', '_', '-']) {
        if let Ok(en) = digits.parse::<u32>() {
            return Some(EpTag { season: None, episode: en });
        }
    }
    None
}

/// Picks the best subtitle file inside a ZIP season pack (adapted from
/// `references/skystream` `subtitle_archive.dart`, GPL-3.0).
pub fn pick_archive_entry(
    entries: &[(String, u64)],
    season: u32,
    episode: u32,
    lang: &str,
) -> Option<String> {
    let subs: Vec<&(String, u64)> = entries
        .iter()
        .filter(|(n, _)| {
            let ext = Path::new(n).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            matches!(ext.as_str(), "srt" | "vtt" | "ass" | "ssa")
        })
        .collect();
    if subs.is_empty() {
        return None;
    }
    let mut pool: Vec<&(String, u64)> = subs.iter().copied().filter(|(_, sz)| *sz >= MIN_SUB_BYTES).collect();
    if pool.is_empty() {
        pool = subs;
    }
    if episode > 0 {
        let tagged: Vec<(&(String, u64), EpTag)> = pool
            .iter()
            .filter_map(|e| episode_tag_of(&e.0).map(|t| (*e, t)))
            .collect();
        let matching: Vec<&(String, u64)> = tagged
            .iter()
            .filter(|(e, t)| (t.episode == episode || double_ep_covers(&e.0, episode)) && (season == 0 || t.season.is_none() || t.season == Some(season)))
            .map(|(e, _)| *e)
            .collect();
        if !matching.is_empty() {
            pool = matching;
        } else if !tagged.is_empty() {
            return None;
        }
    }
    if !lang.trim().is_empty() {
        let lang_code = norm_lang3(lang);
        let words: &[&str] = match lang_code.as_str() {
            "tur" => &["tr", "tur", "turkish", "türkçe", "turkce"],
            "eng" => &["en", "eng", "english"],
            _ => &[],
        };
        if !words.is_empty() {
            let in_lang: Vec<&(String, u64)> = pool
                .iter()
                .copied()
                .filter(|(n, _)| {
                    let low = n.to_lowercase();
                    low.split(|c: char| !c.is_alphabetic()).any(|w| words.contains(&w))
                })
                .collect();
            if !in_lang.is_empty() {
                pool = in_lang;
            }
        }
    }
    // Plain dialogue over forced/SDH variants when both exist.
    let plain: Vec<&(String, u64)> = pool
        .iter()
        .copied()
        .filter(|(n, _)| {
            let low = n.to_lowercase();
            !low.contains("forced") && !low.contains("signs") && !low.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| matches!(w, "sdh" | "hi"))
        })
        .collect();
    if !plain.is_empty() {
        pool = plain;
    }
    // Largest wins: full dialogue over forced signs.
    pool.sort_by_key(|(_, sz)| std::cmp::Reverse(*sz));
    pool.first().map(|(n, _)| n.clone())
}

/// Extract subtitle bytes from a ZIP archive, GZIP stream, or raw subtitle payload.
pub fn extract_payload(bytes: &[u8], season: u32, episode: u32, lang: &str) -> Result<(Vec<u8>, String), String> {
    if bytes.starts_with(b"PK\x03\x04") {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("ZIP açılamadı: {e}"))?;
        if archive.len() > MAX_ARCHIVE_ENTRIES { return Err(ARCHIVE_ERROR.into()); }
        let mut list = Vec::with_capacity(archive.len());
        for i in 0..archive.len().min(MAX_ARCHIVE_ENTRIES) {
            if let Ok(f) = archive.by_index(i) {
                if !f.is_dir() && f.size() <= MAX_ARCHIVE_BYTES as u64 {
                    list.push((f.name().to_string(), f.size()));
                }
            }
        }
        let chosen = pick_archive_entry(&list, season, episode, lang).ok_or("ZIP içinde uygun bölüm altyazısı bulunamadı")?;
        if episode>0 && double_ep_covers(&chosen,episode) || !full_dialogue(&SubResult { name:chosen.clone(), ..Default::default() }) {
            return Err(ARCHIVE_ERROR.into());
        }
        let file = archive.by_name(&chosen).map_err(|e| format!("ZIP okuma hatası: {e}"))?;
        let mut out = Vec::with_capacity(file.size().min(4 * 1024 * 1024) as usize);
        file.take(4 * 1024 * 1024 + 1).read_to_end(&mut out).map_err(|e| format!("ZIP çıkarma hatası: {e}"))?;
        if out.len()>4*1024*1024 { return Err(ARCHIVE_ERROR.into()); }
        let ext = Path::new(&chosen).extension().and_then(|e| e.to_str()).unwrap_or("srt").to_ascii_lowercase();
        return Ok((out, ext));
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let decoder = GzDecoder::new(bytes);
        let mut out = Vec::new();
        decoder.take(4 * 1024 * 1024 + 1).read_to_end(&mut out).map_err(|e| format!("Gunzip hatası: {e}"))?;
        if out.len()>4*1024*1024 { return Err(ARCHIVE_ERROR.into()); }
        return Ok((out, "srt".into()));
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).trim_start_matches('\u{feff}').trim_start().to_string();
    // RAR cannot be opened here; an error page or a JSON answer is no subtitle.
    let low = head.to_ascii_lowercase();
    if bytes.starts_with(b"Rar!") || low.starts_with("<!doctype") || low.starts_with("<html") || low.starts_with("{\"") {
        return Err(ARCHIVE_ERROR.into());
    }
    let ext = if head.starts_with("WEBVTT") {
        "vtt"
    } else if head.contains("[Script Info]") || head.contains("[V4+ Styles]") {
        "ass"
    } else {
        "srt"
    };
    Ok((bytes.to_vec(), ext.into()))
}

/// Download a `SubResult`, unpack ZIP/GZIP if needed, normalize encoding to UTF-8
/// (fixing Turkish Windows-1254), and save into `dir`.
pub async fn download_result(item: &SubResult, dir: &Path, fit: &Fit) -> Result<PathBuf, String> {
    let url = item.download_link.clone();

    if !allowed_download(&item.provider, &url) {
        return Err("Altyazı bağlantısı güvenilir bir sağlayıcıya ait değil".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir failed: {e}"))?;
    let (stem, hash) = cache_key(item, fit);
    if let Some(hit) = cached_download(dir, &stem, hash) {
        return Ok(hit);
    }
    // Redirects are followed by hand: every hop must pass `allowed_download`
    // (HTTPS + a host of this provider). The user's key goes only to those.
    let mut hop = reqwest::Url::parse(&url).map_err(|_| "Geçersiz altyazı bağlantısı".to_string())?;
    let mut resp = None;
    for _ in 0..=MAX_REDIRECTS {
        let mut req = crate::util::http::no_redirect()
            .get(hop.clone())
            .timeout(TIMEOUT)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        if let Some((name, value)) = sub_providers::auth_header(&item.provider, &hop) {
            req = req.header(name, value);
        }
        let r = req.send().await.map_err(|e| format!("İndirme hatası: {}", e.without_url()))?;
        sub_providers::note_status(&item.provider, r.status());
        if !r.status().is_redirection() {
            resp = Some(r.error_for_status().map_err(|e| format!("İndirme hatası: {}", e.without_url()))?);
            break;
        }
        hop = redirect_target(&item.provider, &hop, r.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()))?;
    }
    let mut resp = resp.ok_or("Altyazı çok fazla yönlendirme yaptı")?;
    if resp.content_length().is_some_and(|n| n as usize > MAX_ARCHIVE_BYTES) {
        return Err("Altyazı arşivi çok büyük".into());
    }
    // Bounded read: a missing or lying Content-Length cannot exhaust memory.
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Okuma hatası: {}", e.without_url()))? {
        if bytes.len() + chunk.len() > MAX_ARCHIVE_BYTES {
            return Err("Altyazı arşivi çok büyük".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let (raw_sub, ext) = extract_payload(&bytes, fit.season, fit.episode, &item.lang).map_err(|_| ARCHIVE_ERROR)?;
    let is_tr = norm_lang3(&item.lang) == "tur";
    let decoded = decode_subtitle_bytes(&raw_sub, &item.encoding, is_tr);
    if is_tr && !looks_healthy_turkish(&decoded) {
        tracing::warn!("downloaded Turkish subtitle contains mojibake markers");
    }

    let target = dir.join(format!("{stem}.{hash:016x}.{ext}"));
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{stem}.{hash:016x}.{}.{serial}.part", std::process::id()));
    struct Partial(PathBuf);
    impl Drop for Partial {
        fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
    }
    let _cleanup = Partial(tmp.clone());
    std::fs::write(&tmp, decoded.as_bytes()).map_err(|e| format!("Yazma hatası: {e}"))?;
    std::fs::rename(&tmp, &target).map_err(|e| format!("Yazma hatası: {e}"))?;
    Ok(target)
}

/// Cache identity: link + requested season/episode (a season pack link yields a
/// different file per episode).
fn cache_key(item: &SubResult, fit: &Fit) -> (String, u64) {
    let stem: String = Path::new(&item.name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("subtitle")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') { c } else { '_' })
        .take(80)
        .collect();
    let hash = format!("{}|{}|{}", item.download_link, fit.season, fit.episode)
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    (stem, hash)
}

/// An earlier completed download of the same link/episode: no second request.
fn cached_download(dir: &Path, stem: &str, hash: u64) -> Option<PathBuf> {
    let prefix = format!("{stem}.{hash:016x}.");
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        (n.strip_prefix(&prefix).is_some_and(|ext| !ext.contains('.') && ext != "part") && e.metadata().is_ok_and(|m| m.len() > 0)).then(|| e.path())
    })
}

/// What a downloaded file says and when, whatever its name and format: equal
/// for the same subtitle uploaded twice. `None`: not readable.
pub fn content_fingerprint(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc = SubDoc::parse_str(&text, path.extension().and_then(|e| e.to_str())).ok()?;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut add = |bytes: &[u8]| {
        for b in bytes {
            hash = (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    let mut any = false;
    for c in &doc.cues {
        let words = c.anchor.plain.to_lowercase();
        let mut words = words.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).peekable();
        if words.peek().is_none() {
            continue;
        }
        any = true;
        // Tenths: ASS keeps only hundredths.
        add(&(c.start_ms / 100).to_le_bytes());
        add(&(c.end_ms / 100).to_le_bytes());
        for w in words {
            add(w.as_bytes());
            add(b" ");
        }
    }
    any.then_some(hash)
}

/// Files already tried in one run, by what is in them.
#[derive(Default)]
pub struct SeenContent(std::collections::HashSet<u64>);

impl SeenContent {
    /// False for a copy of an earlier file. An unreadable file is not a copy.
    pub fn is_new(&mut self, path: &Path) -> bool {
        content_fingerprint(path).is_none_or(|f| self.0.insert(f))
    }
}

/// OpenSubtitles file hash: 64-bit sum of file size + 8-byte LE longs across
/// the first and last 64 KiB. `None` unless both are exactly that long.
pub fn compute_hash_from_chunks(file_size: u64, head: &[u8], tail: &[u8]) -> Option<String> {
    let whole = |b: &[u8]| b.len() as u64 == HASH_CHUNK;
    if file_size < HASH_CHUNK || !whole(head) || !whole(tail) {
        return None;
    }
    let hash = [head, tail]
        .into_iter()
        .flat_map(|b| b.as_chunks::<8>().0)
        .fold(file_size, |h, c| h.wrapping_add(u64::from_le_bytes(*c)));
    Some(format!("{hash:016x}"))
}

/// `compute_hash_from_chunks` of a local file, and its size.
pub fn compute_hash(path: &str) -> Result<(String, u64), String> {
    let mut file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
    let size = file.metadata().map_err(|e| format!("Cannot read size: {e}"))?.len();
    if size < HASH_CHUNK {
        return Err("File too small".into());
    }
    let mut head = vec![0u8; HASH_CHUNK as usize];
    let mut tail = head.clone();
    file.read_exact(&mut head).map_err(|e| format!("Read error: {e}"))?;
    file.seek(SeekFrom::End(-(HASH_CHUNK as i64))).map_err(|e| format!("Seek error: {e}"))?;
    file.read_exact(&mut tail).map_err(|e| format!("Read error: {e}"))?;
    let hash = compute_hash_from_chunks(size, &head, &tail).ok_or("File too small")?;
    Ok((hash, size))
}

/// Whether `remote_hash` may read this address: one file over HTTP, not a
/// playlist.
fn hashable_url(url: &str) -> Option<reqwest::Url> {
    let u = reqwest::Url::parse(url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let path = u.path().to_ascii_lowercase();
    let list = [".m3u8", ".m3u", ".mpd"].iter().any(|e| path.ends_with(e) || u.query().is_some_and(|q| q.to_ascii_lowercase().contains(e)));
    (!list).then_some(u)
}

/// `bytes 0-65535/123456` as first, last and size.
fn content_range(v: &str) -> Option<(u64, u64, u64)> {
    let (span, size) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    Some((first.trim().parse().ok()?, last.trim().parse().ok()?, size.trim().parse().ok()?))
}

/// One 64 KiB window from byte `first`: the bytes, the file size and the address that
/// answered. Anything but the exact range is refused before it is read.
async fn range_window(mut url: reqwest::Url, headers: &[(String, String)], first: u64) -> Option<(Vec<u8>, u64, reqwest::Url)> {
    let origin = url.origin();
    let last = first + HASH_CHUNK - 1;
    for _ in 0..=MAX_REDIRECTS {
        let mut req = crate::util::http::no_redirect()
            .get(url.clone())
            .timeout(Duration::from_secs(4))
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::RANGE, format!("bytes={first}-{last}"));
        // The headers of the source are for its own server.
        if url.origin() == origin {
            for (k, v) in headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("range")) {
                req = req.header(k, v);
            }
        }
        let mut r = req.send().await.ok()?;
        if r.status().is_redirection() {
            let next = url.join(r.headers().get(reqwest::header::LOCATION)?.to_str().ok()?).ok()?;
            if url.scheme() == "https" && next.scheme() != "https" {
                return None;
            }
            url = hashable_url(next.as_str())?;
            continue;
        }
        let (a, b, size) = content_range(r.headers().get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?)?;
        if r.status() != reqwest::StatusCode::PARTIAL_CONTENT || (a, b) != (first, last) {
            return None;
        }
        let mut out = Vec::with_capacity(HASH_CHUNK as usize);
        while let Some(chunk) = r.chunk().await.ok()? {
            if (out.len() + chunk.len()) as u64 > HASH_CHUNK {
                return None;
            }
            out.extend_from_slice(&chunk);
        }
        return Some((out, size, url));
    }
    None
}

/// The same hash for the one file behind an HTTP address that answers ranges:
/// two reads of 64 KiB. `None` for a playlist, a server without ranges or any
/// error. Only for the source that plays, never while sources are listed.
pub async fn remote_hash(url: &str, headers: &[(String, String)]) -> Option<(String, u64)> {
    let first = hashable_url(url)?;
    let origin = first.origin();
    let (head, size, at) = range_window(first, headers, 0).await?;
    let start = size.checked_sub(HASH_CHUNK)?;
    let headers = if at.origin() == origin { headers } else { &[] };
    let (tail, again, _) = range_window(at, headers, start).await?;
    (again == size).then(|| compute_hash_from_chunks(size, &head, &tail)).flatten().map(|h| (h, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op1011_series_identity() {
        let mut f = Fit { series:true, season:2, episode:4, ..Default::default() };
        assert_eq!(request_id(&f).unwrap_err(), MISSING_ID);
        f.imdb_id = "tt1234567".into();
        assert_eq!(request_id(&f).unwrap(), ("series", "tt1234567:2:4".into()));
        assert!(!eligible(&cand("S02E04E05", "", "", "imdb", ""), &f));
        assert!(!eligible(&cand("special","0","4","imdb",""),&f));
        f.season = 0;
        assert_eq!(request_id(&f).unwrap_err(), MISSING_EP);
    }

    fn cand(name: &str, season: &str, episode: &str, by: &str, dl: &str) -> SubResult {
        SubResult {
            name: name.into(),
            lang: "tur".into(),
            download_link: format!("https://dl.opensubtitles.org/{name}"),
            matched_by: by.into(),
            season: season.into(),
            episode: episode.into(),
            downloads: dl.into(),
            ..Default::default()
        }
    }

    fn fit_s1e5() -> Fit {
        Fit { season: 1, episode: 5, series: true, release: "Show.S01E05.1080p.WEB-DL-GRP".into(), ..Default::default() }
    }

    fn ranked(mut v: Vec<SubResult>, fit: &Fit) -> Vec<SubResult> {
        rank(&mut v, fit);
        v
    }

    #[test]
    fn op109b_online_full_dialogue_or_none() {
        let fit = fit_s1e5();
        let v = ranked(vec![cand("forced", "1", "5", "moviehash", "900"), cand("dialogue", "1", "5", "imdb", "")], &fit);
        assert_eq!(pick_auto_tr_with_alternates(&v, &fit).unwrap().best.name, "dialogue");
        assert!(pick_auto_tr_with_alternates(&[], &fit).is_none());
    }

    #[test]
    fn auto_pick_rejects_when_only_wrong_episode() {
        let fit = fit_s1e5();
        let mut tagged = cand("b", "", "", "imdb", "");
        tagged.release = "Show.S01E07.720p".into();
        let v = ranked(vec![cand("a", "1", "6", "moviehash", "99999"), tagged], &fit);
        assert!(pick_auto_tr(&v, &fit).is_none());
    }

    #[test]
    fn high_score_wrong_episode_never_beats_correct() {
        let fit = fit_s1e5();
        let v = ranked(vec![cand("wrong", "1", "6", "moviehash", "99999"), cand("right", "1", "5", "imdb", "")], &fit);
        assert!(v[0].score < v[1].score || v[0].name == "right");
        assert_eq!(pick_auto_tr(&v, &fit).unwrap().name, "right");
    }

    #[test]
    fn wrong_candidate_pushed_back_is_not_reselected() {
        let fit = fit_s1e5();
        // Correct candidate fails score floor; wrong one has a high score.
        let mut right = cand("right", "1", "5", "", "");
        right.fps = "30".into();
        let fit2 = Fit { fps: 23.976, ..fit.clone() };
        let v = ranked(vec![cand("wrong", "1", "9", "moviehash", "50000"), right], &fit2);
        assert!(pick_auto_tr(&v, &fit2).map_or(true, |r| r.name != "wrong"));
    }

    #[test]
    fn missing_info_is_not_a_contradiction() {
        let fit = fit_s1e5();
        let v = ranked(vec![cand("unknown", "", "", "imdb", "")], &fit);
        assert_eq!(pick_auto_tr(&v, &fit).unwrap().name, "unknown");
    }

    #[test]
    fn movie_ignores_episode_check() {
        let fit = Fit::default();
        let v = ranked(vec![cand("m", "1", "6", "imdb", "")], &fit);
        assert!(pick_auto_tr(&v, &fit).is_some());
    }


    fn zip_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (n, b) in files {
            w.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(b).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    #[test]
    fn double_episode_files_cover_both_episodes() {
        assert!(double_ep_covers("Show.S01E05E06.720p.srt", 6));
        assert!(double_ep_covers("Show.S01E05-E06.srt", 5));
        assert!(double_ep_covers("Show 1x05-06.srt", 6));
        assert!(!double_ep_covers("Show.S01E05.720p.srt", 6));
        assert!(!double_ep_covers("Show.S01E05E06.srt", 7));
        let fit = Fit { season: 1, episode: 6, series: true, ..Default::default() };
        let mut dbl = cand("dbl", "", "", "imdb", "");
        dbl.release = "Show.S01E05E06.720p".into();
        assert!(!other_episode(&dbl, &fit));
        let mut one = cand("one", "", "", "imdb", "");
        one.release = "Show.S01E05.720p".into();
        assert!(other_episode(&one, &fit));
        let entries = vec![("Show.S01E05E06.TR.srt".to_string(), 50_000), ("Show.S01E07.TR.srt".to_string(), 50_000)];
        assert_eq!(pick_archive_entry(&entries, 1, 6, "tur").as_deref(), Some("Show.S01E05E06.TR.srt"));
    }

    #[test]
    fn archive_prefers_plain_over_sdh_and_other_language() {
        let entries = vec![
            ("Show.S01E05.TR.SDH.srt".to_string(), 60_000),
            ("Show.S01E05.TR.srt".to_string(), 52_000),
            ("Show.S01E05.EN.srt".to_string(), 70_000),
        ];
        assert_eq!(pick_archive_entry(&entries, 1, 5, "tur").as_deref(), Some("Show.S01E05.TR.srt"));
    }

    #[test]
    fn zip_pack_extracts_exact_episode_and_rejects_missing() {
        let body = "1\n00:00:01,000 --> 00:00:02,000\n".to_string() + &"Merhaba dünya\n".repeat(120);
        let other = "1\n00:00:01,000 --> 00:00:02,000\n".to_string() + &"Yanlış bölüm\n".repeat(120);
        let zip = zip_bytes(&[
            ("Show.S01E04.TR.srt", other.as_bytes()),
            ("Show.S01E05.TR.srt", body.as_bytes()),
        ]);
        let (out, ext) = extract_payload(&zip, 1, 5, "tur").unwrap();
        assert_eq!(ext, "srt");
        assert!(String::from_utf8(out).unwrap().contains("Merhaba"));
        assert!(extract_payload(&zip, 1, 9, "tur").is_err());
    }

    #[test]
    fn payload_format_detection_and_turkish_encodings() {
        let (_, ext) = extract_payload(b"WEBVTT\n\n00:00.000 --> 00:01.000\nx\n", 0, 0, "tur").unwrap();
        assert_eq!(ext, "vtt");
        let (_, ext) = extract_payload(b"\xEF\xBB\xBF[Script Info]\nTitle: x\n", 0, 0, "tur").unwrap();
        assert_eq!(ext, "ass");
        // Windows-1254 "Şimdi değil, ışık" with a CP1254 hint; UTF-8 stays untouched.
        let raw: &[u8] = &[0xDE, b'i', b'm', b'd', b'i', b' ', b'd', b'e', 0xF0, b'i', b'l', b',', b' ', 0xFD, 0xFE, 0xFD, b'k'];
        assert_eq!(crate::services::subtitle_extract::decode_subtitle_bytes(raw, "CP1254", true), "Şimdi değil, ışık");
        assert_eq!(crate::services::subtitle_extract::decode_subtitle_bytes("Şimdi değil, ışık".as_bytes(), "CP1254", true), "Şimdi değil, ışık");
    }

    #[test]
    fn wrong_hash_never_outranks_correct_episode_and_release() {
        let fit = Fit { season: 1, episode: 5, series: true, release: "Show.S01E05.1080p.WEB-DL.x264-GRP".into(), fps: 23.976, ..Default::default() };
        // Hash flagged but the file is another episode (bad hash / mirrored upload).
        let wrong = cand("wrong", "1", "6", "moviehash", "");
        let mut right = cand("right", "1", "5", "imdb", "");
        right.release = "Show.S01E05.1080p.WEB-DL.x264-GRP".into();
        right.fps = "23.976".into();
        let v = ranked(vec![wrong, right], &fit);
        assert_eq!(pick_auto_tr(&v, &fit).unwrap().name, "right");
    }

    #[test]
    fn provider_group_and_format_feed_the_score() {
        let fit = Fit { season: 1, episode: 5, series: true, release: "Show.S01E05.720p.HDTV.x264-BIA".into(), ..Default::default() };
        let mut good = cand("good", "1", "5", "imdb", "");
        good.group = "bia".into();
        good.format = "HDTV".into();
        let mut dvd = cand("dvd", "1", "5", "imdb", "");
        dvd.format = "WEB".into();
        assert!(fit_score(&good, &fit) > fit_score(&dvd, &fit));
        // Nothing reported -> no points either way.
        assert_eq!(fit_score(&cand("none", "1", "5", "imdb", ""), &fit), 15);
    }

    #[test]
    fn alternates_are_capped_deduped_even_for_hash() {
        let fit = fit_s1e5();
        let mut v = Vec::new();
        for i in 0..6 {
            let mut c = cand(&format!("c{i}"), "1", "5", "imdb", "");
            c.release = format!("rel{}", i % 5);
            v.push(c);
        }
        v.push({ let mut d = cand("dup", "1", "5", "imdb", ""); d.name = "c0".into(); d.release = "rel0".into(); d });
        let v = ranked(v, &fit);
        let p = pick_auto_tr_with_alternates(&v, &fit).unwrap();
        assert_eq!(p.alternates.len(), 2);
        let mut keys: Vec<_> = p.alternates.iter().map(|r| content_key(r)).collect();
        keys.push(content_key(p.best));
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 3);
        // A failed hash download still has a fallback.
        let mut h = vec![cand("h", "1", "5", "moviehash", ""), cand("x", "1", "5", "imdb", "")];
        h = ranked(h, &fit);
        assert!(pick_auto_tr_with_alternates(&h, &fit).unwrap().alternates.len() == 1);
        // A high score does not prove decodability.
        let mut strong = cand("s", "1", "5", "imdb", "");
        strong.release = "Show.S01E05.1080p.WEB-DL.x264-GRP".into();
        strong.group = "grp".into();
        let weak = cand("w", "1", "5", "imdb", "");
        let v = ranked(vec![weak, strong], &fit);
        assert_eq!(v[0].name, "s");
        assert!(pick_auto_tr_with_alternates(&v, &fit).unwrap().alternates.len() == 1);
    }

    #[test]
    fn v3_url_carries_hash_extras_only_when_valid() {
        let h = ("8e245d9679d31e12".to_string(), 12_909_756u64);
        let u = v3_url("series", "tt0903747:1:1", Some(&h), "Show S01E01 & x=1.mkv").unwrap();
        assert!(u.as_str().contains("videoHash=8e245d9679d31e12&videoSize=12909756&filename=Show"));
        assert!(u.as_str().ends_with(".json") && u.host_str() == Some("opensubtitles-v3.strem.io"));
        assert!(!u.path().contains("=1.mkv"));
        let bad = ("zz".to_string(), 5u64);
        assert_eq!(v3_url("movie", "tt1", Some(&bad), "").unwrap().path(), "/subtitles/movie/tt1.json");
        assert_eq!(v3_url("movie", "tt1", None, "x").unwrap().path(), "/subtitles/movie/tt1.json");
    }

    #[test]
    fn shared_name_never_carries_url_path_or_credentials() {
        assert_eq!(shareable_name("Show.S01E01.1080p.WEB-DL-GRP.mkv"), "Show.S01E01.1080p.WEB-DL-GRP.mkv");
        assert_eq!(shareable_name(r"C:\Users\me\Videos\Show.S01E01.mkv"), "Show.S01E01.mkv");
        assert_eq!(shareable_name("https://cdn.example/x/Show.S01E01.mkv?token=abc&sig=1"), "Show.S01E01.mkv");
        assert_eq!(shareable_name("https://user:pw@host/"), "");
        let h = ("8e245d9679d31e12".to_string(), 12_909_756u64);
        let u = v3_url("movie", "tt1", Some(&h), &shareable_name("https://h/a/F.mkv?token=s")).unwrap();
        assert!(!u.as_str().contains("token") && !u.as_str().contains("/a/"));
    }

    #[test]
    fn cache_key_separates_episodes_and_reuses_completed_download() {
        let item = cand("pack", "", "", "imdb", "");
        let f5 = Fit { season: 1, episode: 5, ..Default::default() };
        let f6 = Fit { season: 1, episode: 6, ..Default::default() };
        assert_ne!(cache_key(&item, &f5).1, cache_key(&item, &f6).1);
        let dir = std::env::temp_dir().join(format!("ks-d1-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (stem, h) = cache_key(&item, &f5);
        assert!(cached_download(&dir, &stem, h).is_none());
        std::fs::write(dir.join(format!("{stem}.{h:016x}.part")), b"x").unwrap();
        std::fs::write(dir.join(format!("{stem}.{h:016x}.synced.srt")), b"old cut").unwrap();
        assert!(cached_download(&dir, &stem, h).is_none());
        std::fs::write(dir.join(format!("{stem}.{h:016x}.srt")), b"ok").unwrap();
        assert!(cached_download(&dir, &stem, h).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_json_fields_map_to_candidates() {
        // Shape captured from opensubtitles-v3.strem.io (Breaking Bad S01E01).
        let item: Value = serde_json::json!({"id":"3838615","url":"https://subs5.strem.io/x","SubEncoding":"CP1254","lang":"tur","m":"h",
            "subtitleFileName":"breaking.bad.s01e01.720p.hdtv.x264.bia.srt","movieReleaseName":"breaking.bad.s01e01.720p.hdtv.x264.bia",
            "releaseGroup":"BIA","releaseFormat":"HDTV","fpsMilli":25000,"season":1,"episode":1});
        let r = parse_v3_item(&item, "tur").unwrap();
        assert_eq!((r.matched_by.as_str(), r.fps.as_str(), r.season.as_str(), r.episode.as_str()), ("moviehash", "25.000", "1", "1"));
        assert_eq!((r.group.as_str(), r.format.as_str(), r.encoding.as_str(), r.lang.as_str()), ("bia", "HDTV", "CP1254", "tur"));
    }

    #[test]
    fn downloads_only_from_provider_hosts_over_https() {
        assert!(super::allowed_download("OpenSubtitles", "https://dl.opensubtitles.org/x.zip"));
        assert!(super::allowed_download("OpenSubtitles", "https://opensubtitles-v3.strem.io/sub.srt"));
        assert!(super::allowed_download("OpenSubtitles", "https://api.opensubtitles.com/x.srt"));
        assert!(!super::allowed_download("OpenSubtitles", "https://api.subsource.net/api/download/1"));
        assert!(!super::allowed_download("OpenSubtitles", "https://dl.subdl.com/subtitle/1.zip"));
        assert!(!super::allowed_download("OpenSubtitles", "https://api.gestdown.info/x"));
        assert!(!super::allowed_download("OpenSubtitles", "http://dl.opensubtitles.org/x.zip"));
        assert!(!super::allowed_download("OpenSubtitles", "https://opensubtitles.org.evil.example/x"));
        assert!(!super::allowed_download("OpenSubtitles", "https://user:pw@dl.opensubtitles.org/x"));
        assert!(!super::allowed_download("OpenSubtitles", "https://dl.opensubtitles.org:8443/x"));
        // Each provider only from its own hosts.
        assert!(super::allowed_download("SubSource", "https://api.subsource.net/api/v1/subtitles/1/download"));
        assert!(super::allowed_download("SubDL", "https://dl.subdl.com/subtitle/1.zip"));
        assert!(!super::allowed_download("SubDL", "https://api.subsource.net/api/v1/subtitles/1/download"));
        assert!(!super::allowed_download("SubSource", "https://dl.opensubtitles.org/x.zip"));
        assert!(super::allowed_download("Wyzie", "https://sub.wyzie.io/c/1/id/2?format=srt"));
        assert!(!super::allowed_download("Wyzie", "https://dl.opensubtitles.org/x.zip"));
        assert!(!super::allowed_download("Wyzie", "http://sub.wyzie.io/c/1/id/2"));
        assert!(!super::allowed_download("SubDL", "https://sub.wyzie.io/c/1/id/2"));
    }

    #[test]
    fn redirects_must_stay_https_on_provider_hosts() {
        let base = reqwest::Url::parse("https://opensubtitles-v3.strem.io/subtitles/1").unwrap();
        assert!(super::redirect_target("OpenSubtitles", &base, Some("https://dl.opensubtitles.org/f.zip")).is_ok());
        assert!(super::redirect_target("OpenSubtitles", &base, Some("/subtitles/2")).is_ok());
        assert!(super::redirect_target("OpenSubtitles", &base, Some("http://dl.opensubtitles.org/f.zip")).is_err());
        assert!(super::redirect_target("OpenSubtitles", &base, Some("https://127.0.0.1/x")).is_err());
        assert!(super::redirect_target("OpenSubtitles", &base, Some("https://evil.example/opensubtitles.org")).is_err());
        assert!(super::redirect_target("OpenSubtitles", &base, None).is_err());
        assert!(!super::allowed_download("OpenSubtitles", "https://evilopensubtitles.org/x"));
        assert!(!super::allowed_download("OpenSubtitles", "https://127.0.0.1/x"));
        assert!(!super::allowed_download("OpenSubtitles", "file:///c:/x"));
    }

    #[test]
    fn technical_words_are_no_release_group() {
        for name in [
            "Show.S01E05.1080p.WEB-DL", "Show.S01E05.1080p.WEB-DL.x264", "Movie.2020.BluRay-x265", "Movie.2020.HEVC-10bit.mkv",
            "Movie.2020.DTS-HD.MA.5.1", "Movie.2020.WEB-Rip", "Movie.2020.BluRay-REMUX", "Movie.2020.1080p-HDR10", "Show.S01E05-E06",
            "Spider-Man.2002.1080p.BluRay", "Spider-Man", "Show - 07 - Title", "Movie.2020-1080p",
        ] {
            assert_eq!(release_group(name), None, "{name}");
        }
        for name in ["Show.S01E05.1080p.WEB-DL-GRP", "Show.S01E05.WEB-DL.H.264-GRP.mkv", "Show.S01E05.720p.HDTV.x264-GRP[rarbg].tr.srt"] {
            assert_eq!(release_group(name).as_deref(), Some("grp"), "{name}");
        }
        // Two WEB-DL names without a group share the source, not a group.
        let fit = Fit { release: "Movie.2020.1080p.WEB-DL".into(), ..Default::default() };
        let mut r = cand("x", "", "", "imdb", "");
        r.release = "Movie.2020.WEB-DL".into();
        assert_eq!(fit_score(&r, &fit), 15 + 25 + 5);
    }

    #[test]
    fn cinema_copies_and_split_halves_lose_to_any_clean_file() {
        let movie = Fit { release: "Movie.2024.1080p.WEB-DL.x264-GRP".into(), year: 2024, ..Default::default() };
        let named = |release: &str| {
            let mut r = cand(release, "", "", "moviehash", "100000");
            r.release = release.into();
            r
        };
        for bad in [
            "Movie.2024.CAM.x264-GRP", "Movie.2024.HDCAM", "Movie.2024.1080p.TS.x264", "Movie.2024.TELESYNC", "Movie.2024.HDTS", "Movie.2024.TC",
            "Movie.2024.TELECINE", "Movie.2024.DVDSCR", "Movie.2024.SCREENER", "Movie.2024.SCR", "Movie.2024.WORKPRINT", "Movie.2024.R5",
            "Movie.2024.DVDRip.CD1", "Movie.2024.DVDRip.CD2", "Movie 2024 Disc 1", "Movie.2024.PART1", "Movie.2024.1080p.Part.2",
        ] {
            assert!(unfit_copy(&named(bad), &movie), "{bad}");
            let v = ranked(vec![named(bad), cand("clean", "", "", "", "")], &movie);
            let p = pick_auto_tr_with_alternates(&v, &movie).unwrap();
            assert_eq!((p.best.name.as_str(), p.relaxed, p.alternates.len()), ("clean", false, 0), "{bad}");
            // On its own it is only the relaxed pick, kept if the timing proves it.
            let v = ranked(vec![named(bad)], &movie);
            assert!(pick_auto_tr(&v, &movie).is_none() && pick_auto_tr_with_alternates(&v, &movie).unwrap().relaxed, "{bad}");
        }
        for good in ["Cam.2018.1080p.WEBRip", "Spy.Cam.2019.BluRay", "Dune.Part.2.2024.BluRay", "Dune.Part2.2024", "Movie.2024.1080p.WEB-DL.ts", "Movie.2024.Scream"] {
            assert!(!unfit_copy(&named(good), &movie), "{good}");
        }
        // The video is such a copy itself.
        let cam = Fit { release: "Movie.2024.HDCAM.x264.mkv".into(), ..Default::default() };
        assert!(!unfit_copy(&named("Movie.2024.CAM"), &cam));
        let half = Fit { release: "Movie.2004.DVDRip.CD1.avi".into(), ..Default::default() };
        assert!(!unfit_copy(&named("Movie.2004.DVDRip.CD1"), &half));
        assert!(unfit_copy(&named("Movie.2004.DVDRip.CD2"), &half));
        // A recorded `.ts` file is no telesync, a part in an episode title no split.
        let ts = Fit { release: "Movie.2024.ts".into(), ..Default::default() };
        assert!(unfit_copy(&named("Movie.2024.HDTS"), &ts));
        let series = fit_s1e5();
        assert!(!unfit_copy(&named("Show.S01E05.Part.2.720p.WEB"), &series));
    }

    #[test]
    fn the_closest_of_many_releases_speaks_for_a_file() {
        let fit = fit_s1e5();
        let mut r = cand("x", "1", "5", "imdb", "");
        r.releases = vec!["Show.S01E05.HDCAM".into(), "Show.S01E05.1080p.WEB-DL-GRP".into(), "Show.S01E06.1080p.WEB-DL-GRP".into()];
        let v = ranked(vec![r], &fit);
        assert_eq!(v[0].release, "Show.S01E05.1080p.WEB-DL-GRP");
        assert_eq!(v[0].releases.len(), 3);
        assert!(eligible(&v[0], &fit));
    }

    #[test]
    fn languages_are_counted_before_the_result_limit() {
        let item = |lang: &str, n: usize| serde_json::json!({
            "id": n.to_string(), "url": format!("https://subs5.strem.io/{lang}/{n}"), "lang": lang, "subtitleFileName": format!("{lang}.{n}.srt")
        });
        let mut items: Vec<Value> = (0..MAX_RESULTS + 15).map(|n| item("eng", n)).collect();
        items.extend((0..6).map(|n| item("tur", n)));
        items.push(item("pob", 0));
        // The same upload again, under the same and under another address.
        items.push(item("tur", 0));
        items.push(serde_json::json!({ "id": "9", "url": "https://subs5.strem.io/mirror", "lang": "tur", "subtitleFileName": "tur.1.srt" }));
        // No address: no file.
        items.push(serde_json::json!({ "id": "10", "lang": "tur" }));
        let body = serde_json::json!({ "subtitles": items });

        let all = parse_v3(&body, "").unwrap();
        assert!(all.results.len() > MAX_RESULTS);
        assert_eq!((all.lang_counts["eng"], all.lang_counts["tur"]), (MAX_RESULTS + 15, 6));
        assert_eq!(all.lang_counts.values().sum::<usize>(), all.results.len());
        // The filter narrows the list, not the counts.
        let tr = parse_v3(&body, "tur").unwrap();
        assert!(tr.results.len() == 6 && tr.results.iter().all(|r| r.lang == "tur"));
        assert_eq!(tr.lang_counts, all.lang_counts);
        assert!(parse_v3(&serde_json::json!({}), "").is_err());
    }

    #[test]
    fn repeated_search_is_answered_from_memory_for_ten_minutes() {
        let mut c = SearchCache(Vec::new());
        let t = Instant::now();
        c.put("a".into(), t, SearchBundle { results: vec![cand("x", "", "", "imdb", "")], lang_counts: HashMap::from([("eng".into(), 4)]) });
        c.put("none".into(), t, SearchBundle::default());
        let held = c.get("a", t + Duration::from_secs(599)).unwrap();
        assert_eq!((held.results[0].name.as_str(), held.lang_counts["eng"]), ("x", 4));
        assert!(c.get("none", t).unwrap().results.is_empty() && c.get("b", t).is_none());
        assert!(c.get("a", t + SEARCH_TTL).is_none());
        for i in 0..=SEARCH_CACHE_MAX {
            c.put(i.to_string(), t, SearchBundle::default());
        }
        assert_eq!(c.0.len(), SEARCH_CACHE_MAX);
        assert!(c.get("0", t).is_none() && c.get("64", t).is_some());

        // Other episode, language, hash or provider: another search. The
        // playing release only changes the ranking.
        let fit = Fit { imdb_id: "tt0944947".into(), ..fit_s1e5() };
        let h = ("8e245d9679d31e12".to_string(), 1u64);
        let key = search_key(None, "Show", "tur", &fit, "");
        assert_eq!(key, search_key(None, "Başka ad", "tur", &Fit { release: "x".into(), fps: 25., ..fit.clone() }, ""));
        for other in [
            search_key(None, "Show", "tur", &Fit { episode: 6, ..fit.clone() }, ""),
            search_key(None, "Show", "", &fit, ""),
            search_key(Some(&h), "Show", "tur", &fit, ""),
            search_key(None, "Show", "tur", &fit, "1"),
        ] {
            assert_ne!(key, other);
        }
    }

    #[test]
    fn same_subtitle_under_another_name_is_tried_once() {
        let dir = std::env::temp_dir().join(format!("turkostream-sub-seen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let a = file("a.srt", "1\n00:00:01,000 --> 00:00:02,500\nMerhaba dünya!\n\n2\n00:00:03,000 --> 00:00:04,000\nNasılsın?\n");
        let b = file("b.vtt", "WEBVTT\n\n00:00:01.000 --> 00:00:02.500\n<i>Merhaba</i> dünya\n\n00:00:03.000 --> 00:00:04.000\nNasılsın\n");
        let moved = file("c.srt", "1\n00:00:09,000 --> 00:00:10,500\nMerhaba dünya!\n\n2\n00:00:11,000 --> 00:00:12,000\nNasılsın?\n");
        let mut seen = SeenContent::default();
        assert!(seen.is_new(&a));
        assert!(!seen.is_new(&b));
        // The same words on another clock can fit where the first did not.
        assert!(seen.is_new(&moved));
        assert!(seen.is_new(&dir.join("missing.srt")) && seen.is_new(&dir.join("missing.srt")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_from_two_chunks_equals_the_local_file_hash() {
        let bytes: Vec<u8> = (0..300_001u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let path = temp_file("chunks", &bytes);
        let (hash, size) = compute_hash(path.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        let n = HASH_CHUNK as usize;
        let (head, tail) = (&bytes[..n], &bytes[bytes.len() - n..]);
        assert_eq!(compute_hash_from_chunks(size, head, tail), Some(hash));
        assert_eq!(compute_hash_from_chunks(size, &head[1..], tail), None);
        assert_eq!(compute_hash_from_chunks(size, head, &[]), None);
        assert_eq!(compute_hash_from_chunks(100, head, tail), None);
    }

    #[test]
    fn remote_hash_reads_only_single_files() {
        assert!(hashable_url("https://h.example/v/movie.mkv?sig=1").is_some());
        for no in ["https://h.example/v/master.m3u8", "https://h.example/p?u=x.m3u8", "https://h.example/a.mpd", "file:///c:/x.mkv", r"C:\x.mkv"] {
            assert!(hashable_url(no).is_none(), "{no}");
        }
        assert_eq!(content_range("bytes 0-65535/123456"), Some((0, 65535, 123_456)));
        assert_eq!(content_range("bytes 0-65535/*"), None);
        assert_eq!(content_range("bytes */123"), None);
    }

    #[test]
    fn rar_and_error_pages_are_not_subtitles() {
        for bad in [b"Rar!\x1a\x07\x01\x00xx".as_slice(), b"<!DOCTYPE html><html>", b"{\"success\":false}"] {
            assert!(extract_payload(bad, 0, 0, "tur").is_err());
        }
        assert!(extract_payload(b"{1}{25}Merhaba", 0, 0, "tur").is_ok());
    }

    fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("kasmayanstream-hash-{name}-{}.bin", std::process::id()));
        std::fs::write(&path, bytes).expect("write fixture");
        path
    }

    #[test]
    fn hash_seeds_from_the_file_size() {
        let path = temp_file("zeros", &vec![0u8; 128 * 1024]);
        let (hash, size) = compute_hash(path.to_str().unwrap()).unwrap();
        assert_eq!(size, 131_072);
        assert_eq!(hash, "0000000000020000");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn every_eight_byte_word_is_summed_little_endian() {
        let mut bytes = vec![0u8; 128 * 1024];
        bytes[0] = 1;
        let path = temp_file("one", &bytes);
        let (hash, _) = compute_hash(path.to_str().unwrap()).unwrap();
        assert_eq!(hash, "0000000000020001");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_two_windows_overlap_on_a_single_chunk_file() {
        let mut bytes = vec![0u8; 64 * 1024];
        bytes[0] = 1;
        let path = temp_file("overlap", &bytes);
        let (hash, size) = compute_hash(path.to_str().unwrap()).unwrap();
        assert_eq!(size, 65_536);
        assert_eq!(hash, "0000000000010002");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rejects_a_file_shorter_than_one_window() {
        let path = temp_file("tiny", b"not enough bytes");
        assert!(compute_hash(path.to_str().unwrap()).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn results_rank_by_episode_language_and_fit() {
        let r = |lang: &str, link: &str| SubResult { lang: lang.into(), download_link: link.into(), ..Default::default() };
        let mut v = vec![r("fre", "a"), r("eng", "b"), r("tur", "c"), r("ger", "d"), r("tur", "e")];
        rank(&mut v, &Fit::default());
        assert_eq!(v.iter().map(|x| x.download_link.as_str()).collect::<String>(), "cebad");

        let fit = Fit { season: 1, episode: 2, release: "Show.S01E02.1080p.WEB-DL.x264-GRP".into(), fps: 23.976, duration: 2550.0, ..Default::default() };
        let mut other_ep = r("tur", "x");
        other_ep.season = "1".into();
        other_ep.episode = "1".into();
        let mut wrong_fps = r("tur", "f");
        wrong_fps.fps = "25.000".into();
        let mut same_release = r("tur", "s");
        same_release.release = "Show.S01E02.1080p.WEB-DL.x264-GRP".into();
        same_release.fps = "23.976".into();
        let mut too_long = r("tur", "l");
        too_long.last_ts = "00:58:10".into();
        let mut v = vec![other_ep, wrong_fps, too_long, r("tur", "p"), same_release, r("eng", "e")];
        rank(&mut v, &fit);
        assert_eq!(v.iter().map(|x| x.download_link.as_str()).collect::<String>(), "spflex");
    }

    #[test]
    fn zip_season_pack_picks_exact_episode_skips_notes_and_prefers_full() {
        let entries = vec![
            ("00_README_DELETE.srt".into(), 296),
            ("Show.S01E01.TR.srt".into(), 45_000),
            ("Show.S01E05.Forced.TR.srt".into(), 4_200),
            ("Show.S01E05.TR.srt".into(), 52_000),
            ("Show.S01E05.EN.srt".into(), 55_000),
        ];
        assert_eq!(
            pick_archive_entry(&entries, 1, 5, "tur").as_deref(),
            Some("Show.S01E05.TR.srt"),
        );
        // Pack of other episodes returns None rather than the wrong episode.
        assert_eq!(pick_archive_entry(&entries, 1, 9, "tur"), None);
    }

    #[test]
    fn relaxed_tr_fallback_picks_single_best_when_none_meets_floor() {
        let fit = Fit { season: 1, episode: 5, series: true, fps: 23.976, release: "Show.S01E05.1080p.WEB-DL-GRP".into(), ..Default::default() };
        // Two TR candidates below -15 (HDTV vs WEB = -40, wrong fps = -20) plus forced & wrong episode.
        let mut low_a = cand("low_a", "1", "5", "imdb", "");
        low_a.format = "HDTV".into(); // +15 - 40 = -25
        let mut low_b = cand("low_b", "1", "5", "imdb", "");
        low_b.format = "HDTV".into();
        low_b.fps = "25.000".into(); // +15 - 40 - 20 = -45
        let mut forced = cand("forced.srt", "1", "5", "imdb", "");
        forced.format = "WEB".into();
        let wrong_ep = cand("wrong", "1", "6", "moviehash", "9999");

        let v = ranked(vec![low_b, low_a, forced, wrong_ep], &fit);
        assert!(pick_auto_tr(&v, &fit).is_none());
        let picked = pick_auto_tr_with_alternates(&v, &fit).expect("relaxed fallback");
        assert!(picked.relaxed);
        assert_eq!(picked.best.name, "low_a");
        assert!(picked.alternates.is_empty());

        // When a normal candidate meets -15, relaxed is false and pick_relaxed_tr is None.
        let good = cand("good", "1", "5", "imdb", "");
        let v2 = ranked(vec![v[0].clone(), good], &fit);
        assert!(pick_relaxed_tr(&v2, &fit).is_none());
        let p2 = pick_auto_tr_with_alternates(&v2, &fit).unwrap();
        assert!(!p2.relaxed);
        assert_eq!(p2.best.name, "good");
    }

    #[test]
    fn episode_tag_parser_handles_common_patterns() {
        assert_eq!(episode_tag_of("Show.S02E05.1080p.srt"), Some(EpTag { season: Some(2), episode: 5 }));
        assert_eq!(episode_tag_of("Show 1x07 WEB-DL.srt"), Some(EpTag { season: Some(1), episode: 7 }));
        assert_eq!(episode_tag_of("07 - The One.srt"), Some(EpTag { season: None, episode: 7 }));
        assert_eq!(episode_tag_of("Show E12.srt"), Some(EpTag { season: None, episode: 12 }));
    }

    #[tokio::test]
    #[ignore = "network"]
    async fn op13_provider_subtitles() {
        let series = Fit { season: 1, episode: 3, series: true, imdb_id: "tt0944947".into(), year: 2011, ..Default::default() };
        let movie = Fit { imdb_id: "tt22084616".into(), year: 2026, ..Default::default() };
        let dir = crate::services::smartskip::stream::TempDir::new("op13-sub").unwrap();
        for (fit, lang) in [(&series,"tur"), (&movie,"eng")] {
            let results = search(None, "", lang, fit).await.unwrap();
            let pick = if fit.series {
                pick_auto_tr_with_alternates(&results, fit).map(|p| p.best)
            } else {
                results.iter().find(|r| translation_source(r,fit))
            }.expect("no eligible result");
            let path = download_result(pick, &dir.0, fit).await.unwrap();
            let doc = crate::services::subtitle_extract::extract_doc_from_file(path.to_str().unwrap(),"",false).unwrap();
            println!("{lang} results={} cues={}", results.len(),doc.cues.len());
            assert!(doc.cues.len()>100);
        }
    }

    /// Live TR search + download (network): `cargo test live_tr_search -- --ignored --nocapture`.
    #[test]
    #[ignore = "network"]
    fn live_tr_search_and_download() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let fit = Fit { season: 1, episode: 1, series: true, imdb_id: "tt0903747".into(), year: 2008, ..Default::default() };
        let res = rt.block_on(search(None, "Breaking Bad", "tr", &fit)).expect("search");
        for r in res.iter().take(5) {
            println!("{} | {} | {} | {}", r.provider, r.lang, r.score, r.name);
        }
        let first = res.first().expect("no TR result");
        let dir = std::env::temp_dir().join(format!("ks-live-sub-{}", std::process::id()));
        let path = rt.block_on(download_result(first, &dir, &fit)).expect("download");
        let text = std::fs::read_to_string(&path).expect("utf8");
        println!("{} bytes -> {}", text.len(), path.display());
        assert!(text.contains("-->"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
