//! Online subtitle discovery (OpenSubtitles v3 Stremio keyless addon),
//! ranking, ZIP season-pack extraction, and UTF-8/Turkish normalization.
//!
//! OpenSubtitles v3 and season-pack ZIP selection logic are adapted from
//! `references/skystream` (GPL-3.0; see `THIRD_PARTY.md`).

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

use crate::services::subtitle_extract::{decode_subtitle_bytes, looks_healthy_turkish};

const USER_AGENT: &str = "TurkoStream/1.0";
const TIMEOUT: Duration = Duration::from_secs(12);
const HASH_CHUNK: u64 = 65536;
const MAX_RESULTS: usize = 60;
const MAX_ARCHIVE_BYTES: usize = 16 * 1024 * 1024;
const MIN_SUB_BYTES: u64 = 1024;
const MAX_ARCHIVE_ENTRIES: usize = 2000;

/// Online subtitle candidate from OpenSubtitles.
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
    #[serde(default, alias = "MovieFPS")]
    pub fps: String,
    #[serde(default, alias = "SeriesSeason")]
    pub season: String,
    #[serde(default, alias = "SeriesEpisode")]
    pub episode: String,
    #[serde(default, alias = "SubLastTS")]
    pub last_ts: String,
    /// Provider display tag (`OpenSubtitles`).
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

/// Download links come from provider JSON: accept only HTTPS on OpenSubtitles'
/// own hosts, so a response cannot point the downloader anywhere else.
fn allowed_download(link: &str) -> bool {
    const HOSTS: &[&str] = &["strem.io", "opensubtitles.org", "opensubtitles.com"];
    let Ok(u) = reqwest::Url::parse(link) else { return false };
    u.scheme() == "https"
        && u.host_str().is_some_and(|h| {
            let h = h.to_ascii_lowercase();
            HOSTS.iter().any(|d| h == *d || h.ends_with(&format!(".{d}")))
        })
}

const MAX_REDIRECTS: usize = 5;

/// Resolves one redirect hop; the target must itself be an allowed download.
fn redirect_target(base: &reqwest::Url, location: Option<&str>) -> Result<reqwest::Url, String> {
    let next = location.and_then(|loc| base.join(loc).ok()).ok_or("Altyazı yönlendirmesi geçersiz")?;
    if !allowed_download(next.as_str()) {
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

fn lang_matches_filter(item_lang: &str, filter: &str) -> bool {
    if filter.trim().is_empty() {
        return true;
    }
    let want = norm_lang3(filter);
    let got = norm_lang3(item_lang);
    want == got || crate::util::same_language(item_lang, filter)
}

fn clean_imdb(id: &str) -> Option<String> {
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

async fn search_opensubtitles_v3(fit: &Fit, lang_filter: &str, hash: Option<&(String, u64)>) -> Result<Vec<SubResult>, String> {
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
    let mut out = Vec::new();
    for item in body.get("subtitles").and_then(Value::as_array).ok_or("OpenSubtitles yanıtı geçersiz.")? {
        if let Some(r) = parse_v3_item(item, lang_filter) {
            out.push(r);
        }
    }
    Ok(out)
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

/// Search OpenSubtitles v3. Resolves missing IMDb ID automatically via
/// `smartskip::online::resolve_title` when `fit.imdb_id` is empty.
pub async fn search(
    file_hash: Option<(String, u64)>,
    query: &str,
    lang: &str,
    fit: &Fit,
) -> Result<Vec<SubResult>, String> {
    if (fit.series || fit.season != 0 || fit.episode != 0) && (fit.season == 0 || fit.episode == 0) {
        return Err(MISSING_EP.into());
    }
    let mut eff_fit = fit.clone();
    if clean_imdb(&eff_fit.imdb_id).is_none() && !query.trim().is_empty() {
        let title = clean_title_query(query);
        let year = (eff_fit.year > 1900).then_some(eff_fit.year);
        let is_series = eff_fit.series || eff_fit.season > 0 || eff_fit.episode > 0;
        if let (Some(imdb), _) = crate::services::smartskip::online::resolve_title(&title, year, is_series).await {
            eff_fit.imdb_id = imdb;
        }
    }

    let items = search_opensubtitles_v3(&eff_fit, lang, file_hash.as_ref()).await?;
    let mut merged = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut seen_content = std::collections::HashSet::new();
    for item in items {
        if !item.download_link.is_empty() && seen.insert(item.download_link.clone()) && seen_content.insert(content_key(&item)) {
            merged.push(item);
        }
    }

    rank(&mut merged, &eff_fit);
    merged.truncate(MAX_RESULTS);
    Ok(merged)
}

/// Same upload mirrored under several ids: identical language, file name,
/// release, FPS and episode. Dropped before ranking so it is never downloaded twice.
fn content_key(r: &SubResult) -> String {
    format!("{}|{}|{}|{}|{}|{}", r.lang, r.name.to_lowercase(), r.release.to_lowercase(), r.fps, r.season, r.episode)
}

/// Order: another episode's subtitle last; then Turkish (nothing to translate),
/// English (best source for translation), the rest; within each, by rich
/// Bazarr/Subliminal-style fit score (hash, release group, source class, FPS,
/// duration fit, non-HI, non-forced, non-AI).
fn rank(v: &mut [SubResult], fit: &Fit) {
    for r in v.iter_mut() {
        r.score = fit_score(r, fit);
    }
    v.sort_by_cached_key(|r| {
        let lang_tier = match r.lang.as_str() {
            "tur" | "tr" => 0,
            "eng" | "en" => 1,
            _ => 2,
        };
        (other_episode(r, fit), lang_tier, -r.score)
    });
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
    r.score >= -15 && base_eligible(r, fit)
}

/// Pure fallback over `results`: when no TR candidate meets the `-15` score floor,
/// returns the single best-scoring TR candidate that still passes `full_dialogue`,
/// `!other_episode`, and series episode checks. Callers MUST NOT auto-apply a
/// relaxed pick unsynced — it is only kept if `sub_sync` returns a verified plan.
pub fn pick_relaxed_tr<'a>(results: &'a [SubResult], fit: &Fit) -> Option<&'a SubResult> {
    if results.iter().any(|r| eligible(r, fit)) {
        return None;
    }
    results
        .iter()
        .filter(|r| base_eligible(r, fit))
        .max_by_key(|r| r.score)
}

/// Single auto-select decision for Turkish subtitles (coordinator + preload).
/// `results` is already ranked. A candidate is rejected only on a definite
/// episode contradiction (`other_episode`); missing season/episode info is
/// not a contradiction and stays eligible.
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

fn release_tags(s: &str) -> Vec<String> {
    const KNOWN: &[&str] = &[
        "web", "webdl", "webrip", "bluray", "bdrip", "brrip", "hdtv", "dvdrip",
        "amzn", "nf", "dsnp", "hmax", "atvp", "hulu", "720p", "1080p", "2160p",
        "remux", "x264", "x265", "h264", "h265", "hevc", "proper", "repack",
    ];
    let words: Vec<String> = s
        .to_lowercase()
        .replace("web-dl", "webdl")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    let mut tags: Vec<String> = words.iter().filter(|w| KNOWN.contains(&w.as_str())).cloned().collect();
    if let Some(g) = s
        .rsplit_once('-')
        .map(|(_, g)| g.split('.').next().unwrap_or("").to_lowercase())
        .filter(|g| g.len() >= 2 && g.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        tags.push(format!("grp:{g}"));
    }
    tags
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
        let mut theirs = release_tags(&text_low);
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

    if !allowed_download(&url) {
        return Err("Altyazı bağlantısı güvenilir bir sağlayıcıya ait değil".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir failed: {e}"))?;
    let (stem, hash) = cache_key(item, fit);
    if let Some(hit) = cached_download(dir, &stem, hash) {
        return Ok(hit);
    }
    // Redirects are followed by hand: every hop must pass `allowed_download`
    // (HTTPS + OpenSubtitles host).
    let mut hop = reqwest::Url::parse(&url).map_err(|_| "Geçersiz altyazı bağlantısı".to_string())?;
    let mut resp = None;
    for _ in 0..=MAX_REDIRECTS {
        let req = crate::util::http::no_redirect()
            .get(hop.clone())
            .timeout(TIMEOUT)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        let r = req.send().await.map_err(|e| format!("İndirme hatası: {}", e.without_url()))?;
        if !r.status().is_redirection() {
            resp = Some(r.error_for_status().map_err(|e| format!("İndirme hatası: {}", e.without_url()))?);
            break;
        }
        hop = redirect_target(&hop, r.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()))?;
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

/// OpenSubtitles file hash: 64-bit sum of file size + 8-byte LE longs across
/// the first and last 64 KiB.
pub fn compute_hash(path: &str) -> Result<(String, u64), String> {
    let mut file = File::open(path).map_err(|e| format!("Cannot open: {e}"))?;
    let size = file.metadata().map_err(|e| format!("Cannot read size: {e}"))?.len();
    if size < HASH_CHUNK {
        return Err("File too small".into());
    }
    let mut hash: u64 = size;
    let mut buf = [0u8; HASH_CHUNK as usize];
    file.read_exact(&mut buf).map_err(|e| format!("Read error: {e}"))?;
    for chunk in buf.as_chunks::<8>().0 {
        hash = hash.wrapping_add(u64::from_le_bytes(*chunk));
    }
    file.seek(SeekFrom::End(-(HASH_CHUNK as i64))).map_err(|e| format!("Seek error: {e}"))?;
    file.read_exact(&mut buf).map_err(|e| format!("Read error: {e}"))?;
    for chunk in buf.as_chunks::<8>().0 {
        hash = hash.wrapping_add(u64::from_le_bytes(*chunk));
    }
    Ok((format!("{hash:016x}"), size))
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
        assert!(super::allowed_download("https://dl.opensubtitles.org/x.zip"));
        assert!(super::allowed_download("https://opensubtitles-v3.strem.io/sub.srt"));
        assert!(super::allowed_download("https://api.opensubtitles.com/x.srt"));
        assert!(!super::allowed_download("https://api.subsource.net/api/download/1"));
        assert!(!super::allowed_download("https://dl.subdl.com/subtitle/1.zip"));
        assert!(!super::allowed_download("https://api.gestdown.info/x"));
        assert!(!super::allowed_download("http://dl.opensubtitles.org/x.zip"));
        assert!(!super::allowed_download("https://opensubtitles.org.evil.example/x"));
    }

    #[test]
    fn redirects_must_stay_https_on_provider_hosts() {
        let base = reqwest::Url::parse("https://opensubtitles-v3.strem.io/subtitles/1").unwrap();
        assert!(super::redirect_target(&base, Some("https://dl.opensubtitles.org/f.zip")).is_ok());
        assert!(super::redirect_target(&base, Some("/subtitles/2")).is_ok());
        assert!(super::redirect_target(&base, Some("http://dl.opensubtitles.org/f.zip")).is_err());
        assert!(super::redirect_target(&base, Some("https://127.0.0.1/x")).is_err());
        assert!(super::redirect_target(&base, Some("https://evil.example/opensubtitles.org")).is_err());
        assert!(super::redirect_target(&base, None).is_err());
        assert!(!super::allowed_download("https://evilopensubtitles.org/x"));
        assert!(!super::allowed_download("https://127.0.0.1/x"));
        assert!(!super::allowed_download("file:///c:/x"));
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
