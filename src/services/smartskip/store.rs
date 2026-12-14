//! What SmartSkip keeps on disk, all under `data_dir()/smartskip/`:
//!
//! - `fp-v1/<season>.json.gz`: head/tail fingerprints of a season's files
//!   (≤ 24 per season, the whole folder ≤ 4 MB, oldest season dropped first).
//! - `learned-v1.json`: segments found for an episode version, and the user's
//!   corrections (an undone auto-skip = that segment never auto-skips again),
//!   and per-series templates the user approved by pressing skip.
//! - `ids-v1.json`: title → IMDb id answers (found: 30 days, none: 1 day).
//!
//! Versioned file names: a format change starts over instead of misreading.

pub(crate) mod analysis;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::local::EpisodeFp;
use super::segment::{Confidence, Kind, Segment, Source};

const MAX_PER_SEASON: usize = 24;
const FP_BUDGET: u64 = 4 * 1024 * 1024;
const MAX_LEARNED: usize = 2000;
const MAX_WRONG: usize = 2000;
const MAX_SERIES: usize = 500;
/// Template entries kept per series (intro and recap shapes).
const PER_SERIES: usize = 6;
/// Episodes kept per template entry.
const MAX_EPS: usize = 8;
/// Distinct episodes whose skip the user approved before a template is offered.
pub const TEMPLATE_MIN: usize = 2;

fn root() -> PathBuf {
    crate::brand::data_dir().join("smartskip")
}

fn hash(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d.iter().take(10).map(|b| format!("{b:02x}")).collect()
}

// ───────────────────────────── fingerprints ─────────────────────────────

#[derive(Default, Serialize, Deserialize)]
struct SeasonFile {
    season: String,
    /// Oldest first.
    eps: Vec<EpisodeFp>,
}

fn season_path(season: &str) -> PathBuf {
    root().join("fp-v1").join(format!("{}.json.gz", hash(season)))
}

fn read_season(season: &str) -> SeasonFile {
    let read = || -> Option<SeasonFile> {
        let f = std::fs::File::open(season_path(season)).ok()?;
        let mut s = String::new();
        flate2::read::GzDecoder::new(f).take(16 * 1024 * 1024).read_to_string(&mut s).ok()?;
        let v: SeasonFile = serde_json::from_str(&s).ok()?;
        (v.season == season).then_some(v)
    };
    read().unwrap_or_else(|| SeasonFile { season: season.to_owned(), eps: Vec::new() })
}

/// The cached fingerprints of a season's files (any audio identity).
#[must_use]
pub fn season_fps(season: &str) -> Vec<EpisodeFp> {
    read_season(season).eps
}

/// File one more fingerprint under its season and keep the folder in budget.
pub fn put_fp(season: &str, fp: EpisodeFp) {
    put_in_season(season, season_fps(season), fp);
}

/// Stream workers already loaded this snapshot to splice the new chunk.
/// Return the exact post-eviction list, without decompressing it again.
pub(crate) fn put_in_season(season: &str, eps: Vec<EpisodeFp>, fp: EpisodeFp) -> Vec<EpisodeFp> {
    let mut s = SeasonFile { season: season.to_owned(), eps };
    let evicted = file_into(&mut s.eps, fp);
    if evicted > 0 {
        tracing::info!(evicted, cap = MAX_PER_SEASON, "smartskip: oldest season fingerprints dropped (per-season cap)");
    }
    let path = season_path(season);
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        let tmp = path.with_extension("tmp");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&tmp)?, flate2::Compression::default());
        gz.write_all(&serde_json::to_vec(&s).map_err(std::io::Error::other)?)?;
        gz.finish()?;
        std::fs::rename(&tmp, &path)
    };
    if let Err(e) = write() {
        tracing::debug!("smartskip: fingerprint cache write failed: {e}");
    }
    enforce_budget();
    s.eps
}

/// Replace this file's entry (same key and audio) and keep the newest
/// `MAX_PER_SEASON`; returns how many old ones were dropped.
fn file_into(eps: &mut Vec<EpisodeFp>, fp: EpisodeFp) -> usize {
    eps.retain(|e| !(e.key == fp.key && e.identity == fp.identity));
    eps.push(fp);
    let extra = eps.len().saturating_sub(MAX_PER_SEASON);
    eps.drain(..extra);
    extra
}

fn enforce_budget() {
    let Ok(rd) = std::fs::read_dir(root().join("fp-v1")) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort();
    for (_, len, p) in files {
        if total <= FP_BUDGET {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            tracing::info!(bytes = len, budget = FP_BUDGET, "smartskip: season fingerprints dropped (folder budget)");
            total -= len;
        }
    }
}

// ───────────────────────────── learned + corrections ─────────────────────────────

#[derive(Default, Serialize, Deserialize)]
struct Learned {
    /// content → segments found for it (each carries its own version).
    found: HashMap<String, (i64, Vec<Segment>)>,
    /// Auto-skips the user undid: (content, version, kind, start in 0.1 s).
    wrong: Vec<(String, String, Kind, i64)>,
    /// Series key → intro/recap shapes the user approved by pressing skip.
    #[serde(default)]
    series: HashMap<String, (i64, Vec<Approved>)>,
}

/// One intro/recap shape of a series: where it was when the user skipped it,
/// on which episodes (an episode counts once, however often it is replayed).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Approved {
    pub kind: Option<Kind>,
    pub start: f64,
    pub end: f64,
    pub duration: f64,
    pub eps: Vec<String>,
}

fn same_shape(a: &Approved, kind: Kind, start: f64, end: f64, duration: f64) -> bool {
    a.kind == Some(kind) && (a.start - start).abs() <= 5.0 && ((a.end - a.start) - (end - start)).abs() <= 5.0 && super::local::durations_compatible(a.duration, duration)
}

/// The user skipped `[start, end]` of `kind` on episode `content`: add it to
/// the series' shapes (running mean of the bounds).
pub fn approve_into(v: &mut Vec<Approved>, content: &str, kind: Kind, start: f64, end: f64, duration: f64) {
    if !matches!(kind, Kind::Intro | Kind::Recap) || !start.is_finite() || !end.is_finite() || end - start < 1.0 {
        return;
    }
    if let Some(a) = v.iter_mut().find(|a| same_shape(a, kind, start, end, duration)) {
        if a.eps.iter().any(|e| e == content) {
            return;
        }
        let n = a.eps.len() as f64;
        a.start = (a.start * n + start) / (n + 1.0);
        a.end = (a.end * n + end) / (n + 1.0);
        a.eps.push(content.to_owned());
        if a.eps.len() > MAX_EPS {
            a.eps.remove(0);
        }
        return;
    }
    v.push(Approved { kind: Some(kind), start, end, duration, eps: vec![content.to_owned()] });
    if v.len() > PER_SERIES {
        // The least approved shape goes first.
        if let Some(i) = v.iter().enumerate().min_by_key(|(_, a)| a.eps.len()).map(|(i, _)| i) {
            v.remove(i);
        }
    }
}

/// The user undid a skip: that shape is not trusted for this series any more.
pub fn disapprove_in(v: &mut Vec<Approved>, kind: Kind, start: f64) {
    v.retain(|a| !(a.kind == Some(kind) && (a.start - start).abs() <= 5.0));
}

/// Segments from the shapes approved on `TEMPLATE_MIN`+ other episodes of
/// compatible length: `Medium` (a button, never automatic) and not checked
/// against this cut.
#[must_use]
pub fn template_segments(v: &[Approved], content: &str, version: &str, duration: f64) -> Vec<Segment> {
    v.iter()
        .filter(|a| a.eps.iter().filter(|e| *e != content).count() >= TEMPLATE_MIN && super::local::durations_compatible(a.duration, duration) && a.end < duration * 0.5)
        .filter_map(|a| {
            Some(Segment {
                kind: a.kind?,
                start: a.start,
                end: a.end,
                source: Source::Template,
                confidence: Confidence::Medium,
                content: content.to_owned(),
                version: version.to_owned(),
                duration,
                audio: String::new(),
                duration_checked: false,
                explicit_end: true,
            })
        })
        .collect()
}

pub fn approve(series: &str, content: &str, kind: Kind, start: f64, end: f64, duration: f64) {
    let now = chrono::Utc::now().timestamp();
    with_learned(
        |l| {
            let e = l.series.entry(series.to_owned()).or_insert_with(|| (now, Vec::new()));
            e.0 = now;
            approve_into(&mut e.1, content, kind, start, end, duration);
            if l.series.len() > MAX_SERIES {
                if let Some(old) = l.series.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone()) {
                    l.series.remove(&old);
                }
            }
        },
        true,
    );
}

pub fn disapprove(series: &str, kind: Kind, start: f64) {
    with_learned(
        |l| {
            if let Some((_, v)) = l.series.get_mut(series) {
                disapprove_in(v, kind, start);
            }
        },
        true,
    );
}

#[must_use]
pub fn template_for(series: &str, content: &str, version: &str, duration: f64) -> Vec<Segment> {
    with_learned(|l| l.series.get(series).map(|(_, v)| template_segments(v, content, version, duration)).unwrap_or_default(), false).unwrap_or_default()
}

fn learned_path() -> PathBuf {
    root().join("learned-v1.json")
}

fn learned() -> &'static Mutex<Option<Learned>> {
    static L: OnceLock<Mutex<Option<Learned>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(None))
}

fn with_learned<R>(f: impl FnOnce(&mut Learned) -> R, save: bool) -> Option<R> {
    let mut g = learned().lock().ok()?;
    let l = g.get_or_insert_with(|| {
        std::fs::read(learned_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    });
    let r = f(l);
    if save {
        let path = learned_path();
        let _ = std::fs::create_dir_all(root());
        let tmp = path.with_extension("tmp");
        if let Ok(b) = serde_json::to_vec(l) {
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
    Some(r)
}

/// Versions are episode lengths in seconds: the same cut within 1.5 s.
fn same_version(a: &str, b: &str) -> bool {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() <= 1.5,
        _ => a == b,
    }
}

/// Segments learned earlier for this content and version, as `Learned`.
#[must_use]
pub fn learned_for(content: &str, version: &str) -> Vec<Segment> {
    with_learned(
        |l| {
            l.found
                .get(content)
                .map(|(_, v)| v.iter().filter(|s| same_version(&s.version, version)).cloned().map(|mut s| {
                    s.source = Source::Learned;
                    s
                }).collect())
                .unwrap_or_default()
        },
        false,
    )
    .unwrap_or_default()
}

/// Remember what the local analysis found for this content and version.
pub fn learn(content: &str, segs: &[Segment]) {
    if segs.is_empty() {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    with_learned(
        |l| {
            let entry = l.found.entry(content.to_owned()).or_insert_with(|| (now, Vec::new()));
            entry.0 = now;
            merge_learned(&mut entry.1, segs);
            if l.found.len() > MAX_LEARNED {
                if let Some(old) = l.found.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone()) {
                    l.found.remove(&old);
                }
            }
        },
        true,
    );
}

/// A later analysis of the same content adds to what was learned: it replaces
/// a segment of the same kind for the same version only. The head and the
/// tail of a stream are analysed at different times (and another cut of the
/// episode has its own boundaries), so one answer must not erase the other.
fn merge_learned(have: &mut Vec<Segment>, new: &[Segment]) {
    have.retain(|h| !new.iter().any(|n| n.kind == h.kind && same_version(&n.version, &h.version)));
    have.extend(new.iter().cloned());
}

/// The user undid an automatic skip of this segment: it was wrong.
pub fn mark_wrong(s: &Segment) {
    let k = s.key();
    with_learned(
        |l| {
            l.wrong.retain(|w| !(w.0 == s.content && w.1 == s.version && w.2 == k.0 && (w.3 - k.1).abs() <= 30));
            l.wrong.push((s.content.clone(), s.version.clone(), k.0, k.1));
            if l.wrong.len() > MAX_WRONG {
                l.wrong.remove(0);
            }
            // What was learned for it is not trusted any more either.
            if let Some((_, v)) = l.found.get_mut(&s.content) {
                v.retain(|x| !(x.kind == s.kind && (x.start - s.start).abs() <= 3.0));
            }
        },
        true,
    );
}

/// Corrections applied: a segment the user undid before is manual only.
pub fn apply_corrections(segs: &mut [Segment]) {
    with_learned(
        |l| {
            for s in segs.iter_mut() {
                let k = s.key();
                if l.wrong.iter().any(|w| w.0 == s.content && same_version(&w.1, &s.version) && w.2 == k.0 && (w.3 - k.1).abs() <= 30) {
                    s.confidence = s.confidence.min(Confidence::Medium);
                }
            }
        },
        false,
    );
}

// ───────────────────────────── resolved ids ─────────────────────────────

/// A title → IMDb id answer worth keeping across runs: found ids for 30 days,
/// "nothing certain" for one (a database may add the title).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct IdEntry {
    pub imdb: Option<String>,
    /// Which resolver answered (`SkipDB`, `TVmaze`, `IMDb`), or why none did.
    pub src: String,
    pub at: i64,
}

const ID_FOUND_TTL: i64 = 30 * 86_400;
const ID_NONE_TTL: i64 = 86_400;
const MAX_IDS: usize = 1000;

fn ids_path() -> PathBuf {
    root().join("ids-v1.json")
}

fn ids() -> &'static Mutex<Option<HashMap<String, IdEntry>>> {
    static I: OnceLock<Mutex<Option<HashMap<String, IdEntry>>>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(None))
}

fn with_ids<R>(f: impl FnOnce(&mut HashMap<String, IdEntry>) -> R, save: bool) -> Option<R> {
    let mut g = ids().lock().ok()?;
    let m = g.get_or_insert_with(|| std::fs::read(ids_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default());
    let r = f(m);
    if save {
        let _ = std::fs::create_dir_all(root());
        let tmp = ids_path().with_extension("tmp");
        if let Ok(b) = serde_json::to_vec(m) {
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, ids_path());
            }
        }
    }
    Some(r)
}

/// A still-valid cached answer for `key` (found or not).
#[must_use]
pub fn cached_id(key: &str) -> Option<IdEntry> {
    let now = chrono::Utc::now().timestamp();
    with_ids(|m| m.get(key).filter(|e| now - e.at < if e.imdb.is_some() { ID_FOUND_TTL } else { ID_NONE_TTL }).cloned(), false).flatten()
}

pub fn put_id(key: &str, imdb: Option<String>, src: &str) {
    let at = chrono::Utc::now().timestamp();
    with_ids(
        |m| {
            m.insert(key.to_owned(), IdEntry { imdb, src: src.to_owned(), at });
            if m.len() > MAX_IDS {
                if let Some(old) = m.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) {
                    m.remove(&old);
                }
            }
        },
        true,
    );
}

/// Settings → "clear learned data": fingerprints, learned segments,
/// corrections, and the online answers in memory.
pub fn clear_all() {
    if let Ok(mut g) = learned().lock() {
        *g = Some(Learned::default());
    }
    if let Ok(mut g) = ids().lock() {
        *g = Some(HashMap::new());
    }
    let _ = std::fs::remove_dir_all(root());
    super::online::clear_cache();
}

/// Bytes on disk (for the settings page).
#[must_use]
pub fn disk_usage() -> u64 {
    fn walk(p: &std::path::Path) -> u64 {
        std::fs::read_dir(p).map_or(0, |rd| {
            rd.filter_map(Result::ok)
                .map(|e| match e.metadata() {
                    Ok(m) if m.is_dir() => walk(&e.path()),
                    Ok(m) => m.len(),
                    Err(_) => 0,
                })
                .sum()
        })
    }
    walk(&root())
}

#[cfg(test)]
mod tests {
    use super::*;


    fn seg(kind: Kind, start: f64, version: &str) -> Segment {
        Segment {
            kind,
            start,
            end: start + 60.0,
            source: Source::Fingerprint,
            confidence: Confidence::High,
            content: "c".into(),
            version: version.into(),
            duration: 1400.0,
            audio: String::new(),
            duration_checked: true,
            explicit_end: true,
        }
    }

    #[test]
    fn season_file_keeps_newest_and_replaces_same_file() {
        let fp = |k: &str, id: &str| EpisodeFp { key: k.into(), identity: id.into(), duration: 1400.0, ..EpisodeFp::default() };
        let mut v = Vec::new();
        for i in 0..MAX_PER_SEASON {
            assert_eq!(file_into(&mut v, fp(&format!("e{i}"), "a0")), 0);
        }
        // Same file + audio: replaced, nothing dropped.
        assert_eq!(file_into(&mut v, fp("e0", "a0")), 0);
        assert_eq!(v.len(), MAX_PER_SEASON);
        // Another audio of a file is its own entry; the oldest (e1) makes room.
        assert_eq!(file_into(&mut v, fp("e5", "lang=eng")), 1);
        assert!(v.iter().all(|e| e.key != "e1") && v.iter().any(|e| e.key == "e0"));
    }

    #[test]
    fn series_template_needs_two_other_approved_episodes() {
        let mut v = Vec::new();
        approve_into(&mut v, "p|s|S1E1", Kind::Intro, 90.0, 150.0, 2700.0);
        approve_into(&mut v, "p|s|S1E1", Kind::Intro, 91.0, 151.0, 2700.0);
        assert_eq!(v[0].eps.len(), 1, "one episode counts once");
        approve_into(&mut v, "p|s|S1E2", Kind::Outro, 2500.0, 2600.0, 2700.0);
        assert_eq!(v.len(), 1, "only intro/recap are templated");
        // One approved episode: no template anywhere.
        assert!(template_segments(&v, "p|s|S1E3", "v", 2700.0).is_empty());
        approve_into(&mut v, "p|s|S1E2", Kind::Intro, 92.0, 152.0, 2710.0);
        assert_eq!(v.len(), 1);
        assert!((v[0].start - 91.0).abs() < 1e-9 && (v[0].end - 151.0).abs() < 1e-9, "running mean");
        // An approving episode does not count towards its own template.
        assert!(template_segments(&v, "p|s|S1E2", "v", 2700.0).is_empty());
        let t = template_segments(&v, "p|s|S1E3", "v", 2690.0);
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].source, t[0].confidence, t[0].duration_checked), (Source::Template, Confidence::Medium, false));
        // Other cut lengths (a double episode, a film) get nothing.
        assert!(template_segments(&v, "p|s|S1E3", "v", 5400.0).is_empty());
        // A different shape is its own entry; undo forgets only that shape.
        approve_into(&mut v, "p|s|S1E4", Kind::Intro, 400.0, 460.0, 2700.0);
        assert_eq!(v.len(), 2);
        disapprove_in(&mut v, Kind::Intro, 93.0);
        assert_eq!(v.len(), 1);
        assert!((v[0].start - 400.0).abs() < 1e-9);
        // Bad input is ignored.
        approve_into(&mut v, "x", Kind::Intro, f64::NAN, 10.0, 2700.0);
        approve_into(&mut v, "x", Kind::Recap, 10.0, 10.5, 2700.0);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn series_template_keeps_the_most_approved_shapes() {
        let mut v = Vec::new();
        for e in 0..3 {
            approve_into(&mut v, &format!("e{e}"), Kind::Intro, 60.0, 120.0, 2700.0);
        }
        for i in 0..PER_SERIES + 2 {
            approve_into(&mut v, "z", Kind::Intro, 200.0 + 20.0 * i as f64, 260.0 + 20.0 * i as f64, 2700.0);
        }
        assert_eq!(v.len(), PER_SERIES);
        assert!(v.iter().any(|a| a.eps.len() == 3), "the approved shape survives");
        for e in 0..MAX_EPS + 3 {
            approve_into(&mut v, &format!("f{e}"), Kind::Intro, 60.0, 120.0, 2700.0);
        }
        assert!(v.iter().all(|a| a.eps.len() <= MAX_EPS));
    }

    #[test]
    fn later_analysis_adds_to_what_was_learned() {
        let mut have = vec![seg(Kind::Intro, 60.0, "1400"), seg(Kind::Intro, 90.0, "1500")];
        // The tail analysed later: the intro learned from the head stays.
        merge_learned(&mut have, &[seg(Kind::Outro, 1340.0, "1400")]);
        assert_eq!(have.len(), 3);
        // A new answer for the same kind and cut replaces only that one.
        merge_learned(&mut have, &[seg(Kind::Intro, 62.0, "1400.5")]);
        assert_eq!(have.len(), 3);
        assert!(have.iter().any(|s| s.kind == Kind::Intro && s.start == 62.0));
        assert!(have.iter().any(|s| s.kind == Kind::Intro && s.start == 90.0), "another cut keeps its own");
    }
}
