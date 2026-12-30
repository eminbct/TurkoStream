//! Local analysis of one episode against its season siblings: which files may
//! be compared, which windows are read, and what the shared sound means.
//!
//! Only files already on this computer are read. Nothing here opens a URL.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fingerprint::{self as fp, ITEM};
use super::segment::{Confidence, Kind, Segment, Source};
use super::vsig;

/// Fingerprints of one file's head and tail, filed under its audio identity.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct EpisodeFp {
    /// `file_key`: path + size + mtime, so a replaced file is re-read.
    pub key: String,
    pub identity: String,
    pub duration: f64,
    pub head_start: f64,
    pub head: Vec<u32>,
    pub tail_start: f64,
    pub tail: Vec<u32>,
    /// Streams: the stretches of the head that were fingerprinted, as they
    /// arrived in mpv's cache (empty = the whole `head` is one stretch).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub head_cov: Vec<(f64, f64)>,
    /// Picture signature of the head (`vsig`, slot i = i × `vsig::STEP`
    /// from 0) and the stretches actually decoded. Language-free: a dub of
    /// the season shares it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vhead: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vhead_cov: Vec<(f64, f64)>,
    /// Picture signature of the tail from `vtail_start`.
    #[serde(default)]
    pub vtail_start: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vtail: Vec<u64>,
}

impl EpisodeFp {
    /// Seconds of the head that were fingerprinted.
    #[must_use]
    pub fn head_coverage(&self) -> Vec<(f64, f64)> {
        if !self.head_cov.is_empty() {
            return self.head_cov.clone();
        }
        if self.head.is_empty() {
            return Vec::new();
        }
        vec![(self.head_start, self.head_start + self.head.len() as f64 * ITEM)]
    }

    /// The tail was heard to the end of the file (not a partial stretch
    /// taken before the end of a stream was cached).
    #[must_use]
    pub fn tail_complete(&self) -> bool {
        !self.tail.is_empty() && self.tail_start + self.tail.len() as f64 * ITEM >= self.duration - 5.0
    }

    /// Put the points of the piece `[a, b]` at their place in a head that
    /// starts at 0. Never-heard stretches hold points unique to this file, so
    /// a gap can never match another episode's gap; alignment and the
    /// original times are kept.
    pub fn splice_head(&mut self, a: f64, b: f64, pts: &[u32]) {
        let mut cov = self.head_coverage();
        if self.head_start.abs() > 1e-9 {
            self.head.clear();
            cov.clear();
            self.head_start = 0.0;
        }
        let i0 = (a.max(0.0) / ITEM).round() as usize;
        let n = ((b - a).max(0.0) / ITEM).round() as usize;
        let salt = self.key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, c| (h ^ u64::from(c)).wrapping_mul(0x100_0000_01b3));
        let len = self.head.len();
        if len < i0 + n {
            self.head.extend((len..i0 + n).map(|i| filler(salt, i)));
        }
        for (k, &p) in pts.iter().take(n).enumerate() {
            self.head[i0 + k] = p;
        }
        cov.push((a, b));
        self.head_cov = join(cov);
    }

    /// Put the picture hashes of the head piece `[a, b]` in place.
    pub fn splice_vhead(&mut self, a: f64, b: f64, frames: &[(f64, u64)]) {
        vsig::splice(&mut self.vhead, 0.0, a, b, frames);
        self.vhead_cov.push((a, b));
        self.vhead_cov = join(std::mem::take(&mut self.vhead_cov));
    }

    /// Put the picture hashes of the tail slice `[a, b]` in place; a new
    /// tail origin (another duration estimate) starts over.
    pub fn splice_vtail(&mut self, origin: f64, a: f64, b: f64, frames: &[(f64, u64)]) {
        if (self.vtail_start - origin).abs() > 1e-6 {
            self.vtail.clear();
            self.vtail_start = origin;
        }
        vsig::splice(&mut self.vtail, origin, a, b, frames);
    }
}

/// Points for a never-heard slot: splitmix64 of (file, slot).
fn filler(salt: u64, i: usize) -> u32 {
    let mut z = salt.wrapping_add((i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as u32
}

/// Sorted stretches with touching ones joined.
#[must_use]
pub fn join(mut v: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 + 0.5 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Seconds of `[a, b]` not in `done`.
#[must_use]
pub fn gaps(a: f64, b: f64, done: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let mut at = a;
    for &(s, e) in &join(done.to_vec()) {
        if e <= at {
            continue;
        }
        if s >= b {
            break;
        }
        if s > at {
            out.push((at, s.min(b)));
        }
        at = at.max(e);
    }
    if at < b {
        out.push((at, b));
    }
    out
}

/// The first minutes, where an intro/recap can be: up to 10 min for standard
/// episodes (<= 70 min), expanding dynamically up to 25 min for long Turkish
/// TV episodes (> 70 min, where recap + cold open push the intro past 10 min).
#[must_use]
pub fn head_window(duration: f64) -> (f64, f64) {
    let cap = if duration > 4200.0 { (duration * 0.35).min(1500.0) } else { (duration * 0.4).min(600.0) };
    (0.0, cap)
}

/// Late intros: a head window that grows only when it has to. While no intro
/// is known for this episode, standard episodes (<= 70 min) are heard up to
/// `min(45 %, 15 min)` instead of 10 min (long cold opens); a user-approved
/// series template (`hint`, its intro end) widens it to reach past that end.
/// Never more than half the episode. Normal episodes whose intro was found in
/// the base window pay nothing extra.
#[must_use]
pub fn head_window_ext(duration: f64, intro_known: bool, hint: Option<f64>) -> (f64, f64) {
    let (_, mut cap) = head_window(duration);
    if !intro_known && duration <= 4200.0 {
        cap = cap.max((duration * 0.45).min(900.0));
    }
    if let Some(h) = hint.filter(|h| h.is_finite() && *h > 0.0) {
        cap = cap.max(h + 60.0);
    }
    (0.0, cap.min(duration * 0.5))
}

/// The last minutes, where the credits are: 2–7 min for standard episodes,
/// expanding up to 15 min for feature films and long dramas (> 80 min).
#[must_use]
pub fn tail_window(duration: f64) -> (f64, f64) {
    let len = if duration > 4800.0 {
        (duration * 0.20).clamp(180.0, 900.0).min(duration * 0.5)
    } else {
        (duration * 0.25).clamp(120.0, 420.0).min(duration * 0.5)
    };
    (duration - len, len)
}

/// Versions of one episode are comparable only at similar lengths.
#[must_use]
pub fn durations_compatible(a: f64, b: f64) -> bool {
    (a - b).abs() <= (a.max(b) * 0.15).max(180.0)
}

/// Identity of a file on disk: path, size and modification time.
#[must_use]
pub fn file_key(path: &str) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(format!("{}|{}|{mtime}", path.to_lowercase(), m.len()))
}

/// `Show.Name.S01E02.x.mkv`, `Show 1x02.mkv`, `Dizi.Adi.14.Bolum.mkv`, or
/// `[Group] Anime Title - 05 (1080p).mkv` → `(show, season, episode)`.
#[must_use]
pub fn parse_episode(name: &str) -> Option<(String, u32, u32)> {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let lower = stem.to_ascii_lowercase();
    let b = lower.as_bytes();
    // 1. Standard SxxEyy
    for i in 0..b.len() {
        if b[i] != b's' || (i > 0 && b[i - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let sd: String = lower[i + 1..].chars().take_while(char::is_ascii_digit).collect();
        if sd.is_empty() || sd.len() > 2 {
            continue;
        }
        let j = i + 1 + sd.len();
        if b.get(j) != Some(&b'e') {
            continue;
        }
        let ed: String = lower[j + 1..].chars().take_while(char::is_ascii_digit).collect();
        if ed.is_empty() || ed.len() > 4 {
            continue;
        }
        let show = clean_show(&lower[..i]);
        return Some((show, sd.parse().ok()?, ed.parse().ok()?));
    }
    // 2. NxNN (e.g. `Show 1x02`)
    for i in 1..b.len() {
        if b[i] != b'x' {
            continue;
        }
        let left_start = lower[..i].rfind(|c: char| !c.is_ascii_digit()).map_or(0, |p| p + 1);
        let sd = &lower[left_start..i];
        if sd.is_empty() || sd.len() > 2 || (left_start > 0 && b[left_start - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let ed: String = lower[i + 1..].chars().take_while(char::is_ascii_digit).collect();
        if ed.len() < 2 || ed.len() > 3 {
            continue;
        }
        let show = clean_show(&lower[..left_start]);
        if !show.is_empty() {
            return Some((show, sd.parse().ok()?, ed.parse().ok()?));
        }
    }
    // 3. Turkish `Bölüm N` / `N. Bölüm` (season defaults to 1)
    let folded = fold_tr(stem);
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    for (idx, &w) in words.iter().enumerate() {
        if w == "bolum" {
            // `Dizi Adi 14 Bolum`
            if idx >= 2 && words[idx - 1].chars().all(|c| c.is_ascii_digit()) {
                if let Ok(ep) = words[idx - 1].parse::<u32>() {
                    let show = words[..idx - 1].join(" ");
                    return Some((show, 1, ep));
                }
            }
            // `Dizi Adi Bolum 14`
            if idx >= 1 && idx + 1 < words.len() && words[idx + 1].chars().all(|c| c.is_ascii_digit()) {
                if let Ok(ep) = words[idx + 1].parse::<u32>() {
                    let show = words[..idx].join(" ");
                    return Some((show, 1, ep));
                }
            }
        }
    }
    // 4. Anime `[SubGroup] Show Name - 05 ...`
    if let Some((left, right)) = lower.split_once(" - ") {
        let left_clean = strip_brackets(left);
        let ed: String = right.trim_start().chars().take_while(char::is_ascii_digit).collect();
        if !left_clean.is_empty() && (1..=4).contains(&ed.len()) {
            let ep: u32 = ed.parse().ok()?;
            // Avoid matching years like `2019`
            if ep > 0 && ep < 1900 {
                return Some((clean_show(&left_clean), 1, ep));
            }
        }
    }
    None
}

fn clean_show(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn fold_tr(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'ı' | 'i' => 'i',
            'ş' => 's',
            'ğ' => 'g',
            'ü' => 'u',
            'ö' => 'o',
            'ç' => 'c',
            o => o,
        })
        .collect()
}

/// The series/season a local file belongs to: folder + show name + season.
#[must_use]
pub fn season_key(path: &str) -> Option<String> {
    let p = Path::new(path);
    let (show, season, _) = parse_episode(&p.file_name()?.to_string_lossy())?;
    Some(format!("{}|{show}|s{season}", p.parent()?.to_string_lossy().to_lowercase()))
}

/// Up to `n` other episodes of the same show and season in the same folder,
/// nearest episode numbers first.
#[must_use]
pub fn siblings(path: &str, n: usize) -> Vec<PathBuf> {
    let p = Path::new(path);
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return Vec::new() };
    let Some((show, season, ep)) = parse_episode(&name.to_string_lossy()) else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<(u32, PathBuf)> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|q| q.is_file() && q.as_path() != p && is_media(q))
        .filter_map(|q| {
            let (s2, se2, e2) = parse_episode(&q.file_name()?.to_string_lossy())?;
            (s2 == show && se2 == season && e2 != ep).then_some((e2.abs_diff(ep), q))
        })
        .collect();
    v.sort();
    v.into_iter().take(n).map(|(_, q)| q).collect()
}

fn is_media(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        let e = e.to_ascii_lowercase();
        crate::services::playlist::MEDIA_EXTENSIONS.iter().any(|m| m.eq_ignore_ascii_case(&e))
    })
}

/// Fingerprint one file's head and tail with the audio stream of `identity`
/// (`None` stream = no compatible audio: the file is skipped).
pub async fn fingerprint_file(path: &str, identity: &str) -> Result<EpisodeFp, String> {
    let key = file_key(path).ok_or("dosya okunamadı")?;
    let probe = fp::probe(path).await?;
    let stream = fp::stream_for_identity(&probe.audio, identity).ok_or("uyumlu ses izi yok")?;
    let d = probe.duration;
    let (hs, hl) = head_window(d);
    let (ts, tl) = tail_window(d);
    let head = fp::extract(path, stream, hs, hl).await?;
    let tail = fp::extract(path, stream, ts, tl).await?;
    Ok(EpisodeFp { key, identity: identity.to_owned(), duration: d, head_start: hs, head, tail_start: ts, tail, ..EpisodeFp::default() })
}

/// What the episode shares with its references: an intro in the head, the
/// credits in the tail. Two or more agreeing references = High, one = Medium.
/// Times come only from matched sound; nothing is guessed.
/// Why the stored fingerprints of a season were (not) used for one episode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefStats {
    pub stored: usize,
    pub same_file: usize,
    pub other_audio: usize,
    pub other_cut: usize,
    pub no_audio: usize,
    pub usable: usize,
}

impl RefStats {
    #[must_use]
    pub fn label(&self) -> String {
        let mut s = format!("{} kayıt, {} kullanılabilir", self.stored, self.usable);
        for (n, why) in [(self.other_audio, "başka ses"), (self.other_cut, "başka kesim"), (self.no_audio, "boş")] {
            if n > 0 {
                s.push_str(&format!(", {n} {why}"));
            }
        }
        s
    }
}

/// The stored fingerprints that may serve as references for `cur`, and the
/// reason for each one left out.
#[must_use]
pub fn usable_refs<'a>(all: &'a [EpisodeFp], cur: &EpisodeFp) -> (Vec<&'a EpisodeFp>, RefStats) {
    let mut st = RefStats { stored: all.len(), ..RefStats::default() };
    let mut out = Vec::new();
    for r in all {
        if r.key == cur.key {
            st.same_file += 1;
        } else if r.identity != cur.identity {
            st.other_audio += 1;
        } else if !durations_compatible(r.duration, cur.duration) {
            st.other_cut += 1;
        } else if r.head.is_empty() && r.tail.is_empty() {
            st.no_audio += 1;
        } else {
            out.push(r);
        }
    }
    st.usable = out.len();
    (out, st)
}

/// Stored entries whose picture may serve `cur`: another file of a
/// compatible cut, any audio (a dub has the same picture), one entry per
/// file (the same file filed under two audio tracks must not vote twice).
#[must_use]
pub fn visual_refs<'a>(all: &'a [EpisodeFp], cur: &EpisodeFp) -> Vec<&'a EpisodeFp> {
    let mut out: Vec<&EpisodeFp> = Vec::new();
    for r in all.iter().filter(|r| r.key != cur.key && durations_compatible(r.duration, cur.duration) && (vsig::known(&r.vhead) > 0 || vsig::known(&r.vtail) > 0)) {
        let size = |e: &EpisodeFp| vsig::known(&e.vhead) + vsig::known(&e.vtail);
        match out.iter_mut().find(|o| o.key == r.key) {
            Some(o) if size(r) > size(o) => *o = r,
            Some(_) => {}
            None => out.push(r),
        }
    }
    out
}

/// Openings and credits this file's picture shares with other episodes,
/// wherever they sit (`vsig`). Two or more agreeing references = High, one =
/// Medium; a match cut by the edge of what was decoded waits for more.
/// Independent of the audio identity: it backs or dissents with the audio
/// fingerprint in `segment::merge`, and still works across dubs.
#[must_use]
pub fn detect_visual(cur: &EpisodeFp, refs: &[&EpisodeFp], content: &str, version: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let mk = |kind, start: f64, end: f64, support: usize| Segment {
        kind,
        start,
        end,
        source: Source::VisualFingerprint,
        confidence: if support >= 2 { Confidence::High } else { Confidence::Medium },
        content: content.to_owned(),
        version: version.to_owned(),
        duration: cur.duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end: true,
    };
    let refs: Vec<&&EpisodeFp> = refs.iter().filter(|r| r.key != cur.key && durations_compatible(r.duration, cur.duration)).collect();
    if refs.is_empty() {
        return out;
    }
    let heads: Vec<_> = refs.iter().map(|r| vsig::shared_ranges(&cur.vhead, &r.vhead, fp::MIN_INTRO, fp::MAX_INTRO)).collect();
    if let Some((s, e, n)) = fp::consensus(&heads) {
        let whole = head_window(cur.duration).1 - 1.0;
        let cut = |t: f64, start: bool| cur.vhead_cov.iter().any(|&(a, b)| if start { a > 0.5 && (t - a).abs() <= 1.0 } else { b < whole && (t - b).abs() <= 1.0 });
        if !cut(s, true) && !cut(e, false) {
            out.push(mk(Kind::Intro, s, e, n));
        }
    }
    let cover_end = cur.vtail_start + cur.vtail.len() as f64 * vsig::STEP;
    let tails: Vec<_> = refs.iter().filter(|r| vsig::known(&r.vtail) > 0).map(|r| vsig::shared_ranges(&cur.vtail, &r.vtail, fp::MIN_OUTRO, fp::MAX_OUTRO)).collect();
    if let Some((s, e, n)) = fp::consensus(&tails) {
        let (s, mut e) = (cur.vtail_start + s, cur.vtail_start + e);
        // Shared credits that run to the end of what was seen, at the end
        // of the file, are credits to the end; credits that stop while the
        // file goes on leave the rest (a post-credits scene) alone.
        if e >= cover_end - 1.0 && cur.duration - e <= 4.0 {
            e = cur.duration;
        }
        out.push(mk(Kind::Outro, s, e, n));
    }
    out
}

#[must_use]
pub fn detect(cur: &EpisodeFp, refs: &[&EpisodeFp], content: &str, version: &str) -> Vec<Segment> {
    let refs: Vec<&&EpisodeFp> = refs.iter().filter(|r| r.identity == cur.identity && r.key != cur.key && durations_compatible(r.duration, cur.duration) && !(r.head.is_empty() && r.tail.is_empty())).collect();
    if refs.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mk = |kind, start: f64, end: f64, support: usize| Segment {
        kind,
        start,
        end,
        source: Source::Fingerprint,
        confidence: if support >= 2 { Confidence::High } else { Confidence::Medium },
        content: content.to_owned(),
        version: version.to_owned(),
        duration: cur.duration,
        audio: cur.identity.clone(),
        duration_checked: true,
        explicit_end: true,
    };

    let heads: Vec<_> = refs.iter().map(|r| fp::shared_ranges(&cur.head, &r.head, fp::MIN_INTRO, fp::MAX_INTRO)).collect();
    if let Some((s, e, n)) = fp::consensus(&heads) {
        let (s, e) = (cur.head_start + s, cur.head_start + e);
        // A match cut by the edge of what was heard (a resume mid-intro, a
        // piece still to come) has an unproven bound: wait for more audio.
        let cov = cur.head_coverage();
        // The end of the whole head window is no cut: every second of it was
        // heard, and a match ending there skips at most into the opening.
        let whole = head_window(cur.duration).1 - 1.0;
        let cut = |t: f64, start: bool| cov.iter().any(|&(a, b)| if start { a > 0.5 && (t - a).abs() <= 2.0 } else { b < whole && (t - b).abs() <= 2.0 });
        if !cut(s, true) && !cut(e, false) {
            out.push(mk(Kind::Intro, s, e, n));
        }
    }

    // Credits: a match that runs to the end of this file's analysed audio is
    // credits to the end (Chromaprint's last points stop a second or two
    // early). A match that stops while this file goes on leaves the rest — a
    // post-credits scene — alone.
    let cover_end = cur.tail_start + cur.tail.len() as f64 * ITEM;
    let tails: Vec<_> = refs.iter().map(|r| fp::shared_ranges(&cur.tail, &r.tail, fp::MIN_OUTRO, fp::MAX_OUTRO)).collect();
    if let Some((s, e, n)) = fp::consensus(&tails) {
        let (s, mut e) = (cur.tail_start + s, cur.tail_start + e);
        if e >= cover_end - 1.0 && cur.duration - e <= 4.0 {
            e = cur.duration;
        }
        out.push(mk(Kind::Outro, s, e, n));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_names_parse() {
        assert_eq!(parse_episode("Deneme.Dizisi.S01E02.mkv"), Some(("deneme dizisi".into(), 1, 2)));
        assert_eq!(parse_episode("show_name - s2e10 - title.mp4"), Some(("show name".into(), 2, 10)));
        assert_eq!(parse_episode("Show.Name.1x04.720p.mkv"), Some(("show name".into(), 1, 4)));
        assert_eq!(parse_episode("Kizilcik.Serbeti.52.Bolum.1080p.mkv"), Some(("kizilcik serbeti".into(), 1, 52)));
        assert_eq!(parse_episode("Yargi Bölüm 14.mp4"), Some(("yargi".into(), 1, 14)));
        assert_eq!(parse_episode("[SubsPlease] Frieren - 05 (1080p).mkv"), Some(("frieren".into(), 1, 5)));
        assert_eq!(parse_episode("Mass.Effect.mkv"), None);
        assert_eq!(parse_episode("movie.2019.1080p.mkv"), None);
    }

    #[test]
    fn windows_and_versions() {
        assert_eq!(head_window(1400.0), (0.0, 560.0));
        assert_eq!(head_window(3700.0), (0.0, 600.0));
        assert_eq!(head_window(340.0), (0.0, 136.0));
        // Long Turkish TV drama (130 min = 7800 s): expanded dynamic head (25 min cap) & tail (15 min cap).
        assert_eq!(head_window(7800.0), (0.0, 1500.0));
        assert_eq!(tail_window(7800.0), (6900.0, 900.0));
        assert_eq!(tail_window(1400.0), (1050.0, 350.0));
        assert_eq!(tail_window(340.0), (220.0, 120.0));
        // Late intro: grows past 10 min only while no intro is known.
        assert_eq!(head_window_ext(2700.0, true, None), (0.0, 600.0));
        assert_eq!(head_window_ext(2700.0, false, None), (0.0, 900.0));
        assert_eq!(head_window_ext(1400.0, false, None), (0.0, 630.0));
        assert_eq!(head_window_ext(2700.0, true, Some(1000.0)), (0.0, 1060.0), "template hint reaches past its end");
        assert_eq!(head_window_ext(1400.0, true, Some(1000.0)), (0.0, 700.0), "never past half the episode");
        assert_eq!(head_window_ext(7800.0, false, None), (0.0, 1500.0), "long dramas keep their own window");
        assert!(durations_compatible(1400.0, 1500.0));
        assert!(!durations_compatible(1400.0, 2700.0), "a double episode is another cut");
    }

    /// Real audio through ffmpeg + Chromaprint on the generated test season
    /// (`TURKOSTREAM_SS_MEDIA` = folder with Deneme.Dizisi.S01E01-03.mkv).
    #[test]
    #[ignore = "needs ffmpeg and the generated test season"]
    fn real_season_fingerprints() {
        let dir = std::env::var("TURKOSTREAM_SS_MEDIA").expect("set TURKOSTREAM_SS_MEDIA");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let f = |n: u32| format!("{dir}/Deneme.Dizisi.S01E0{n}.mkv");
        let t = std::time::Instant::now();
        let eps: Vec<EpisodeFp> = (1..=3).map(|n| rt.block_on(fingerprint_file(&f(n), "lang=tur")).unwrap()).collect();
        println!("3 files fingerprinted in {:?}", t.elapsed());
        assert!(rt.block_on(fingerprint_file(&f(1), "lang=eng")).is_err(), "no English track: never mixed");
        let truth = [(20.0, 65.0, true), (35.0, 80.0, false), (20.0, 65.0, true)];
        for (i, cur) in eps.iter().enumerate() {
            let refs: Vec<&EpisodeFp> = eps.iter().filter(|e| e.key != cur.key).collect();
            let segs = detect(cur, &refs, "c", "v");
            println!("E0{}: {segs:#?}", i + 1);
            let intro = segs.iter().find(|s| s.kind == Kind::Intro).expect("intro");
            let outro = segs.iter().find(|s| s.kind == Kind::Outro).expect("outro");
            let (is, ie, nothing) = truth[i];
            assert!((intro.start - is).abs() < 1.5 && (intro.end - ie).abs() < 2.5, "intro {}-{}", intro.start, intro.end);
            assert_eq!(intro.confidence, Confidence::High);
            assert!((outro.start - 300.0).abs() < 1.5, "outro start {}", outro.start);
            assert_eq!(super::super::segment::nothing_after(&segs, cur.duration), nothing, "E0{} tail", i + 1);
        }
    }

    fn noise(seed: u64, n: usize) -> Vec<u32> {
        (0..n).map(|i| filler(seed, i)).collect()
    }

    fn at(t: f64) -> usize {
        (t / ITEM).round() as usize
    }

    /// Controlled E1 example: episode 1's stored head is the only reference
    /// when episode 2 starts; the intro is found from it alone (Medium), and
    /// every kind of unusable record is counted with its reason.
    #[test]
    fn first_episode_reference_serves_the_second() {
        let theme = noise(7, at(60.0));
        let head = |seed: u64| {
            let mut v = noise(seed, at(30.0));
            v.extend_from_slice(&theme);
            v.extend(noise(seed + 1, at(300.0) - v.len()));
            v
        };
        let mk = |key: &str, id: &str, d: f64, seed: u64| {
            let mut e = EpisodeFp { key: key.into(), identity: id.into(), duration: d, ..EpisodeFp::default() };
            e.splice_head(0.0, 300.0, &head(seed));
            e
        };
        let e1 = mk("stream|e1", "a0", 1400.0, 11);
        let e2 = mk("stream|e2", "a0", 1405.0, 21);
        let all = vec![
            e1.clone(),
            mk("stream|dub", "lang=tur", 1400.0, 31),
            mk("stream|double", "a0", 2800.0, 41),
            EpisodeFp { key: "stream|empty".into(), identity: "a0".into(), duration: 1400.0, ..EpisodeFp::default() },
            e2.clone(),
        ];
        let (r, st) = usable_refs(&all, &e2);
        assert_eq!(st, RefStats { stored: 5, same_file: 1, other_audio: 1, other_cut: 1, no_audio: 1, usable: 1 });
        assert_eq!(r[0].key, "stream|e1");
        let segs = detect(&e2, &r, "c", "v");
        let i = segs.iter().find(|s| s.kind == Kind::Intro).expect("intro from the one reference");
        assert!((i.start - 30.0).abs() < 2.0 && (i.end - 90.0).abs() < 2.5, "{i:?}");
        assert_eq!(i.confidence, Confidence::Medium, "one reference = Medium");
        // Without the first episode there is nothing to compare with.
        let none: Vec<EpisodeFp> = all[1..].to_vec();
        assert!(detect(&e2, &usable_refs(&none, &e2).0, "c", "v").is_empty());
    }

    /// E2: the same opening at 0:10, 3:40 and 8:00 in three episodes is found
    /// at each episode's own time (the match is position free); an episode
    /// without it gets no intro. Credits of other lengths, and a scene after
    /// them, keep their bounds: the scene is never folded into the credits.
    #[test]
    fn same_intro_anywhere_and_credits_of_any_length() {
        let d = 2700.0;
        let theme = noise(7, at(90.0));
        let credits = noise(9, at(60.0));
        let head = |seed: u64, intro: Option<f64>| {
            let mut v = noise(seed, at(600.0));
            if let Some(t) = intro {
                v[at(t)..at(t) + theme.len()].copy_from_slice(&theme);
            }
            v
        };
        // Tail window 2280–2700 (420 s): credits at `c`, then `after` seconds of story.
        // Whatever follows the shared credits is this episode's own audio.
        let tail = |seed: u64, c: f64| {
            let mut v = noise(seed + 100, at(420.0));
            let i = at(c - 2280.0).min(v.len() - credits.len());
            v[i..i + credits.len()].copy_from_slice(&credits);
            v
        };
        let mk = |k: &str, seed: u64, intro: Option<f64>, c: f64| {
            let mut e = EpisodeFp { key: k.into(), identity: "a0".into(), duration: d, tail_start: 2280.0, ..EpisodeFp::default() };
            e.splice_head(0.0, 600.0, &head(seed, intro));
            e.tail = tail(seed, c);
            e
        };
        let eps = [
            mk("stream|e1", 11, Some(10.0), 2640.0),  // credits to the end
            mk("stream|e2", 21, Some(220.0), 2600.0), // credits, then a 40 s scene
            mk("stream|e3", 31, Some(480.0), 2580.0), // shared credits, then 60 s of its own credits music
        ];
        for (i, cur) in eps.iter().enumerate() {
            let refs: Vec<&EpisodeFp> = eps.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, e)| e).collect();
            let segs = detect(cur, &refs, "c", "v");
            let want = [10.0, 220.0, 480.0][i];
            let intro = segs.iter().find(|s| s.kind == Kind::Intro).unwrap_or_else(|| panic!("intro of e{}", i + 1));
            assert!((intro.start - want).abs() < 2.0 && (intro.end - want - 90.0).abs() < 2.5, "e{}: {intro:?}", i + 1);
            assert_eq!(intro.confidence, Confidence::High, "two references agree");
            let outro = segs.iter().find(|s| s.kind == Kind::Outro).expect("credits");
            let c = [2640.0, 2600.0, 2580.0][i];
            assert!((outro.start - c).abs() < 2.0, "e{}: {outro:?}", i + 1);
            if i == 0 {
                assert_eq!(outro.end, d, "credits run to the end");
            } else {
                assert!(outro.end <= c + 62.0, "e{}: what follows the shared credits is kept: {outro:?}", i + 1);
            }
        }
        // An episode without the opening: no intro, whatever the others have.
        let none = mk("stream|e4", 41, None, 2640.0);
        let refs: Vec<&EpisodeFp> = eps.iter().collect();
        assert!(detect(&none, &refs, "c", "v").iter().all(|s| s.kind != Kind::Intro));
    }

    #[test]
    fn coverage_gaps_and_joins() {
        assert_eq!(join(vec![(120.0, 240.0), (0.0, 120.2), (300.0, 310.0)]), vec![(0.0, 240.0), (300.0, 310.0)]);
        assert_eq!(gaps(0.0, 600.0, &[(0.0, 240.0), (300.0, 310.0)]), vec![(240.0, 300.0), (310.0, 600.0)]);
        assert!(gaps(0.0, 600.0, &[(0.0, 600.0)]).is_empty());
        assert_eq!(gaps(100.0, 200.0, &[]), vec![(100.0, 200.0)]);
    }

    /// A late intro (after a 7-minute cold open) arriving piece by piece,
    /// including a resume that skipped the first minutes, is found at its
    /// original time; unheard stretches never match.
    #[test]
    fn late_intro_found_from_pieces_in_any_order() {
        let theme = noise(7, at(100.0));
        let ep = |seed: u64| {
            let mut v = noise(seed, at(443.0));
            v.extend_from_slice(&theme);
            v.extend(noise(seed + 1, at(600.0) - v.len()));
            v
        };
        let piece = |full: &[u32], a: f64, b: f64| full[at(a)..at(b).min(full.len())].to_vec();
        let d = 3700.0;
        let mut refs = Vec::new();
        for (k, seed) in [11_u64, 21].into_iter().enumerate() {
            let full = ep(seed);
            let mut r = EpisodeFp { key: format!("stream|e{k}"), identity: "a0".into(), duration: d, ..EpisodeFp::default() };
            for (a, b) in [(0.0, 120.0), (120.0, 240.0), (240.0, 360.0), (360.0, 480.0), (480.0, 600.0)] {
                r.splice_head(a, b, &piece(&full, a, b));
            }
            assert_eq!(r.head_cov, vec![(0.0, 600.0)]);
            refs.push(r);
        }
        // Resumed at 5:00, pieces arrive out of order; the first 5 minutes are never heard.
        let full = ep(31);
        let mut cur = EpisodeFp { key: "stream|e3".into(), identity: "a0".into(), duration: d, ..EpisodeFp::default() };
        cur.splice_head(420.0, 540.0, &piece(&full, 420.0, 540.0));
        cur.splice_head(300.0, 420.0, &piece(&full, 300.0, 420.0));
        // Before the end of the theme is heard: no intro cut at 9:00.
        let r: Vec<&EpisodeFp> = refs.iter().collect();
        assert!(detect(&cur, &r, "c", "v").iter().all(|s| s.kind != Kind::Intro));
        // Resumed mid-theme (7:30): the start is not proven either.
        let mut mid = EpisodeFp { key: "stream|e4".into(), identity: "a0".into(), duration: d, ..EpisodeFp::default() };
        mid.splice_head(450.0, 570.0, &piece(&full, 450.0, 570.0));
        assert!(detect(&mid, &r, "c", "v").iter().all(|s| s.kind != Kind::Intro));
        cur.splice_head(540.0, 600.0, &piece(&full, 540.0, 600.0));
        assert_eq!(cur.head_cov, vec![(300.0, 600.0)]);
        let segs = detect(&cur, &r, "c", "v");
        let i = segs.iter().find(|s| s.kind == Kind::Intro).expect("intro");
        assert!((i.start - 443.0).abs() < 2.0 && (i.end - 543.0).abs() < 2.0, "{i:?}");
        assert_eq!(i.confidence, Confidence::High);
        // The first episode of a season: no references, no guess.
        assert!(detect(&cur, &[], "c", "v").is_empty());
    }

    /// Picture shots of 1.5 s (3 slots) with unrelated hashes.
    fn vstrip(seed: u64, n: usize) -> Vec<u64> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n.div_ceil(3))
            .flat_map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                [x | 1; 3]
            })
            .take(n)
            .collect()
    }

    fn vep(key: &str, identity: &str, intro_at: Option<f64>, credits_at: f64, seed: u64) -> EpisodeFp {
        let d = 2400.0;
        let (ts, tl) = tail_window(d);
        let mut vhead = vstrip(seed, (head_window(d).1 / vsig::STEP) as usize);
        if let Some(t) = intro_at {
            let i = (t / vsig::STEP) as usize;
            vhead.splice(i..i + 80, vstrip(7, 80));
        }
        let mut vtail = vstrip(seed + 500, (tl / vsig::STEP) as usize);
        let i = ((credits_at - ts) / vsig::STEP) as usize;
        vtail.splice(i..i + 120, vstrip(9, 120));
        EpisodeFp { key: key.into(), identity: identity.into(), duration: d, vhead, vhead_cov: vec![(0.0, head_window(d).1)], vtail_start: ts, vtail, ..EpisodeFp::default() }
    }

    #[test]
    fn picture_finds_the_opening_across_dubs_and_spares_post_credits() {
        // TR dub at 30 s, an EN dub at 120 s, another TR at 5 s; credits to the end.
        let cur = vep("e3", "tr", Some(30.0), 2340.0, 3);
        let r1 = vep("e1", "en", Some(120.0), 2340.0, 1);
        let r2 = vep("e2", "tr", Some(5.0), 2340.0, 2);
        let all = [r1.clone(), r2.clone(), r1.clone()];
        let refs = visual_refs(&all, &cur);
        assert_eq!(refs.len(), 2, "same file listed twice counts once");
        let segs = detect_visual(&cur, &refs, "c", "v");
        let intro = segs.iter().find(|s| s.kind == Kind::Intro).expect("intro");
        assert!((intro.start - 30.0).abs() <= 1.0 && (intro.end - 70.0).abs() <= 1.0, "{intro:?}");
        assert_eq!((intro.confidence, intro.source), (Confidence::High, Source::VisualFingerprint));
        let outro = segs.iter().find(|s| s.kind == Kind::Outro).expect("outro");
        assert!((outro.start - 2340.0).abs() <= 1.0 && outro.end == 2400.0, "{outro:?}");

        // Credits that stop with a minute to go: the post-credits scene stays.
        let cur = vep("e3", "tr", None, 2280.0, 3);
        let r1 = vep("e1", "en", Some(120.0), 2280.0, 1);
        let segs = detect_visual(&cur, &[&r1], "c", "v");
        assert!(segs.iter().all(|s| s.kind != Kind::Intro), "no opening in this episode: {segs:?}");
        let outro = segs.iter().find(|s| s.kind == Kind::Outro).expect("outro");
        assert!((outro.end - 2340.0).abs() <= 1.0 && outro.confidence == Confidence::Medium, "{outro:?}");

        // An opening cut by the edge of what was decoded waits for more.
        let mut cur = vep("e3", "tr", Some(30.0), 2340.0, 3);
        cur.vhead_cov = vec![(0.0, 50.0)];
        cur.vhead.truncate(100);
        assert!(detect_visual(&cur, &[&r2], "c", "v").iter().all(|s| s.kind != Kind::Intro));
    }
}
