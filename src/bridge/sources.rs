//! Audio language (dub) of a provider's separate sources.
//!
//! A CloudStream `ExtractorLink` has no language field: the engine forwards
//! `source`, `name`, `url`, `type`, `quality`, `referer` and `headers`, nothing
//! more, so a plugin that offers a dub next to the original under one name (the
//! "DiziYou 1 / 2" case) leaves nothing to read. The language is therefore taken
//! only from
//!
//! 1. what the user labelled by hand (kept per series), then
//! 2. what the provider's own `name` / `source` text says,
//!
//! and is **never** guessed from a url, an index or a quality. A source with
//! neither stays unlabelled. Separate audio tracks inside one stream are mpv's
//! track list and are handled elsewhere.

use serde_json::Value;

pub const DUB: &str = "Dublaj";
pub const ORIGINAL: &str = "Orijinal ses";
pub const SUBBED: &str = "Altyazılı";
/// What a click on "label" cycles through (then back to none).
pub const CYCLE: [&str; 3] = [DUB, ORIGINAL, SUBBED];

fn s(l: &Value, k: &str) -> String {
    l.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn fold_lower(text: &str) -> String {
    text.replace('İ', "i").to_lowercase()
}

fn strip_brand(field: &str, brand: &str) -> String {
    if brand.is_empty() {
        return field.to_owned();
    }
    let mut from = 0;
    while let Some(rel) = field[from..].find(brand) {
        let start = from + rel;
        let end = start + brand.len();
        let before_ok = field[..start].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let after_ok = field[end..].chars().next().is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return format!("{} {}", &field[..start], &field[end..]);
        }
        from = start + field[start..].chars().next().map_or(1, char::len_utf8);
    }
    field.to_owned()
}

pub(super) fn hint_text(l: &Value, provider: Option<&str>) -> String {
    let brand = provider.map(|p| fold_lower(p.split(" @").next().unwrap_or(p).trim())).unwrap_or_default();
    let name = strip_brand(&fold_lower(&s(l, "name")), &brand);
    let src = strip_brand(&fold_lower(&s(l, "source")), &brand);
    format!("{name} {src}")
}

/// What the provider itself says about the audio of a link, ignoring the
/// provider's own brand name when given.
pub fn provider_hint_for(l: &Value, provider: Option<&str>) -> Option<&'static str> {
    let text = hint_text(l, provider);
    let words: Vec<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
    if text.contains("dublaj") || words.contains(&"dub") || words.contains(&"dubbed") {
        Some(DUB)
    } else if words.contains(&"orijinal") || words.contains(&"orjinal") || words.contains(&"original") {
        Some(ORIGINAL)
    } else if text.contains("altyaz") || words.contains(&"sub") || words.contains(&"subbed") {
        Some(SUBBED)
    } else {
        None
    }
}

/// What the provider itself says about the audio of a link.
pub fn provider_hint(l: &Value) -> Option<&'static str> {
    provider_hint_for(l, None)
}

/// The provider's own words when they explicitly name Turkish audio ("Türkçe
/// Dublaj"), kept verbatim with their origin: [`provider_hint`] keeps only
/// "Dublaj", which says nothing about the language. A subtitle or original
/// label, or another language in the same text, is no such claim.
pub fn provider_turkish_for(l: &Value, provider: Option<&str>) -> Option<String> {
    let lang = crate::services::fusion::Lang::of("", &hint_text(l, provider));
    (matches!(provider_hint_for(l, provider), None | Some(DUB)) && lang.named_turkish())
        .then(|| format!("{} {}", s(l, "name"), s(l, "source")).trim().to_owned())
}

pub fn provider_turkish(l: &Value) -> Option<String> {
    provider_turkish_for(l, None)
}

/// The label Audio Fusion weighs: the user's, else the provider's explicit
/// Turkish words, else its hint. A dub hint the provider gave only in English
/// ("Multi-Dub", "Dub", "Dubbed") keeps the provider's words: the display
/// label "Dublaj" is a Turkish word, and Fusion would read it as a Turkish
/// claim (`Lang::dub_without_turkish` false) and never defer that source.
pub fn fusion_label_for(l: &Value, manual: Option<&str>, provider: Option<&str>) -> Option<String> {
    if let Some(m) = manual.filter(|m| !m.is_empty()) {
        return Some(m.to_owned());
    }
    if let Some(t) = provider_turkish_for(l, provider) {
        return Some(t);
    }
    let hint = provider_hint_for(l, provider)?;
    if hint == DUB && !hint_text(l, provider).contains("dublaj") {
        let words = format!("{} {}", s(l, "name"), s(l, "source"));
        return Some(words.trim().to_owned());
    }
    Some(hint.to_owned())
}

#[cfg(test)]
pub fn fusion_label(l: &Value, manual: Option<&str>) -> Option<String> {
    fusion_label_for(l, manual, None)
}

/// The text a source is listed under (its name, else its source).
pub fn title_of(l: &Value) -> String {
    let n = s(l, "name");
    if n.is_empty() { s(l, "source") } else { n }
}

/// For each link: the number among links of the same title (1-based) and how
/// many share it. Numbered by url order, not arrival order — plugins fetch their
/// servers concurrently, so arrival order can change between loads while a label
/// kept for "DiziYou 2" must keep pointing at the same stream.
pub fn twin_numbers(links: &[Value]) -> Vec<(usize, usize)> {
    links
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let t = title_of(l);
            let mut group: Vec<(String, usize)> = links.iter().enumerate().filter(|(_, o)| title_of(o) == t).map(|(j, o)| (link_id(o), j)).collect();
            group.sort();
            let n = group.iter().position(|(_, j)| *j == i).map_or(1, |p| p + 1);
            (n, group.len())
        })
        .collect()
}

/// Key a manual label is stored under: provider, series, title and twin number.
pub fn label_key(provider: &str, series: &str, title: &str, twin: usize) -> String {
    digest((provider, series, title, twin))
}

/// A link's audio label and whether the user set it: manual first, then the
/// provider's own words.
pub fn label_of_for(l: &Value, manual: Option<&str>, provider: Option<&str>) -> Option<(String, bool)> {
    if let Some(m) = manual.filter(|m| !m.is_empty()) {
        return Some((m.to_string(), true));
    }
    provider_hint_for(l, provider).map(|h| (h.to_string(), false))
}

#[cfg(test)]
pub fn label_of(l: &Value, manual: Option<&str>) -> Option<(String, bool)> {
    label_of_for(l, manual, None)
}

/// The next manual label in the cycle (`None` after the last = cleared).
pub fn next_manual(cur: Option<&str>) -> Option<&'static str> {
    match cur {
        None | Some("") => Some(CYCLE[0]),
        Some(c) => CYCLE.iter().position(|x| *x == c).and_then(|p| CYCLE.get(p + 1).copied()),
    }
}

/// A link of an online source (`catalog::remote`): its address is asked for
/// when it plays, and never by a probe.
pub fn is_lazy(l: &Value) -> bool {
    l.get("lazy").is_some_and(Value::is_string)
}

/// The debrid service does not hold the file; playing it would mean a download.
pub fn not_cached(l: &Value) -> bool {
    l.get("cache").and_then(Value::as_str) == Some("missing")
}

/// Keep these rows available in the expanded list. Automatic choices, including
/// failover, must not open a different episode or a protected rendition.
pub(super) fn automatic(l: &Value) -> bool {
    let clear = match &l["drm"] {
        Value::Null | Value::Bool(false) => true,
        Value::String(v) => v.trim().is_empty(),
        Value::Object(v) => v.is_empty(),
        Value::Array(v) => v.is_empty(),
        _ => false,
    };
    clear && !not_cached(l) && l["wrongEpisode"] != true && l["protected"] != true
}

/// How sure it is that the link plays at once: 0 it does (or it is an ordinary
/// link), 1 the addon does not say, 2 it does not.
fn cache_rank(l: &Value) -> u8 {
    match l.get("cache").and_then(Value::as_str) {
        Some("missing") => 2,
        Some("unknown") => 1,
        _ => 0,
    }
}

/// The words a link of an addon is judged by: the file name and the addon's own
/// lines, since the file of a season pack is often called just `S01E01.mkv`.
fn release_words(l: &Value) -> Vec<String> {
    let name = s(l, "name").to_lowercase();
    // "film.ts" is a container, "Film.2024.TS.x264.mkv" a recording.
    let name = name.strip_suffix(".ts").unwrap_or(&name);
    format!("{name} {}", s(l, "about").to_lowercase())
        .split(|c: char| !(c.is_alphanumeric() || c == '+')).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// Filmed in a cinema, a screener or a 3D picture: plays only when nothing
/// else is there.
fn unwanted(l: &Value) -> bool {
    is_lazy(l) && unwanted_words(&release_words(l))
}

fn unwanted_words(words: &[String]) -> bool {
    const WORDS: [&str; 22] = [
        "cam", "camrip", "hdcam", "hqcam", "ts", "hdts", "tsrip", "telesync", "tc", "hdtc", "telecine",
        "scr", "screener", "dvdscr", "bdscr", "webscr", "predvd", "3d", "hsbs", "htab", "sbs", "hou",
    ];
    words.iter().any(|w| WORDS.contains(&w.as_str()))
}

pub fn is_remux(l: &Value) -> bool {
    release_words(l).iter().any(|w| w == "remux" || w == "bdremux")
}

/// One extraction per candidate per ranking pass. Network evidence is supplied
/// by the caller. Building a list must never open a lazy address.
#[derive(Default)]
struct SourceFacts {
    score: i32,
    eligible: bool,
    dv5: bool,
    unwanted: bool,
    keys: Vec<String>,
}

fn technical(l: &Value, audio: Option<&str>, ranged: Option<bool>, failed: bool) -> SourceFacts {
    if !is_lazy(l) {
        return SourceFacts::default();
    }
    let words = release_words(l);
    let has = |w: &[&str]| words.iter().any(|x| w.contains(&x.as_str()));
    let pair = |a: &str, b: &str| words.windows(2).any(|w| w[0] == a && w[1] == b);
    let dv = has(&["dv", "dovi", "dvhe", "dvh1", "dv8", "dvp8", "dovi8"]) || pair("dolby", "vision");
    let dv5 = has(&["dv5", "dvp5", "dovi5", "dv05", "dovip5"])
        || dv && (has(&["p5", "profile5"]) || ["dv", "dvhe", "dvh1", "dovi", "profile"].iter().any(|a| pair(a, "05") || pair(a, "5")));
    let compatible =
        has(&["hdr", "hdr10", "hdr10+", "hdr10plus", "dv8", "dvp8", "dovi8"]) || dv && (has(&["p8", "profile8"]) || pair("dv", "8") || pair("dvhe", "08") || pair("profile", "8"));
    let vision = if dv5 {
        -35
    } else if compatible {
        8
    } else if dv {
        -6
    } else if has(&["sdr"]) {
        6
    } else {
        0
    };
    let codec = if has(&["hevc", "x265", "h265"]) || pair("h", "265") {
        6
    } else if has(&["av1"]) {
        5
    } else if has(&["avc", "x264", "h264"]) || pair("h", "264") {
        4
    } else {
        0
    };
    let release = if has(&["remux", "bdremux"]) {
        -6
    } else if has(&["webdl", "bluray", "bdrip", "brrip"]) || pair("web", "dl") || pair("blu", "ray") {
        12
    } else if has(&["webrip"]) || pair("web", "rip") {
        4
    } else {
        0
    };
    let upscale = has(&["upscale", "upscaled", "aiupscale"]) || pair("ai", "enhanced");
    let tr = has(&["tr", "tur", "türkçe", "turkish", "turkce"]) || audio == Some(DUB);
    let surround = pair("5", "1") || pair("7", "1") || has(&["ddp5", "dd5", "dd+5"]);
    let dd = words.iter().any(|w| w.starts_with("ddp") || w.starts_with("dd+") || w == "eac3");
    let atmos = has(&["atmos"]);
    let multi = has(&["dual", "multi"]);
    let sound = (6 * i32::from(tr) + 2 * i32::from(surround) + 2 * i32::from(dd) + 3 * i32::from(atmos) + 2 * i32::from(multi)).min(12);
    let cache = match l["cacheProof"].as_str() {
        _ if !is_cached(l) => 0,
        Some("torbox") => 30,
        Some("structured") => 26,
        _ => 20,
    };
    let seek = match ranged.or_else(|| l["seekable"].as_bool()) {
        Some(false) => -45,
        Some(true) if l["fullRange"] == true => 32,
        Some(true) => 26,
        None if l["hlsVod"] == true => 17,
        None if l["rangeHint"] == true => 8,
        None => 0,
    };
    let h = height(l);
    let size = l["size"].as_u64().filter(|&n| n > 0);
    let single = l["singleFile"].as_bool().unwrap_or_else(|| !has(&["pack", "complete", "season", "collection"]) && l["pack"] != true);
    let mut rate = 0;
    if let (Some(bytes), Some(seconds)) = (size.filter(|_| single), l["duration_s"].as_f64().filter(|s| (60.0..=86400.0).contains(s))) {
        let mbps = bytes as f64 * 8e-6 / seconds;
        let (min, max) = match h {
            2160.. => (15., 45.),
            1440.. => (9., 25.),
            _ => (5., 15.),
        };
        rate = if (min..=max).contains(&mbps) {
            14
        } else if mbps > max * 1.5 {
            -18
        } else {
            -5
        };
        if let Some(cap) = l["network_mbps"].as_f64().filter(|&n| n > 0.).or_else(measured_capacity) {
            rate += if cap < mbps {
                -40
            } else if cap < mbps * 1.3 {
                -12
            } else {
                6
            };
        }
    } else if single && size.is_some_and(|n| n > 40 << 30) {
        rate = -10;
    }
    let score = cache + seek + release + vision + codec + sound + rate - 25 * i32::from(upscale)
        + match h {
            2160.. => 16,
            1440.. => 12,
            1080.. => 8,
            _ => 0,
        };
    let mut keys = Vec::with_capacity(3);
    if let (Some(hash), Some(bytes)) = (l["videoHash"].as_str().filter(|h| !h.is_empty()), size.filter(|_| single)) {
        keys.push(format!("v:{}:{bytes}", hash.to_ascii_lowercase()));
    }
    if let Some(hash) = l["torrent"].as_str() {
        if let Some(file) = l["fileIdx"].as_u64() {
            keys.push(format!("t:{hash}:{file}"));
        } else if let Some(file) = l["filename"].as_str() {
            keys.push(format!("f:{hash}:{}", file.to_lowercase()));
        }
    }
    let name = l["filename"].as_str().or_else(|| l["release"].as_str()).or_else(|| l["name"].as_str()).unwrap_or_default().to_lowercase();
    let source = s(l, "source").to_lowercase();
    let name = name.strip_prefix(&source).filter(|rest| rest.starts_with(|c: char| !c.is_alphanumeric())).unwrap_or(&name);
    let norm = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    if norm.len() >= 8 && !matches!(norm.as_str(), "1080p mkv" | "2160p mkv" | "1440p mkv") {
        let mut variants: Vec<_> = words
            .iter()
            .filter(|w| {
                matches!(
                    w.as_str(),
                    "extended"
                        | "uncut"
                        | "directors"
                        | "theatrical"
                        | "imax"
                        | "unrated"
                        | "dub"
                        | "dubbed"
                        | "eng"
                        | "en"
                        | "fr"
                        | "de"
                        | "es"
                        | "ita"
                        | "rus"
                        | "jpn"
                        | "hindi"
                        | "aac"
                        | "dts"
                        | "truehd"
                )
            })
            .collect();
        variants.sort_unstable();
        variants.dedup();
        keys.push(digest((norm, h, codec, (dv, vision), (audio, tr, surround, dd, atmos, multi), variants, size, release, upscale)));
    }
    if keys.is_empty() {
        keys.push(link_id(l));
    }
    let unwanted = unwanted_words(&words);
    let eligible = !failed && !unwanted && automatic(l) && l["failed"] != true;
    SourceFacts { score, eligible, dv5, unwanted, keys }
}

static CAPACITY: std::sync::Mutex<Option<(std::time::Instant, f64)>> = std::sync::Mutex::new(None);

pub(super) fn note_capacity(bytes_per_second: f64) {
    if bytes_per_second.is_finite() && bytes_per_second > 0.0 {
        *CAPACITY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((std::time::Instant::now(), bytes_per_second * 8e-6));
    }
}

fn measured_capacity() -> Option<f64> {
    CAPACITY.lock().ok()?.as_ref().filter(|(at, _)| at.elapsed().as_secs() < 120).map(|(_, n)| *n)
}

/// The place of the link's addon in the user's list.
fn addon_rank(l: &Value) -> u64 {
    l.get("rank").and_then(Value::as_u64).unwrap_or(0)
}

/// What a link is recognized by while its list lives. A lazy link keeps its
/// name when its address becomes known.
pub fn link_id(l: &Value) -> String {
    match l.get("lazy").and_then(Value::as_str) {
        Some(key) => format!("lazy:{key}"),
        None => s(l, "url"),
    }
}

fn height(l: &Value) -> i64 {
    l.get("quality").and_then(Value::as_i64).unwrap_or(0)
}

/// Index of the link to start with: the best quality among those carrying the
/// preferred audio label, else the best quality overall. Quality only breaks
/// ties inside a language — it never overrides the language the user asked for.
#[cfg(test)]
pub fn choose(links: &[Value], labels: &[Option<(String, bool)>], pref: Option<&str>) -> usize {
    choose_with(links, labels, pref, &[])
}

/// Test the same capability classes used at opening.
#[cfg(test)]
pub fn choose_with(links: &[Value], labels: &[Option<(String, bool)>], pref: Option<&str>, ranged: &[Option<bool>]) -> usize {
    choose_pref(links, labels, pref, None, ranged, &[])
}

#[cfg(test)]
pub fn choose_pref(links: &[Value], labels: &[Option<(String, bool)>], pref: Option<&str>, pinned: Option<&crate::services::settings::SourcePref>, ranged: &[Option<bool>], bad: &[bool]) -> usize {
    ranked(links, labels, pref, pinned, None, ranged, bad).first().copied().unwrap_or(0)
}

pub(super) fn digest(value: impl serde::Serialize) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(&value).expect("serializable source identity");
    format!("{:x}", Sha256::digest(bytes))
}

/// Stable across refreshed signatures and episode numbers. Never persist a link.
pub(super) fn family(l: &Value, audio: Option<&str>) -> String {
    let source = host_of(l);
    let source = if source.is_empty() || source.contains("://") { failed_host_of(l) } else { source };
    let name = title_of(l).to_lowercase();
    let variant: Vec<_> = name.split(|c: char| !c.is_alphanumeric())
        .filter(|w| matches!(*w, "download" | "direct" | "10gbps" | "instant" | "pixeldrain" | "hls")).collect();
    digest((source, variant, s(l, "type"), audio, height(l)))
}

/// The place of the addon when the user wants their own order of the addons
/// to decide, not the quality.
fn lead_rank(l: &Value) -> u64 {
    if l["lead"] == true { addon_rank(l) } else { 0 }
}

pub(super) fn ranked(links: &[Value], labels: &[Option<(String, bool)>], pref: Option<&str>,
    pinned: Option<&crate::services::settings::SourcePref>, last: Option<&str>, ranged: &[Option<bool>], bad: &[bool]) -> Vec<usize> {
    let audio = |i: usize| labels.get(i).and_then(Option::as_ref).map(|v| v.0.as_str());
    let want = pref.filter(|p| !p.is_empty() && (0..links.len()).any(|i| audio(i) == Some(*p)));
    let mut indices: Vec<_> = (0..links.len()).filter(|&i| want.is_none() || audio(i) == want).collect();
    indices.sort_by_cached_key(|&i| {
        let l = &links[i];
        let pin = pinned.is_some_and(|p| !p.host.is_empty() && p.height == height(l)
            && (p.host == host_of(l) || p.host == family(l, audio(i))));
        let success = last.is_some_and(|v| v == family(l, audio(i)));
        let seek = seek_score(ranged, i);
        let failed = bad.get(i).copied().unwrap_or(false);
        let f = technical(l, audio(i), ranged.get(i).copied().flatten(), failed);
        let lazy = is_lazy(l);
        let quality = if lazy { i64::from(f.score) } else { height(l) };
        use std::cmp::Reverse;
        Reverse((!not_cached(l), if lazy { f.eligible } else { !failed }, if lazy { 1 } else { seek },
            pin, Reverse(lead_rank(l)), !lazy && seek != 2 && success, quality, success,
            Reverse(addon_rank(l)), Reverse(lazy.then(|| link_id(l)))))
    });
    indices
}

/// The host a link is served by, as the series preference keeps it.
pub fn host_of(l: &Value) -> String {
    s(l, "source").trim().to_lowercase()
}

/// The real network host penalized in [`FAILED_HOSTS`]: the URL's authority
/// host (without credentials), falling back to `l["source"]` only when the URL
/// carries no host.
pub fn failed_host_of(l: &Value) -> String {
    // One dead source says nothing about the addon or the service behind it.
    if is_lazy(l) {
        return link_id(l);
    }
    let url = s(l, "url");
    let url = url.trim();
    let url_host = if url.contains("://") {
        crate::services::stream_caps::host_of(url).trim().to_ascii_lowercase()
    } else {
        String::new()
    };
    if !url_host.is_empty() { url_host } else { host_of(l) }
}

/// The height a link reports (0 = unknown).
pub fn height_of(l: &Value) -> i64 {
    height(l)
}

/// How long a host that failed (refused, cut, 403) goes after the others.
const HOST_TTL: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// The same after an answer about one file (403 quota, 404, 410): the host
/// itself works, so other titles on it are not held back for long.
const REFUSED_TTL: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// Host and the moment it is asked first again.
static FAILED_HOSTS: std::sync::Mutex<Vec<(String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());

fn failed_hosts() -> std::sync::MutexGuard<'static, Vec<(String, std::time::Instant)>> {
    FAILED_HOSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A host failed now (failover): ranked after the others of the same height
/// for `HOST_TTL`, in this session only. Not persisted, never a removal.
pub fn note_host_failed(host: &str) {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return;
    }
    hold_host(host, HOST_TTL);
}

/// [`note_host_failed`] by what the server said, when it said something.
pub fn note_host_fault(host: &str, fault: Option<crate::services::stream_caps::Fault>) {
    use crate::services::stream_caps::Fault;
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return;
    }
    hold_host(host, if matches!(fault, Some(Fault::Http(401 | 403 | 404 | 410))) { REFUSED_TTL } else { HOST_TTL });
}

fn hold_host(host: String, ttl: std::time::Duration) {
    let now = std::time::Instant::now();
    let mut v = failed_hosts();
    v.retain(|(h, until)| h != &host && *until > now);
    v.push((host, now + ttl));
}

/// The user picked this host by hand: it is not held back any more.
pub fn note_host_ok(host: &str) {
    let host = host.trim().to_ascii_lowercase();
    failed_hosts().retain(|(h, _)| h != &host);
}

pub fn host_failed_recently(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    !host.is_empty() && failed_hosts().iter().any(|(h, until)| h == &host && *until > std::time::Instant::now())
}

/// [`host_failed_recently`] per link.
pub fn bad_hosts(links: &[Value]) -> Vec<bool> {
    links.iter().map(|l| host_failed_recently(&failed_host_of(l))).collect()
}

/// One entry per distinct audio label: the link that represents it (best
/// quality), how many links carry it, and whether the current link is among them.
pub struct Group {
    pub label: String,
    pub best: usize,
    pub count: usize,
    pub current: bool,
}

#[cfg(test)]
pub fn groups(links: &[Value], labels: &[Option<(String, bool)>], current: usize) -> Vec<Group> {
    groups_with(links, labels, current, &[], &[])
}

pub fn groups_with(links: &[Value], labels: &[Option<(String, bool)>], current: usize, ranged: &[Option<bool>], failed: &[bool]) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    for want in CYCLE {
        let idx: Vec<usize> = (0..links.len()).filter(|i| labels.get(*i).and_then(Option::as_ref).is_some_and(|(l, _)| l == want)).collect();
        if idx.is_empty() {
            continue;
        }
        let best = ranked(links, labels, Some(want), None, None, ranged, failed)[0];
        out.push(Group { label: want.to_string(), best, count: idx.len(), current: idx.contains(&current) });
    }
    out
}

/// 2 = host serves byte ranges, 1 = not known yet, 0 = host only serves from
/// the start (seeking stays inside what is buffered).
fn seek_score(ranged: &[Option<bool>], i: usize) -> u8 {
    match ranged.get(i).copied().flatten() {
        Some(true) => 2,
        None => 1,
        Some(false) => 0,
    }
}

/// Safe, whitelisted technical keywords extracted from the URL path filename
/// (scheme/host/query/fragment stripped; never displayed raw).
fn url_filename_text(l: &Value) -> String {
    let raw = s(l, "url");
    let no_q = raw.split(['?', '#']).next().unwrap_or("");
    let path = match no_q.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, p)| p),
        None => no_q,
    };
    let tail = path.rsplit('/').next().unwrap_or("");
    if tail.len() < 4 {
        return String::new();
    }
    tail.replace("%20", " ")
        .replace("%2E", ".")
        .replace("%2e", ".")
        .replace("%5B", " ")
        .replace("%5D", " ")
        .replace("%5b", " ")
        .replace("%5d", " ")
        .to_lowercase()
}

/// What the provider's own name (and source/URL filename) says about a link —
/// resolution, source, HDR/SDR, codec, audio, size. Provider-reported, never
/// verified here: shown as the provider's words.
pub fn tags_of(l: &Value) -> Vec<String> {
    let name_src = format!(" {} {} ", s(l, "name").to_lowercase(), s(l, "source").to_lowercase());
    let url_tail = url_filename_text(l);
    let text = if url_tail.is_empty() {
        name_src.clone()
    } else {
        format!("{name_src} {url_tail} ")
    };
    let words: Vec<&str> = text.split(|c: char| !(c.is_alphanumeric() || c == '+')).filter(|w| !w.is_empty()).collect();
    let has = |w: &str| words.contains(&w);
    let mut out: Vec<String> = Vec::new();
    if has("2160p") || has("4k") || has("uhd") {
        out.push("4K".into());
    } else if let Some(r) = ["1440p", "1080p", "720p", "480p"].into_iter().find(|r| has(r)) {
        out.push(r.into());
    }
    if has("bluray") || text.contains("blu-ray") || text.contains("blu.ray") || text.contains("blu_ray") || has("bdrip") || has("brrip") || has("bdremux") {
        out.push("BluRay".into());
    } else if has("webdl") || text.contains("web-dl") || text.contains("web.dl") || text.contains("web_dl") {
        out.push("WEB-DL".into());
    } else if has("webrip") || text.contains("web-rip") || text.contains("web.rip") {
        out.push("WEBRip".into());
    } else if has("hdrip") || text.contains("hd-rip") || text.contains("hd.rip") {
        out.push("HDRip".into());
    }
    if has("remux") || has("bdremux") || (is_lazy(l) && is_remux(l)) {
        out.push("Remux".into());
    }
    if has("dv") || has("dovi") || text.contains("dolby vision") || text.contains("dolby.vision") {
        out.push("DV".into());
    }
    if has("hdr10+") {
        out.push("HDR10+".into());
    } else if has("hdr") || has("hdr10") {
        out.push("HDR".into());
    } else if has("sdr") {
        out.push("SDR".into());
    }
    if has("10bit") || has("10bits") || text.contains("10-bit") || text.contains("10 bit") || text.contains("10.bit") {
        out.push("10bit".into());
    }
    if has("hevc") || has("x265") || has("h265") || text.contains("h.265") {
        out.push("HEVC".into());
    } else if has("av1") {
        out.push("AV1".into());
    } else if has("x264") || has("h264") || has("avc") || text.contains("h.264") {
        out.push("AVC".into());
    }
    if has("atmos") {
        out.push("Atmos".into());
    }
    if has("truehd") {
        out.push("TrueHD".into());
    } else if text.contains("dts-hd") || text.contains("dts.hd") || has("dtshd") {
        out.push("DTS-HD".into());
    } else if has("dts") {
        out.push("DTS".into());
    } else if words.iter().any(|w| w.starts_with("ddp") || *w == "eac3" || *w == "dd+") {
        out.push("DD+".into());
    } else if has("ac3") || has("dd5") {
        out.push("DD5.1".into());
    } else if has("aac") {
        out.push("AAC".into());
    }
    if has("dual") {
        out.push("Dual".into());
    } else if has("multi") {
        out.push("Multi".into());
    }
    let given = l.get("size").and_then(Value::as_u64).and_then(size_text);
    // An addon gives the size of the file; a size in the name can be the pack's.
    if let Some(size) = if is_lazy(l) { given.or_else(|| size_of(&name_src)) } else { size_of(&name_src).or(given) } {
        out.push(size);
    }
    out
}

fn size_text(bytes: u64) -> Option<String> {
    let mb = bytes as f64 / f64::from(1 << 20);
    match mb {
        m if m >= 1024.0 => Some(format!("{:.1} GB", m / 1024.0)),
        m if m >= 1.0 => Some(format!("{m:.0} MB")),
        _ => None,
    }
}

/// `2.54 GB` / `700 MB` as the provider wrote it.
fn size_of(text: &str) -> Option<String> {
    let b = text.as_bytes();
    for unit in ["gb", "mb"] {
        let mut from = 0;
        while let Some(p) = text[from..].find(unit) {
            let at = from + p;
            from = at + unit.len();
            // A unit word, not part of another word.
            if b.get(at + unit.len()).is_some_and(u8::is_ascii_alphanumeric) {
                continue;
            }
            let num_end = text[..at].trim_end().len();
            let num_start = text[..num_end].rfind(|c: char| !(c.is_ascii_digit() || c == '.' || c == ',')).map_or(0, |i| i + 1);
            let n = text[num_start..num_end].replace(',', ".");
            if n.parse::<f64>().is_ok_and(|v| v > 0.0) {
                return Some(format!("{n} {}", unit.to_uppercase()));
            }
        }
    }
    None
}

/// Link-wrapper site names that say nothing about the stream ("Hub-Cloud",
/// "GDFlix", "HDHub4u"…), compared without case and without `-`/`_`/`.`.
const WRAPPERS: [&str; 22] = [
    "hubcloud", "gdflix", "filepress", "moviesdrive", "4khdhub", "hdhub4u",
    "uhdmovies", "vcloud", "gofile", "hubdrive", "driveseed", "driveleech",
    "gdtot", "hubcdn", "filebee", "moviesmod", "cinevood", "vegamovies",
    "hblinks", "extraflix", "hdmovie2", "hubstream",
];

fn wrapper(word: &str) -> bool {
    let w: String = word.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    WRAPPERS.contains(&w.as_str())
}

fn is_sep_token(word: &str) -> bool {
    word.chars().all(|c| " -–—|·•:.".contains(c))
}

/// `text` with bracket marks opened up, wrapper names and stray bullets taken
/// out and spaces collapsed: "Hub-Cloud[Download]" → "Download",
/// "HubCloud • FSLv2 • 27.8 GB" → "FSLv2 • 27.8 GB".
fn without_wrappers(text: &str) -> String {
    let open = text.replace(['[', ']', '(', ')'], " ");
    let mut words: Vec<&str> = Vec::new();
    for w in open.split_whitespace() {
        if wrapper(w) {
            continue;
        }
        if is_sep_token(w) {
            if !words.is_empty() && !words.last().is_some_and(|prev| is_sep_token(prev)) {
                words.push("·");
            }
            continue;
        }
        words.push(w);
    }
    while words.last().is_some_and(|w| is_sep_token(w)) {
        words.pop();
    }
    words.join(" ").trim_matches(|c: char| " -–—|·•:.".contains(c)).to_string()
}

/// Extract server/transport hints from bracketed `[Download]` / `[FSLv2]` /
/// `[PixelDrain]` segments or known server keywords inside `name`.
fn server_from_name(name: &str) -> String {
    let mut parts: Vec<String> = name
        .split('[')
        .skip(1)
        .filter_map(|p| p.split_once(']').map(|(t, _)| without_wrappers(t)))
        .filter(|t| {
            let low = format!(" {} ", t.to_lowercase());
            !t.is_empty()
                && size_of(&low).is_none()
                && !matches!(t.to_ascii_lowercase().as_str(), "4k" | "2160p" | "1440p" | "1080p" | "720p" | "480p")
        })
        .collect();
    if !parts.is_empty() {
        return parts.join(" ");
    }
    // Unbracketed known transport words ("HubCloud • FSLv2 • 27.8 GB").
    const SERVERS: [(&str, &str); 10] = [
        ("fslv2", "FSLv2"),
        ("fsl", "FSL"),
        ("pixeldrain", "PixelDrain"),
        ("10gbps", "10Gbps"),
        ("download", "Download"),
        ("direct", "Direct"),
        ("instant", "Instant"),
        ("cfworker", "CF Worker"),
        ("buzzheavier", "Buzzheavier"),
        ("fast", "Fast"),
    ];
    let cleaned = without_wrappers(name);
    for w in cleaned.split(|c: char| !c.is_alphanumeric()) {
        let low = w.to_ascii_lowercase();
        if let Some((_, nice)) = SERVERS.iter().find(|(k, _)| *k == low) {
            if !parts.iter().any(|p| p.eq_ignore_ascii_case(nice)) {
                parts.push((*nice).to_owned());
            }
        }
    }
    parts.join(" ")
}

/// `S01E01` / `S1E10`: an episode marker.
fn episode_marker(word: &str) -> bool {
    let w = word.to_ascii_lowercase();
    let Some(rest) = w.strip_prefix('s') else { return false };
    let Some((se, ep)) = rest.split_once('e') else { return false };
    (1..=2).contains(&se.len()) && (1..=3).contains(&ep.len()) && se.bytes().chain(ep.bytes()).all(|b| b.is_ascii_digit())
}

/// The bold line of a source row. A release name ("Hub-Cloud[Download] Show
/// S01E01 2160p BluRay REMUX HDR 10bit 12.4GB") is shown as what it says
/// about the stream ("4K · BluRay · Remux · HDR · 10bit · 12.4 GB"); any other
/// name without wrapper sites and the show's own title. Never empty. Display
/// only: `title_of` stays the key labels are stored under.
pub fn display_title(l: &Value, show_title: Option<&str>) -> String {
    let tags = tags_of(l);
    let res = |t: &String| t == "4K" || t.ends_with('p');
    if tags.len() >= 2 && tags.iter().any(|t| !res(t)) {
        return tags.join(" · ");
    }
    let mut name = without_wrappers(&title_of(l));
    if let Some(show) = show_title.map(str::trim).filter(|t| t.chars().count() >= 3) {
        let (low, needle) = (fold_lower(&name), fold_lower(show));
        if let Some(at) = low.find(&needle) {
            let end = at + needle.len();
            // Only where folding kept every byte offset.
            if low.len() == name.len() && name.is_char_boundary(at) && name.is_char_boundary(end) {
                name.replace_range(at..end, " ");
            }
        }
    }
    let name = name.split_whitespace().filter(|w| !episode_marker(w)).collect::<Vec<_>>().join(" ");
    let name = name.trim_matches(|c: char| " -–—|·•:.".contains(c));
    if !name.is_empty() {
        return name.to_string();
    }
    let src = without_wrappers(&s(l, "source"));
    if src.is_empty() { title_of(l) } else { src }
}

/// The row of a link of an addon or TorBox: its title without what stands on
/// its own (resolution, colour range, size), then the range and the size.
pub fn facts(l: &Value) -> (String, String, String) {
    let (mut rest, mut range, mut size) = (Vec::new(), Vec::new(), String::new());
    for t in tags_of(l) {
        match t.as_str() {
            "DV" | "HDR" | "HDR10+" => range.push(t),
            "SDR" => {}
            _ if t.ends_with(" GB") || t.ends_with(" MB") => size = t,
            _ if height(l) > 0 && (t == "4K" || t.strip_suffix('p').is_some_and(|n| n.parse::<u16>().is_ok())) => {}
            _ => rest.push(t),
        }
    }
    let title = if rest.is_empty() { s(l, "source") } else { rest.join(" · ") };
    (title, range.join(" · "), size)
}

/// Known to be in the TorBox cache: it starts at once.
pub fn is_cached(l: &Value) -> bool {
    is_lazy(l) && l["cache"] == "ready"
}

/// The second line of a source row: audio label, the server the source names
/// ("Download", "FSLv2", "PixelDrain", "10Gbps"; wrapper sites left out)
/// unless the title already says it, and a stream type other than video.
pub fn display_detail(l: &Value, label: Option<&str>) -> String {
    let mut out: Vec<String> = label.filter(|a| !a.is_empty()).map(str::to_owned).into_iter().collect();
    let (src, name) = (s(l, "source"), s(l, "name"));
    let from_src = if !src.is_empty() && src != name {
        without_wrappers(&src)
    } else {
        String::new()
    };
    let server = if !from_src.is_empty() {
        from_src
    } else {
        server_from_name(&name)
    };
    let title = fold_lower(&display_title(l, None));
    if !server.is_empty() && !title.contains(&fold_lower(&server)) {
        out.push(server);
    }
    let kind = s(l, "type");
    if !kind.is_empty() && kind != "VIDEO" {
        out.push(kind);
    }
    out.join(" · ")
}

/// Links that are the same file on different hosts ("HubCloud [Pixeldrain]
/// …" and "HubCloud 10Gbps …" with the same release text): the name with the
/// source part taken off, with the quality and audio label. `None` when the
/// name says nothing beyond the source — then nothing is merged.
pub fn mirror_key(l: &Value, label: Option<&str>) -> Option<String> {
    let name = s(l, "name");
    let src = s(l, "source");
    let rest = if !src.is_empty() && name.starts_with(&src) { &name[src.len()..] } else { name.as_str() };
    let rest: String = rest.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    // Too short to identify a release (e.g. "1080p", "TR").
    if rest.len() < 8 || rest == src.to_lowercase() {
        return None;
    }
    Some(format!("{rest}|{}|{}", height(l), label.unwrap_or("")))
}

/// One row of the source list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub idx: usize,
    /// Resolution heading shown above this row (first row of a resolution).
    pub header: String,
    /// More hosts of the same file listed under this row (hidden until "all").
    pub mirrors: usize,
    /// This row is another host of the file `Some(row idx)` stands for.
    pub mirror_of: Option<usize>,
    /// Why the row is among the suggested ones; empty = it is not.
    pub pick: &'static str,
    /// Left out of the short list (shown with "all").
    pub folded: bool,
}

/// A list of online sources longer than this is shown as its suggestions.
const SHORT_LIST: usize = 6;

/// Ready beats unknown within a resolution. Deduplicate before counting
/// compatible 4K releases, so two addons cannot fill both slots with one file.
fn suggestions(links: &[Value], sorted: &[usize], facts: &[SourceFacts]) -> Vec<(usize, &'static str)> {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut pool: Vec<_> = sorted.iter().copied().filter(|&i| facts[i].eligible).collect();
    pool.sort_by_key(|&i| !is_cached(&links[i]));
    pool.retain(|&i| {
        let keys = &facts[i].keys;
        let fresh = keys.iter().all(|k| !seen.contains(k));
        seen.extend(keys.iter().cloned());
        fresh
    });
    let h = |i: usize| height(&links[i]);
    let compatible = pool.iter().filter(|&&i| h(i) == 2160 && !facts[i].dv5).count();
    let mut dv_slots = 2usize.saturating_sub(compatible);
    pool.retain(|&i| {
        if h(i) != 2160 || !facts[i].dv5 {
            return true;
        }
        if dv_slots == 0 {
            return compatible == 0;
        }
        dv_slots -= 1;
        true
    });
    let mut picks = Vec::with_capacity(5);
    for target in [2160, 1080, 2160, 1080, 1440] {
        if let Some(at) = pool.iter().position(|&i| h(i) == target) {
            picks.push(pool.remove(at));
        }
    }
    while picks.len() < 5 && !pool.is_empty() {
        let at = pool.iter().enumerate().min_by_key(|&(_, &i)| (h(i) < 1080, picks.iter().filter(|&&p| h(p) == h(i)).count(), std::cmp::Reverse(h(i)))).map_or(0, |(at, _)| at);
        picks.push(pool.remove(at));
    }
    picks
        .into_iter()
        .enumerate()
        .map(|(n, i)| {
            (
                i,
                match (n, h(i)) {
                    (0, _) => "En uyumlu",
                    (_, 2160) => "4K",
                    (_, 1440) => "2K",
                    (_, 1080) => "1080p",
                    _ => "Yedek",
                },
            )
        })
        .collect()
}

fn res_name(h: i64) -> String {
    match h {
        h if h >= 2160 => "4K".into(),
        h if h > 0 => format!("{h}p"),
        _ => "Diğer".into(),
    }
}

const NOT_CACHED: i64 = -1;
const UNWANTED: i64 = -2;
const SUGGESTED: i64 = -3;

/// Health and seek class precede resolution. Keep mirror metadata for folding.
pub fn order(links: &[Value], labels: &[Option<(String, bool)>], failed: &[bool], ranged: &[Option<bool>]) -> Vec<Row> {
    let mut idx: Vec<usize> = (0..links.len()).collect();
    let ok = |i: usize| !failed.get(i).copied().unwrap_or(false);
    let facts: Vec<_> = links.iter().enumerate().map(|(i,l)| {
        let audio = labels.get(i).and_then(Option::as_ref).map(|v| v.0.as_str());
        technical(l, audio, ranged.get(i).copied().flatten(), !ok(i))
    }).collect();
    idx.sort_by_cached_key(|&i| {
        let l = &links[i];
        let lazy = is_lazy(l);
        let seek = if lazy { 1 } else { seek_score(ranged,i) };
        (not_cached(l), facts[i].unwanted, !ok(i), std::cmp::Reverse(seek), lead_rank(l), std::cmp::Reverse(height(l)),
            std::cmp::Reverse(facts[i].score), addon_rank(l), lazy.then(|| link_id(l)))
    });
    let picks = suggestions(links, &idx, &facts);
    let pick_of = |i: usize| picks.iter().find(|p| p.0 == i).map_or("", |p| p.1);
    if !picks.is_empty() {
        idx.retain(|&i| pick_of(i).is_empty());
        idx.splice(0..0, picks.iter().map(|p| p.0));
    }
    let fold = !picks.is_empty() && links.len() > SHORT_LIST;
    let many_res = idx.iter().map(|i| height(&links[*i])).collect::<std::collections::HashSet<_>>().len() > 1;
    let mut rows: Vec<Row> = Vec::with_capacity(idx.len());
    let mut reps: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut last_h = None;
    for i in idx {
        // What is not cached is listed last, under one heading of its own.
        let pick = pick_of(i);
        let h = match &links[i] {
            _ if !pick.is_empty() => SUGGESTED,
            l if not_cached(l) => NOT_CACHED,
            _ if facts[i].unwanted => UNWANTED,
            l => height(l),
        };
        let header = match h {
            _ if last_h == Some(h) => String::new(),
            SUGGESTED => "Önerilen".to_owned(),
            NOT_CACHED => "Önbellekte yok".to_owned(),
            UNWANTED => "Sinema çekimi veya 3D".to_owned(),
            _ if many_res => res_name(h),
            _ => String::new(),
        };
        last_h = Some(h);
        let label = labels.get(i).and_then(Option::as_ref).map(|(a, _)| a.as_str());
        let mirror_of = mirror_key(&links[i], label).and_then(|k| match reps.get(&k) {
            Some(r) => Some(*r),
            None => {
                reps.insert(k, i);
                None
            }
        });
        if let Some(r) = mirror_of {
            if let Some(row) = rows.iter_mut().find(|x| x.idx == r) {
                row.mirrors += 1;
            }
        }
        rows.push(Row { idx: i, header, mirrors: 0, mirror_of, pick, folded: fold && pick.is_empty() });
    }
    // Other hosts of a file sit right under it.
    rows
}

/// Preserve audio and exclude failed links. A resume requires a viable seek.
#[cfg(test)]
pub fn fallback(links: &[Value], labels: &[Option<(String, bool)>], current: usize, failed: &[bool], ranged: &[Option<bool>], pos: f64) -> Option<usize> {
    fallback_with(links, labels, current, failed, ranged, pos, &[])
}

pub fn fallback_with(links: &[Value], labels: &[Option<(String, bool)>], current: usize, failed: &[bool], ranged: &[Option<bool>], pos: f64, bad: &[bool]) -> Option<usize> {
    fallback_ranked(links, labels, current, failed, ranged, pos, bad, &[])
}

pub(super) fn fallback_ranked(links: &[Value], labels: &[Option<(String, bool)>], current: usize, failed: &[bool], ranged: &[Option<bool>], pos: f64, bad: &[bool], order: &[usize]) -> Option<usize> {
    let cur = links.get(current)?;
    let label = |i: usize| labels.get(i).and_then(Option::as_ref).map(|(a, _)| a.as_str());
    let (h, lab) = (height(cur), label(current));
    let key = mirror_key(cur, lab);
    (0..links.len())
        .filter(|i| *i != current && !failed.get(*i).copied().unwrap_or(false) && automatic(&links[*i]))
        .filter(|i| label(*i) == lab)
        .filter(|i| pos <= 30.0 || ranged.get(*i).copied().flatten() != Some(false))
        .min_by_key(|i| {
            let same = key.is_some() && mirror_key(&links[*i], label(*i)) == key;
            (unwanted(&links[*i]), bad.get(*i).copied().unwrap_or(false), cache_rank(&links[*i]), std::cmp::Reverse(seek_score(ranged, *i)), order.iter().position(|v| v == i).unwrap_or(usize::MAX), !same, lead_rank(&links[*i]), height(&links[*i]) != h, std::cmp::Reverse(height(&links[*i])), std::cmp::Reverse(technical(&links[*i], label(*i), ranged.get(*i).copied().flatten(), false).score), addon_rank(&links[*i]), *i)
        })
}

/// A source that keeps starving the buffer: the link to move to, and whether
/// it is certainly the same file (same release name and height, so playback
/// continues unchanged). Only another healthy host, same audio label, never a
/// lower resolution: the same file first, then the same class, then a higher
/// one. `None` = nothing better to offer.
pub fn slow_alternative(links: &[Value], labels: &[Option<(String, bool)>], current: usize, failed: &[bool], ranged: &[Option<bool>], pos: f64, bad: &[bool]) -> Option<(usize, bool)> {
    let cur = links.get(current)?;
    let label = |k: usize| labels.get(k).and_then(Option::as_ref).map(|(a, _)| a.as_str());
    let (key, host, class) = (mirror_key(cur, label(current)), failed_host_of(cur), res_class(height(cur)));
    let same = |i: usize| key.is_some() && mirror_key(&links[i], label(i)) == key;
    // Leaving for a lazy link is not offered: whether it is faster cannot be
    // known without opening it.
    let usable = |i: usize| !is_lazy(&links[i]) && !failed.get(i).copied().unwrap_or(false) && !bad.get(i).copied().unwrap_or(false) && failed_host_of(&links[i]) != host;
    let pick = |fits: &dyn Fn(usize) -> bool| {
        let out: Vec<bool> = (0..links.len()).map(|i| !usable(i) || !fits(i)).collect();
        fallback_with(links, labels, current, &out, ranged, pos, bad)
    };
    let i = pick(&same)
        .or_else(|| pick(&|i| res_class(height(&links[i])) == class))
        .or_else(|| pick(&|i| res_class(height(&links[i])) > class))?;
    Some((i, same(i)))
}

/// Resolution class of a reported height. Cropped pictures count as what they
/// are sold as (3840x1600 is 4K, 1920x800 is 1080p); 0 = unknown.
fn res_class(h: i64) -> u8 {
    match h {
        1500.. => 5,
        1100.. => 4,
        740.. => 3,
        500.. => 2,
        1.. => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_users_own_addon_order_beats_quality_only_when_asked() {
        let mk = |rank: u64, q: i64, lead: bool| json!({ "name": format!("Film {q}p"), "url": format!("https://a{rank}.example/{q}.mkv"), "quality": q, "rank": rank, "lead": lead });
        let first = |lead: bool| ranked(&[mk(1, 2160, lead), mk(0, 1080, lead)], &[None, None], None, None, None, &[], &[])[0];
        assert_eq!(first(false), 0, "kalite önce");
        assert_eq!(first(true), 1, "ilk addon önce");
    }

    #[test]
    fn slow_alternative_is_another_healthy_host_and_flags_the_same_file() {
        let mk = |n: &str, src: &str| json!({ "name": format!("{src} {n}"), "source": src, "url": format!("https://{src}.example/v.mkv"), "quality": 1080 });
        let links = vec![mk("Show.S01E01.1080p.WEB-DL", "pixeldrain"), mk("Show.S01E01.1080p.WEB-DL", "hubcloud"), mk("Other.Release.x265.1080p", "gdrive")];
        let (i, same) = slow_alternative(&links, &[], 0, &[], &[], 600.0, &[false; 3]).unwrap();
        assert_eq!((i, same), (1, true));
        // The only candidate is a recently failed host: nothing is offered.
        assert_eq!(slow_alternative(&links[..2], &[], 0, &[], &[], 600.0, &[false, true]), None);
        // A different release is offered, never as the same file.
        let (i, same) = slow_alternative(&[links[0].clone(), links[2].clone()], &[], 0, &[], &[], 600.0, &[false; 2]).unwrap();
        assert_eq!((i, same), (1, false));
    }

    #[test]
    fn slow_alternative_never_lowers_the_resolution() {
        let mk = |n: &str, src: &str, q: i64| json!({ "name": format!("{src} {n}"), "source": src, "url": format!("https://{src}.example/v.mkv"), "quality": q });
        let links = vec![mk("Film.2160p.A", "slow", 2160), mk("Film.C", "mega", 674), mk("Film.2160p.B", "other", 1600), mk("Film.D", "nameless", 0)];
        // The known-seekable 674p link must not win over the unknown 4K one.
        let ranged = [Some(true), Some(true), None, Some(true)];
        assert_eq!(slow_alternative(&links, &[], 0, &[], &ranged, 600.0, &[]), Some((2, false)));
        assert_eq!(slow_alternative(&[links[0].clone(), links[1].clone(), links[3].clone()], &[], 0, &[], &[], 600.0, &[]), None);
        // From a small picture a larger one is only the last resort.
        assert_eq!(slow_alternative(&[links[1].clone(), links[0].clone(), mk("Film.720p", "third", 720)], &[], 0, &[], &[Some(true), Some(true), None], 600.0, &[]), Some((2, false)));
        // A mirror on the slow host itself does not hide the next candidate.
        let twin = mk("Film.2160p.A", "slow", 2160);
        assert_eq!(slow_alternative(&[links[0].clone(), twin, links[2].clone()], &[], 0, &[], &[], 600.0, &[]), Some((2, false)));
    }


    fn l(name: &str, url: &str, q: i64) -> Value {
        json!({ "name": name, "source": name, "url": url, "quality": q })
    }

    fn h(name: &str, src: &str, q: i64) -> Value {
        json!({ "name": name, "source": src, "url": "u", "quality": q })
    }

    #[test]
    fn op109b_seek_pin_and_renewal() {
        let mut links = vec![h("Download", "A", 2160), h("Direct", "B", 1080)];
        let pin = crate::services::settings::SourcePref { host: "a".into(), height: 2160 };
        assert_eq!(choose_pref(&links, &[], None, Some(&pin), &[Some(false), Some(true)], &[]), 1);
        assert_eq!(choose_pref(&links[..1], &[], None, None, &[Some(false)], &[]), 0);
        let last = family(&links[1], None);
        links[1]["url"] = json!("renewed");
        assert_eq!(ranked(&links, &[], None, None, Some(&last), &[], &[])[0], 1);
        assert_eq!(ranked(&links, &[], None, None, Some(&last), &[Some(true), None], &[])[0], 0);
        assert_eq!(ranked(&links, &[], None, None, Some(&last), &[Some(true), Some(true)], &[])[0], 0);
    }

    #[test]
    fn pinned_host_and_height_win_inside_the_audio_only() {
        use crate::services::settings::SourcePref;
        let links = vec![h("A 2160", "HubCloud", 2160), h("B 1080", "Pixeldrain", 1080), h("C 1080", "Pixeldrain", 1080)];
        let labels = vec![Some((DUB.to_owned(), false)), Some((DUB.to_owned(), false)), Some((ORIGINAL.to_owned(), false))];
        let pin = SourcePref { host: "pixeldrain".into(), height: 1080 };
        // The user's hand pick (Pixeldrain 1080, dub) over the higher 4K.
        assert_eq!(choose_pref(&links, &labels, Some(DUB), Some(&pin), &[], &[]), 1);
        // Never across the audio the user asked for.
        assert_eq!(choose_pref(&links, &labels, Some(ORIGINAL), Some(&pin), &[], &[]), 2);
        // A failing pinned host is not forced: the normal best is taken, the
        // stored preference itself is untouched (no write here).
        assert_eq!(choose_pref(&links, &labels, Some(DUB), Some(&pin), &[], &[false, true, false]), 0);
        // A pin that matches nothing changes nothing.
        let gone = SourcePref { host: "x".into(), height: 720 };
        assert_eq!(choose_pref(&links, &labels, Some(DUB), Some(&gone), &[], &[]), choose_with(&links, &labels, Some(DUB), &[]));
    }

    #[test]
    fn healthy_source_precedes_a_failing_higher_resolution() {
        let links = vec![h("A", "Bad", 1080), h("B", "Good", 1080), h("C", "Bad", 2160)];
        let bad = [true, false, true];
        // Quality is never given up for a host: the failing 4K still wins.
        assert_eq!(choose_pref(&links, &[], None, None, &[], &bad), 1);
        let links2 = vec![h("A", "Bad", 1080), h("B", "Good", 1080)];
        assert_eq!(choose_pref(&links2, &[], None, None, &[], &[true, false]), 1);
        assert_eq!(choose_pref(&links2, &[], None, None, &[], &[]), 0);
        // Fallback: same tier, the failing host after the healthy one.
        let three = vec![h("Cur", "X", 1080), h("A", "Bad", 1080), h("B", "Good", 1080)];
        assert_eq!(fallback_with(&three, &[], 0, &[], &[], 10.0, &[false, true, false]), Some(2));
        assert_eq!(fallback(&three, &[], 0, &[], &[], 10.0), Some(1));
    }

    #[test]
    fn host_ttl_notes() {
        note_host_failed("ttl-test-host");
        assert!(host_failed_recently("ttl-test-host"));
        note_host_ok("ttl-test-host");
        assert!(!host_failed_recently("ttl-test-host"));
        assert!(!host_failed_recently(""));
    }

    #[test]
    fn explicit_turkish_survives_the_dub_hint() {
        let tr = l("DiziYou Türkçe Dublaj", "u", 400);
        assert_eq!(label_of(&tr, None).map(|(t, _)| t).as_deref(), Some(DUB));
        let kept = fusion_label(&tr, None).unwrap();
        assert!(kept.contains("Türkçe Dublaj"), "{kept}");
        assert!(crate::services::fusion::Lang::of("", &kept).named_turkish());
        // A bare dub, a subtitle, an original or a conflicting language stays a hint.
        assert_eq!(fusion_label(&l("Dublaj", "u", 400), None).as_deref(), Some(DUB));
        assert_eq!(provider_turkish(&l("Türkçe Altyazılı", "u", 400)), None);
        assert_eq!(provider_turkish(&l("Orijinal TR", "u", 400)), None);
        assert_eq!(provider_turkish(&l("English Dub TR", "u", 400)), None);
        // The user's own label wins.
        assert_eq!(fusion_label(&tr, Some(SUBBED)).as_deref(), Some(SUBBED));
    }

    #[test]
    fn language_is_read_from_the_providers_words_only() {
        assert_eq!(provider_hint(&l("DiziYou Türkçe Dublaj", "u", 400)), Some(DUB));
        assert_eq!(provider_hint(&l("Orjinal Dil", "u", 400)), Some(ORIGINAL));
        assert_eq!(provider_hint(&l("English Original", "u", 400)), Some(ORIGINAL));
        assert_eq!(provider_hint(&l("Altyazılı", "u", 400)), Some(SUBBED));
        // Nothing to read: stays unknown, whatever the url or quality says.
        assert_eq!(provider_hint(&l("DiziYou", "https://x.example/dub/ep1/2/play.m3u8", 400)), None);
        assert_eq!(provider_hint(&l("Subway", "u", 400)), None);
    }

    #[test]
    fn provider_brand_with_original_is_not_filtered_as_original_audio() {
        assert_eq!(provider_hint(&l("DiziPalOriginal", "https://cdn.example/1.m3u8", 1080)), None);
        assert_eq!(provider_hint(&json!({ "name": "DiziPalOriginal 1080p", "source": "DiziPalOriginal", "url": "https://cdn.example/1.m3u8" })), None);
        assert_eq!(provider_hint_for(&json!({ "name": "DiziPal Original 1080p", "source": "DiziPal Original", "url": "https://cdn.example/1.m3u8" }), Some("DiziPal Original @1234abcd")), None);
        assert_eq!(provider_hint_for(&json!({ "name": "DiziPal Original (Original)", "source": "DiziPal Original", "url": "https://cdn.example/1.m3u8" }), Some("DiziPal Original")), Some(ORIGINAL));
        assert_eq!(provider_hint(&l("Original", "u", 400)), Some(ORIGINAL));
        assert_eq!(provider_hint(&l("[PUB] DiziPal (Orijinal)", "u", 400)), Some(ORIGINAL));
        assert_eq!(provider_hint(&l("ORİJİNAL SES", "u", 400)), Some(ORIGINAL));
    }

    #[test]
    fn failed_host_penalty_uses_url_host_not_shared_source_label() {
        let links = vec![
            json!({ "name": "A", "source": "DiziYou", "url": "https://dead-mirror-test.example/1.m3u8", "quality": 1080 }),
            json!({ "name": "B", "source": "DiziYou", "url": "https://good-mirror-test.example/1.m3u8", "quality": 1080 }),
            json!({ "name": "C", "source": "RecTV", "url": "https://user:pass@DEAD-MIRROR-TEST.example/2.m3u8", "quality": 1080 }),
            json!({ "name": "D", "source": "FallbackOnlySrc", "url": "", "quality": 1080 }),
        ];
        assert_eq!(failed_host_of(&links[0]), "dead-mirror-test.example");
        assert_eq!(failed_host_of(&links[2]), "dead-mirror-test.example");
        assert_eq!(failed_host_of(&links[3]), "fallbackonlysrc");
        note_host_failed(&failed_host_of(&links[0]));
        let bad = bad_hosts(&links);
        note_host_ok(&failed_host_of(&links[0]));
        assert_eq!(bad, vec![true, false, true, false]);

        note_host_failed(&failed_host_of(&links[3]));
        let bad_fb = bad_hosts(&links);
        note_host_ok(&failed_host_of(&links[3]));
        assert_eq!(bad_fb, vec![false, false, false, true]);
    }

    #[test]
    fn same_resolution_sources_of_different_languages_stay_apart() {
        // The DiziYou case: identical name and quality, no language anywhere.
        let links = vec![l("DiziYou", "https://x.example/e/2/p.m3u8", 400), l("DiziYou", "https://x.example/e/1/p.m3u8", 400)];
        let tw = twin_numbers(&links);
        // Numbered by url, so arrival order does not change which one is "2".
        assert_eq!(tw, vec![(2, 2), (1, 2)]);
        let rev: Vec<Value> = links.iter().rev().cloned().collect();
        assert_eq!(twin_numbers(&rev), vec![(1, 2), (2, 2)]);
        assert_ne!(label_key("p", "s", "DiziYou", 1), label_key("p", "s", "DiziYou", 2));
    }

    #[test]
    fn manual_label_beats_provider_text_and_cycles_back_to_none() {
        let a = l("Orijinal", "u", 1);
        assert_eq!(label_of(&a, None), Some((ORIGINAL.into(), false)));
        assert_eq!(label_of(&a, Some(DUB)), Some((DUB.into(), true)));
        assert_eq!(next_manual(None), Some(DUB));
        assert_eq!(next_manual(Some(DUB)), Some(ORIGINAL));
        assert_eq!(next_manual(Some(ORIGINAL)), Some(SUBBED));
        assert_eq!(next_manual(Some(SUBBED)), None);
    }

    #[test]
    fn preferred_language_wins_over_quality_and_falls_back_when_absent() {
        let links = vec![l("A", "1", 1080), l("B", "2", 400), l("C", "3", 720)];
        let labels = vec![Some((ORIGINAL.to_string(), true)), Some((DUB.to_string(), true)), Some((DUB.to_string(), true))];
        assert_eq!(choose(&links, &labels, Some(DUB)), 2, "best dub, not the best overall");
        assert_eq!(choose(&links, &labels, None), 0);
        assert_eq!(choose(&links, &labels, Some(SUBBED)), 0, "preference not offered: best overall");
        let none = vec![None, None, None];
        assert_eq!(choose(&links, &none, Some(DUB)), 0, "unlabelled sources are never assumed to be the dub");
    }

    #[test]
    fn groups_list_each_language_once_with_its_best_source() {
        let links = vec![l("A", "1", 400), l("B", "2", 720), l("C", "3", 400)];
        let labels = vec![Some((DUB.to_string(), false)), Some((DUB.to_string(), false)), Some((ORIGINAL.to_string(), false))];
        let g = groups(&links, &labels, 2);
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].label.as_str(), g[0].best, g[0].count, g[0].current), (DUB, 1, 2, false));
        assert_eq!((g[1].label.as_str(), g[1].best, g[1].count, g[1].current), (ORIGINAL, 2, 1, true));
    }

    fn m(name: &str, src: &str, q: i64) -> Value {
        json!({ "name": name, "source": src, "url": format!("https://{src}/x"), "quality": q })
    }

    #[test]
    fn provider_tags_are_read_from_the_name() {
        let l = m("HubCloud [Pixeldrain] BLURAY HEVC X265 NF DDP5 AAC [2.54 GB]", "HubCloud [Pixeldrain]", 1080);
        assert_eq!(tags_of(&l), vec!["BluRay", "HEVC", "DD+", "2.54 GB"]);
        let l = m("Film 2160p REMUX DV HDR10 TrueHD Atmos 7.1 58,2GB", "X", 2160);
        assert_eq!(tags_of(&l), vec!["4K", "Remux", "DV", "HDR", "Atmos", "TrueHD", "58.2 GB"]);
        let l = m("Film.1080p.WEB-DL.SDR.10-bit.x265.Dual 2.1GB", "X", 1080);
        assert_eq!(tags_of(&l), vec!["1080p", "WEB-DL", "SDR", "10bit", "HEVC", "Dual", "2.1 GB"]);
        // Wrapper names are not tags: "4KHDHub" is no 4K, "UHDMovies" no UHD, "10Gbps" no size.
        assert!(tags_of(&m("4KHDHub UHDMovies 10Gbps", "X", 0)).is_empty());
        assert!(tags_of(&m("DiziYou", "DiziYou", 1080)).is_empty());
    }

    #[test]
    fn source_rows_show_the_stream_not_the_wrapper() {
        let raw = "Hub-Cloud[Download] Game of Thrones S01E01 2160p BluRay REMUX HDR 10bit 12.4GB";
        let l = m(raw, "Hub-Cloud[Download]", 2160);
        assert_eq!(display_title(&l, Some("Game of Thrones")), "4K · BluRay · Remux · HDR · 10bit · 12.4 GB");
        assert_eq!(display_detail(&l, Some("Orijinal ses")), "Orijinal ses · Download");
        // No separate source: the bracket mark of the name is the server.
        let bare = json!({ "name": raw, "url": "https://x/v" });
        assert_eq!(display_detail(&bare, None), "Download");
        assert!(!display_title(&bare, None).contains("Hub"));
        let l2 = m("HubCloud 10Gbps [Download] 1080p BluRay SDR HEVC [2.1 GB]", "HubCloud 10Gbps [Download]", 1080);
        assert_eq!(display_title(&l2, None), "1080p · BluRay · SDR · HEVC · 2.1 GB");
        assert_eq!(display_detail(&l2, None), "10Gbps Download");
        // Plain Turkish sources keep their name and never come out empty.
        for (n, src) in [("RecTV", "RecTV"), ("DiziBal", "DiziBal"), ("RecTV 1080p", "RecTV"), ("Game of Thrones S01E01", "DiziBal")] {
            let p = m(n, src, 1080);
            let t = display_title(&p, Some("Game of Thrones"));
            assert!(!t.is_empty(), "{n}");
            assert!(!t.contains("Game of Thrones"), "{n}");
        }
        assert_eq!(display_title(&m("RecTV 1080p", "RecTV", 1080), None), "RecTV 1080p");
        assert_eq!(display_detail(&m("RecTV", "RecTV", 1080), Some(DUB)), DUB);
        assert_eq!(display_title(&m("Game of Thrones S01E01", "DiziBal", 1080), Some("Game of Thrones")), "DiziBal");
        assert_eq!(display_title(&m("HubCloud", "GDFlix", 720), None), "HubCloud");
        // Keys stay on the provider's raw words.
        assert_eq!(title_of(&l), raw);
        assert_eq!(label_key("p", "s", &title_of(&l), 1), digest(("p", "s", raw, 1usize)));
        assert_eq!(family(&l, Some("Orijinal ses")), family(&m(raw, "Hub-Cloud[Download]", 2160), Some("Orijinal ses")));

        // URL filename supplies BluRay/HDR/10bit/HEVC even when name only has size & FSLv2,
        // leading bullets and HDHub4u wrappers are stripped, and server tag survives in detail.
        let url_rich = json!({
            "name": "HubCloud • FSLv2 • 27.8 GB",
            "source": "HDHub4u",
            "url": "https://cdn.example/files/Movie.2026.2160p.BluRay.REMUX.DV.HDR.10bit.HEVC.mkv?token=secret",
            "quality": 2160
        });
        assert_eq!(display_title(&url_rich, None), "4K · BluRay · Remux · DV · HDR · 10bit · HEVC · 27.8 GB");
        assert_eq!(display_detail(&url_rich, None), "FSLv2");
        assert!(!display_title(&url_rich, None).contains("secret"));
        // Even with no URL tags, leading bullet is stripped.
        let bare_fsl = m("HubCloud • FSLv2 • 27.8 GB", "HDHub4u", 2160);
        assert_eq!(display_title(&bare_fsl, None), "FSLv2 · 27.8 GB");
        assert_eq!(display_detail(&bare_fsl, None), "");
    }

    fn online(name: &str, q: i64, gb: u64, cache: &str, rank: u64) -> Value {
        json!({ "lazy": name, "url": format!("lazy:{name}"), "name": name, "source": "A", "quality": q, "size": gb << 30, "cache": cache, "rank": rank })
    }

    #[test]
    fn the_cached_4k_that_simply_plays_is_first() {
        let l = vec![
            online("Film.2024.2160p.HDCAM.x264.mkv", 2160, 5, "ready", 0),
            online("Film.2024.2160p.BluRay.REMUX.DV.HDR.HEVC.mkv", 2160, 70, "ready", 0),
            online("Film.2024.1080p.WEB-DL.x264.mkv", 1080, 6, "ready", 0),
            online("Film.2024.2160p.WEB-DL.HDR.HEVC-late.mkv", 2160, 18, "ready", 1),
            online("Film.2024.2160p.WEB-DL.HDR.HEVC-gone.mkv", 2160, 18, "missing", 0),
            online("Film.2024.2160p.WEB-DL.HDR.HEVC-first.mkv", 2160, 20, "ready", 0),
            online("Film.2024.3D.HSBS.2160p.BluRay.HDR.mkv", 2160, 20, "ready", 0),
            online("Film.2024.720p.WEB-DL.x264.mkv", 720, 2, "ready", 0),
        ];
        let none = vec![None; l.len()];
        let play = ranked(&l, &none, None, None, None, &[], &[]);
        assert_eq!(play[..4], [5, 3, 2, 7], "the user's first addon, then the next; the Remux after them");
        assert_eq!(play[7], 4, "not cached is never before the others: {play:?}");

        let rows = order(&l, &none, &[false; 8], &[]);
        let top: Vec<_> = rows.iter().take_while(|r| !r.pick.is_empty()).map(|r| (r.idx, r.pick)).collect();
        assert_eq!(top, [(5, "En uyumlu"), (2, "1080p"), (3, "4K"), (1, "4K"), (7, "Yedek")]);
        assert_eq!(rows[0].header, "Önerilen");
        assert!(rows[..5].iter().all(|r| !r.folded) && rows[5..].iter().all(|r| r.folded));
        assert_eq!(rows.iter().map(|r| r.idx).collect::<std::collections::HashSet<_>>().len(), 8, "nothing is lost");
        // What failed is not suggested, and the next one takes its place.
        let mut failed = [false; 8];
        failed[5] = true;
        assert_eq!(order(&l, &none, &failed, &[])[0].idx, 3);

        // No 4K: the 1080p. Only a recording: still something to play.
        assert_eq!(ranked(&[l[7].clone(), l[2].clone(), l[0].clone()], &none[..3], None, None, None, &[], &[]), [1, 0, 2]);
        assert_eq!(ranked(&l[..1], &none[..1], None, None, None, &[], &[]), [0]);
    }

    fn picks(links: &[Value]) -> Vec<usize> {
        order(links, &[], &[], &[]).into_iter().filter(|r| !r.pick.is_empty()).map(|r| r.idx).collect()
    }

    #[test]
    fn balanced_releases_are_independent_of_arrival_order() {
        let mut v: Vec<_> =
            (0..140).map(|n| online(&format!("Show.WEB-DL.x265.group{n}"), [2160, 1080, 1440, 720][n % 4], 6, if n % 4 == 0 { "ready" } else { "unknown" }, 0)).collect();
        let ids = |v: &[Value]| picks(v).iter().map(|&i| link_id(&v[i])).collect::<Vec<_>>();
        let resolutions = |v: &[Value]| picks(v).iter().map(|&i| height(&v[i])).collect::<Vec<_>>();
        assert_eq!(resolutions(&v), [2160, 1080, 2160, 1080, 1440]);
        let first = ids(&v);
        v.reverse();
        v.rotate_left(37);
        assert_eq!(ids(&v), first);
        v.retain(|l| height(l) != 1440);
        assert_eq!(resolutions(&v), [2160, 1080, 2160, 1080, 2160]);
        v.retain(|l| height(l) == 1080);
        assert_eq!(resolutions(&v), [1080; 5]);
    }

    #[test]
    fn deduplicates_releases_but_keeps_dubs_and_edits() {
        let mut v = vec![online("Film.2024.WEB-DL", 1080, 5, "ready", 0); 6];
        for (i, l) in v.iter_mut().enumerate() {
            l["lazy"] = format!("addon{i}").into();
        }
        v[1]["name"] = "Film 2024 WEB DL".into();
        v[2]["about"] = "TR DUB".into();
        v[3]["about"] = "extended".into();
        v[4]["name"] = "Another release".into();
        v[5]["name"] = "Third release".into();
        for i in [0, 4] {
            v[i]["videoHash"] = "0123456789abcdef".into();
        }
        for i in [0, 5] {
            v[i]["torrent"] = "abc".into();
            v[i]["fileIdx"] = 2.into();
        }
        assert_eq!(picks(&v).len(), 3);
        assert_eq!(order(&v, &[], &[], &[]).len(), 6);
    }

    #[test]
    fn dolby_vision_compatibility_and_invalid_sources() {
        let mut v: Vec<_> = ["Movie DV5 A", "Movie DV Profile 5 B", "Movie HDR10 C", "Movie DV8.1 D"].iter().map(|s| online(s, 2160, 9, "ready", 0)).collect();
        assert_eq!(picks(&v[..2]).len(), 2);
        assert!(picks(&v[..3]).contains(&2));
        assert_eq!(picks(&v).len(), 2);
        assert!(picks(&v).iter().all(|&i| i >= 2));
        for (l, key) in v.iter_mut().zip(["wrongEpisode", "drm", "failed", "protected"]) {
            l[key] = true.into();
        }
        assert!(picks(&v).is_empty());
    }

    #[test]
    fn seekable_encode_beats_broken_range_and_oversize_remux() {
        let mut v =
            vec![online("Film WEB-DL HDR10", 2160, 20, "ready", 0), online("Film Remux HDR10 HEVC", 2160, 80, "ready", 0), online("Film BluRay HDR10 HEVC", 2160, 18, "ready", 0)];
        for l in &mut v {
            l["duration_s"] = 7200.into();
        }
        let ranges = [Some(false), Some(true), Some(true)];
        assert_eq!(order(&v, &[], &[], &ranges)[0].idx, 2);
        assert_eq!(ranked(&v, &[], None, None, None, &ranges, &[])[0], 2);
        v[1]["singleFile"] = false.into();
        let pack = technical(&v[1], None, None, false).score;
        v[1]["size"] = json!(1u64 << 30);
        assert_eq!(technical(&v[1], None, None, false).score, pack);
    }

    #[test]
    fn ready_is_local_to_the_quota_and_proof_strength_is_scored() {
        let mut l = vec![
            online("Movie One DV5", 2160, 9, "ready", 0),
            online("Movie Two WEB-DL", 2160, 9, "unknown", 0),
            online("Movie Three WEB-DL", 1080, 5, "unknown", 0),
            online("Movie Four WEB-DL", 1440, 5, "missing", 0),
        ];
        assert_eq!(picks(&l), [0, 2, 1]);
        let score = |l: &Value| technical(l, None, None, false).score;
        let tag = score(&l[0]);
        l[0]["cacheProof"] = "structured".into();
        assert_eq!(score(&l[0]), tag + 6);
        l[0]["cacheProof"] = "torbox".into();
        assert_eq!(score(&l[0]), tag + 10);
        let baseline = score(&l[1]);
        l[1]["rangeHint"] = true.into();
        assert_eq!(score(&l[1]), baseline + 8);
        l[1]["hlsVod"] = true.into();
        assert_eq!(score(&l[1]), baseline + 17);
        assert_eq!(technical(&l[1], None, Some(true), false).score, baseline + 26);
        l[1]["fullRange"] = true.into();
        assert_eq!(technical(&l[1], None, Some(true), false).score, baseline + 32);
        assert_eq!(technical(&l[1], None, Some(false), false).score, baseline - 45);
    }

    #[test]
    fn recordings_and_remuxes_are_told_by_whole_words() {
        let bare = |n: &str| online(n, 1080, 4, "ready", 0);
        for n in ["Film.2024.HDTS.x264", "Film 2024 TS 1080p.mkv", "Film.DVDSCR.mkv"] { assert!(unwanted(&bare(n)), "{n}"); }
        for n in ["film.ts", "Camelot.S01E01.WEB-DL.mkv", "Tsotsi.2005.BluRay.mkv"] { assert!(!unwanted(&bare(n)), "{n}"); }
        // The file of a pack says nothing, the addon's own lines do.
        let mut pack = bare("S01E01.mkv");
        pack["about"] = "Show S01 2160p BluRay REMUX 💾 400 GB".into();
        assert!(is_remux(&pack));
        assert_eq!(facts(&pack), ("Remux".into(), String::new(), "4.0 GB".into()));
        // The ordinary sources of a plugin are left as they were.
        assert!(!unwanted(&m("Film CAM", "X", 1080)));
        assert_eq!(technical(&m("Film REMUX", "X", 2160), None, None, false).score, 0);
    }

    #[test]
    fn mirrors_fold_and_resolutions_group() {
        let links = vec![
            m("HubCloud 10Gbps [Download] BLURAY HEVC X265 NF DDP5 AAC [2.54 GB]", "HubCloud 10Gbps [Download]", 1080),
            m("HubCloud [Pixeldrain] BLURAY HEVC X265 NF DDP5 AAC [2.54 GB]", "HubCloud [Pixeldrain]", 1080),
            m("Instant 2160p HDR [20 GB]", "Instant", 2160),
            m("DiziYou", "DiziYou", 1080),
        ];
        let labels = vec![None; 4];
        // 10Gbps was seen to serve only from the start, Pixeldrain ranges.
        let ranged = vec![Some(false), Some(true), None, None];
        let rows = order(&links, &labels, &[false; 4], &ranged);
        let ids: Vec<usize> = rows.iter().map(|r| r.idx).collect();
        assert_eq!(ids, vec![1, 2, 3, 0]);
        assert_eq!(rows[0].header, "1080p");
        assert_eq!(rows[1].header, "4K");
        assert_eq!(rows[0].mirrors, 1);
        assert_eq!(rows[3].mirror_of, Some(1));
        assert_eq!(rows[2].mirror_of, None, "a bare name is never merged");
        let rows = order(&links, &labels, &[false, true, false, false], &ranged);
        assert_eq!(rows.iter().map(|r| r.idx).collect::<Vec<_>>(), vec![2, 3, 0, 1]);
        assert_eq!(choose_with(&links[..2], &labels[..2], None, &ranged[..2]), 1, "same quality: the seekable host first");
    }

    #[test]
    fn fallback_keeps_language_and_prefers_seek_before_quality() {
        let links = vec![
            m("HubCloud [Pixeldrain] WEB 1080p x264 [3 GB]", "HubCloud [Pixeldrain]", 1080),
            l("Other 720p", "u2", 720),
            m("HubCloud 10Gbps WEB 1080p x264 [3 GB]", "HubCloud 10Gbps", 1080),
            l("Dub 1080p", "u4", 1080),
            l("Other 1080p", "u5", 1080),
        ];
        let mut labels = vec![None; 5];
        labels[3] = Some((DUB.to_string(), false));
        let ranged = vec![None, None, Some(false), None, None];
        // Early: the same file on another host, even a buffer-only one.
        assert_eq!(fallback(&links, &labels, 0, &[true, false, false, false, false], &ranged, 5.0), Some(4));
        // Later: a buffer-only host cannot resume; never the dub, never 720p.
        assert_eq!(fallback(&links, &labels, 0, &[true, false, false, false, false], &ranged, 600.0), Some(4));
        assert_eq!(fallback(&links, &labels, 0, &[true, false, false, false, true], &ranged, 600.0), Some(1));
    }
}
