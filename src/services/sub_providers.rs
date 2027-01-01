//! Optional subtitle sources next to OpenSubtitles v3: SubSource, SubDL and
//! Wyzie. All are free and need the user's own API key. Without one nothing
//! here makes a request, waits or fails.
//!
//! The request formats follow the providers' public API and Bazarr's clients
//! (no code taken). Results join the OpenSubtitles pool in
//! `opensubtitles::search`; `opensubtitles::download_result` fetches them.

use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{StatusCode, Url};
use serde_json::Value;
use turkostream_sources::Secret;

use crate::services::opensubtitles::{clean_imdb, https_on, lang_matches_filter, norm_lang3, Fit, SubResult};

const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 4 * 1024 * 1024;
/// After "too many requests", and after a key that was not accepted.
const BUSY_PAUSE: Duration = Duration::from_secs(60);
const REFUSED_PAUSE: Duration = Duration::from_mins(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    SubSource,
    SubDl,
    Wyzie,
}

impl Provider {
    pub const ALL: [Self; 3] = [Self::SubSource, Self::SubDl, Self::Wyzie];

    /// The name in `SubResult::provider`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::SubSource => "SubSource",
            Self::SubDl => "SubDL",
            Self::Wyzie => "Wyzie",
        }
    }

    const fn hosts(self) -> &'static [&'static str] {
        match self {
            Self::SubSource => &["subsource.net"],
            Self::SubDl => &["subdl.com"],
            // `.ru` is the former address. It only redirects to `.io`.
            Self::Wyzie => &["sub.wyzie.io", "sub.wyzie.ru"],
        }
    }

    fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }
}

#[derive(Default)]
struct Slot {
    key: Secret,
    /// Counts the keys given, so an answer kept for an old key is not used.
    epoch: u32,
    paused: Option<Instant>,
}

impl Slot {
    fn ready(&self, now: Instant) -> bool {
        !self.key.is_empty() && self.paused.is_none_or(|until| now >= until)
    }
}

static SLOTS: LazyLock<Mutex<[Slot; 3]>> = LazyLock::new(Mutex::default);

fn slots() -> MutexGuard<'static, [Slot; 3]> {
    SLOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key to use from now on, in memory only. Empty: the provider is off.
pub fn set_key(p: Provider, key: &Secret) {
    let slot = &mut slots()[p as usize];
    *slot = Slot { key: Secret::new(key.expose().trim()), epoch: slot.epoch.wrapping_add(1), paused: None };
}

/// Changes whenever the providers a search asks change. Holds no key.
pub(crate) fn state_tag() -> String {
    let now = Instant::now();
    slots().iter().map(|s| if s.ready(now) { format!("{},", s.epoch) } else { "-,".to_owned() }).collect()
}

/// The hosts files of this provider may come from; `None` for any other name.
pub(crate) fn hosts(provider: &str) -> Option<&'static [&'static str]> {
    Provider::of(provider).map(Provider::hosts)
}

/// The key as a request header, only for an HTTPS address of its own provider.
/// Wyzie has none: it takes the key in the search address, downloads need none.
pub(crate) fn auth_header(provider: &str, url: &Url) -> Option<(HeaderName, HeaderValue)> {
    let p = Provider::of(provider)?;
    key_header(p, &slots()[p as usize].key, url)
}

fn key_header(p: Provider, key: &Secret, url: &Url) -> Option<(HeaderName, HeaderValue)> {
    if p == Provider::Wyzie || key.is_empty() || !https_on(url, p.hosts()) {
        return None;
    }
    let mut value = HeaderValue::from_str(key.expose()).ok()?;
    value.set_sensitive(true);
    Some((HeaderName::from_static("x-api-key"), value))
}

/// Leaves a provider alone for a while after a refusal.
pub(crate) fn note_status(provider: &str, status: StatusCode) {
    let pause = match status {
        StatusCode::TOO_MANY_REQUESTS => BUSY_PAUSE,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => REFUSED_PAUSE,
        _ => return,
    };
    if let Some(p) = Provider::of(provider) {
        slots()[p as usize].paused = Some(Instant::now() + pause);
    }
}

/// Two-letter code, SubDL code, SubSource name.
const LANGUAGES: &[(&str, &str, &str)] = &[
    ("tr", "TR", "turkish"),
    ("en", "EN", "english"),
    ("de", "DE", "german"),
    ("fr", "FR", "french"),
    ("es", "ES", "spanish"),
    ("it", "IT", "italian"),
    ("pt", "PT", "portuguese"),
    ("ru", "RU", "russian"),
    ("ar", "AR", "arabic"),
    ("ja", "JA", "japanese"),
    ("ko", "KO", "korean"),
];

/// Any language: Turkish and English, the source of a translation.
fn languages(filter: &str) -> Vec<&'static (&'static str, &'static str, &'static str)> {
    let any = filter.trim().is_empty();
    LANGUAGES.iter().filter(|(code, ..)| if any { matches!(*code, "tr" | "en") } else { lang_matches_filter(code, filter) }).collect()
}

/// What the providers with a key have for this title, and whether each of them
/// answered. Done at once, without a request, when there is no key.
pub(crate) async fn search(fit: &Fit, lang: &str) -> (Vec<SubResult>, bool) {
    let now = Instant::now();
    let [source, dl, wyzie_key] = Provider::ALL.map(|p| {
        let slot = &slots()[p as usize];
        slot.ready(now).then(|| slot.key.clone())
    });
    let langs = languages(lang);
    let Some(imdb) = clean_imdb(&fit.imdb_id).filter(|_| !langs.is_empty() && (source.is_some() || dl.is_some() || wyzie_key.is_some())) else {
        return (Vec::new(), true);
    };
    let answers: [_; 3] = tokio::join!(
        async {
            match &source {
                Some(key) => subsource(key, &imdb, fit, &langs).await,
                None => Ok(Vec::new()),
            }
        },
        async {
            match &dl {
                Some(key) => subdl(key, &imdb, fit, &langs).await,
                None => Ok(Vec::new()),
            }
        },
        async {
            match &wyzie_key {
                Some(key) => wyzie(key, &imdb, fit, &langs).await,
                None => Ok(Vec::new()),
            }
        }
    )
    .into();
    let (mut out, mut complete) = (Vec::new(), true);
    for (p, r) in Provider::ALL.into_iter().zip(answers) {
        match r {
            Ok(v) => out.extend(v),
            Err(e) => {
                complete = false;
                tracing::info!(provider = p.name(), "optional subtitles: {e}");
            }
        }
    }
    (out, complete)
}

/// One JSON answer. No redirect is followed: the key must not travel on.
async fn get(p: Provider, url: Url, key: &Secret) -> Result<Value, String> {
    if key.is_empty() || !https_on(&url, p.hosts()) {
        return Err("anahtar kullanılamıyor".into());
    }
    let header = key_header(p, key, &url);
    if header.is_none() && p != Provider::Wyzie {
        return Err("anahtar kullanılamıyor".into());
    }
    let mut request = crate::util::http::no_redirect()
        .get(url)
        .timeout(TIMEOUT)
        .header(reqwest::header::USER_AGENT, "TurkoStream/1.0");
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let mut r = request
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    note_status(p.name(), r.status());
    // SubDL and Wyzie report an unknown title as an error status of their own.
    if !r.status().is_success() && r.status() != StatusCode::NOT_FOUND {
        return Err(format!("HTTP {}", r.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
        if body.len() + chunk.len() > MAX_ANSWER {
            return Err("yanıt çok büyük".into());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| "yanıt okunamadı".into())
}

/// The list under `key`. An unknown title is an empty list; any other
/// reported error stays one. Its text is not passed on: it can quote the
/// request.
fn list<'a>(body: &'a Value, key: &str) -> Result<&'a [Value], String> {
    let failed = ["success", "status"].iter().any(|k| body.get(k) == Some(&Value::Bool(false)));
    if failed {
        let text = ["error", "message"].iter().find_map(|k| body.get(k)?.as_str()).unwrap_or_default().to_lowercase();
        let unknown = ["can't find", "not found", "no subtitles"].iter().any(|t| text.contains(t));
        return if unknown { Ok(&[]) } else { Err("sağlayıcı isteği kabul etmedi".into()) };
    }
    body.get(key).and_then(Value::as_array).map(Vec::as_slice).ok_or_else(|| "yanıt geçersiz".into())
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default().trim()
}

/// A number, also as text. Zero is how SubDL says "unknown".
fn number(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(|n| n.as_u64().or_else(|| n.as_str()?.trim().parse().ok())).unwrap_or(0)
}

fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64() != Some(0),
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true"),
        _ => false,
    }
}

fn names(v: &Value, key: &str) -> Vec<String> {
    match v.get(key) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).take(30).collect(),
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_owned()],
        _ => Vec::new(),
    }
}

/// `name` stays empty: the ranking fills it with the release that fits best.
fn result(p: Provider, lang: &str, link: String, mut releases: Vec<String>) -> SubResult {
    let mut seen = std::collections::HashSet::new();
    releases.retain(|r| seen.insert(r.to_lowercase()));
    if releases.is_empty() {
        releases.push(format!("{} altyazısı", p.name()));
    }
    SubResult {
        lang: norm_lang3(lang),
        download_link: link,
        matched_by: "imdb".into(),
        releases,
        provider: p.name().into(),
        ..Default::default()
    }
}

// --- SubSource ---------------------------------------------------------------

const SUBSOURCE: &str = "https://api.subsource.net/api/v1/";

type Lang = (&'static str, &'static str, &'static str);

async fn subsource(key: &Secret, imdb: &str, fit: &Fit, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    let season = fit.season.to_string();
    let mut query = vec![("searchType", "imdb"), ("imdb", imdb)];
    if fit.episode > 0 {
        query.push(("season", season.as_str()));
    }
    let url = Url::parse_with_params(&format!("{SUBSOURCE}movies/search"), &query).map_err(|e| e.to_string())?;
    let found = get(Provider::SubSource, url, key).await?;
    let Some(id) = list(&found, "data")?.iter().map(|m| number(m, "movieId")).find(|id| *id > 0) else { return Ok(Vec::new()) };

    let (id, episode) = (id.to_string(), fit.episode.to_string());
    let wanted = langs.iter().map(|l| l.2).collect::<Vec<_>>().join(",");
    let mut query = vec![("movieId", id.as_str()), ("language", wanted.as_str()), ("limit", "100"), ("page", "1")];
    if fit.episode > 0 {
        query.extend([("seasonNumber", season.as_str()), ("episodeNumber", episode.as_str())]);
    }
    let url = Url::parse_with_params(&format!("{SUBSOURCE}subtitles"), &query).map_err(|e| e.to_string())?;
    parse_subsource(&get(Provider::SubSource, url, key).await?, langs)
}

fn parse_subsource(body: &Value, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    Ok(list(body, "data")?
        .iter()
        // Foreign parts only: not the whole dialogue.
        .filter(|i| !flag(i, "foreignParts"))
        .filter_map(|i| {
            let id = number(i, "subtitleId");
            let lang = text(i, "language").to_lowercase();
            let (code, ..) = langs.iter().find(|l| l.2 == lang).filter(|_| id > 0)?;
            let mut r = result(Provider::SubSource, code, format!("{SUBSOURCE}subtitles/{id}/download"), names(i, "releaseInfo"));
            r.hearing_impaired = flag(i, "hearingImpaired");
            Some(r)
        })
        .collect())
}

// --- SubDL -------------------------------------------------------------------

async fn subdl(key: &Secret, imdb: &str, fit: &Fit, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    let (season, episode) = (fit.season.to_string(), fit.episode.to_string());
    let wanted = langs.iter().map(|l| l.1).collect::<Vec<_>>().join(",");
    // The search takes the key in the address. It is never logged: errors
    // lose their address in `get`.
    let mut query = vec![
        ("api_key", key.expose()),
        ("imdb_id", imdb),
        ("type", if fit.episode > 0 { "tv" } else { "movie" }),
        ("languages", wanted.as_str()),
        ("releases", "1"),
        ("unpack", "1"),
        ("subs_per_page", "30"),
    ];
    if fit.episode > 0 {
        query.extend([("season_number", season.as_str()), ("episode_number", episode.as_str())]);
    }
    let url = Url::parse_with_params("https://api.subdl.com/api/v1/subtitles", &query).map_err(|e| e.to_string())?;
    parse_subdl(&get(Provider::SubDl, url, key).await?, fit, langs)
}

fn parse_subdl(body: &Value, fit: &Fit, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    Ok(list(body, "subtitles")?.iter().filter_map(|i| subdl_item(i, fit, langs)).collect())
}

fn subdl_item(i: &Value, fit: &Fit, langs: &[&Lang]) -> Option<SubResult> {
    // A machine translation is made here too, from a better source.
    if flag(i, "ai_translated") {
        return None;
    }
    let lang = text(i, "language").to_uppercase();
    let (code, ..) = langs.iter().find(|l| l.1 == lang)?;
    let mut link = text(i, "url");
    let (mut season, mut episode) = (String::new(), String::new());
    if fit.episode > 0 {
        let (want_s, want_e) = (u64::from(fit.season), u64::from(fit.episode));
        let (s, e) = (number(i, "season"), number(i, "episode"));
        let (from, to) = (number(i, "episode_from"), number(i, "episode_end"));
        let pack = flag(i, "full_season") || e == 0 || (from > 0 && to > from);
        if (s > 0 && s != want_s) || (!pack && e != want_e) || (from > 0 && to > from && !(from..=to).contains(&want_e)) {
            return None;
        }
        if s > 0 {
            season = want_s.to_string();
        }
        // The one file of this episode, without the rest of the pack.
        let files = i.get("unpack_files").and_then(Value::as_array);
        let own = files.into_iter().flatten().find(|f| {
            number(f, "episode") == want_e && [0, want_s].contains(&number(f, "season")) && !text(f, "url").is_empty()
        });
        if let Some(f) = own {
            link = text(f, "url");
            episode = want_e.to_string();
        } else if !pack {
            episode = want_e.to_string();
        }
    }
    let mut releases = names(i, "release_name");
    releases.extend(names(i, "releases"));
    let mut r = result(Provider::SubDl, code, subdl_link(link)?, releases);
    r.hearing_impaired = flag(i, "hi");
    (r.season, r.episode) = (season, episode);
    Some(r)
}

/// The download address without the key SubDL puts into some of them: it goes
/// in a header, and the address is kept with the result.
fn subdl_link(url: &str) -> Option<String> {
    if url.is_empty() {
        return None;
    }
    let mut u = Url::parse("https://dl.subdl.com/").ok()?.join(url).ok()?;
    let rest: Vec<(String, String)> = u.query_pairs().filter(|(k, _)| !k.eq_ignore_ascii_case("api_key")).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    u.set_query(None);
    u.set_fragment(None);
    if !rest.is_empty() {
        u.query_pairs_mut().extend_pairs(rest);
    }
    https_on(&u, Provider::SubDl.hosts()).then(|| u.into())
}

// --- Wyzie -------------------------------------------------------------------

async fn wyzie(key: &Secret, imdb: &str, fit: &Fit, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    parse_wyzie(&get(Provider::Wyzie, wyzie_url(key, imdb, fit, langs)?, key).await?, langs)
}

/// The key has to be in the address. It is never logged: errors lose their
/// address in `get`.
fn wyzie_url(key: &Secret, imdb: &str, fit: &Fit, langs: &[&Lang]) -> Result<Url, String> {
    let (season, episode) = (fit.season.to_string(), fit.episode.to_string());
    let wanted = langs.iter().map(|l| l.0).collect::<Vec<_>>().join(",");
    let mut query = vec![("id", imdb), ("language", wanted.as_str()), ("machine", "exclude")];
    if fit.episode > 0 {
        query.extend([("season", season.as_str()), ("episode", episode.as_str())]);
    }
    query.push(("key", key.expose()));
    Url::parse_with_params("https://sub.wyzie.io/search", &query).map_err(|e| e.to_string())
}

/// A list of files. An unknown title is an object that says so; any other
/// object is a refusal, and its text is not passed on.
fn parse_wyzie(body: &Value, langs: &[&Lang]) -> Result<Vec<SubResult>, String> {
    let Some(items) = body.as_array() else {
        let said = text(body, "message").to_lowercase();
        return if said.contains("no subtitles") { Ok(Vec::new()) } else { Err("sağlayıcı isteği kabul etmedi".into()) };
    };
    Ok(items.iter().filter_map(|i| wyzie_item(i, langs)).collect())
}

fn wyzie_item(i: &Value, langs: &[&Lang]) -> Option<SubResult> {
    // As with SubDL, no machine translation. Image formats hold no text.
    if flag(i, "ai") || flag(i, "machine") || !matches!(text(i, "format").to_lowercase().as_str(), "" | "srt" | "ass" | "ssa" | "vtt") {
        return None;
    }
    // BCP 47: `pt-BR` is Portuguese.
    let lang = text(i, "language").split(['-', '_']).next().unwrap_or_default().to_lowercase();
    let (code, ..) = langs.iter().find(|l| l.0 == lang)?;
    let releases = ["release", "releases", "matchedRelease", "fileName"].iter().flat_map(|k| names(i, k)).collect();
    let mut r = result(Provider::Wyzie, code, wyzie_link(text(i, "url"))?, releases);
    r.hearing_impaired = flag(i, "isHearingImpaired");
    let downloads = number(i, "downloadCount");
    if downloads > 0 {
        r.downloads = downloads.to_string();
    }
    Some(r)
}

/// The download address, never with the key: it is kept with the result.
fn wyzie_link(url: &str) -> Option<String> {
    let mut u = Url::parse(url).ok()?;
    if u.query_pairs().any(|(k, _)| k.eq_ignore_ascii_case("key")) {
        let rest: Vec<(String, String)> = u.query_pairs().filter(|(k, _)| !k.eq_ignore_ascii_case("key")).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        u.set_query(None);
        if !rest.is_empty() {
            u.query_pairs_mut().extend_pairs(rest);
        }
    }
    u.set_fragment(None);
    https_on(&u, Provider::Wyzie.hosts()).then(|| u.into())
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use serde_json::json;

    use super::*;

    const KEY: &str = "test-key-123";

    fn movie() -> Fit {
        Fit { imdb_id: "tt1375666".into(), ..Default::default() }
    }

    fn episode() -> Fit {
        Fit { imdb_id: "tt0944947".into(), series: true, season: 1, episode: 5, ..Default::default() }
    }

    /// No test sets a key of the running process, so this is a fresh install.
    #[test]
    fn without_a_key_a_search_ends_at_once_and_asks_nobody() {
        for lang in ["tur", ""] {
            // One poll and no runtime: any request or wait would be pending.
            let fit = movie();
            let job = std::pin::pin!(search(&fit, lang));
            let Poll::Ready((found, complete)) = job.poll(&mut Context::from_waker(Waker::noop())) else { panic!("no waiting") };
            assert!(found.is_empty() && complete);
        }
        let url = Url::parse("https://api.subsource.net/api/v1/subtitles/1/download").unwrap();
        assert!(auth_header("SubSource", &url).is_none());
        assert_eq!(state_tag(), "-,-,-,");
    }

    #[test]
    fn a_key_goes_only_to_its_own_provider_over_https() {
        let key = Secret::new(KEY);
        let sent = |p, u: &str| key_header(p, &key, &Url::parse(u).unwrap());
        let (name, value) = sent(Provider::SubSource, "https://api.subsource.net/x").unwrap();
        assert_eq!((name.as_str(), value.to_str().unwrap(), value.is_sensitive()), ("x-api-key", KEY, true));
        assert!(!format!("{value:?}").contains(KEY));
        assert!(sent(Provider::SubDl, "https://dl.subdl.com/subtitle/1.zip").is_some());
        for (p, u) in [
            (Provider::SubSource, "http://api.subsource.net/x"),
            (Provider::SubSource, "https://dl.subdl.com/x"),
            (Provider::SubSource, "https://subsource.net.evil.example/x"),
            (Provider::SubSource, "https://evilsubsource.net/x"),
            (Provider::SubDl, "https://api.subsource.net/x"),
            (Provider::SubDl, "https://127.0.0.1/x"),
            // Its key belongs in the search address, and only there.
            (Provider::Wyzie, "https://sub.wyzie.io/c/1/id/2"),
            (Provider::Wyzie, "https://api.subsource.net/x"),
        ] {
            assert!(sent(p, u).is_none(), "{u}");
        }
        assert!(hosts("OpenSubtitles").is_none() && hosts("").is_none());
    }

    #[test]
    fn a_paused_or_empty_slot_is_not_asked() {
        let now = Instant::now();
        assert!(!Slot::default().ready(now));
        let mut s = Slot { key: Secret::new(KEY), ..Default::default() };
        assert!(s.ready(now));
        s.paused = Some(now + BUSY_PAUSE);
        assert!(!s.ready(now) && s.ready(now + BUSY_PAUSE));
    }

    #[test]
    fn subsource_answer_becomes_candidates() {
        let body = json!({ "success": true, "data": [
            { "subtitleId": 42, "language": "turkish", "releaseInfo": ["Movie.2010.1080p.BluRay.x264-GRP", "Movie.2010.720p.BluRay-ABC"], "hearingImpaired": true },
            { "subtitleId": 43, "language": "turkish", "releaseInfo": ["Movie.2010.Forced"], "foreignParts": true },
            { "subtitleId": 44, "language": "french", "releaseInfo": ["Movie.2010"] },
            { "language": "turkish", "releaseInfo": ["no id"] },
            { "subtitleId": "45", "language": "English", "releaseInfo": [] }
        ], "pagination": { "pages": 1 } });
        let v = parse_subsource(&body, &languages("")).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].lang.as_str(), v[0].provider.as_str(), v[0].hearing_impaired), ("tur", "SubSource", true));
        assert_eq!(v[0].download_link, "https://api.subsource.net/api/v1/subtitles/42/download");
        assert_eq!(v[0].releases.len(), 2);
        assert_eq!((v[1].lang.as_str(), v[1].releases.len()), ("eng", 1));
        assert!(parse_subsource(&json!({ "success": false, "message": "Invalid API key" }), &languages("tur")).is_err());
        assert!(parse_subsource(&json!({ "data": 1 }), &languages("tur")).is_err());
    }

    #[test]
    fn subdl_answer_becomes_candidates_without_the_key() {
        let body = json!({ "status": true, "subtitles": [
            { "release_name": "Show.S01E05.1080p.WEB-DL-GRP", "language": "TR", "url": format!("/subtitle/1-2.zip?api_key={KEY}"), "season": 1, "episode": 5, "hi": false,
              "releases": ["Show.S01E05.1080p.WEB-DL-GRP", "Show.S01E05.720p.WEB-ABC"] },
            { "release_name": "Show.S01", "language": "TR", "url": "/subtitle/3-4.zip", "season": 1, "episode": 0, "full_season": true,
              "unpack_files": [{ "name": "e4.srt", "url": "/subtitle/e4.srt", "season": 1, "episode": 4 }, { "name": "e5.srt", "url": "/subtitle/e5.srt?x=1", "season": 0, "episode": 5 }] },
            { "release_name": "Show.S01", "language": "TR", "url": "/subtitle/5-6.zip", "season": 1, "episode": 1, "episode_from": 1, "episode_end": 10 },
            { "release_name": "Show.S01E06", "language": "TR", "url": "/subtitle/7.zip", "season": 1, "episode": 6 },
            { "release_name": "Show.S02E05", "language": "TR", "url": "/subtitle/8.zip", "season": 2, "episode": 5 },
            { "release_name": "Show.S01E05", "language": "TR", "url": "/subtitle/9.zip", "season": 1, "episode": 5, "ai_translated": true },
            { "release_name": "Show.S01E05", "language": "TR", "url": "https://evil.example/10.zip", "season": 1, "episode": 5 },
            { "release_name": "Show.S01E05", "language": "AR", "url": "/subtitle/11.zip", "season": 1, "episode": 5 }
        ] });
        let v = parse_subdl(&body, &episode(), &languages("tur")).unwrap();
        let links: Vec<_> = v.iter().map(|r| (r.download_link.as_str(), r.season.as_str(), r.episode.as_str())).collect();
        assert_eq!(links, [
            ("https://dl.subdl.com/subtitle/1-2.zip", "1", "5"),
            ("https://dl.subdl.com/subtitle/e5.srt?x=1", "1", "5"),
            ("https://dl.subdl.com/subtitle/5-6.zip", "1", ""),
        ]);
        assert_eq!(v[0].releases.len(), 2);
        assert!(!format!("{v:?}").contains(KEY));
        // A title SubDL does not know is no failure; a refused key is one.
        assert!(parse_subdl(&json!({ "status": false, "error": "can't find movie or tv" }), &movie(), &languages("tur")).unwrap().is_empty());
        assert!(parse_subdl(&json!({ "status": false, "error": "invalid api_key" }), &movie(), &languages("tur")).is_err());
    }

    #[test]
    fn subdl_links_stay_on_subdl() {
        assert_eq!(subdl_link("/subtitle/a b.zip").as_deref(), Some("https://dl.subdl.com/subtitle/a%20b.zip"));
        for bad in ["", "//evil.example/x.zip", "http://dl.subdl.com/x.zip", "https://subdl.com.evil.example/x.zip", "file:///c:/x"] {
            assert!(subdl_link(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn wyzie_answer_becomes_candidates_without_the_key() {
        let link = |id: u32| format!("https://sub.wyzie.io/c/a1/id/{id}?format=srt&encoding=UTF-8&tok=t{id}&lang=tr");
        let body = json!([
            { "id": "1", "url": format!("{}&key={KEY}", link(1)), "format": "srt", "encoding": "CP1254", "language": "tr", "isHearingImpaired": true, "source": "opensubtitles",
              "release": "Show.S01E05.1080p.WEB-DL-GRP", "releases": ["Show.S01E05.1080p.WEB-DL-GRP", "Show.S01E05.720p.WEB-ABC"], "fileName": null, "downloadCount": 1200, "ai": false, "machine": false },
            { "id": "2", "url": link(2), "format": "ass", "language": "en-US", "release": null, "releases": [] },
            { "id": "3", "url": link(3), "format": "srt", "language": "tr", "ai": true },
            { "id": "4", "url": link(4), "format": "srt", "language": "tr", "machine": true },
            { "id": "5", "url": link(5), "format": "sub", "language": "tr" },
            { "id": "6", "url": link(6), "format": "srt", "language": "fr" },
            { "id": "7", "url": "https://evil.example/7.srt", "format": "srt", "language": "tr" },
            { "id": "8", "format": "srt", "language": "tr" }
        ]);
        let v = parse_wyzie(&body, &languages("")).unwrap();
        assert_eq!(v.iter().map(|r| r.download_link.clone()).collect::<Vec<_>>(), [link(1), link(2)]);
        assert_eq!((v[0].lang.as_str(), v[0].provider.as_str(), v[0].hearing_impaired, v[0].downloads.as_str()), ("tur", "Wyzie", true, "1200"));
        assert_eq!((v[0].releases.len(), v[0].encoding.as_str()), (2, ""));
        assert_eq!((v[1].lang.as_str(), v[1].releases.len(), v[1].downloads.as_str()), ("eng", 1, ""));
        assert!(!format!("{v:?}").contains(KEY));
        // An unknown title is no failure; a refused key is one.
        assert!(parse_wyzie(&json!({ "code": 404, "message": "No subtitles found" }), &languages("tur")).unwrap().is_empty());
        assert!(parse_wyzie(&json!({ "code": 403, "message": "Invalid API key" }), &languages("tur")).is_err());
        assert!(parse_wyzie(&json!(null), &languages("tur")).is_err());
    }

    #[test]
    fn wyzie_is_asked_for_one_episode_at_its_own_host() {
        let key = Secret::new(KEY);
        let asked = |fit: &Fit, lang: &str| {
            let u = wyzie_url(&key, &fit.imdb_id, fit, &languages(lang)).unwrap();
            assert!(https_on(&u, Provider::Wyzie.hosts()));
            let query = u.query_pairs().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
            (u.host_str().unwrap_or_default().to_owned(), query)
        };
        assert_eq!(asked(&episode(), "tur"), ("sub.wyzie.io".into(), format!("id=tt0944947&language=tr&machine=exclude&season=1&episode=5&key={KEY}")));
        assert_eq!(asked(&movie(), "").1, format!("id=tt1375666&language=tr,en&machine=exclude&key={KEY}"));
    }

    #[test]
    fn wyzie_links_stay_on_wyzie() {
        assert_eq!(hosts("Wyzie"), Some(["sub.wyzie.io", "sub.wyzie.ru"].as_slice()));
        assert_eq!(wyzie_link("https://sub.wyzie.ru/c/1/id/2#x").as_deref(), Some("https://sub.wyzie.ru/c/1/id/2"));
        for bad in [
            "", "/c/1/id/2", "http://sub.wyzie.io/c/1", "https://sub.wyzie.io.evil.example/c/1", "https://evilsub.wyzie.io/c/1", "https://wyzie.io/c/1",
            "https://user:pw@sub.wyzie.io/c/1", "https://sub.wyzie.io:8443/c/1", "https://dl.subdl.com/1.zip", "https://127.0.0.1/c/1", "file:///c:/x",
        ] {
            assert!(wyzie_link(bad).is_none(), "{bad}");
        }
    }
}
