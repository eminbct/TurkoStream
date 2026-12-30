//! Audio Fusion (Operation 05): play the full Turkish dub mix of another
//! authorised source under the current video, picture untouched.
//!
//! This module holds the decisions that need no mpv: whose HTTP context an
//! added track may travel with, how the fusion offset combines with the user's
//! own delay and Vision's compensation, what is known about a track's language,
//! which candidates are worth analysing and what a fitted time map allows.
//! mpv and the UI are in `bridge::fusion`; the audio analysis is in [`sync`].

pub mod loopback;
pub mod sync;
pub mod visual;
#[cfg(test)]
mod private_tests;
#[cfg(test)]
pub(crate) mod live;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use media_timeline::{Anchor, FitError, Timeline};

// ───────────────────────────── HTTP context ─────────────────────────────

/// The HTTP context a remote request goes out with: lower-cased header names
/// (the referrer folded in as `referer`) → value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpCtx {
    pub url: String,
    pub headers: BTreeMap<String, String>,
}

impl HttpCtx {
    /// From `Name: value` lines (as mpv gets them) and an optional referrer.
    pub fn from_lines(url: &str, lines: &[String], referer: Option<&str>) -> Self {
        let pairs = lines.iter().filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()));
        Self::from_pairs(url, pairs, referer)
    }

    pub fn from_pairs(url: &str, pairs: impl IntoIterator<Item = (String, String)>, referer: Option<&str>) -> Self {
        let mut headers: BTreeMap<String, String> = pairs.into_iter().filter(|(k, _)| !k.is_empty()).map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        if let Some(r) = referer.map(str::trim).filter(|r| !r.is_empty()) {
            headers.insert("referer".into(), r.to_owned());
        }
        Self { url: url.to_owned(), headers }
    }

    pub fn is_http(&self) -> bool {
        is_http(&self.url)
    }

    /// mpv normalizes local path separators on Windows. HTTP source identity
    /// includes the original query and must never undergo filesystem folding.
    pub fn matches_path(&self, path: &str) -> bool {
        self.url == path || (!self.is_http() && std::path::Path::new(&self.url) == std::path::Path::new(path))
    }

    pub fn media_name(&self) -> &str {
        if self.is_http() { self.url.split('#').next().unwrap_or(&self.url) } else { &self.url }
    }

    /// A header's value, whatever the name's case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// `user-agent` → `User-Agent` (ffmpeg looks for its own `User-Agent` and
/// `Referer` case-sensitively).
pub(crate) fn canonical(name: &str) -> String {
    name.split('-').map(|w| {
        let mut c = w.chars();
        c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
    }).collect::<Vec<_>>().join("-")
}

pub fn is_http(url: &str) -> bool {
    let l = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// `scheme://host:port` (port made explicit), lower-cased; `None` if not http(s).
pub fn origin(url: &str) -> Option<String> {
    if !is_http(url) {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let auth = rest.split(['/', '?', '#']).next()?;
    let host_port = auth.rsplit_once('@').map_or(auth, |(_, h)| h).to_ascii_lowercase();
    let has_port = host_port.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && !host_port.ends_with(']'));
    let full = if has_port { host_port } else { format!("{host_port}:{}", if scheme == "https" { 443 } else { 80 }) };
    Some(format!("{scheme}://{full}"))
}

/// Both urls are http(s) on one `scheme://host:port`.
pub fn same_origin(a: &str, b: &str) -> bool {
    origin(a).is_some_and(|o| Some(o) == origin(b))
}

/// Origins whose addresses came from the user's Stremio addons or TorBox: they
/// may carry the account's key.
static PRIVATE: std::sync::LazyLock<std::sync::RwLock<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);

pub fn mark_private(url: &str) {
    if let Some(o) = origin(url) {
        PRIVATE.write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(o);
    }
}

pub fn is_private(url: &str) -> bool {
    origin(url).is_some_and(|o| PRIVATE.read().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&o))
}

/// `ctx` as another process may be given it. Every program of the user can
/// read a command line, so an address from the user's account, a signed one,
/// or one with a cookie or key in its headers goes there as the bridge's own
/// one, without its headers. No bridge: an address that opens nothing.
pub fn for_child(ctx: &HttpCtx) -> HttpCtx {
    let secret = is_private(&ctx.url) || crate::services::stream_caps::is_sensitive_url(&ctx.url) || ctx.headers.keys().any(|k| sensitive(k));
    if !ctx.is_http() || !secret || loopback::owns(&ctx.url) {
        return ctx.clone();
    }
    loopback::register(ctx, ctx).unwrap_or_else(|| HttpCtx { url: "http://127.0.0.1:0/".into(), headers: BTreeMap::new() })
}

/// The video's own external audio track (its stream spec's), which belongs to
/// the video's request context: the video's headers under the track's own, its
/// credentials only to its own origin. Any other candidate keeps its own only.
pub fn companion_ctx(main: &HttpCtx, mut track: HttpCtx) -> HttpCtx {
    if !track.is_http() {
        return track;
    }
    let same = same_origin(&main.url, &track.url);
    for (k, v) in &main.headers {
        if (same || !sensitive(k)) && track.header(k).is_none() {
            track.headers.insert(k.clone(), v.clone());
        }
    }
    track
}

/// Why an added track may not go out through mpv.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// mpv has one global `http-header-fields`: the video's credentials
    /// (cookie, authorization, …) would go to another server.
    CredentialLeak,
    /// The track needs its own credentials, which mpv can only send by
    /// changing the playing video's headers: it needs a separate connection
    /// context (proxy), not available in this build.
    NeedsOwnContext,
    /// Not a local file and not http(s).
    Scheme,
}

impl Refusal {
    pub const fn text(self) -> &'static str {
        match self {
            Self::CredentialLeak => "videonun oturum bilgisi başka sunucuya gidecekti (reddedildi)",
            Self::NeedsOwnContext => "kendi oturum bilgisi gerekiyor · yerel köprü açılamadı",
            Self::Scheme => "desteklenmeyen adres türü",
        }
    }
}

/// Headers that carry access, not just description. Referer, Origin and
/// User-Agent are harmless to repeat to another server.
pub fn sensitive(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(n.as_str(), "cookie" | "authorization" | "proxy-authorization")
        || ["token", "auth", "api-key", "apikey", "secret", "session", "signature", "password"].iter().any(|w| n.contains(w))
}

/// Whether mpv may open `audio` while `main`'s headers go with every request.
/// Another server is no reason to refuse when the video carries no
/// credentials (its Referer/User-Agent are harmless to repeat). Refused when
/// the video's credentials would reach another origin, or the track needs
/// credentials of its own. A harmless header of its own (Referer, User-Agent,
/// Origin, …) is no reason to refuse: a track whose set differs from what mpv
/// sends goes through the bridge (`loopback::wanted`). A local file sends
/// nothing.
pub fn isolation(main: &HttpCtx, audio: &HttpCtx) -> Result<(), Refusal> {
    // The loopback bridge: the video's headers reach 127.0.0.1 and stop
    // there; the bridge goes upstream with the candidate's own context.
    if loopback::owns(&audio.url) {
        return Ok(());
    }
    if !audio.is_http() {
        let u = &audio.url;
        return if u.contains("://") || u.starts_with("\\\\") || u.starts_with("//") { Err(Refusal::Scheme) } else { Ok(()) };
    }
    if !same_origin(&main.url, &audio.url) && main.headers.keys().any(|k| sensitive(k)) {
        return Err(Refusal::CredentialLeak);
    }
    if audio.headers.iter().any(|(k, v)| sensitive(k) && main.header(k) != Some(v.as_str())) {
        return Err(Refusal::NeedsOwnContext);
    }
    Ok(())
}

/// The one context a candidate that needs no bridge is probed, analysed,
/// previewed and played with. On the video's origin: the video's header set,
/// as mpv sends it for `audio-add`. Elsewhere: the candidate's own only (another
/// plugin's server answers the video's Referer/Origin with 403); one whose set
/// differs from mpv's goes through the bridge first (`loopback::wanted`). A
/// local file: nothing. Refused before any request when [`isolation`] does.
pub fn playback_ctx(main: &HttpCtx, audio: &HttpCtx) -> Result<HttpCtx, Refusal> {
    isolation(main, audio)?;
    let headers = if !audio.is_http() {
        BTreeMap::new()
    } else if same_origin(&main.url, &audio.url) {
        main.headers.clone()
    } else {
        audio.headers.clone()
    };
    Ok(HttpCtx { url: audio.url.clone(), headers })
}

// ─────────────────────────────── Delay ───────────────────────────────

/// mpv `audio-delay` that, with the time map `t_dub = t_video + offset`,
/// plays dub time `t_video + offset` at video time `t_video`. mpv shows audio
/// with pts `p` at `p + audio-delay`, so the delay is `-offset` (checked live
/// against libmpv in `fusion::live`).
pub fn delay_for_offset(offset: f64) -> f64 {
    -offset
}

/// Seconds of `audio-delay` that belong to Fusion (map + the user's fusion
/// nudge). The user's own delay is `audio-delay + vision − fusion`; see
/// `TracksService::set_audio_delay` and the audio panel.
static FUSION_DELAY_BITS: AtomicU64 = AtomicU64::new(0);

pub fn fusion_delay() -> f64 {
    f64::from_bits(FUSION_DELAY_BITS.load(Ordering::Relaxed))
}

pub fn set_fusion_delay(v: f64) {
    FUSION_DELAY_BITS.store(v.to_bits(), Ordering::Relaxed);
}

/// mpv's `audio-delay` for the user's delay, Vision's compensation and Fusion.
pub fn mpv_delay(user: f64, vision: f64, fusion: f64) -> f64 {
    user - vision + fusion
}

/// mpv's `audio-delay` after Fusion's part moves from `old` to `new`; the
/// user's and Vision's parts are kept exactly.
pub fn rebase_fusion(current: f64, old: f64, new: f64) -> f64 {
    current - old + new
}

// ─────────────────────────── Track identity ───────────────────────────

/// Which of the audio tracks one `audio-add` brought in is the stream that
/// was analysed: its ffmpeg index with consistent metadata, or (index moved,
/// as HLS renditions may) the only track whose tagged language, codec and
/// channels all agree. `want: None`: the source's single audio stream.
/// Nothing certain: `None` (the caller leaves the original playing).
pub fn match_track(added: &[crate::services::tracks::TrackInfo], want: Option<&sync::AudioInfo>, n_audio: usize) -> Option<i64> {
    let Some(w) = want else {
        return (n_audio <= 1 && added.len() == 1).then(|| added[0].id);
    };
    let wl = Lang::of(w.lang.as_deref().unwrap_or(""), "");
    let fits = |t: &crate::services::tracks::TrackInfo| {
        // mpv leaves an external track's language empty: the ff-index is
        // the identity then, a stated language must still agree.
        (t.lang.is_empty() || Lang::of(&t.lang, "") == wl)
            && (w.codec.is_empty() || t.codec.is_empty() || t.codec.eq_ignore_ascii_case(&w.codec))
            && (w.channels == 0 || t.channel_count <= 0 || t.channel_count == i64::from(w.channels))
    };
    let one = |v: Vec<&crate::services::tracks::TrackInfo>| (v.len() == 1).then(|| v[0].id);
    one(added.iter().filter(|t| t.ff_index == Some(i64::from(w.index)) && fits(t)).collect())
        .or_else(|| if matches!(wl, Lang::Tagged(_)) { one(added.iter().filter(|t| !t.lang.is_empty() && Lang::of(&t.lang, "") == wl && fits(t)).collect()) } else { None })
        .or_else(|| (n_audio == 1 && added.len() == 1 && fits(&added[0])).then(|| added[0].id))
}

// ────────────────────────────── Language ──────────────────────────────

/// What is known about a track's language. A title alone ("Dublaj") is not
/// proof: the provider may label a server, not its audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lang {
    /// The container/track tags it with a language (ISO code).
    Tagged(String),
    /// Only the provider's or user's text says it is a dub.
    TitleOnly(String),
    Unknown,
}

/// Strict provider / playlist tags, independent of free-form audio titles.
pub(crate) fn turkish_tag(tag: &str) -> bool {
    let mut parts = tag.trim().split(['-', '_']);
    if !matches!(parts.next().unwrap_or("").to_ascii_lowercase().as_str(), "tr" | "tur") { return false; }
    let mut part = parts.next();
    if part.is_some_and(|s| s.len() == 4 && s.bytes().all(|c| c.is_ascii_alphabetic())) {
        part = parts.next();
    }
    part.is_none_or(|s| (s.len() == 2 && s.bytes().all(|c| c.is_ascii_alphabetic()))
        || (s.len() == 3 && s.bytes().all(|c| c.is_ascii_digit()))) && parts.next().is_none()
}

impl Lang {
    pub fn of(tag: &str, title: &str) -> Self {
        if turkish_tag(tag) { return Self::Tagged("tr".into()); }
        if let Some(c) = crate::util::lang_code(tag) {
            return Self::Tagged(c);
        }
        let tag = tag.trim().to_ascii_lowercase();
        if !matches!(tag.as_str(), "" | "und" | "unknown") { return Self::Tagged(tag); }
        let t = title.trim();
        if t.is_empty() { Self::Unknown } else { Self::TitleOnly(t.to_owned()) }
    }

    pub fn turkish(&self) -> bool {
        matches!(self, Self::Tagged(c) if c == "tr")
    }

    /// Possibly Turkish (tagged, or a dub by name only).
    pub fn maybe_turkish(&self) -> bool {
        match self {
            Self::Tagged(c) => c == "tr",
            Self::TitleOnly(t) => {
                let n = Named::of(t);
                // "Türkçe Altyazılı": Turkish subtitles over the original audio.
                // "English Dub" names its language, and it is not Turkish.
                (n.dub || !(n.sub || n.original)) && (n.dub || n.turkish) && (n.turkish || !n.other)
            }
            Self::Unknown => false,
        }
    }

    /// Turkish by its tag, or a text that names Turkish audio ("Türkçe
    /// Dublaj", "TR"); a bare "Dublaj" does not say which language.
    pub fn named_turkish(&self) -> bool {
        match self {
            Self::Tagged(c) => c == "tr",
            Self::TitleOnly(t) => {
                let n = Named::of(t);
                n.turkish && !n.sub && !n.other && !n.original
            }
            Self::Unknown => false,
        }
    }

    /// Language gate of an untagged stream, `self` being the provider's own
    /// words: the stream's title when it names Turkish; a blank or neutral
    /// title ("Dublaj", "Dub 5.1") leaves the provider's explicit "Türkçe
    /// Dublaj" standing. A title naming anything else (another language,
    /// subtitles, "Original") outranks the provider.
    pub fn names_untagged(&self, stream_title: &str) -> bool {
        Self::of("", stream_title).named_turkish() || (neutral_title(stream_title) && self.named_turkish())
    }

    /// [`Self::names_untagged`] and the track's identity: a provider label
    /// identifies an otherwise unnamed stream only when it is the only audio.
    pub fn identifies_untagged(&self, stream_title: &str, only_audio: bool) -> bool {
        self.names_untagged(stream_title) && (only_audio || Self::of("", stream_title).named_turkish())
    }

    /// A dub claim with no Turkish signal at all: an English "Dub",
    /// "Dubbed" or "Multi-Dub" label, neither a Turkish word ("Dublaj") nor
    /// a Turkish name. Still possibly Turkish, but weaker than any other hint.
    pub fn dub_without_turkish(&self) -> bool {
        match self {
            Self::TitleOnly(t) => {
                let n = Named::of(t);
                n.dub && !n.turkish && !n.turkish_word
            }
            _ => false,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Tagged(c) => crate::util::lang_label(c),
            Self::TitleOnly(t) if self.named_turkish() => format!("Başlık Türkçe sesi belirtiyor · {t}"),
            Self::TitleOnly(t) => format!("Dil belirsiz · başlık: {t}"),
            Self::Unknown => "Dil bilinmiyor".into(),
        }
    }
}

/// A stream title that says nothing about the language: blank, or only dub,
/// codec and channel words ("Dublaj", "Dub · AAC 5.1").
fn neutral_title(t: &str) -> bool {
    const PLAIN: [&str; 26] = ["dublaj", "dublajlı", "dublajli", "dub", "dubbed", "ses", "audio", "track", "iz", "stereo", "mono", "surround", "aac", "ac3", "eac3", "dd", "ddp", "dts", "opus", "mp3", "flac", "truehd", "atmos", "ch", "default", "main"];
    let t = t.replace('İ', "i").to_lowercase();
    t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).all(|w| PLAIN.contains(&w) || w.chars().all(|c| c.is_ascii_digit()))
}

/// What a provider's or file's text says about audio.
struct Named {
    turkish: bool,
    dub: bool,
    sub: bool,
    /// Names another language: contradicts a Turkish claim in the same text.
    other: bool,
    /// Says "dub" in Turkish ("Dublaj"): the label itself is Turkish.
    turkish_word: bool,
    original: bool,
}

/// Negative audio evidence. A mixed card may still expose a Turkish rendition.
/// For movie/episode names avoid interpreting a title such as "The English"
/// as a language unless it explicitly describes the audio.
pub(crate) fn excludes_dub(text: &str, link: bool) -> bool {
    let n = Named::of(text);
    let lower = text.replace('İ', "i").to_lowercase();
    let audio = lower.split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "ses" | "audio"));
    // "Dublaj & Altyazı": the Turkish word for dub names the language as
    // well as "Türkçe Dublaj" does; a subtitle mention next to it is a mixed
    // card, not a subtitle-only one.
    let mixed = (n.turkish || n.turkish_word) && n.dub && !n.other;
    !mixed && (n.sub || (n.original && (link || audio || lower.contains("orijinal") || lower.contains("orjinal")))
        || (n.other && (link || audio || n.dub)))
}

impl Named {
    fn of(t: &str) -> Self {
        // "İ" lowercases to "i" + a combining dot: folded first.
        let t = t.replace('İ', "i").to_lowercase();
        let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let has = |w: &[&str]| words.iter().any(|x| w.contains(x));
        Self {
            turkish: t.contains("türkçe") || t.contains("turkce") || t.contains("turkish") || has(&["tr", "tur", "türk", "turk"]),
            dub: t.contains("dublaj") || has(&["dub", "dubbed", "dublajlı", "dublajli"]),
            sub: t.contains("altyaz") || t.contains("subtitle")
                || words.windows(2).any(|w| w[0] == "alt" && w[1].starts_with("yaz"))
                || has(&["sub", "subbed", "subs", "trsub", "subtr", "tursub", "trsubs"]),
            original: has(&["original", "orijinal", "orjinal", "özgün"]),
            other: has(&["english", "ingilizce", "japanese", "japonca", "korean", "korece", "german", "almanca", "french", "fransızca", "spanish", "ispanyolca", "russian", "rusça", "eng", "jpn", "kor", "ger", "fre", "spa", "rus"]),
            turkish_word: t.contains("dublaj"),
        }
    }
}

/// Whether a track title indicates commentary or audio description rather than the main dub.
pub(crate) fn is_commentary(title: &str) -> bool {
    let low = title.replace('İ', "i").to_lowercase();
    ["commentary", "yorum", "descriptive", "betimleme", "audio description"]
        .iter()
        .any(|w| low.contains(w))
}

/// Where a dub source stands before it is read (Operation 05F), best first:
/// 0 separate audio named Turkish, 1 a stream tagged Turkish, 2 a dub by
/// name, 3 language unknown. Equal tiers: cheaper transfer first (callers).
pub fn tier(lang: &Lang, audio_only: bool) -> u8 {
    if audio_only && lang.named_turkish() {
        0
    } else if lang.turkish() {
        1
    } else if lang.maybe_turkish() {
        2
    } else {
        3
    }
}

// ───────────────────────────── Candidates ─────────────────────────────

/// Where a dub can come from, in the order Operation 05 prefers them.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    /// A Turkish track inside the playing video: no fusion needed.
    Embedded { aid: i64 },
    /// A separate audio track the provider attached to the playing link.
    ProviderTrack,
    /// Another link of the same episode (another release of the same work).
    OtherLink { link: usize },
    /// The same episode in another plugin (Operation 05B).
    OtherProvider,
    /// A file the user picked.
    LocalFile,
}

impl Origin {
    const fn rank(&self) -> u8 {
        match self {
            Self::Embedded { .. } => 0,
            Self::ProviderTrack => 1,
            Self::OtherLink { .. } => 2,
            Self::OtherProvider => 3,
            Self::LocalFile => 4,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub origin: Origin,
    pub ctx: HttpCtx,
    pub title: String,
    pub lang: Lang,
    /// Known to carry no picture (audio-only file or track).
    pub audio_only: bool,
    /// Whether its host served byte ranges (seeking), when measured or hinted.
    pub seek_ok: Option<bool>,
    /// Failed to open earlier in this episode.
    pub failed: bool,
    pub isolation: Result<(), Refusal>,
}

/// What reading a candidate would cost, as known before reading it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Access {
    /// A verified map of it is held (Verified Sync Memory): no read at all.
    pub held: bool,
    /// Its host stalled a read earlier in this run.
    pub stalled: bool,
}

/// Cheap metadata pre-selection: what may be analysed at all, best first, at
/// most `max`. Picture size, duration and frame rate are not evidence of a
/// match and play no part. A refused or failed source, or another link with no
/// hint of Turkish audio, is never analysed automatically. A provider's own
/// audio track carries no language at all (CloudStream `AudioFile`), so it is
/// analysed and shown as "Dil bilinmiyor"; the analysis rejects it when its
/// dialogue is the video's own.
///
/// Within one trust class, access cost decides: `cost(c)` says whether a
/// verified map of it is held (no read at all) and whether its host stalled
/// earlier in this run (tried later, never dropped: a timeout is no evidence).
pub fn preselect(cands: &[Candidate], max: usize, cost: &dyn Fn(&Candidate) -> Access) -> Vec<usize> {
    let mut ok: Vec<usize> = (0..cands.len()).filter(|&i| {
        let c = &cands[i];
        c.isolation.is_ok() && !c.failed && (c.lang.maybe_turkish() || c.origin == Origin::ProviderTrack) && !matches!(c.origin, Origin::Embedded { .. } | Origin::LocalFile)
    }).collect();
    ok.sort_by_key(|&i| {
        let c = &cands[i];
        let a = cost(c);
        (tier(&c.lang, c.audio_only), !c.lang.named_turkish(), c.lang.dub_without_turkish(), !a.held, a.stalled, !c.audio_only, match c.seek_ok { Some(true) => 0u8, None => 1, Some(false) => 2 }, c.origin.rank(), i)
    });
    ok.truncate(max);
    ok
}

/// The provider's separate audio tracks of a link (`"audioTracks"`, forwarded by
/// the compat agent), each with only its own headers and referrer, checked as
/// a link's are (`stream_caps::link_headers`). A track with a header HTTP
/// cannot carry is left out: its required context cannot be given.
/// Old engines send none.
pub fn provider_tracks(link: &serde_json::Value) -> Vec<HttpCtx> {
    link.get("audioTracks")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|t| {
                    let url = t.get("url")?.as_str()?.trim();
                    if url.is_empty() {
                        return None;
                    }
                    let referer = t.get("referer").and_then(serde_json::Value::as_str).unwrap_or("");
                    let h = crate::services::stream_caps::link_headers(t.get("headers").and_then(serde_json::Value::as_object), referer);
                    if !h.rejected.is_empty() {
                        tracing::warn!(names = ?h.rejected, host = %crate::services::stream_caps::host_of(url), "audio track: headers HTTP cannot carry, track left out");
                        return None;
                    }
                    Some(HttpCtx::from_lines(url, &h.lines, h.referer.as_deref()))
                })
                .collect()
        })
        .unwrap_or_default()
}

// ──────────────────────────────── Plan ────────────────────────────────

/// What the anchors allow for playback.
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// One constant offset explains every retained anchor: `t_dub = t_video + offset`.
    Offset { offset: f64, matched: usize, max_error: f64, from: f64, to: f64 },
    /// The dub runs at another speed (e.g. 25 vs 23.976 fps). mpv's audio
    /// filter chain cannot remap seeks, so this is reported, not played.
    Tempo { rate: f64, offset: f64 },
    /// The anchors disagree (another cut, a missing scene, or a wrong match),
    /// or one was rejected: a global offset would hide the difference.
    Conflicting,
    /// Not enough independent matches.
    Insufficient,
}

/// Target sync error for verified anchors (Operation 05: 20–40 ms).
pub const TOLERANCE: f64 = 0.040;

/// Fit the anchors (`source` = video time, `target` = dub time). `max_gap`
/// bounds the unobserved stretch between anchors.
pub fn plan(anchors: &[Anchor], max_gap: f64) -> Plan {
    match Timeline::fit(anchors, TOLERANCE, max_gap) {
        Ok(t) => {
            let e = t.evidence();
            let (from, to) = anchors.iter().fold((f64::INFINITY, 0.0_f64), |(a, b), p| (a.min(p.source), b.max(p.source)));
            if e.rejected > 0 {
                Plan::Conflicting
            } else if t.rate() == 1.0 {
                Plan::Offset { offset: t.offset(), matched: e.matched, max_error: e.max_error, from, to }
            } else {
                Plan::Tempo { rate: t.rate(), offset: t.offset() }
            }
        }
        Err(FitError::ConflictingEvidence) => Plan::Conflicting,
        Err(FitError::InsufficientEvidence | FitError::UnsupportedGap | FitError::InvalidInput) => Plan::Insufficient,
    }
}

/// How far a measured speed may sit from a standard conversion's.
pub const SPEED_TOLERANCE: f64 = 0.004;

/// Whether `rate` (dub time per video second) is a PAL↔film conversion:
/// 23.976 or 24 fps against 25, either way.
pub fn standard_speed(rate: f64) -> bool {
    const NTSC_FILM: f64 = 24000.0 / 1001.0;
    [NTSC_FILM / 25.0, 24.0 / 25.0, 25.0 / NTSC_FILM, 25.0 / 24.0].iter().any(|r| (rate - r).abs() <= SPEED_TOLERANCE)
}

/// What a finished analysis allows.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Enough independent anchors over enough of the runtime: may be applied
    /// automatically.
    Verified { offset: f64, matched: usize, max_error: f64 },
    /// One offset fits, but on thin evidence: the user decides.
    Weak { offset: f64, matched: usize },
    /// The candidate's picture matched the playing one around the playback
    /// position at one constant offset (Live Visual Sync); nothing away from
    /// it confirmed it yet: the user decides.
    Visual { offset: f64, windows: usize, span: f64 },
    /// Matched at another speed. `offset`: the picture's lock on the main
    /// clock (candidate time `(t + offset) * rate`), known only when the
    /// picture measured the speed; with it the row is playable by hand
    /// through the bridge's speed correction; by itself only as a proven
    /// standard conversion when no same-speed dub plays.
    Tempo { rate: f64, offset: Option<f64> },
    /// Matched in parts only, or the parts disagree: another cut.
    OtherEdit,
    /// Its dialogue is the video's own: not a dub.
    SameAudio,
    /// Windows compared and none lined up.
    NotFound,
    /// Reads failed, windows were silent, or only windows around the
    /// playback position were compared: no claim either way.
    Inconclusive,
}

impl Verdict {
    /// `audio`: windows whose whole mix matched the original's, and windows
    /// whose timing matched with different dialogue (mode B; `(0, _)` in A).
    /// `anchors`/`windows`: timed windows and all analysed windows.
    pub fn of(plan: &Plan, audio: (usize, usize), anchors: usize, windows: usize, duration: f64) -> Self {
        let (same, differs) = audio;
        // The original's own audio only when nothing contradicts it: shared
        // music beside differing dialogue is a dub with a common score.
        if same >= 2 && differs == 0 {
            return Self::SameAudio;
        }
        match *plan {
            Plan::Offset { offset, matched, max_error, from, to } => {
                // Three anchors over at least 40 % of the runtime, no window left
                // unexplained, and differing dialogue heard more than once when
                // some windows sounded identical.
                if matched >= 3 && to - from >= 0.4 * duration && anchors == windows && (same == 0 || differs >= 2) {
                    Self::Verified { offset, matched, max_error }
                } else {
                    Self::Weak { offset, matched }
                }
            }
            // The audio's own offset is in another clock: not reused.
            Plan::Tempo { rate, .. } => Self::Tempo { rate, offset: None },
            Plan::Conflicting => Self::OtherEdit,
            // Some windows matched, some did not, and none disagreed on the
            // offset (that is `Conflicting`): a silent or noisy window is no
            // evidence of another cut, and too few anchors for a plan say
            // nothing either way.
            Plan::Insufficient if anchors > 0 => Self::Inconclusive,
            Plan::Insufficient => Self::NotFound,
        }
    }

    pub const fn verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// One file holding the video's own language and the dub: `same` is the
    /// own-language stream matched dialogue to dialogue (mode A), `dub` the
    /// dub stream's own result and `dub_offsets` its anchors' offsets. The
    /// map carries over only where the dub's anchors agree with it (one
    /// timeline in fact, not by assumption); with none, the user decides.
    /// `None`: the dub's own result stands.
    pub fn same_file(same: &Self, dub: &Self, dub_offsets: &[f64]) -> Option<Self> {
        const AGREE: f64 = 0.060;
        let Self::Verified { offset, matched, max_error } = *same else { return None };
        if !matches!(dub, Self::Weak { .. } | Self::NotFound | Self::Inconclusive) {
            return None;
        }
        Some(if !dub_offsets.is_empty() && dub_offsets.iter().all(|o| (o - offset).abs() <= AGREE) { Self::Verified { offset, matched, max_error } } else { Self::Weak { offset, matched } })
    }

    pub fn text(&self) -> String {
        match self {
            Self::Verified { offset, matched, max_error } => format!("Doğrulandı · {matched} eşleşme · ofset {offset:+.3} s · en büyük sapma {:.0} ms", max_error * 1000.0),
            Self::Weak { offset, matched } => format!("Zayıf eşleşme · {matched} nokta · ofset {offset:+.3} s · elle onay gerekli"),
            Self::Visual { offset, windows, span } => format!("Geçici yerel eşleşme · {windows} pencere, {span:.0} s · ofset {offset:+.3} s"),
            Self::Tempo { rate, offset: Some(offset) } => format!("Hız farkı ×{rate:.4} · ofset {offset:+.3} s · uzakta doğrulanamadı · ses hızı düzeltilerek elle uygulanabilir"),
            Self::Tempo { rate, offset: None } => format!("Hız farkı ×{rate:.4} (ör. 25/23,976 fps) · ofset bilinmiyor · desteklenmiyor"),
            Self::OtherEdit => "Farklı kurgu ya da eksik sahne · desteklenmiyor".into(),
            Self::SameAudio => "Diyalog videonun kendisiyle aynı · dublaj değil".into(),
            Self::NotFound => "Eşleşme yok".into(),
            Self::Inconclusive => "Yetersiz kanıt · okuma, sessizlik ya da kapsam (eşleşmeme kanıtı değil)".into(),
        }
    }
}

/// Analysis windows (video seconds) spread over the runtime, away from the
/// first and last minutes where intros, recaps and credits repeat.
pub fn windows(duration: f64, n: usize, len: f64) -> Vec<f64> {
    if !(duration.is_finite() && duration > len * 2.0) || n == 0 {
        return Vec::new();
    }
    let lo = (duration * 0.08).max(30.0_f64.min(duration * 0.2));
    let hi = (duration * 0.92).min(duration - len - 30.0_f64.min(duration * 0.1));
    if hi <= lo {
        return vec![(duration - len) / 2.0];
    }
    (0..n).map(|i| lo + (hi - lo) * (i as f64 + 0.5) / n as f64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_speeds_are_the_pal_film_conversions() {
        for r in [23.976 / 25.0, 24.0 / 25.0, 25.0 / 23.976, 25.0 / 24.0, 0.9590, 1.0427] {
            assert!(standard_speed(r), "{r}");
        }
        for r in [1.0, 24.0 / 23.976, 0.82, 0.95, 1.05, f64::NAN] {
            assert!(!standard_speed(r), "{r}");
        }
    }

    fn ctx(url: &str, h: &[(&str, &str)]) -> HttpCtx {
        HttpCtx::from_pairs(url, h.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())), None)
    }

    #[test]
    fn mixed_turkish_dub_label_with_subtitle_is_not_excluded() {
        for keep in ["Dublaj & Altyazı", "Türkçe Dublaj / Altyazılı", "Dublaj | Altyazı", "TR Dublaj + Altyazı"] {
            assert!(!excludes_dub(keep, false) && !excludes_dub(keep, true), "{keep}");
        }
        for drop in ["Türkçe Altyazılı", "Altyazı", "English Dub & Altyazı", "Orijinal Ses"] {
            assert!(excludes_dub(drop, true), "{drop}");
        }
    }

    #[test]
    fn origin_normalises_port_and_case() {
        assert_eq!(origin("https://CDN.example.com/a.m3u8?x=1").as_deref(), Some("https://cdn.example.com:443"));
        assert_eq!(origin("http://u:p@h.example:8080/x").as_deref(), Some("http://h.example:8080"));
        assert_eq!(origin("C:\\a.mka"), None);
    }

    #[test]
    fn isolation_blocks_only_credentials() {
        let main = ctx("https://v.example/x.m3u8", &[("Cookie", "s=1"), ("Referer", "https://site.example/")]);
        // Same origin: the cookie goes where it belongs.
        assert_eq!(isolation(&main, &ctx("https://v.example/a.m4a", &[])), Ok(()));
        assert_eq!(isolation(&main, &ctx("https://v.example/a.m4a", &[("Cookie", "s=1")])), Ok(()));
        // Another host would receive the video's cookie.
        assert_eq!(isolation(&main, &ctx("https://other.example/a.m4a", &[])), Err(Refusal::CredentialLeak));
        // The track's own credential cannot be sent without the video's context.
        assert_eq!(isolation(&main, &ctx("https://v.example/a.m4a", &[("Authorization", "t")])), Err(Refusal::NeedsOwnContext));
        // No credentials: another server is fine with the video's own
        // harmless headers; a harmless header of the track's own is not sent
        // (`playback_ctx`) and is no reason to refuse it unseen.
        let plain = ctx("https://v.example/x.m3u8", &[("Referer", "https://site.example/"), ("User-Agent", "u")]);
        assert_eq!(isolation(&plain, &ctx("https://other.example/a.m4a", &[])), Ok(()));
        assert_eq!(isolation(&plain, &ctx("https://other.example/a.m4a", &[("Referer", "https://site.example/")])), Ok(()));
        assert_eq!(isolation(&plain, &ctx("https://other.example/a.m4a", &[("Referer", "https://dub.example/")])), Ok(()));
        assert_eq!(isolation(&plain, &ctx("https://other.example/a.m4a", &[("User-Agent", "other")])), Ok(()));
        assert_eq!(isolation(&ctx("C:\\v.mkv", &[]), &ctx("https://a.example/d.mka", &[("Referer", "r")])), Ok(()));
        assert_eq!(isolation(&ctx("C:\\v.mkv", &[]), &ctx("https://a.example/d.mka", &[])), Ok(()));
        assert_eq!(isolation(&plain, &ctx("https://other.example/a.m4a", &[("X-Auth-Token", "k")])), Err(Refusal::NeedsOwnContext));
        assert!(sensitive("X-API-Key") && sensitive("cookie") && !sensitive("Referer") && !sensitive("User-Agent") && !sensitive("Origin"));
        // Local files send nothing; other schemes are refused.
        assert_eq!(isolation(&main, &ctx("D:\\dub.mka", &[])), Ok(()));
        assert_eq!(isolation(&main, &ctx("ftp://x/a.mka", &[])), Err(Refusal::Scheme));
        assert_eq!(isolation(&main, &ctx("\\\\nas\\a.mka", &[])), Err(Refusal::Scheme));
    }

    /// Probe, analysis, reference and `audio-add` use one context: on the
    /// video's origin its headers, elsewhere the candidate's own, and never
    /// the video's credentials to another origin.
    #[test]
    fn candidate_context_is_what_mpv_sends() {
        let plain = ctx("https://v.example/x.m3u8", &[("Referer", "https://site.example/"), ("User-Agent", "u")]);
        let p = playback_ctx(&plain, &ctx("https://other.example/a.m4a", &[])).unwrap();
        assert_eq!(p.url, "https://other.example/a.m4a");
        assert!(p.headers.is_empty(), "the video's Referer is not another server's");
        assert_eq!(isolation(&plain, &p), Ok(()), "apply re-checks the same context");
        assert_eq!(playback_ctx(&plain, &ctx("https://v.example/a.m4a", &[])).unwrap().headers, plain.headers, "same origin");
        let cred = ctx("https://v.example/x.m3u8", &[("Cookie", "s=1")]);
        assert_eq!(playback_ctx(&cred, &ctx("https://other.example/a.m4a", &[])), Err(Refusal::CredentialLeak));
        assert_eq!(playback_ctx(&cred, &ctx("https://v.example/a.m4a", &[])).unwrap().headers["cookie"], "s=1");
        // A track's own Referer/User-Agent (RecTV) is what it goes out with.
        let dub = ctx("https://other.example/a.m3u8", &[("Referer", "https://dub.example/"), ("User-Agent", "d")]);
        assert_eq!(playback_ctx(&plain, &dub).unwrap().headers, dub.headers);
        let local = playback_ctx(&cred, &ctx("D:\\dub.mka", &[])).unwrap();
        assert!(local.headers.is_empty(), "a local file sends nothing");
    }

    /// The video's own external track keeps the video's headers (under its
    /// own) on any origin; its cookie stays on the video's.
    #[test]
    fn companion_track_and_same_origin_keep_the_videos_headers() {
        let main = ctx("https://v.example/x.m3u8", &[("Referer", "https://site.example/"), ("Cookie", "s=1")]);
        let near = companion_ctx(&main, ctx("https://v.example/a.m4a", &[]));
        assert_eq!(near.headers, main.headers);
        assert!(!loopback::wanted(&main, &near));
        let far = companion_ctx(&main, ctx("https://cdn.example/a.m4a", &[("Referer", "https://dub.example/")]));
        assert_eq!(far.headers.len(), 1);
        assert_eq!(far.headers["referer"], "https://dub.example/");
        let plain = ctx("https://v.example/x.m3u8", &[("Referer", "https://site.example/")]);
        let far = companion_ctx(&plain, ctx("https://cdn.example/a.m4a", &[]));
        assert!(!loopback::wanted(&plain, &far), "mpv already sends exactly this set");
        assert_eq!(playback_ctx(&plain, &far).unwrap().headers, plain.headers);
        assert_eq!(loopback::upstream_headers(&plain, &far), plain.headers);
        let same = ctx("https://v.example/a.m4a", &[]);
        assert!(!loopback::wanted(&plain, &same));
        assert_eq!(playback_ctx(&plain, &same).unwrap().headers, plain.headers);
        assert_eq!(companion_ctx(&plain, ctx("D:\\dub.mka", &[])).headers.len(), 0);
    }

    #[test]
    fn referer_and_lines_fold_into_one_context() {
        let a = HttpCtx::from_lines("https://v.example/", &["Origin: https://o.example".into(), "X-Bad".into()], Some("https://r.example/"));
        assert_eq!(a.headers.len(), 2);
        assert_eq!(a.headers["referer"], "https://r.example/");
        assert_eq!(a.headers["origin"], "https://o.example");
    }

    #[test]
    fn delays_compose_and_fusion_part_rebases_exactly() {
        let user = 0.3;
        let vision = 0.09;
        let off = 2.5;
        let on = mpv_delay(user, vision, delay_for_offset(off));
        assert!((on - (0.3 - 0.09 - 2.5)).abs() < 1e-12);
        // User nudges while fusion is on, then fusion goes off: user's delay stays.
        let off_again = rebase_fusion(on, delay_for_offset(off), 0.0);
        assert!((off_again - mpv_delay(user, vision, 0.0)).abs() < 1e-12);
        // Vision's own rebase keeps Fusion's part.
        let moved = crate::services::vision::rebase_audio_delay(on, vision, 0.12);
        assert!((moved - mpv_delay(user, 0.12, -off)).abs() < 1e-12);
    }

    #[test]
    fn title_alone_is_not_a_language() {
        assert!(Lang::of("tur", "").turkish());
        let t = Lang::of("", "Türkçe Dublaj");
        assert!(!t.turkish() && t.maybe_turkish());
        assert!(t.label().starts_with("Başlık Türkçe sesi belirtiyor"));
        assert!(Lang::of("", "Dublaj").label().starts_with("Dil belirsiz"));
        assert!(!Lang::of("", "Server 2").maybe_turkish());
        assert!(!Lang::of("eng", "Dublaj").maybe_turkish(), "a tag outranks a title");
        assert_eq!(Lang::of("", ""), Lang::Unknown);
    }

    fn cand(origin: Origin, lang: Lang, audio_only: bool, seek: Option<bool>) -> Candidate {
        Candidate { origin, ctx: HttpCtx::default(), title: String::new(), lang, audio_only, seek_ok: seek, failed: false, isolation: Ok(()) }
    }

    #[test]
    fn preselect_orders_by_origin_language_cost_and_caps_at_three() {
        let none = |_: &Candidate| Access::default();
        let dub = || Lang::TitleOnly("Dublaj".into());
        let mut c = vec![
            cand(Origin::OtherLink { link: 0 }, dub(), false, Some(false)),
            cand(Origin::OtherLink { link: 1 }, dub(), false, Some(true)),
            cand(Origin::ProviderTrack, dub(), true, None),
            cand(Origin::OtherLink { link: 2 }, Lang::Unknown, false, Some(true)),
            cand(Origin::OtherLink { link: 3 }, Lang::Tagged("tr".into()), false, None),
            cand(Origin::OtherLink { link: 4 }, dub(), false, Some(true)),
            cand(Origin::Embedded { aid: 2 }, Lang::Tagged("tr".into()), false, None),
        ];
        c[5].isolation = Err(Refusal::CredentialLeak);
        // B (a tagged Turkish stream), then the "Dublaj" ones: separate audio, then seekable.
        assert_eq!(preselect(&c, 3, &none), vec![4, 2, 1]);
        c[1].failed = true;
        assert_eq!(preselect(&c, 3, &none), vec![4, 2, 0]);
        // A provider track without any language is still a candidate, but last (D).
        c[2].lang = Lang::Unknown;
        assert_eq!(preselect(&c, 3, &none), vec![4, 0, 2]);
        // A: separate audio named Turkish, ahead of everything.
        c.push(cand(Origin::OtherLink { link: 5 }, Lang::of("", "Türkçe Dublaj"), true, None));
        assert_eq!(preselect(&c, 3, &none)[0], 7);
        // Same class: a held map first, a host that stalled last.
        let d = vec![
            cand(Origin::OtherLink { link: 0 }, dub(), false, Some(true)),
            cand(Origin::OtherLink { link: 1 }, dub(), false, Some(true)),
            cand(Origin::OtherLink { link: 2 }, dub(), false, Some(true)),
        ];
        let cost = |c: &Candidate| Access { held: c.origin == Origin::OtherLink { link: 2 }, stalled: c.origin == Origin::OtherLink { link: 0 } };
        assert_eq!(preselect(&d, 3, &cost), vec![2, 1, 0]);
        // A "Multi-Dub" label with no Turkish signal goes behind a Turkish
        // "Dublaj", even when it is held and seekable; "English Dub" is no hint.
        let mut m = d.clone();
        m[2].lang = Lang::of("", "Multi-Dub");
        m.push(cand(Origin::OtherLink { link: 3 }, Lang::of("", "English Dub"), false, Some(true)));
        assert_eq!(preselect(&m, 4, &cost), vec![1, 0, 2]);
        // Never across classes: a tagged stream stays ahead of a held "Dublaj".
        let mut e = d.clone();
        e[0].lang = Lang::Tagged("tr".into());
        assert_eq!(preselect(&e, 3, &cost)[0], 0);
    }

    #[test]
    fn a_same_file_map_carries_over_only_where_the_dub_agrees() {
        let en = Verdict::Verified { offset: 1.5, matched: 4, max_error: 0.02 };
        assert!(matches!(Verdict::same_file(&en, &Verdict::Inconclusive, &[1.57]), Some(Verdict::Weak { .. })));
        assert_eq!(Verdict::same_file(&en, &Verdict::Inconclusive, &[1.52]), Some(en.clone()));
        assert_eq!(Verdict::same_file(&en, &Verdict::NotFound, &[]), Some(Verdict::Weak { offset: 1.5, matched: 4 }));
        assert_eq!(Verdict::same_file(&en, &Verdict::Weak { offset: 9.0, matched: 1 }, &[9.0]), Some(Verdict::Weak { offset: 1.5, matched: 4 }), "separately muxed: another timeline");
        assert_eq!(Verdict::same_file(&en, &Verdict::OtherEdit, &[1.5]), None, "another cut stays one");
        assert_eq!(Verdict::same_file(&Verdict::Weak { offset: 1.5, matched: 2 }, &Verdict::NotFound, &[1.5]), None, "thin own-language evidence");
        let tr = Verdict::Verified { offset: 3.0, matched: 3, max_error: 0.01 };
        assert_eq!(Verdict::same_file(&en, &tr, &[3.0]), None);
    }

    #[test]
    fn turkish_evidence_from_tags_and_text() {
        for t in ["Türkçe Dublaj", "TÜRKÇE DUBLAJ", "Turkce Dublaj", "Turkish Dub", "TR", "tr-TR", "TUR · Dublaj", "TÜRKİYE DUBLAJ TR", "Türkçe"] {
            assert!(Lang::of("", t).named_turkish() && Lang::of("", t).maybe_turkish(), "{t}");
        }
        // A bare dub label says nothing about the language: the user decides.
        assert!(Lang::of("", "Dublaj").maybe_turkish() && !Lang::of("", "DUBLAJ").named_turkish());
        // Dub labels without any Turkish signal: weakest hint, or none at all.
        for t in ["Multi-Dub", "Dub", "DUBBED", "Multi Dub 5.1"] {
            assert!(Lang::of("", t).maybe_turkish() && Lang::of("", t).dub_without_turkish(), "{t}");
        }
        for t in ["Dublaj", "Türkçe Dublaj", "TR Dub", "Multi-Dub TR", "Türkçe"] {
            assert!(!Lang::of("", t).dub_without_turkish(), "{t}");
        }
        for t in ["English Dub", "Japanese Dub", "Rus Dublaj"] {
            assert!(!Lang::of("", t).maybe_turkish(), "{t}");
        }
        assert!(Lang::of("", "Türkçe Dublaj · English").maybe_turkish());
        // Turkish subtitles are not Turkish audio; a real tag outranks any text.
        for t in ["Türkçe Altyazılı", "TR Sub", "Turkish Subtitles", "TÜRKÇE ALTYAZI"] {
            assert!(!Lang::of("", t).maybe_turkish() && !Lang::of("", t).named_turkish(), "{t}");
        }
        assert!(!Lang::of("eng", "Türkçe Dublaj").maybe_turkish() && !Lang::of("eng", "Türkçe Dublaj").named_turkish());
        let turkish_label = Lang::of("", "Türkçe Dublaj");
        assert!(turkish_label.identifies_untagged("", true));
        assert!(!turkish_label.identifies_untagged("Original English", true));
        assert!(!turkish_label.identifies_untagged("", false));
        // Operation 05: one untagged stream with a neutral title, the provider
        // explicitly naming Turkish dub.
        for t in ["Dublaj", "DUBLAJ", "Dub · AAC 5.1", "Dublaj 2.0", " "] {
            assert!(turkish_label.names_untagged(t) && turkish_label.identifies_untagged(t, true), "{t}");
            assert!(!turkish_label.identifies_untagged(t, false), "several streams: {t}");
        }
        // Negative: a bare provider "Dublaj", a subtitle label, conflicting language.
        assert!(!Lang::of("", "Dublaj").identifies_untagged("Dublaj", true));
        assert!(!Lang::of("", "Türkçe Altyazılı").identifies_untagged("Dublaj", true));
        assert!(!Lang::of("", "English Dub").identifies_untagged("", true));
        assert!(!Lang::of("", "Türkçe Dublaj · English").named_turkish());
        for t in ["English", "Original", "Orijinal ses", "Altyazı", "Commentary", "Japanese Dub", "Rus Dublaj"] {
            assert!(!turkish_label.names_untagged(t) && !turkish_label.identifies_untagged(t, true), "{t}");
        }
        // The stream's own Turkish title stands without the provider.
        assert!(Lang::Unknown.identifies_untagged("Türkçe Dublaj", false));
        assert!(!Lang::of("", "English Dub · TR Sub").named_turkish());
        assert!(!Lang::of("swe", "Türkçe Dublaj").named_turkish());
        assert!(Lang::of("tur", "").named_turkish() && Lang::of("tr-TR", "").turkish());
        assert_eq!(tier(&Lang::of("", "Türkçe Dublaj"), true), 0);
        assert_eq!(tier(&Lang::of("tur", ""), false), 1);
        assert_eq!(tier(&Lang::of("", "Dublaj"), true), 2);
        assert_eq!(tier(&Lang::Unknown, true), 3);
    }

    fn a(s: f64, t: f64) -> Anchor {
        Anchor { source: s, target: t }
    }

    #[test]
    fn provider_tracks_keep_only_their_own_headers() {
        let l = serde_json::json!({"url": "https://v/x", "headers": {"Cookie": "a"}, "audioTracks": [
            {"url": "https://a/tr.m4a", "headers": {"Referer": "https://a/"}}, {"url": ""}, {"headers": {}},
            {"url": "https://a/inj.m4a", "headers": {"X-Inject": "a\r\nCookie: stolen"}},
            {"url": "https://a/ref.m4a", "referer": "https://field.example/", "headers": {"X-Num": 5}}]});
        let t = provider_tracks(&l);
        assert_eq!(t.len(), 2, "a header HTTP cannot carry drops the track");
        assert_eq!(t[0].url, "https://a/tr.m4a");
        assert_eq!(t[0].headers.len(), 1);
        assert_eq!(t[0].headers["referer"], "https://a/");
        assert_eq!(t[1].headers["referer"], "https://field.example/");
        assert_eq!(t[1].headers["x-num"], "5");
        assert!(provider_tracks(&serde_json::json!({"url": "x"})).is_empty());
    }

    fn tr(id: i64, ff: Option<i64>, lang: &str, codec: &str, ch: i64) -> crate::services::tracks::TrackInfo {
        crate::services::tracks::TrackInfo { id, track_type: "audio".into(), title: String::new(), lang: lang.into(), selected: false, forced: false, external: true, external_filename: String::new(), codec: codec.into(), channels: String::new(), channel_count: ch, ff_index: ff }
    }

    #[test]
    fn analysed_stream_is_the_one_played() {
        let a = |i, l: Option<&str>, c: &str, ch| sync::AudioInfo { index: i, lang: l.map(Into::into), channels: ch, codec: c.into(), ..Default::default() };
        // English first, Turkish second: never "the first new track".
        let added = [tr(3, Some(1), "eng", "aac", 2), tr(4, Some(2), "tur", "eac3", 6)];
        assert_eq!(match_track(&added, Some(&a(2, Some("tur"), "eac3", 6)), 2), Some(4));
        assert_eq!(match_track(&added, Some(&a(1, Some("eng"), "aac", 2)), 2), Some(3));
        // Same index, different metadata: not the analysed stream.
        assert_eq!(match_track(&added, Some(&a(2, Some("tur"), "aac", 2)), 2), None);
        // Index moved (HLS rendition): the unique tagged match.
        let moved = [tr(5, Some(7), "eng", "aac", 2), tr(6, Some(8), "tur", "aac", 2)];
        assert_eq!(match_track(&moved, Some(&a(2, Some("tur"), "aac", 2)), 2), Some(6));
        // Untagged and moved among several: ambiguous.
        let un = [tr(5, Some(7), "", "aac", 2), tr(6, Some(8), "", "aac", 2)];
        assert_eq!(match_track(&un, Some(&a(1, None, "aac", 2)), 2), None);
        assert_eq!(match_track(&un, Some(&a(8, None, "aac", 2)), 2), Some(6));
        // A missing ff-index cannot turn the one unlabelled stream of the right
        // codec into the Turkish stream that was probed.
        assert_eq!(match_track(&[tr(9, Some(3), "", "aac", 2)], Some(&a(2, Some("tur"), "aac", 2)), 2), None);
        // A single-stream source.
        assert_eq!(match_track(&[tr(9, Some(0), "", "aac", 2)], Some(&a(0, None, "aac", 2)), 1), Some(9));
        assert_eq!(match_track(&[tr(9, Some(3), "", "aac", 2)], Some(&a(0, None, "aac", 2)), 1), Some(9));
        assert_eq!(match_track(&un, None, 1), None);
    }

    #[test]
    fn subtitles_are_not_a_dub_hint() {
        assert!(!Lang::of("", "Türkçe Altyazılı").maybe_turkish());
        assert!(!Lang::of("", "TR Sub").maybe_turkish());
        assert!(Lang::of("", "Türkçe Dublaj").maybe_turkish());
        assert!(Lang::of("", "Dublaj + Altyazı").maybe_turkish());
        assert!(Lang::of("", "TR").maybe_turkish());
    }

    #[test]
    fn verdict_needs_spread_agreeing_evidence() {
        let off = |m, from, to| Plan::Offset { offset: 2.5, matched: m, max_error: 0.002, from, to };
        assert!(Verdict::of(&off(4, 46.0, 118.0), (0, 4), 4, 4, 150.0).verified());
        assert!(matches!(Verdict::of(&off(2, 46.0, 118.0), (0, 2), 2, 2, 150.0), Verdict::Weak { .. }));
        assert!(matches!(Verdict::of(&off(4, 46.0, 70.0), (0, 4), 4, 4, 150.0), Verdict::Weak { .. }), "coverage");
        assert!(matches!(Verdict::of(&off(4, 46.0, 118.0), (0, 4), 4, 6, 150.0), Verdict::Weak { .. }), "unexplained windows");
        assert_eq!(Verdict::of(&off(4, 46.0, 118.0), (4, 0), 4, 4, 150.0), Verdict::SameAudio);
        // Some windows matched, the rest silent or noisy, no offset disagrees:
        // no claim either way (a strong Visual Lock is not undone by it).
        assert_eq!(Verdict::of(&Plan::Insufficient, (0, 2), 2, 7, 150.0), Verdict::Inconclusive);
        // A real disagreement stays another cut.
        assert_eq!(Verdict::of(&Plan::Conflicting, (0, 3), 3, 7, 150.0), Verdict::OtherEdit);
        assert_eq!(Verdict::of(&Plan::Insufficient, (0, 0), 0, 7, 150.0), Verdict::NotFound);
        // One spread window matched and nothing else compared: too little,
        // not "no match".
        assert_eq!(Verdict::of(&Plan::Insufficient, (0, 1), 1, 1, 150.0), Verdict::Inconclusive);
        // Shared music (identical windows) beside differing dialogue: a dub.
        assert!(Verdict::of(&off(4, 46.0, 118.0), (2, 2), 4, 4, 150.0).verified());
        // Contradicting evidence is never a definite answer either way.
        assert!(matches!(Verdict::of(&off(4, 46.0, 118.0), (3, 1), 4, 4, 150.0), Verdict::Weak { .. }));
        assert!(matches!(Verdict::of(&off(3, 46.0, 118.0), (2, 1), 3, 3, 150.0), Verdict::Weak { .. }));
        assert!(matches!(Verdict::of(&Plan::Tempo { rate: 0.959, offset: 1.2 }, (0, 4), 4, 4, 150.0), Verdict::Tempo { .. }));
    }

    #[test]
    fn plan_accepts_constant_offset_only() {
        let off = [a(300.0, 302.51), a(900.0, 902.49), a(1500.0, 1502.50), a(2100.0, 2102.52)];
        match plan(&off, 700.0) {
            Plan::Offset { offset, matched, from, to, .. } => {
                assert!((offset - 2.505).abs() < 0.02, "{offset}");
                assert_eq!((matched, from, to), (4, 300.0, 2100.0));
            }
            p => panic!("{p:?}"),
        }
        // 25 / 23.976 fps: the dub runs 4.27 % faster.
        let r = 25.0 / 23.976;
        let tempo: Vec<Anchor> = [300.0, 900.0, 1500.0, 2100.0].iter().map(|&s| a(s, s / r + 1.0)).collect();
        assert!(matches!(plan(&tempo, 700.0), Plan::Tempo { rate, .. } if (rate - 1.0 / r).abs() < 1e-3));
        // A missing scene after the second anchor: two offsets.
        let cut = [a(300.0, 302.5), a(900.0, 902.5), a(1500.0, 1490.5), a(2100.0, 2090.5)];
        assert_eq!(plan(&cut, 700.0), Plan::Conflicting);
        // One wrong match among five is rejected, which still blocks a global offset.
        let one_bad = [a(300.0, 302.5), a(700.0, 702.5), a(1100.0, 1180.0), a(1500.0, 1502.5), a(1900.0, 1902.5)];
        assert_eq!(plan(&one_bad, 700.0), Plan::Conflicting);
        assert_eq!(plan(&off[..2], 700.0), Plan::Insufficient);
        assert_eq!(plan(&[a(300.0, 302.5), a(1500.0, 1502.5), a(2100.0, 2102.5)], 700.0), Plan::Insufficient, "gap too wide");
    }

    #[test]
    fn windows_avoid_the_edges() {
        let w = windows(2700.0, 4, 10.0);
        assert_eq!(w.len(), 4);
        assert!(w[0] > 216.0 && w[3] + 10.0 < 2700.0 - 216.0, "{w:?}");
        assert!(windows(15.0, 4, 10.0).is_empty());
    }
}
