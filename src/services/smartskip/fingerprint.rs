//! Local audio fingerprints: an intro/outro is the stretch of sound several
//! episodes of a season share at about the same place.
//!
//! PCM comes from a short-lived ffmpeg child (below-normal priority, one
//! thread, killed on drop) as s16le mono 11025 Hz on a pipe, straight into
//! the pure-Rust Chromaprint (`rusty-chromaprint`, MIT). No fpcalc.exe, no
//! temporary WAV, local files only.
//!
//! The shift search and the gap-tolerant range scan are ported from
//! Streamee's `intro_skipper.rs` (GPL-3.0, see THIRD_PARTY.md).

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::time::Duration;

use rusty_chromaprint::{Configuration, Fingerprinter};
use tokio::io::AsyncReadExt;

use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};

/// Seconds per fingerprint point (Chromaprint `preset_test2`, 11025 Hz).
pub const ITEM: f64 = 4096.0 / 11025.0 / 3.0;
const MAX_POINT_BIT_DIFFERENCES: u32 = 6;
const MAX_MATCH_GAP_POINTS: usize = 16;
const MIN_MATCH_DENSITY: f64 = 0.65;
pub const MIN_INTRO: f64 = 15.0;
pub const MAX_INTRO: f64 = 180.0;
pub const MIN_OUTRO: f64 = 10.0;
pub const MAX_OUTRO: f64 = 420.0;
/// Two episodes agree on a segment within these tolerances.
const START_TOL: f64 = 5.0;
const LEN_TOL: f64 = 10.0;

/// Whether a path is something we may read: a local file, never a URL or a
/// network share (no new media traffic, ever).
#[must_use]
pub fn is_local(path: &str) -> bool {
    !path.contains("://") && !path.starts_with("\\\\") && !path.starts_with("//") && std::path::Path::new(path).is_file()
}

/// An audio stream as ffmpeg numbers it, and its language when tagged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioStream {
    pub index: u32,
    pub lang: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Probe {
    pub duration: f64,
    pub audio: Vec<AudioStream>,
}

/// A language that actually names a language (not und/mul/zxx/unknown).
#[must_use]
pub fn known_lang(l: &str) -> Option<String> {
    let l = l.trim().to_ascii_lowercase();
    (!l.is_empty() && !matches!(l.as_str(), "und" | "unk" | "unknown" | "mul" | "zxx" | "mis")).then_some(l)
}

/// The identity an analysis is filed under: same language, or — untagged —
/// the same position among the audio streams. Different identities are never
/// compared.
#[must_use]
pub fn audio_identity(streams: &[AudioStream], index: u32) -> String {
    let pos = streams.iter().position(|s| s.index == index).unwrap_or(0);
    match streams.iter().find(|s| s.index == index).and_then(|s| s.lang.as_deref()).and_then(known_lang) {
        Some(l) => format!("lang={l}"),
        None => format!("a{pos}"),
    }
}

/// The stream of a sibling file with the same identity, if any.
#[must_use]
pub fn stream_for_identity(streams: &[AudioStream], identity: &str) -> Option<u32> {
    if let Some(l) = identity.strip_prefix("lang=") {
        return streams.iter().find(|s| s.lang.as_deref().and_then(known_lang).as_deref() == Some(l)).map(|s| s.index);
    }
    let pos: usize = identity.strip_prefix('a')?.parse().ok()?;
    let s = streams.get(pos)?;
    s.lang.as_deref().and_then(known_lang).is_none().then_some(s.index)
}

/// Parses `ffmpeg -i` stderr: `Duration: 00:23:41.52` and
/// `Stream #0:1[0x2](tur): Audio: …` lines.
#[must_use]
pub fn parse_probe(stderr: &str) -> Probe {
    let mut p = Probe::default();
    for line in stderr.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Duration: ") {
            let hms = rest.split(',').next().unwrap_or("");
            let mut secs = 0.0;
            for part in hms.split(':') {
                secs = secs * 60.0 + part.trim().parse::<f64>().unwrap_or(f64::NAN);
            }
            if secs.is_finite() && secs > 0.0 {
                p.duration = secs;
            }
        } else if let Some(rest) = l.strip_prefix("Stream #0:") {
            let Some((head, kind)) = rest.split_once(": ") else { continue };
            if !kind.starts_with("Audio:") {
                continue;
            }
            let digits: String = head.chars().take_while(char::is_ascii_digit).collect();
            let Ok(index) = digits.parse() else { continue };
            let lang = head.split_once('(').and_then(|(_, r)| r.split_once(')')).map(|(l, _)| l.to_owned());
            p.audio.push(AudioStream { index, lang });
        }
    }
    p
}

/// SmartSkip reads files only. A web address never gets onto an ffmpeg
/// command line from here: it may carry an account key.
pub(super) fn not_web(path: &str) -> Result<(), String> {
    if path.contains("://") { Err("yalnızca yerel dosya".into()) } else { Ok(()) }
}

/// Duration and audio streams of a local file (ffmpeg reads the header only).
pub async fn probe(path: &str) -> Result<Probe, String> {
    not_web(path)?;
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let mut c = cmd(&ff);
    c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-i", path]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(20), c.output()).await.map_err(|_| "probe zaman aşımı")?.map_err(|e| e.to_string())?;
    let p = parse_probe(&String::from_utf8_lossy(&out.stderr));
    if p.duration <= 0.0 {
        return Err("süre okunamadı".into());
    }
    Ok(p)
}

/// Fingerprint `len` seconds of audio stream `stream` from `start`, PCM piped
/// from ffmpeg into Chromaprint as it arrives (nothing written to disk).
pub async fn extract(path: &str, stream: u32, start: f64, len: f64) -> Result<Vec<u32>, String> {
    if !is_local(path) {
        return Err("yalnızca yerel dosya".into());
    }
    let input = ["-ss".to_owned(), format!("{start:.3}"), "-t".to_owned(), format!("{len:.3}"), "-i".to_owned(), path.to_owned()];
    extract_from(&input, &format!("0:{stream}"), None, len).await
}

/// Fingerprint audio stream `audio` (`0:a:N`, see `stream::dump_window`) of an
/// ffconcat list of local files (buffered stream pieces). Time 0 is the
/// list's first inpoint.
pub async fn extract_concat(list: &str, audio: usize, len: f64) -> Result<Vec<u32>, String> {
    if !is_local(list) {
        return Err("yalnızca yerel dosya".into());
    }
    let input = ["-copyts".to_owned(), "-f".to_owned(), "concat".to_owned(), "-safe".to_owned(), "0".to_owned(), "-i".to_owned(), list.to_owned()];
    extract_from(&input, &format!("0:a:{audio}"), Some(TIMELINE), len).await
}

/// Samples go where their timestamps say: packets a concat `inpoint` let
/// through from before it (timestamps running backwards) are dropped, gaps
/// padded, so sample n is time n / rate from the first inpoint. Needs
/// `-copyts` on the concat input: without it ffmpeg rebases the input to its
/// earliest (pre-inpoint) packet and `first_pts=0` keeps that audio, the
/// window then starts up to a GOP early (measured 1.6–3 s).
// async=1 would only fix the first timestamp; any larger value turns on
// drop/pad (hard compensation past min_hard_comp) for every packet.
pub(crate) const TIMELINE: &str = "aresample=async=1000:min_hard_comp=0.02:first_pts=0";

async fn extract_from(input: &[String], map: &str, filter: Option<&str>, len: f64) -> Result<Vec<u32>, String> {
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let mut c = cmd(&ff);
    c.kill_on_drop(true)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .args(input)
        .args(filter.map(|f| ["-af", f]).into_iter().flatten())
        .args(["-map", map, "-vn", "-sn", "-dn", "-ac", "1", "-ar", "11025", "-f", "s16le", "-threads", "1", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("stdout yok")?;
    // `Fingerprinter` is not `Send`: it lives on a blocking-pool thread and is
    // fed decoded chunks through a short bounded channel.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<i16>>(4);
    let fp_task = tokio::task::spawn_blocking(move || -> Result<Vec<u32>, String> {
        let cfg = Configuration::preset_test2();
        let mut fp = Fingerprinter::new(&cfg);
        fp.start(11025, 1).map_err(|e| format!("{e:?}"))?;
        while let Some(pcm) = rx.blocking_recv() {
            fp.consume(&pcm);
        }
        fp.finish();
        Ok(fp.fingerprint().to_vec())
    });
    let work = async move {
        let mut buf = vec![0u8; 64 * 1024];
        let mut carry: Option<u8> = None;
        let mut pcm: Vec<i16>;
        let mut total = 0usize;
        loop {
            let n = out.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            pcm = Vec::with_capacity(n / 2 + 1);
            let mut bytes = &buf[..n];
            if let Some(lo) = carry.take() {
                pcm.push(i16::from_le_bytes([lo, bytes[0]]));
                bytes = &bytes[1..];
            }
            let mut it = bytes.chunks_exact(2);
            pcm.extend(it.by_ref().map(|b| i16::from_le_bytes([b[0], b[1]])));
            carry = it.remainder().first().copied();
            total += pcm.len();
            if tx.send(pcm).await.is_err() {
                return Err("parmak izi iş parçacığı durdu".to_owned());
            }
        }
        Ok::<usize, String>(total)
    };
    // Audio-only decode of a few minutes takes seconds; a stuck read must not
    // hold the worker.
    let total = tokio::time::timeout(Duration::from_secs_f64(30.0 + len / 4.0), work).await.map_err(|_| "çıkarma zaman aşımı")??;
    let _ = child.wait().await;
    if total < (MIN_OUTRO * 11025.0) as usize {
        return Err("ses yok veya çok kısa".into());
    }
    fp_task.await.map_err(|e| e.to_string())?
}

/// ffmpeg `silencedetect` / `blackdetect` lines (`tag`, `start_key`,
/// `end_key`) → `(start, end)` stretches; one still open at the end of the
/// input runs to `len`.
fn parse_detect(stderr: &str, tag: &str, start_key: &str, end_key: &str, len: f64) -> Vec<(f64, f64)> {
    let num = |l: &str, key: &str| l.split(key).nth(1).and_then(|r| r.split_whitespace().next()).and_then(|v| v.parse::<f64>().ok());
    let mut out = Vec::new();
    let mut open: Option<f64> = None;
    for l in stderr.lines().filter(|l| l.contains(tag)) {
        if let Some(s) = num(l, start_key) {
            open = Some(s.max(0.0));
        }
        if let Some(e) = num(l, end_key) {
            if let Some(s) = open.take() {
                out.push((s, e));
            }
        }
    }
    if let Some(s) = open {
        out.push((s, len));
    }
    out
}

/// Silences (`silencedetect`) in ffmpeg's log.
#[must_use]
pub fn parse_silences(stderr: &str, len: f64) -> Vec<(f64, f64)> {
    parse_detect(stderr, "silencedetect", "silence_start:", "silence_end:", len)
}

/// Black pictures (`blackdetect`) in ffmpeg's log.
#[must_use]
pub fn parse_blacks(stderr: &str, len: f64) -> Vec<(f64, f64)> {
    parse_detect(stderr, "blackdetect", "black_start:", "black_end:", len)
}

/// Boundary evidence in `len` seconds of input: silences (intro-skipper's
/// defaults, ≤ −50 dB for ≥ 0.33 s) and, when there is a picture, black
/// frames (≥ 0.1 s, on a 144-line copy). One thread, nothing written.
async fn boundary_from(input: &[String], audio: &str, pre: Option<&str>, len: f64) -> Result<(Vec<(f64, f64)>, Vec<(f64, f64)>), String> {
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let af = match pre {
        Some(p) => format!("{p},silencedetect=noise=-50dB:d=0.33"),
        None => "silencedetect=noise=-50dB:d=0.33".to_owned(),
    };
    let mut c = cmd(&ff);
    c.kill_on_drop(true)
        .args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "info"])
        .args(input)
        .args(["-map", audio, "-map", "0:v:0?", "-sn", "-dn", "-af", &af, "-vf", "scale=-2:144,blackdetect=d=0.1:pix_th=0.10", "-threads", "1", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let child = c.spawn().map_err(|e| e.to_string())?;
    let out = tokio::time::timeout(Duration::from_secs_f64(30.0 + len * 2.0), child.wait_with_output()).await.map_err(|_| "sınır analizi zaman aşımı")?.map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&out.stderr);
    Ok((parse_silences(&err, len), parse_blacks(&err, len)))
}

/// Silences and black frames in `[start, start + len]` of a local file
/// (audio stream `map`; times from `start`).
pub async fn boundary(path: &str, map: &str, start: f64, len: f64) -> Result<(Vec<(f64, f64)>, Vec<(f64, f64)>), String> {
    if !is_local(path) {
        return Err("yalnızca yerel dosya".into());
    }
    let input = ["-ss".to_owned(), format!("{start:.3}"), "-t".to_owned(), format!("{len:.3}"), "-i".to_owned(), path.to_owned()];
    boundary_from(&input, map, None, len).await
}

/// Silences and black frames in an ffconcat list of buffered stream pieces
/// (times from its first inpoint).
pub async fn boundary_concat(list: &str, audio: usize, len: f64) -> Result<(Vec<(f64, f64)>, Vec<(f64, f64)>), String> {
    if !is_local(list) {
        return Err("yalnızca yerel dosya".into());
    }
    let input = ["-copyts".to_owned(), "-f".to_owned(), "concat".to_owned(), "-safe".to_owned(), "0".to_owned(), "-i".to_owned(), list.to_owned()];
    boundary_from(&input, &format!("0:a:{audio}"), Some(TIMELINE), len).await
}

/// Enough variety that a match means shared sound, not shared silence.
#[must_use]
pub fn has_detail(points: &[u32]) -> bool {
    if points.len() < (MIN_OUTRO / ITEM) as usize {
        return false;
    }
    let unique = points.iter().copied().collect::<HashSet<_>>().len();
    unique >= 24 && unique as f64 / points.len() as f64 >= 0.01
}

// ───────────────────── matcher (after Streamee, GPL-3.0) ─────────────────────

/// Alignment offsets (`rhs index − lhs index`) worth scanning, most voted first.
pub(crate) fn candidate_shifts(lhs: &[u32], rhs: &[u32]) -> Vec<i32> {
    let mut pos = HashMap::<u32, Vec<usize>>::new();
    for (i, p) in rhs.iter().copied().enumerate() {
        let v = pos.entry(p).or_default();
        if v.len() < 8 {
            v.push(i);
        }
    }
    let mut counts = HashMap::<i32, usize>::new();
    for (li, p) in lhs.iter().copied().enumerate().step_by(2) {
        if let Some(v) = pos.get(&p) {
            for &ri in v {
                *counts.entry(ri as i32 - li as i32).or_default() += 1;
            }
        }
    }
    let mut s: Vec<_> = counts.into_iter().filter(|&(_, c)| c >= 3).collect();
    s.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    s.into_iter().take(32).map(|(k, _)| k).collect()
}

/// Matching runs at one alignment: points within a few bits, gaps bridged,
/// dense enough, of plausible length. Returned in `lhs` seconds.
fn ranges_for_shift(lhs: &[u32], rhs: &[u32], shift: i32, min: f64, max: f64) -> Vec<(f64, f64)> {
    let lo = (-shift).max(0) as usize;
    let ro = shift.max(0) as usize;
    let overlap = lhs.len().saturating_sub(lo).min(rhs.len().saturating_sub(ro));
    let mut out = Vec::new();
    let mut finish = |start: Option<usize>, end: usize, matches: usize| {
        let Some(start) = start else { return };
        let span = end - start + 1;
        let dur = span as f64 * ITEM;
        if (min..=max).contains(&dur) && matches as f64 / span as f64 >= MIN_MATCH_DENSITY && has_range_detail(&lhs[lo + start..=lo + end]) {
            out.push(((lo + start) as f64 * ITEM, (lo + end + 1) as f64 * ITEM));
        }
    };
    let (mut gs, mut last, mut n) = (None, 0usize, 0usize);
    for i in 0..overlap {
        if (lhs[lo + i] ^ rhs[ro + i]).count_ones() > MAX_POINT_BIT_DIFFERENCES {
            continue;
        }
        if gs.is_some() && i - last > MAX_MATCH_GAP_POINTS {
            finish(gs, last, n);
            gs = None;
            n = 0;
        }
        gs.get_or_insert(i);
        last = i;
        n += 1;
    }
    finish(gs, last, n);
    out
}

/// A matched stretch must itself vary: silence or a held tone matches
/// anything at any offset.
fn has_range_detail(points: &[u32]) -> bool {
    let unique = points.iter().copied().collect::<HashSet<_>>().len();
    unique >= 16 && unique * 4 >= points.len()
}

/// Every stretch `a` shares with `b` (seconds from the start of `a`'s window),
/// overlapping finds collapsed to the longest.
#[must_use]
pub fn shared_ranges(a: &[u32], b: &[u32], min: f64, max: f64) -> Vec<(f64, f64)> {
    if !has_detail(a) || !has_detail(b) {
        return Vec::new();
    }
    let mut all: Vec<(f64, f64)> = candidate_shifts(a, b).into_iter().flat_map(|s| ranges_for_shift(a, b, s, min, max)).collect();
    all.sort_by(|x, y| (y.1 - y.0).total_cmp(&(x.1 - x.0)));
    let mut kept: Vec<(f64, f64)> = Vec::new();
    for r in all {
        if !kept.iter().any(|k| r.0 < k.1 && k.0 < r.1) {
            kept.push(r);
        }
    }
    kept
}

/// The stretch most other episodes agree on: `per_ref[i]` is what the current
/// window shares with reference `i`. Returns (start, end, how many references
/// agree), in window seconds. One reference = weak, two or more = strong.
#[must_use]
pub fn consensus(per_ref: &[Vec<(f64, f64)>]) -> Option<(f64, f64, usize)> {
    let agrees = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() <= START_TOL && ((a.1 - a.0) - (b.1 - b.0)).abs() <= LEN_TOL;
    let mut best: Option<(f64, f64, usize)> = None;
    for c in per_ref.iter().flatten().copied() {
        let support = per_ref.iter().filter(|rs| rs.iter().any(|&r| agrees(c, r))).count();
        let better = match best {
            None => true,
            Some(b) => support > b.2 || (support == b.2 && (c.1 - c.0) > (b.1 - b.0) + 0.01),
        };
        if better {
            best = Some((c.0, c.1, support));
        }
    }
    // Report what the agreeing references have in common (the intersection):
    // a skip errs towards showing a second of theme, never towards skipping
    // a second of story.
    let (s, e, n) = best?;
    let (mut lo, mut hi) = (s, e);
    for rs in per_ref {
        if let Some(r) = rs.iter().copied().filter(|&r| agrees((s, e), r)).min_by(|a, b| (a.0 - s).abs().total_cmp(&(b.0 - s).abs())) {
            lo = lo.max(r.0);
            hi = hi.min(r.1);
        }
    }
    (hi - lo >= 3.0).then_some((lo, hi, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random points (xorshift): "unique sound".
    fn noise(seed: u32, n: usize) -> Vec<u32> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x
            })
            .collect()
    }

    fn secs(n: f64) -> usize {
        (n / ITEM).round() as usize
    }

    /// An episode head: own sound, then the theme at `at` seconds, own sound.
    fn episode(seed: u32, at: f64, theme: &[u32], total: f64) -> Vec<u32> {
        let mut v = noise(seed, secs(at));
        v.extend_from_slice(theme);
        let rest = secs(total).saturating_sub(v.len());
        v.extend(noise(seed + 1000, rest));
        v
    }

    #[test]
    fn probe_parses_duration_and_audio_streams() {
        let s = "Input #0, matroska,webm, from 'x.mkv':\n  Duration: 00:23:41.52, start: 0.000000, bitrate: 2000 kb/s\n  Stream #0:0: Video: h264\n  Stream #0:1(tur): Audio: aac (LC), 48000 Hz, stereo\n  Stream #0:2[0x1100](eng): Audio: ac3, 48000 Hz, 5.1(side)\n  Stream #0:3: Audio: aac\n  Stream #0:4(tur): Subtitle: subrip";
        let p = parse_probe(s);
        assert!((p.duration - 1421.52).abs() < 1e-6);
        assert_eq!(p.audio, vec![
            AudioStream { index: 1, lang: Some("tur".into()) },
            AudioStream { index: 2, lang: Some("eng".into()) },
            AudioStream { index: 3, lang: None },
        ]);
        assert_eq!(audio_identity(&p.audio, 2), "lang=eng");
        assert_eq!(audio_identity(&p.audio, 3), "a2");
    }

    #[test]
    fn languages_are_never_mixed() {
        let a = vec![AudioStream { index: 1, lang: Some("eng".into()) }, AudioStream { index: 2, lang: Some("tur".into()) }];
        assert_eq!(stream_for_identity(&a, "lang=tur"), Some(2));
        assert_eq!(stream_for_identity(&a, "lang=jpn"), None);
        // An untagged identity only matches an untagged stream at that position.
        assert_eq!(stream_for_identity(&a, "a0"), None);
        let u = vec![AudioStream { index: 1, lang: Some("und".into()) }];
        assert_eq!(stream_for_identity(&u, "a0"), Some(1));
        assert!(!is_local("https://example.com/a.mkv"));
        assert!(!is_local("\\\\server\\share\\a.mkv"));
    }

    #[test]
    fn shared_theme_is_found_at_its_place() {
        let theme = noise(7, secs(45.0));
        let cur = episode(1, 62.0, &theme, 300.0);
        let r1 = episode(2, 30.0, &theme, 300.0);
        let r2 = episode(3, 95.0, &theme, 300.0);
        let a = shared_ranges(&cur, &r1, MIN_INTRO, MAX_INTRO);
        let b = shared_ranges(&cur, &r2, MIN_INTRO, MAX_INTRO);
        let (s, e, n) = consensus(&[a, b]).expect("found");
        assert_eq!(n, 2);
        assert!((s - 62.0).abs() < 0.5 && (e - 107.0).abs() < 0.5, "{s}-{e}");
    }

    #[test]
    fn small_differences_are_tolerated() {
        let theme = noise(7, secs(40.0));
        // Re-encoded: a couple of bits flipped in every third point.
        let worn: Vec<u32> = theme.iter().enumerate().map(|(i, p)| if i % 3 == 0 { p ^ 0b101 } else { *p }).collect();
        let cur = episode(1, 50.0, &theme, 240.0);
        let r = episode(2, 50.0, &worn, 240.0);
        assert_eq!(shared_ranges(&cur, &r, MIN_INTRO, MAX_INTRO).len(), 1);
    }

    #[test]
    fn logos_silence_and_strangers_are_not_intros() {
        // A 6 s logo shared by all episodes is too short to be an intro.
        let logo = noise(9, secs(6.0));
        let cur = episode(1, 0.0, &logo, 200.0);
        let r = episode(2, 0.0, &logo, 200.0);
        assert!(shared_ranges(&cur, &r, MIN_INTRO, MAX_INTRO).is_empty());
        // Shared silence (a constant point) matches nothing.
        let quiet = vec![0x5555_5555; secs(40.0)];
        let cur = episode(1, 20.0, &quiet, 200.0);
        let r = episode(2, 20.0, &quiet, 200.0);
        assert!(shared_ranges(&cur, &r, MIN_INTRO, MAX_INTRO).is_empty());
        // Unrelated episodes share nothing.
        assert!(shared_ranges(&noise(1, 2000), &noise(2, 2000), MIN_INTRO, MAX_INTRO).is_empty());
    }

    #[test]
    fn a_recap_shared_with_one_episode_loses_to_the_theme() {
        // Recap of episode 2 (a scene from it) at 0–30 s, theme at 40–85 s.
        let theme = noise(7, secs(45.0));
        let scene = noise(77, secs(30.0));
        let mut cur = scene.clone();
        cur.extend(noise(1, secs(10.0)));
        cur.extend_from_slice(&theme);
        cur.extend(noise(2, secs(100.0)));
        let mut prev = noise(3, secs(20.0));
        prev.extend_from_slice(&theme);
        prev.extend(noise(4, secs(30.0)));
        prev.extend_from_slice(&scene);
        prev.extend(noise(5, secs(60.0)));
        let other = episode(6, 25.0, &theme, 200.0);
        let a = shared_ranges(&cur, &prev, MIN_INTRO, MAX_INTRO);
        let b = shared_ranges(&cur, &other, MIN_INTRO, MAX_INTRO);
        assert_eq!(a.len(), 2, "theme and recap both match the previous episode");
        let (s, _, n) = consensus(&[a, b]).unwrap();
        assert_eq!(n, 2);
        assert!((s - 40.0).abs() < 0.5, "the theme, not the recap: {s}");
    }

    #[test]
    fn silencedetect_output_parses() {
        let e = "[silencedetect @ 000001] silence_start: 1.20833
[silencedetect @ 000001] silence_end: 1.9 | silence_duration: 0.69
size=N/A
[silencedetect @ 0x1] silence_start: -0.01
";
        assert_eq!(parse_silences(e, 7.0), vec![(1.20833, 1.9), (0.0, 7.0)]);
        assert!(parse_silences("nothing", 7.0).is_empty());
        let b = "[Parsed_blackdetect_1 @ 00000169c86dba40] black_start:2 black_end:2.96 black_duration:0.96\n[blackdetect @ 1] black_start:5.5\n";
        assert_eq!(parse_blacks(b, 7.0), vec![(2.0, 2.96), (5.5, 7.0)]);
        assert!(parse_blacks(e, 7.0).is_empty());
    }
}
