//! Online skip databases: SkipDB, IntroDB, TheIntroDB, and AniSkip (anime only).
//!
//! The adapters, the "no segment" conventions and the version guard follow
//! JumpSkip's `mpv-jumpskip` (MIT, see THIRD_PARTY.md), rewritten in Rust.
//!
//! Privacy: a request carries only a public id (IMDb / TMDB / TVDB / MAL),
//! season/episode numbers and the episode length. Never the media URL, a
//! token, a cookie, audio or video. Nothing is ever submitted. When a plugin
//! gives no ids at all, the title (folded to lower-case ASCII) is sent once
//! to IMDb's public title suggestion endpoint to find the IMDb id (see
//! `resolve_imdb`); the settings say so and the online switch turns it off.
//!
//! Cost: one request per database per episode, all concurrent, 6 s timeout,
//! cached in memory (found and not-found alike), a per-host pace limit and a
//! cooldown after 429 or failures. The caller drops the future to cancel.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::segment::{Confidence, Kind, Segment, Source};

/// Public ids of a title, from the plugin's `syncIds` (all optional).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ids {
    pub imdb: Option<String>,
    pub tmdb: Option<String>,
    pub tvdb: Option<String>,
    pub mal: Option<String>,
    /// AniList: kept and shown, never queried (AniSkip takes MAL ids).
    pub anilist: Option<String>,
}

impl Ids {
    /// Keeps only well-formed ids, so nothing else can reach a query string.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let digits = |s: Option<String>| s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit()) && v != "0");
        let imdb = self.imdb.map(|v| v.trim().to_owned()).filter(|v| {
            v.len() >= 7 && v.len() <= 12 && v.starts_with("tt") && v[2..].bytes().all(|b| b.is_ascii_digit())
        });
        Self { imdb, tmdb: digits(self.tmdb), tvdb: digits(self.tvdb), mal: digits(self.mal), anilist: digits(self.anilist) }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.imdb.is_none() && self.tmdb.is_none() && self.tvdb.is_none() && self.mal.is_none()
    }

    /// For diagnostics: which ids there are (values are public catalogue ids).
    #[must_use]
    pub fn describe(&self) -> String {
        let v: Vec<String> = [("IMDb", &self.imdb), ("TMDB", &self.tmdb), ("TVDB", &self.tvdb), ("MAL", &self.mal), ("AniList", &self.anilist)]
            .into_iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k} {v}")))
            .collect();
        if v.is_empty() { "yok".to_owned() } else { v.join(", ") }
    }
}

/// One lookup: which episode, how long this copy is, and the identity the
/// results are stamped with.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub ids: Ids,
    /// `None` for a movie.
    pub season: Option<u32>,
    pub episode: Option<u32>,
    /// Length of the file being played (s). The version guard.
    pub duration: f64,
    /// Anime: AniSkip is asked, and the general databases (whose season
    /// numbering often differs for anime) count as weak evidence only.
    pub anime: bool,
    pub content: String,
    pub version: String,
    pub audio: String,
}

impl Query {
    const fn is_movie(&self) -> bool {
        self.season.is_none() && self.episode.is_none()
    }
}

/// Whether an answer may be used for `q`. An intro or a recap belongs to one
/// episode: without a season and an episode (`AniSkip`: the season's own id and
/// an episode) the answer is about a film or a whole show. Intros must also
/// have an intro's shape in a file this long.
fn belongs(s: &Segment, q: &Query) -> bool {
    if !s.kind.is_skip() {
        return true;
    }
    let episode = q.episode.is_some() && (q.season.is_some() || s.source == Source::AniSkip);
    episode && (s.kind != Kind::Intro || super::segment::online_intro_fits(s, q.duration))
}

// ───────────────────────────── parsers ─────────────────────────────

fn ms(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64).map(|x| x / 1000.0)
}

fn stamp(q: &Query, kind: Kind, start: f64, end: f64, source: Source, confidence: Confidence, checked: bool, explicit_end: bool) -> Segment {
    let confidence = if q.anime && source != Source::AniSkip { Confidence::Low } else { confidence };
    Segment {
        kind,
        start,
        end,
        source,
        confidence,
        content: q.content.clone(),
        version: q.version.clone(),
        duration: q.duration,
        audio: q.audio.clone(),
        duration_checked: checked,
        explicit_end,
    }
}

/// SkipDB: `segments.{intro,recap,outro,preview}`, each with the database's
/// own judgement of how well our `duration` matches what it knows.
#[must_use]
pub fn parse_skipdb(v: &Value, q: &Query) -> Vec<Segment> {
    let Some(segs) = v.get("segments") else { return Vec::new() };
    let mut out = Vec::new();
    for (key, kind) in [("intro", Kind::Intro), ("recap", Kind::Recap), ("outro", Kind::Outro), ("preview", Kind::Preview)] {
        let Some(s) = segs.get(key).filter(|s| s.is_object()) else { continue };
        let (Some(start), Some(end)) = (ms(s, "start_ms"), ms(s, "end_ms")) else { continue };
        if start == 0.0 && end == 0.0 {
            continue;
        }
        let conf = s.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
        let m = s.get("match").and_then(Value::as_str).unwrap_or("");
        // exact: the stored version is within 2 s of ours; shifted: within 15 s.
        // agnostic / out-of-range: nothing ties the times to this cut.
        let (confidence, checked) = match m {
            "exact" if conf >= 0.7 => (Confidence::High, true),
            "exact" | "shifted" => (Confidence::Medium, true),
            _ => (Confidence::Low, false),
        };
        // An outro ending exactly at our duration is SkipDB filling in the end,
        // not evidence that nothing follows the credits.
        let explicit = !(matches!(kind, Kind::Outro | Kind::Preview) && (end - q.duration).abs() < 1.0);
        out.push(stamp(q, kind, start, end, Source::SkipDb, confidence, checked, explicit));
    }
    out
}

/// IntroDB: crowd averages without a version check, so at most Medium.
#[must_use]
pub fn parse_introdb(v: &Value, q: &Query) -> Vec<Segment> {
    let mut out = Vec::new();
    for (key, kind) in [("intro", Kind::Intro), ("recap", Kind::Recap), ("outro", Kind::Outro), ("post_credits", Kind::PostCredits)] {
        let Some(s) = v.get(key).filter(|s| s.is_object()) else { continue };
        let start = ms(s, "start_ms").or_else(|| s.get("start_sec").and_then(Value::as_f64));
        let end = ms(s, "end_ms").or_else(|| s.get("end_sec").and_then(Value::as_f64));
        let (Some(start), Some(end)) = (start, end) else { continue };
        if end <= start {
            continue;
        }
        let conf = s.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
        let n = s.get("submission_count").and_then(Value::as_u64).unwrap_or(0);
        let confidence = if conf >= 0.7 && n >= 2 { Confidence::Medium } else { Confidence::Low };
        out.push(stamp(q, kind, start, end, Source::IntroDb, confidence, false, true));
    }
    out
}

/// TheIntroDB: arrays per kind; it answers whatever our duration is, so the
/// version guard is entirely ours (at most Medium).
#[must_use]
pub fn parse_theintrodb(v: &Value, q: &Query) -> Vec<Segment> {
    let mut out = Vec::new();
    for (key, kind) in [("intro", Kind::Intro), ("recap", Kind::Recap), ("credits", Kind::Outro), ("preview", Kind::Preview)] {
        // Every entry counts (split intro, two recaps); `segment::merge`
        // picks between overlapping ones.
        for s in v.get(key).and_then(Value::as_array).into_iter().flatten().take(4) {
        let start = ms(s, "start_ms");
        let end = ms(s, "end_ms");
        let (start, end, explicit) = match kind {
            // JumpSkip: an intro/recap without an end is no segment; a missing
            // start means "from the beginning".
            Kind::Intro | Kind::Recap => match end {
                Some(e) if e > 0.0 => (start.unwrap_or(0.0), e, true),
                _ => continue,
            },
            // Credits/preview need a start; a null end means "to the end".
            _ => match (start, end) {
                (Some(s), _) if s <= 0.0 => continue,
                (Some(_), Some(e)) if e <= 0.0 => continue,
                (Some(s), Some(e)) => (s, e, true),
                (Some(s), None) => (s, q.duration, false),
                (None, _) => continue,
            },
        };
        if end <= start {
            continue;
        }
        out.push(stamp(q, kind, start, end, Source::TheIntroDb, Confidence::Medium, false, explicit));
        }
    }
    out
}

/// AniSkip: each result carries the episode length it was timed on — the
/// version check.
#[must_use]
pub fn parse_aniskip(v: &Value, q: &Query) -> Vec<Segment> {
    if v.get("found").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    let Some(results) = v.get("results").and_then(Value::as_array) else { return Vec::new() };
    let mut out = Vec::new();
    for r in results {
        let kind = match r.get("skipType").and_then(Value::as_str) {
            Some("op") => Kind::Intro,
            Some("ed") => Kind::Outro,
            Some("recap") => Kind::Recap,
            _ => continue,
        };
        let iv = r.get("interval");
        let start = iv.and_then(|i| i.get("startTime")).and_then(Value::as_f64);
        let end = iv.and_then(|i| i.get("endTime")).and_then(Value::as_f64);
        let (Some(start), Some(end)) = (start, end) else { continue };
        let len = r.get("episodeLength").and_then(Value::as_f64).unwrap_or(0.0);
        let delta = (len - q.duration).abs();
        let confidence = if len <= 0.0 || delta > 15.0 {
            continue; // timed on another cut
        } else if delta <= 2.0 {
            Confidence::High
        } else {
            Confidence::Medium
        };
        out.push(stamp(q, kind, start, end, Source::AniSkip, confidence, true, true));
    }
    out
}

// ───────────────────────────── transport ─────────────────────────────

const TIMEOUT: Duration = Duration::from_secs(6);
const FOUND_TTL: Duration = Duration::from_secs(6 * 3600);
const ERROR_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const RATE_COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// Spacing between two requests to one host, and how far ahead a request may
/// be queued before it is dropped instead.
const PACE: Duration = Duration::from_millis(500);
const MAX_QUEUE: Duration = Duration::from_secs(3);
const CACHE_CAP: usize = 128;

fn client() -> &'static reqwest::Client {
    crate::util::http::https_strict()
}

struct Entry {
    at: Instant,
    segs: Vec<Segment>,
}

#[derive(Default)]
struct Net {
    cache: HashMap<String, Entry>,
    /// Folded title|year|kind → IMDb id (or none found).
    titles: HashMap<String, (Instant, Option<String>)>,
    /// Host → no request before this instant.
    cool: HashMap<&'static str, Instant>,
    /// Host → next free request slot.
    next: HashMap<&'static str, Instant>,
}

fn net() -> &'static Mutex<Net> {
    static N: OnceLock<Mutex<Net>> = OnceLock::new();
    N.get_or_init(Mutex::default)
}

/// Forget every cached answer (settings: "clear learned data").
pub fn clear_cache() {
    if let Ok(mut n) = net().lock() {
        n.cache.clear();
        n.titles.clear();
    }
}

enum Got {
    Json(Value),
    NotFound,
}

/// Reserves a slot for `host`; `None` = cooling down or the queue is full.
fn slot(host: &'static str) -> Option<Duration> {
    let mut n = net().lock().ok()?;
    let now = Instant::now();
    if n.cool.get(host).is_some_and(|&c| c > now) {
        return None;
    }
    let at = n.next.get(host).copied().filter(|&t| t > now).unwrap_or(now);
    if at > now + MAX_QUEUE {
        return None;
    }
    n.next.insert(host, at + PACE);
    Some(at - now)
}

fn cool(host: &'static str, d: Duration) {
    if let Ok(mut n) = net().lock() {
        n.cool.insert(host, Instant::now() + d);
    }
}

async fn get(host: &'static str, url: String) -> Option<Got> {
    let wait = slot(host)?;
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    let r = match client().get(&url).header("Accept", "application/json").timeout(TIMEOUT).send().await {
        Ok(r) => r,
        Err(_) => {
            tracing::debug!(host, "metadata request failed");
            cool(host, ERROR_COOLDOWN);
            return None;
        }
    };
    let status = r.status();
    if status.as_u16() == 404 {
        return Some(Got::NotFound);
    }
    if status.as_u16() == 429 {
        let after = r.headers().get("retry-after").and_then(|h| h.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
        cool(host, after.map_or(RATE_COOLDOWN, |s| Duration::from_secs(s.clamp(30, 3600))));
        return None;
    }
    if !status.is_success() {
        cool(host, ERROR_COOLDOWN);
        return None;
    }
    // Bounded: a skip answer is a few hundred bytes.
    match r.bytes().await {
        Ok(b) if b.len() <= 256 * 1024 => serde_json::from_slice(&b).ok().map(Got::Json),
        _ => None,
    }
}

/// How one database answered (diagnostics; never the URL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiState {
    Found(usize),
    Empty,
    /// Error, rate limit or cooldown: nothing cached, asked again later.
    Failed,
    Cached(usize),
}

impl ApiState {
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Found(n) => format!("{n} aday"),
            Self::Empty => "kayıt yok".to_owned(),
            Self::Failed => "yanıt yok (hata/sınır, sonra tekrar)".to_owned(),
            Self::Cached(n) => format!("{n} aday (önbellek)"),
        }
    }
}

/// Cached lookup: a hit (found or empty) skips the network for `FOUND_TTL`.
/// Errors are not cached; the host cooldown handles them.
async fn cached(key: String, host: &'static str, url: String, parse: fn(&Value, &Query) -> Vec<Segment>, q: &Query) -> (Vec<Segment>, ApiState) {
    if let Ok(n) = net().lock() {
        if let Some(e) = n.cache.get(&key).filter(|e| e.at.elapsed() < FOUND_TTL) {
            let segs: Vec<Segment> = e.segs.iter().cloned().map(|s| restamp(s, q)).filter(|s| belongs(s, q)).collect();
            let n = segs.len();
            return (segs, ApiState::Cached(n));
        }
    }
    let segs = match get(host, url).await {
        Some(Got::Json(v)) => parse(&v, q),
        Some(Got::NotFound) => Vec::new(),
        None => return (Vec::new(), ApiState::Failed),
    };
    if let Ok(mut n) = net().lock() {
        if n.cache.len() >= CACHE_CAP {
            if let Some(old) = n.cache.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) {
                n.cache.remove(&old);
            }
        }
        n.cache.insert(key, Entry { at: Instant::now(), segs: segs.clone() });
    }
    let segs: Vec<Segment> = segs.into_iter().filter(|s| belongs(s, q)).collect();
    let st = if segs.is_empty() { ApiState::Empty } else { ApiState::Found(segs.len()) };
    (segs, st)
}

fn restamp(mut s: Segment, q: &Query) -> Segment {
    s.content = q.content.clone();
    s.version = q.version.clone();
    s.audio = q.audio.clone();
    // Cached on another copy of the same cut (rounding): the open end and the
    // duration follow the file being played.
    if !s.explicit_end {
        s.end = q.duration;
    }
    s.duration = q.duration;
    s
}

fn se(q: &Query) -> String {
    match (q.season, q.episode) {
        (Some(s), Some(e)) => format!("&season={s}&episode={e}"),
        (None, Some(e)) => format!("&season=1&episode={e}"),
        _ => String::new(),
    }
}

/// The requests a query leads to: (cache key, host, url, parser).
fn plan(q: &Query) -> Vec<(String, &'static str, String, fn(&Value, &Query) -> Vec<Segment>)> {
    let mut v: Vec<(String, &'static str, String, fn(&Value, &Query) -> Vec<Segment>)> = Vec::new();
    let secs = q.duration.round() as u64;
    if secs < 60 {
        return v;
    }
    let se = se(q);
    if let Some(imdb) = &q.ids.imdb {
        let u = format!("https://api.skipdb.tv/api/segments?imdb_id={imdb}{se}&duration={secs}");
        v.push((format!("skipdb|{imdb}{se}|{secs}"), "api.skipdb.tv", u, parse_skipdb));
        let tail = if q.is_movie() { "&is_movie=true".to_owned() } else { se.clone() };
        let u = format!("https://api.introdb.app/segments?imdb_id={imdb}{tail}");
        v.push((format!("introdb|{imdb}{tail}"), "api.introdb.app", u, parse_introdb));
    }
    let tid = q.ids.tmdb.as_ref().map(|i| ("tmdb_id", i)).or_else(|| q.ids.tvdb.as_ref().map(|i| ("tvdb_id", i))).or_else(|| q.ids.imdb.as_ref().map(|i| ("imdb_id", i)));
    if let Some((k, id)) = tid {
        let u = format!("https://api.theintrodb.org/v4/media?{k}={id}{se}&duration_ms={}", secs * 1000);
        // The request carries the duration, so the answer is per cut.
        v.push((format!("theintrodb|{k}={id}{se}|{secs}"), "api.theintrodb.org", u, parse_theintrodb));
    }
    if q.anime {
        if let (Some(mal), Some(ep)) = (&q.ids.mal, q.episode) {
            let u = format!("https://api.aniskip.com/v2/skip-times/{mal}/{ep}?types=op&types=ed&types=recap&episodeLength={secs}");
            v.push((format!("aniskip|{mal}|{ep}|{secs}"), "api.aniskip.com", u, parse_aniskip));
        }
    }
    v
}

/// Ask every database that applies, concurrently. Returns raw candidates
/// (merging is `segment::merge`'s job). Drop the future to cancel.
pub async fn fetch(q: &Query) -> (Vec<Segment>, Vec<(&'static str, ApiState)>) {
    let jobs = plan(q);
    let names: Vec<&'static str> = jobs.iter().map(|j| db_name(j.1)).collect();
    let futs: Vec<_> = jobs.into_iter().map(|(key, host, url, parse)| cached(key, host, url, parse, q)).collect();
    let mut out = Vec::new();
    let mut states = Vec::new();
    for (name, (segs, st)) in names.into_iter().zip(join_all(futs).await) {
        out.extend(segs);
        states.push((name, st));
    }
    (out, states)
}

fn db_name(host: &str) -> &'static str {
    match host {
        "api.skipdb.tv" => "SkipDB",
        "api.introdb.app" => "IntroDB",
        "api.theintrodb.org" => "TheIntroDB",
        "api.aniskip.com" => "AniSkip",
        _ => "?",
    }
}

// ─────────────────────── title → IMDb id ───────────────────────

/// Lower-case ASCII words: Turkish letters folded, `&` read as "and",
/// punctuation dropped. "Taht Oyunları" → "taht oyunlari".
#[must_use]
pub fn fold_title(t: &str) -> String {
    let mut out = String::new();
    for c in t.chars().flat_map(char::to_lowercase) {
        let c = match c {
            'ı' | 'i' | 'î' | 'ï' | 'í' | 'ì' => 'i',
            'ş' => 's',
            'ğ' => 'g',
            'ü' | 'û' | 'ú' | 'ù' => 'u',
            'ö' | 'ô' | 'ó' | 'ò' => 'o',
            'ç' => 'c',
            'â' | 'á' | 'à' | 'ä' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            '&' => {
                out.push_str(" and ");
                continue;
            }
            c => c,
        };
        out.push(if c.is_ascii_alphanumeric() { c } else { ' ' });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The IMDb id in a suggestion answer (`{"d":[{"id","l","qid","y"}]}`) for
/// `title`, or none. Only titles of the right kind (series / film) count:
/// - exactly one whose folded title equals ours, within a year of `year`
///   (any year if we have none), or the one of those with our exact year;
/// - otherwise IMDb's first answer, if it is of the right kind and of our
///   exact year (the title we have is a translation, e.g. "Taht Oyunları").
///
/// Anything less certain gives no id: a wrong id is worse than none.
#[must_use]
pub fn pick_imdb(v: &Value, title: &str, year: Option<i32>, series: bool) -> Option<String> {
    let kinds: &[&str] = if series { &["tvSeries", "tvMiniSeries"] } else { &["movie", "tvMovie"] };
    let want = fold_title(title);
    if want.is_empty() {
        return None;
    }
    let all = v.get("d")?.as_array()?;
    let fits = |e: &&Value| {
        e.get("qid").and_then(Value::as_str).is_some_and(|q| kinds.contains(&q))
            && e.get("id").and_then(Value::as_str).is_some_and(|i| i.starts_with("tt"))
    };
    let y = |e: &Value| e.get("y").and_then(Value::as_i64).and_then(|y| i32::try_from(y).ok());
    let id = |e: &Value| e.get("id").and_then(Value::as_str).map(str::to_owned);
    let same: Vec<&Value> = all
        .iter()
        .filter(fits)
        .filter(|e| e.get("l").and_then(Value::as_str).is_some_and(|l| fold_title(l) == want))
        .filter(|e| year.is_none_or(|w| y(e).is_some_and(|g| (g - w).abs() <= 1)))
        .collect();
    match same.as_slice() {
        [one] => return id(one),
        [_, _, ..] => {
            let exact: Vec<_> = same.iter().filter(|e| year.is_some() && y(e) == year).collect();
            return if let [one] = exact.as_slice() { id(one) } else { None };
        }
        [] => {}
    }
    let first = all.first().filter(|e| fits(e))?;
    (year.is_some() && y(first) == year).then(|| id(first)).flatten()
}

/// IMDb id for a title the plugin gave no ids for. Sends only the folded
/// title; cached (found or not) like the skip answers, paced and cooled down
/// with the same rules.
pub async fn resolve_imdb(title: &str, year: Option<i32>, series: bool) -> Option<String> {
    const HOST: &str = "v3.sg.media-imdb.com";
    let folded = fold_title(title);
    if folded.len() < 2 {
        return None;
    }
    let key = format!("{folded}|{year:?}|{series}");
    if let Ok(n) = net().lock() {
        if let Some((at, got)) = n.titles.get(&key) {
            if at.elapsed() < FOUND_TTL {
                return got.clone();
            }
        }
    }
    let url = format!("https://{HOST}/suggestion/x/{}.json", urlencoding::encode(&folded));
    let got = match get(HOST, url).await? {
        Got::Json(v) => pick_imdb(&v, title, year, series),
        Got::NotFound => None,
    };
    let got = Ids { imdb: got, ..Ids::default() }.sanitized().imdb;
    if let Ok(mut n) = net().lock() {
        if n.titles.len() >= CACHE_CAP {
            n.titles.clear();
        }
        n.titles.insert(key, (Instant::now(), got.clone()));
    }
    got
}

/// One title among `(name, year, id)` answers: exactly one whose folded name
/// is ours within a year of `year` (any year when we have none), or among
/// several the one of our exact year.
#[derive(Debug, PartialEq, Eq)]
pub enum Pick {
    One(String),
    /// Several titles of that name: a wrong id is worse than none.
    Ambiguous(usize),
    None,
}

#[must_use]
pub fn pick_named(all: &[(String, Option<i32>, String)], title: &str, year: Option<i32>) -> Pick {
    let want = fold_title(title);
    if want.is_empty() {
        return Pick::None;
    }
    let same: Vec<&(String, Option<i32>, String)> = all
        .iter()
        .filter(|(n, _, _)| fold_title(n) == want)
        .filter(|(_, y, _)| year.is_none_or(|w| y.is_some_and(|g| (g - w).abs() <= 1)))
        .collect();
    let mut ids: Vec<&String> = same.iter().map(|e| &e.2).collect();
    ids.sort();
    ids.dedup();
    match ids.as_slice() {
        [] => Pick::None,
        [one] => Pick::One((*one).clone()),
        _ => {
            let exact: Vec<_> = same.iter().filter(|e| year.is_some() && e.1 == year).collect();
            if let [one] = exact.as_slice() { Pick::One(one.2.clone()) } else { Pick::Ambiguous(ids.len()) }
        }
    }
}

/// SkipDB `titles/search`: `local[]` are titles it holds segments for.
#[must_use]
pub fn skipdb_titles(v: &Value, series: bool) -> Vec<(String, Option<i32>, String)> {
    let kind = if series { "series" } else { "movie" };
    v.get("local")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| e.get("mediaType").or_else(|| e.get("media_type")).and_then(Value::as_str) == Some(kind))
        .filter_map(|e| {
            let id = e.get("imdb_id").or_else(|| e.get("imdbId")).and_then(Value::as_str)?.to_owned();
            let name = e.get("name").and_then(Value::as_str)?.to_owned();
            let y = e.get("year").and_then(Value::as_i64).and_then(|y| i32::try_from(y).ok());
            Some((name, y, id))
        })
        .collect()
}

/// TVmaze `search/shows`: name, premiere year, `externals.imdb`.
#[must_use]
pub fn tvmaze_titles(v: &Value) -> Vec<(String, Option<i32>, String)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let sh = e.get("show")?;
            let id = sh.get("externals")?.get("imdb")?.as_str()?.to_owned();
            let name = sh.get("name")?.as_str()?.to_owned();
            let y = sh.get("premiered").and_then(Value::as_str).and_then(|p| p.get(..4)).and_then(|y| y.parse().ok());
            Some((name, y, id))
        })
        .collect()
}

/// Cinemeta (Stremio's public, key-less catalogue): `metas[]` with an IMDb
/// id, a name and `releaseInfo` ("2011–2019") or `year`.
#[must_use]
pub fn cinemeta_titles(v: &Value) -> Vec<(String, Option<i32>, String)> {
    v.get("metas")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let id = e.get("imdb_id").or_else(|| e.get("id")).and_then(Value::as_str).filter(|i| i.starts_with("tt"))?.to_owned();
            let name = e.get("name").and_then(Value::as_str)?.to_owned();
            let y = e
                .get("releaseInfo")
                .or_else(|| e.get("year"))
                .and_then(|y| y.as_str().map(str::to_owned).or_else(|| y.as_i64().map(|n| n.to_string())))
                .and_then(|y| y.get(..4).and_then(|y| y.parse().ok()));
            Some((name, y, id))
        })
        .collect()
}

/// Jikan (MyAnimeList's public API) `anime?q=`: every title variant of each
/// entry (romaji, English, synonyms) against its MAL id and year.
#[must_use]
pub fn jikan_titles(v: &Value) -> Vec<(String, Option<i32>, String)> {
    let mut out = Vec::new();
    for e in v.get("data").and_then(Value::as_array).into_iter().flatten() {
        let Some(id) = e.get("mal_id").and_then(Value::as_u64).filter(|&i| i > 0) else { continue };
        let y = e
            .get("year")
            .and_then(Value::as_i64)
            .or_else(|| e.get("aired")?.get("prop")?.get("from")?.get("year")?.as_i64())
            .and_then(|y| i32::try_from(y).ok());
        let mut names: Vec<String> = ["title", "title_english"].iter().filter_map(|k| e.get(*k).and_then(Value::as_str).map(str::to_owned)).collect();
        names.extend(e.get("titles").and_then(Value::as_array).into_iter().flatten().filter_map(|t| t.get("title").and_then(Value::as_str).map(str::to_owned)));
        names.extend(e.get("title_synonyms").and_then(Value::as_array).into_iter().flatten().filter_map(|t| t.as_str().map(str::to_owned)));
        names.sort();
        names.dedup();
        out.extend(names.into_iter().map(|n| (n, y, id.to_string())));
    }
    out
}

/// Words a streaming site or release name adds to a title that are never
/// part of the name itself (folded).
const NOISE: &[&str] = &[
    "izle", "full", "hd", "fullhd", "dublaj", "dublajli", "turkce", "altyazi", "altyazili", "tr", "dual", "web", "dl", "webdl", "webrip", "bluray", "brrip",
    "bdrip", "hdrip", "dvdrip", "x264", "x265", "h264", "h265", "hevc", "480p", "720p", "1080p", "2160p", "4k", "uhd", "hdr", "online", "yerli", "dizi",
];

/// The names worth looking up for a noisy title, and the year found in it.
/// Bracketed tags go, a `(2011)` year is kept as the year, site/release
/// words and "Sezon 2" / "3. Bölüm" go; then the whole name and each side of
/// a bilingual "Show: Türkçe Ad" / "Show - Ad" / "Show | Ad" form.
#[must_use]
pub fn title_variants(title: &str, year: Option<i32>) -> (Vec<String>, Option<i32>) {
    let mut found_year = year;
    let mut clean = |part: &str| -> String {
        let mut flat = String::new();
        let mut depth = 0usize;
        let mut inner = String::new();
        for c in part.chars() {
            match c {
                '[' | '(' | '{' => depth += 1,
                ']' | ')' | '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if let Ok(y) = inner.trim().parse::<i32>() {
                            if (1900..=2099).contains(&y) && found_year.is_none() {
                                found_year = Some(y);
                            }
                        }
                        inner.clear();
                    }
                }
                _ if depth > 0 => inner.push(c),
                _ => flat.push(c),
            }
        }
        let words: Vec<String> = fold_title(&flat).split(' ').map(str::to_owned).collect();
        let mut keep: Vec<&str> = Vec::new();
        let mut i = 0;
        while i < words.len() {
            let w = words[i].as_str();
            let num = |x: Option<&String>| x.is_some_and(|x| !x.is_empty() && x.len() <= 3 && x.bytes().all(|b| b.is_ascii_digit()));
            if matches!(w, "sezon" | "season" | "bolum" | "episode") {
                // "Sezon 2" (number after), "2 Sezon" (number already taken off below).
                i += if num(words.get(i + 1)) { 2 } else { 1 };
                continue;
            }
            if num(Some(&words[i])) && words.get(i + 1).is_some_and(|n| matches!(n.as_str(), "sezon" | "season" | "bolum")) {
                i += 2;
                continue;
            }
            // A bare year is dropped only when it is the known year ("Dune
            // 2021 izle"); "Blade Runner 2049" keeps its number.
            if !keep.is_empty() && w.len() == 4 && w.parse::<i32>().ok().is_some_and(|y| found_year == Some(y)) {
                i += 1;
                continue;
            }
            if !w.is_empty() && !NOISE.contains(&w) {
                keep.push(w);
            }
            i += 1;
        }
        keep.join(" ")
    };
    let mut out: Vec<String> = Vec::new();
    let push = |v: String, out: &mut Vec<String>| {
        if v.len() >= 2 && !out.contains(&v) {
            out.push(v);
        }
    };
    let whole = clean(title);
    push(whole, &mut out);
    for sep in [":", " - ", " – ", " | ", " / "] {
        if title.contains(sep) {
            for part in title.split(sep) {
                let c = clean(part);
                push(c, &mut out);
            }
        }
    }
    (out, found_year)
}

/// IMDb id for a title the plugin gave no ids for, and where it came from
/// (or why there is none). The title is cleaned of site/release noise and a
/// bilingual title is tried side by side ([`title_variants`]). Order per
/// name: this computer's earlier answer, SkipDB (titles it has segments
/// for), TVmaze (series), Cinemeta, IMDb's suggestions. Only the cleaned
/// title is sent; ambiguous names give no id. Answers are kept on disk
/// (found 30 days, none 1 day); a network failure is not remembered.
pub async fn resolve_title(title: &str, year: Option<i32>, series: bool) -> (Option<String>, String) {
    let folded = fold_title(title);
    if folded.len() < 2 {
        return (None, "başlık yok".to_owned());
    }
    let key = format!("{folded}|{year:?}|{series}");
    if let Some(e) = super::store::cached_id(&key) {
        return (e.imdb, format!("{} (önbellek)", e.src));
    }
    let (names, year) = title_variants(title, year);
    let mut failed = false;
    let mut notes: Vec<String> = Vec::new();
    // One answer with the id (exact name and year) beside the services asked
    // in turn: a slow or limited one of those no longer holds the id up.
    let catalogue = async {
        crate::services::metadata::dub::lookup(title, year, series, None, None).await.ok().flatten()
            .and_then(|t| Ids { imdb: Some(t.imdb), ..Ids::default() }.sanitized().imdb)
    };
    let found = {
        let in_turn = async {
            for name in &names {
                let found = resolve_name(name, year, series, &mut notes, &mut failed).await;
                if found.is_some() {
                    return found;
                }
            }
            None
        };
        tokio::pin!(catalogue, in_turn);
        tokio::select! {
            id = &mut catalogue => match id {
                Some(id) => Some((id, "JustWatch")),
                None => in_turn.await,
            },
            found = &mut in_turn => match found {
                Some(f) => Some(f),
                None => catalogue.await.map(|id| (id, "JustWatch")),
            },
        }
    };
    match found {
        Some((id, src)) => {
            super::store::put_id(&key, Some(id.clone()), src);
            (Some(id), src.to_owned())
        }
        None => {
            let why = if notes.is_empty() { "eşleşme yok".to_owned() } else { notes.join("; ") };
            if !failed {
                super::store::put_id(&key, None, &why);
            }
            (None, if failed { format!("{why} (bazı servisler yanıt vermedi)") } else { why })
        }
    }
}

/// One cleaned name through the resolvers, first clear answer wins.
async fn resolve_name(title: &str, year: Option<i32>, series: bool, notes: &mut Vec<String>, failed: &mut bool) -> Option<(String, &'static str)> {
    let clean = |id: Option<String>| Ids { imdb: id, ..Ids::default() }.sanitized().imdb;
    let q = urlencoding::encode(title.trim()).into_owned();
    let pick = |all: Vec<(String, Option<i32>, String)>, src: &'static str, notes: &mut Vec<String>| match pick_named(&all, title, year) {
        Pick::One(id) => clean(Some(id)).map(|i| (i, src)),
        Pick::Ambiguous(n) => {
            notes.push(format!("{src}: {n} aynı adlı başlık"));
            None
        }
        Pick::None => None,
    };
    // SkipDB: its `local` titles carry an IMDb id.
    match get("skipdb.tv", format!("https://skipdb.tv/api/titles/search?q={q}")).await {
        Some(Got::Json(v)) => {
            if let Some(f) = pick(skipdb_titles(&v, series), "SkipDB", notes) {
                return Some(f);
            }
        }
        Some(Got::NotFound) => {}
        None => *failed = true,
    }
    if series {
        match get("api.tvmaze.com", format!("https://api.tvmaze.com/search/shows?q={q}")).await {
            Some(Got::Json(v)) => {
                if let Some(f) = pick(tvmaze_titles(&v), "TVmaze", notes) {
                    return Some(f);
                }
            }
            Some(Got::NotFound) => {}
            None => *failed = true,
        }
    }
    let kind = if series { "series" } else { "movie" };
    match get("v3-cinemeta.strem.io", format!("https://v3-cinemeta.strem.io/catalog/{kind}/top/search={q}.json")).await {
        Some(Got::Json(v)) => {
            if let Some(f) = pick(cinemeta_titles(&v), "Cinemeta", notes) {
                return Some(f);
            }
        }
        Some(Got::NotFound) => {}
        None => *failed = true,
    }
    // Last resort; with no year it still needs one exact-name match.
    match resolve_imdb(title, year, series).await {
        Some(id) => Some((id, "IMDb öneri")),
        None => {
            *failed |= imdb_failed();
            None
        }
    }
}

/// MyAnimeList id for an anime the plugin gave no MAL id for (AniSkip takes
/// only MAL ids). Jikan, title only; cached on disk like the IMDb answers.
pub async fn resolve_mal(title: &str, year: Option<i32>) -> (Option<String>, String) {
    let folded = fold_title(title);
    if folded.len() < 2 {
        return (None, "başlık yok".to_owned());
    }
    let key = format!("mal|{folded}|{year:?}");
    if let Some(e) = super::store::cached_id(&key) {
        return (e.imdb, format!("{} (önbellek)", e.src));
    }
    let (names, year) = title_variants(title, year);
    let mut failed = false;
    let mut notes = Vec::new();
    for name in &names {
        let q = urlencoding::encode(name).into_owned();
        match get("api.jikan.moe", format!("https://api.jikan.moe/v4/anime?q={q}&limit=10")).await {
            Some(Got::Json(v)) => match pick_named(&jikan_titles(&v), name, year) {
                Pick::One(id) => {
                    if let Some(id) = (Ids { mal: Some(id), ..Ids::default() }).sanitized().mal {
                        super::store::put_id(&key, Some(id.clone()), "Jikan");
                        return (Some(id), "Jikan".to_owned());
                    }
                }
                Pick::Ambiguous(n) => notes.push(format!("Jikan: {n} aynı adlı anime")),
                Pick::None => {}
            },
            Some(Got::NotFound) => {}
            None => failed = true,
        }
    }
    let why = if notes.is_empty() { "eşleşme yok".to_owned() } else { notes.join("; ") };
    if !failed {
        super::store::put_id(&key, None, &why);
    }
    (None, why)
}

/// The IMDb suggestion host is cooling down after an error.
fn imdb_failed() -> bool {
    net().lock().is_ok_and(|n| n.cool.get("v3.sg.media-imdb.com").is_some_and(|&c| c > Instant::now()))
}

/// Minimal `join_all` for a handful of futures (no `futures` crate on Windows).
pub(crate) async fn join_all<F: std::future::Future>(futs: Vec<F>) -> Vec<F::Output> {
    let mut futs: Vec<_> = futs.into_iter().map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = futs.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in futs.iter_mut().enumerate() {
            if out[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => out[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
    })
    .await;
    out.into_iter().map(|o| o.expect("all ready")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn q(duration: f64) -> Query {
        Query {
            ids: Ids { imdb: Some("tt0903747".into()), ..Ids::default() },
            season: Some(1),
            episode: Some(2),
            duration,
            content: "c".into(),
            version: "v".into(),
            ..Query::default()
        }
    }

    #[test]
    fn ids_are_sanitized() {
        let i = Ids { imdb: Some("tt0903747&x=1".into()), tmdb: Some(" 1396 ".into()), tvdb: Some("abc".into()), mal: Some("0".into()), anilist: Some("x".into()) }.sanitized();
        assert_eq!(i, Ids { imdb: None, tmdb: Some("1396".into()), tvdb: None, mal: None, anilist: None });
        assert!(Ids::default().sanitized().is_empty());
    }

    #[test]
    fn skipdb_match_kinds_map_to_confidence() {
        let v = json!({"segments": {
            "intro": {"start_ms": 60000, "end_ms": 150000, "match": "exact", "confidence": 0.9},
            "recap": {"start_ms": 0, "end_ms": 0, "match": "exact", "confidence": 0.9},
            "outro": {"start_ms": 2700000, "end_ms": 2900000, "match": "shifted", "confidence": 0.9},
            "preview": null}});
        let s = parse_skipdb(&v, &q(2900.0));
        assert_eq!(s.len(), 2, "0/0 recap is no segment");
        assert_eq!((s[0].kind, s[0].confidence, s[0].duration_checked), (Kind::Intro, Confidence::High, true));
        assert_eq!((s[1].kind, s[1].confidence), (Kind::Outro, Confidence::Medium));
        assert!(!s[1].explicit_end, "an outro ending at our duration is SkipDB's default");
        // Wrong cut (live answer for 2700 vs 2900): out-of-range → Low, unchecked.
        let v = json!({"segments": {"intro": {"start_ms": 60000, "end_ms": 150000, "match": "out-of-range", "confidence": 0.6}}});
        let s = parse_skipdb(&v, &q(2700.0));
        assert_eq!((s[0].confidence, s[0].duration_checked), (Confidence::Low, false));
        let v = json!({"segments": {"intro": {"start_ms": 1, "end_ms": 90000, "match": "agnostic", "confidence": 0.95}}});
        assert_eq!(parse_skipdb(&v, &q(2700.0))[0].confidence, Confidence::Low);
    }

    #[test]
    fn an_intro_belongs_to_one_episode_and_looks_like_one() {
        let v = json!({"segments": {
            "intro": {"start_ms": 60000, "end_ms": 150000, "match": "exact", "confidence": 0.9},
            "recap": {"start_ms": 0, "end_ms": 40000, "match": "exact", "confidence": 0.9},
            "outro": {"start_ms": 2600000, "end_ms": 2690000, "match": "exact", "confidence": 0.9}}});
        let kept = |q: &Query| parse_skipdb(&v, q).into_iter().filter(|s| belongs(s, q)).map(|s| s.kind).collect::<Vec<_>>();
        let mut e = q(2700.0);
        (e.season, e.episode) = (Some(1), Some(3));
        assert_eq!(kept(&e), [Kind::Intro, Kind::Recap, Kind::Outro]);
        for (season, episode) in [(None, None), (Some(1), None), (None, Some(3))] {
            let mut x = e.clone();
            (x.season, x.episode) = (season, episode);
            assert_eq!(kept(&x), [Kind::Outro], "{season:?} {episode:?}");
        }
        // AniSkip's id is the season's own.
        let mut anime = e.clone();
        (anime.season, anime.anime) = (None, true);
        assert!(belongs(&stamp(&anime, Kind::Intro, 60.0, 150.0, Source::AniSkip, Confidence::High, true, true), &anime));
        // Five minutes, or past the middle: not an opening.
        for (a, b) in [(60.0, 360.0), (1400.0, 1490.0), (60.0, 70.0)] {
            assert!(!belongs(&stamp(&e, Kind::Intro, a, b, Source::TheIntroDb, Confidence::Medium, false, true), &e));
        }
    }

    #[test]
    fn introdb_is_never_high() {
        let v = json!({"intro": {"start_ms": 5000, "end_ms": 65000, "confidence": 0.95, "submission_count": 12},
                       "recap": null, "outro": {"start_sec": 2600.0, "end_sec": 2650.0, "confidence": 0.4, "submission_count": 1},
                       "post_credits": null, "no_intro": false});
        let s = parse_introdb(&v, &q(2700.0));
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].confidence, Confidence::Medium);
        assert_eq!((s[1].kind, s[1].confidence, s[1].start), (Kind::Outro, Confidence::Low, 2600.0));
        assert!(parse_introdb(&json!({"intro": null, "outro": null}), &q(2700.0)).is_empty(), "not found = 200 with nulls");
    }

    #[test]
    fn theintrodb_conventions() {
        let v = json!({"tvdb_id": 81189, "intro": [{"start_ms": null, "end_ms": 40000}], "recap": [{"start_ms": 0, "end_ms": 0}],
                       "credits": [{"start_ms": 2600000, "end_ms": null}], "preview": []});
        let s = parse_theintrodb(&v, &q(2700.0));
        assert_eq!(s.len(), 2, "recap with end 0 is no segment");
        assert_eq!((s[0].kind, s[0].start, s[0].end), (Kind::Intro, 0.0, 40.0));
        assert_eq!((s[1].kind, s[1].end, s[1].explicit_end), (Kind::Outro, 2700.0, false));
        assert!(s.iter().all(|x| x.confidence == Confidence::Medium && !x.duration_checked));
    }

    #[test]
    fn theintrodb_keeps_every_segment_and_drops_inverted_ones() {
        let v = json!({"intro": [{"start_ms": 30000, "end_ms": 60000}, {"start_ms": 600000, "end_ms": 650000}, {"start_ms": 90000, "end_ms": 80000}],
                       "recap": [{"start_ms": 0, "end_ms": 20000}], "credits": [{"start_ms": 2600000, "end_ms": 2650000}, {"start_ms": 2690000, "end_ms": null}]});
        let s = parse_theintrodb(&v, &q(2700.0));
        let got: Vec<_> = s.iter().map(|x| (x.kind, x.start, x.end)).collect();
        assert_eq!(got, [
            (Kind::Intro, 30.0, 60.0),
            (Kind::Intro, 600.0, 650.0),
            (Kind::Recap, 0.0, 20.0),
            (Kind::Outro, 2600.0, 2650.0),
            (Kind::Outro, 2690.0, 2700.0),
        ]);
    }

    #[test]
    fn theintrodb_cache_is_per_cut_and_restamps_open_ends() {
        let mut a = q(2700.0);
        a.ids.tmdb = Some("1396".into());
        let mut b = a.clone();
        b.duration = 2790.0;
        let key = |q: &Query| plan(q).into_iter().find(|j| j.1 == "api.theintrodb.org").unwrap().0;
        assert_ne!(key(&a), key(&b), "two cuts of one episode never share an answer");
        assert_eq!(key(&a), key(&{ let mut c = a.clone(); c.duration = 2700.4; c }), "rounding of the same cut still hits");
        // An open credits end cached on 2700.0 follows the file of 2700.4.
        let open = parse_theintrodb(&json!({"credits": [{"start_ms": 2600000, "end_ms": null}]}), &a).remove(0);
        let r = restamp(open, &{ let mut c = a.clone(); c.duration = 2700.4; c });
        assert_eq!((r.end, r.duration), (2700.4, 2700.4));
        // A stated end is never moved.
        let fixed = parse_theintrodb(&json!({"credits": [{"start_ms": 2600000, "end_ms": 2650000}]}), &a).remove(0);
        assert_eq!(restamp(fixed, &b).end, 2650.0);
    }

    #[test]
    fn aniskip_needs_the_same_cut() {
        let v = json!({"found": true, "results": [
            {"interval": {"startTime": 30.5, "endTime": 120.5}, "skipType": "op", "episodeLength": 1420.0},
            {"interval": {"startTime": 1300.0, "endTime": 1390.0}, "skipType": "ed", "episodeLength": 1430.0},
            {"interval": {"startTime": 0.0, "endTime": 60.0}, "skipType": "recap", "episodeLength": 1500.0},
            {"interval": {"startTime": 0.0, "endTime": 60.0}, "skipType": "mixed-op", "episodeLength": 1420.0}]});
        let mut qa = q(1421.0);
        qa.anime = true;
        let s = parse_aniskip(&v, &qa);
        assert_eq!(s.len(), 2, "recap timed on a 79 s longer cut is dropped");
        assert_eq!((s[0].kind, s[0].confidence), (Kind::Intro, Confidence::High));
        assert_eq!((s[1].kind, s[1].confidence), (Kind::Outro, Confidence::Medium));
        assert!(parse_aniskip(&json!({"found": false, "results": []}), &qa).is_empty());
    }

    #[test]
    fn anime_caps_general_databases() {
        let mut qa = q(2900.0);
        qa.anime = true;
        let v = json!({"segments": {"intro": {"start_ms": 60000, "end_ms": 150000, "match": "exact", "confidence": 0.9}}});
        assert_eq!(parse_skipdb(&v, &qa)[0].confidence, Confidence::Low);
    }

    #[test]
    fn plan_sends_only_ids_numbers_and_duration() {
        let mut qq = q(1421.4);
        qq.ids.tmdb = Some("1396".into());
        let p = plan(&qq);
        let urls: Vec<&str> = p.iter().map(|x| x.2.as_str()).collect();
        assert_eq!(urls, [
            "https://api.skipdb.tv/api/segments?imdb_id=tt0903747&season=1&episode=2&duration=1421",
            "https://api.introdb.app/segments?imdb_id=tt0903747&season=1&episode=2",
            "https://api.theintrodb.org/v4/media?tmdb_id=1396&season=1&episode=2&duration_ms=1421000",
        ]);
        // No ids: nothing at all goes out.
        assert!(plan(&Query { duration: 1400.0, ..Query::default() }).is_empty());
        // Movie.
        let m = Query { season: None, episode: None, ..q(6000.0) };
        assert!(plan(&m)[1].2.ends_with("&is_movie=true"));
        // Anime with a MAL id adds AniSkip.
        let a = Query { anime: true, ids: Ids { mal: Some("21".into()), ..Ids::default() }, ..q(1420.0) };
        assert_eq!(plan(&a).last().unwrap().2, "https://api.aniskip.com/v2/skip-times/21/2?types=op&types=ed&types=recap&episodeLength=1420");
    }

    /// Live network check (run by hand: `cargo test live_lookup -- --ignored --nocapture`).
    #[test]
    #[ignore = "network"]
    fn live_lookup() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut found = Query { ids: Ids { imdb: Some("tt0903747".into()), tmdb: Some("1396".into()), ..Ids::default() }, ..q(2900.0) };
        found.season = Some(1);
        found.episode = Some(2);
        let (a, states) = rt.block_on(fetch(&found));
        println!("states: {states:?}");
        for s in &a { println!("found: {:?} {:.1}-{:.1} {:?} {:?} checked={}", s.source, s.start, s.end, s.kind, s.confidence, s.duration_checked); }
        assert!(!a.is_empty(), "known episode has data");
        let missing = Query { ids: Ids { imdb: Some("tt0000001".into()), ..Ids::default() }, season: Some(9), episode: Some(99), ..q(1500.0) };
        let (b, _) = rt.block_on(fetch(&missing));
        println!("missing: {b:?}");
        assert!(b.is_empty());
        // Second ask is served from the cache: no request leaves.
        let t = Instant::now();
        assert_eq!(rt.block_on(fetch(&found)).0.len(), a.len());
        assert!(t.elapsed() < Duration::from_millis(50));
        // Title → IMDb id through the chain (run with TURKOSTREAM_DATA set:
        // the answer is kept on disk).
        if std::env::var_os("TURKOSTREAM_DATA").is_some() {
            for (title, year, series) in [("Game of Thrones", Some(2011), true), ("Breaking Bad", None, true), ("The Office", None, true), ("Inception", Some(2010), false), ("Taht Oyunları", Some(2011), true)] {
                let t = Instant::now();
                let r = rt.block_on(resolve_title(title, year, series));
                println!("resolve {title:?} {year:?}: {r:?} in {} ms", t.elapsed().as_millis());
            }
            let t = Instant::now();
            let r = rt.block_on(resolve_title("Game of Thrones", Some(2011), true));
            println!("again: {r:?} in {} µs", t.elapsed().as_micros());
            assert_eq!(r.0.as_deref(), Some("tt0944947"));
        }
    }

    #[test]
    fn imdb_from_title_is_strict() {
        assert_eq!(fold_title("Taht Oyunları"), "taht oyunlari");
        assert_eq!(fold_title("  Law & Order: SVU "), "law and order svu");
        let v = serde_json::json!({"d": [
            {"id": "tt0944947", "l": "Game of Thrones", "qid": "tvSeries", "y": 2011},
            {"id": "tt31205904", "l": "Aegon's Conquest", "qid": "movie", "y": 2029},
            {"id": "tt6857128", "l": "Unaired Game of Thrones Prequel Pilot", "qid": "tvMovie"}
        ]});
        assert_eq!(pick_imdb(&v, "Game of Thrones", Some(2011), true).as_deref(), Some("tt0944947"));
        assert_eq!(pick_imdb(&v, "game of thrones", None, true).as_deref(), Some("tt0944947"), "unique exact title");
        assert_eq!(pick_imdb(&v, "Game of Thrones", Some(2011), false), None, "a series is not a film");
        assert_eq!(pick_imdb(&v, "Game of Thrones", Some(2019), true), None, "year far off");
        // A translated title: only IMDb's first answer, right kind, exact year.
        assert_eq!(pick_imdb(&v, "Taht Oyunları", Some(2011), true).as_deref(), Some("tt0944947"));
        assert_eq!(pick_imdb(&v, "Taht Oyunları", Some(2012), true), None);
        assert_eq!(pick_imdb(&v, "Taht Oyunları", None, true), None);
        // Remakes with the same title: the year decides, or nothing.
        let r = serde_json::json!({"d": [
            {"id": "tt0077651", "l": "Halloween", "qid": "movie", "y": 1978},
            {"id": "tt1502407", "l": "Halloween", "qid": "movie", "y": 2018},
            {"id": "tt0373883", "l": "Halloween", "qid": "movie", "y": 2007}
        ]});
        assert_eq!(pick_imdb(&r, "Halloween", Some(2018), false).as_deref(), Some("tt1502407"));
        assert_eq!(pick_imdb(&r, "Halloween", None, false), None, "ambiguous without a year");
        assert_eq!(pick_imdb(&serde_json::json!({"d": []}), "x", Some(2000), true), None);
    }

    #[test]
    fn pace_limit_drops_a_flood() {
        let host = "test.invalid";
        let granted = (0..20).filter(|_| slot(host).is_some()).count();
        // 0 s, 0.5 s … 3.0 s ahead: 7 slots, the rest dropped.
        assert_eq!(granted, 7);
    }
    #[test]
    fn title_resolvers_need_one_clear_match() {
        // Live shapes (2026-12): SkipDB `local[]`, TVmaze `show.externals`.
        let sdb = json!({"query":"Game of Thrones","provider":"tmdb","results":[{"tmdbId":1399,"imdbId":null,"mediaType":"series","name":"Game of Thrones","year":2011}],
            "local":[{"imdb_id":"tt0944947","name":"Game of Thrones","year":2011,"mediaType":"series"}]});
        let t = skipdb_titles(&sdb, true);
        assert_eq!(pick_named(&t, "Game of Thrones", Some(2011)), Pick::One("tt0944947".into()));
        assert_eq!(pick_named(&t, "Game of Thrones", None), Pick::One("tt0944947".into()));
        assert!(skipdb_titles(&sdb, false).is_empty(), "a film search never takes a series");
        assert_eq!(pick_named(&t, "Game of Thrones", Some(2019)), Pick::None, "wrong year");
        // Same-name series: the year decides, or nothing does.
        let tvm = json!([
            {"show":{"name":"The Office","premiered":"2005-03-24","externals":{"imdb":"tt0386676"}}},
            {"show":{"name":"The Office","premiered":"2001-07-09","externals":{"imdb":"tt0290978"}}},
            {"show":{"name":"The Office Mixtape","premiered":"2023-01-01","externals":{"imdb":"tt9999999"}}},
            {"show":{"name":"No Imdb","premiered":"2020-01-01","externals":{"imdb":null}}}
        ]);
        let t = tvmaze_titles(&tvm);
        assert_eq!(t.len(), 3);
        assert_eq!(pick_named(&t, "The Office", None), Pick::Ambiguous(2));
        assert_eq!(pick_named(&t, "The Office", Some(2005)), Pick::One("tt0386676".into()));
        assert_eq!(pick_named(&t, "the office", Some(2001)), Pick::One("tt0290978".into()));
        assert_eq!(pick_named(&t, "Office", Some(2005)), Pick::None, "no partial names");
    }

    #[test]
    fn anilist_is_kept_but_never_queried() {
        let ids = Ids { anilist: Some(" 21 ".into()), mal: Some("21".into()), ..Ids::default() }.sanitized();
        assert_eq!(ids.anilist.as_deref(), Some("21"));
        let q = Query { ids: Ids { anilist: Some("21".into()), ..Ids::default() }, season: Some(1), episode: Some(1), duration: 1400.0, anime: true, ..Query::default() };
        assert!(plan(&q).is_empty(), "AniList alone asks nobody");
        assert!(ids.describe().contains("AniList 21"));
    }

    #[test]
    fn noisy_and_bilingual_titles_give_clean_lookups() {
        let (v, y) = title_variants("Breaking Bad (2008) 2. Sezon 1080p WEB-DL Türkçe Dublaj izle", None);
        assert_eq!(y, Some(2008));
        assert_eq!(v, vec!["breaking bad".to_owned()]);
        let (v, _) = title_variants("Game of Thrones: Taht Oyunları [Dual]", None);
        assert_eq!(v, vec!["game of thrones taht oyunlari".to_owned(), "game of thrones".to_owned(), "taht oyunlari".to_owned()]);
        // A number that is part of the name stays.
        let (v, _) = title_variants("Blade Runner 2049 izle", Some(2017));
        assert_eq!(v, vec!["blade runner 2049".to_owned()]);
        let (v, _) = title_variants("Dune 2021 altyazılı izle", Some(2021));
        assert_eq!(v, vec!["dune".to_owned()]);
    }

    #[test]
    fn cinemeta_and_jikan_answers_parse() {
        let c = json!({"metas": [
            {"imdb_id": "tt0944947", "name": "Game of Thrones", "releaseInfo": "2011–2019"},
            {"id": "tt1520211", "name": "The Walking Dead", "year": 2010},
            {"id": "kitsu:1", "name": "No imdb"}
        ]});
        assert_eq!(cinemeta_titles(&c), vec![
            ("Game of Thrones".to_owned(), Some(2011), "tt0944947".to_owned()),
            ("The Walking Dead".to_owned(), Some(2010), "tt1520211".to_owned()),
        ]);
        let j = json!({"data": [{
            "mal_id": 16498, "title": "Shingeki no Kyojin", "title_english": "Attack on Titan",
            "title_synonyms": ["AoT"], "year": null, "aired": {"prop": {"from": {"year": 2013}}}
        }]});
        let t = jikan_titles(&j);
        assert!(t.contains(&("Attack on Titan".to_owned(), Some(2013), "16498".to_owned())));
        assert!(t.contains(&("AoT".to_owned(), Some(2013), "16498".to_owned())));
        assert_eq!(t.len(), 3);
    }
}
