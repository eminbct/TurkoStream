//! Visual signatures: a sparse, position-free picture fingerprint of the head
//! and tail of an episode, matched across episodes like the audio
//! (`fingerprint`), but blind to the soundtrack — a dub shares the picture.
//!
//! - Decode: the same mpv-cache pieces the audio scan already dumped (no
//!   extra network, no GPU readback), CPU, `-skip_frame noref`, one frame per
//!   `STEP` scaled by FFmpeg's area filter to `GW`×`GH` grey.
//! - Hash: 64-bit difference hash on a 9×8 grid of that grey frame. Flat
//!   frames (black, fades, solid cards) hash to `NONE` and never match.
//! - Match: offsets voted by near-equal hashes, runs at each offset with
//!   ±1 slot phase tolerance (sampling phases of two episodes differ), dense
//!   enough and of at least `MIN_SCENES` distinct shots: a held logo or a
//!   black stretch is no intro.
//! - Boundaries: `cuts` finds hard shot cuts in a short dense window, only
//!   around a candidate end (`refine`), never over the whole episode.
//!
//! Measured on a synthetic clip (`docs/OPERATION_10_4.md` E2.1): decoding
//! dominates, ~0.06 CPU-s per media second for 1080p H.264 and ~0.22 for
//! 4K HEVC 10-bit; the sample rate itself is almost free.

use std::process::Stdio;

use tokio::io::AsyncReadExt;

use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};

/// Seconds between samples.
pub const STEP: f64 = 0.5;
/// Grey frame size handed over by FFmpeg (area-averaged).
pub const GW: usize = 64;
pub const GH: usize = 36;
/// No information (flat picture, never sampled).
pub const NONE: u64 = 0;

/// Bits two samples of the same picture may differ by (re-encodes, phase).
const MAX_BITS: u32 = 10;
/// Bits that make two matched samples different shots.
const SCENE_BITS: u32 = 18;
/// Distinct shots a shared run must hold.
const MIN_SCENES: usize = 4;
/// Known mismatches in a row that end a run.
const MAX_MISS: usize = 4;
/// Unknown slots (never sampled, flat) in a row that end a run.
const MAX_UNKNOWN: usize = 16;
const MIN_DENSITY: f64 = 0.6;
/// Grid standard deviation below which a frame is flat.
const FLAT_STD: f64 = 3.5;
/// Hard cut: hash distance or mean-luma jump between consecutive frames.
const CUT_BITS: u32 = 22;
const CUT_MEAN: i32 = 40;

fn ham(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Mean luma and 64-bit difference hash of a `w`×`h` grey frame.
#[must_use]
pub fn hash_luma(l: &[u8], w: usize, h: usize) -> (u64, u8) {
    if w < 9 || h < 8 || l.len() < w * h {
        return (NONE, 0);
    }
    let mut g = [[0f64; 9]; 8];
    for (gy, row) in g.iter_mut().enumerate() {
        let (y0, y1) = (gy * h / 8, ((gy + 1) * h / 8).max(gy * h / 8 + 1));
        for (gx, cell) in row.iter_mut().enumerate() {
            let (x0, x1) = (gx * w / 9, ((gx + 1) * w / 9).max(gx * w / 9 + 1));
            let mut sum = 0u32;
            for y in y0..y1 {
                sum += l[y * w + x0..y * w + x1].iter().map(|&p| u32::from(p)).sum::<u32>();
            }
            *cell = f64::from(sum) / ((y1 - y0) * (x1 - x0)) as f64;
        }
    }
    let n = 72.0;
    let mean = g.iter().flatten().sum::<f64>() / n;
    let std = (g.iter().flatten().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
    let m = mean.round().clamp(0.0, 255.0) as u8;
    if std < FLAT_STD {
        return (NONE, m);
    }
    let mut bits = 0u64;
    for (y, row) in g.iter().enumerate() {
        for x in 0..8 {
            if row[x] < row[x + 1] {
                bits |= 1 << (y * 8 + x);
            }
        }
    }
    (bits, m)
}

/// Same hash from an RGB24 frame (the credits scan's `visual::W`×`H`).
#[must_use]
pub fn hash_rgb(rgb: &[u8], w: usize, h: usize) -> u64 {
    let luma: Vec<u8> = rgb.chunks_exact(3).take(w * h).map(|p| ((66 * u32::from(p[0]) + 129 * u32::from(p[1]) + 25 * u32::from(p[2]) + 128) >> 8).saturating_add(16).min(255) as u8).collect();
    hash_luma(&luma, w, h).0
}

/// Put timed hashes of `[a, b]` into `seq` (slot `i` = `origin + i * STEP`).
/// Slots never sampled stay `NONE`; a newer sample replaces an older one.
pub fn splice(seq: &mut Vec<u64>, origin: f64, a: f64, b: f64, frames: &[(f64, u64)]) {
    let slot = |t: f64| ((t - origin) / STEP).round();
    let end = slot(b).max(0.0) as usize;
    if seq.len() < end {
        seq.resize(end, NONE);
    }
    for &(t, h) in frames {
        let i = slot(t);
        if t < a - STEP * 0.5 || t > b + STEP * 0.5 || i < 0.0 {
            continue;
        }
        let i = i as usize;
        if i >= seq.len() {
            seq.resize(i + 1, NONE);
        }
        seq[i] = h;
    }
}

/// Samples that carry a picture.
#[must_use]
pub fn known(seq: &[u64]) -> usize {
    seq.iter().filter(|&&h| h != NONE).count()
}

fn near(a: u64, b: u64) -> bool {
    a != NONE && b != NONE && ham(a, b) <= MAX_BITS
}

/// Offsets (`b` slot − `a` slot) worth scanning, most voted first.
fn candidate_shifts(a: &[u64], b: &[u64]) -> Vec<i64> {
    let mut votes = std::collections::HashMap::<i64, usize>::new();
    let bk: Vec<(usize, u64)> = b.iter().copied().enumerate().filter(|x| x.1 != NONE).collect();
    for (i, &h) in a.iter().enumerate() {
        if h == NONE {
            continue;
        }
        for &(j, g) in &bk {
            if ham(h, g) <= MAX_BITS {
                *votes.entry(j as i64 - i as i64).or_default() += 1;
            }
        }
    }
    // Neighbouring offsets are the same alignment seen at another phase.
    let mut v: Vec<(i64, usize)> = votes.iter().map(|(&d, &c)| (d, c + votes.get(&(d - 1)).copied().unwrap_or(0) + votes.get(&(d + 1)).copied().unwrap_or(0))).filter(|x| x.1 >= MIN_SCENES * 2).collect();
    v.sort_unstable_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    let mut out: Vec<i64> = Vec::new();
    for (d, _) in v {
        if !out.iter().any(|o| (o - d).abs() <= 1) {
            out.push(d);
        }
        if out.len() == 16 {
            break;
        }
    }
    out
}

/// One run of matches at one offset.
struct Run {
    first: usize,
    last: usize,
    hits: usize,
    /// Known pairs up to `last` (misses after it are not part of the run).
    seen: usize,
    shots: Vec<u64>,
}

fn ranges_for_shift(a: &[u64], b: &[u64], d: i64, min: f64, max: f64) -> Vec<(f64, f64)> {
    let get = |j: i64| usize::try_from(j).ok().and_then(|j| b.get(j)).copied().unwrap_or(NONE);
    let mut out = Vec::new();
    let finish = |out: &mut Vec<(f64, f64)>, run: Option<Run>| {
        let Some(r) = run else { return };
        let len = (r.last - r.first + 1) as f64 * STEP;
        if (min..=max).contains(&len) && r.hits as f64 >= r.seen as f64 * MIN_DENSITY && r.shots.len() >= MIN_SCENES {
            out.push((r.first as f64 * STEP, (r.last + 1) as f64 * STEP));
        }
    };
    let mut run: Option<Run> = None;
    let (mut miss, mut unknown) = (0usize, 0usize);
    for (i, &h) in a.iter().enumerate() {
        let j = i as i64 + d;
        let (c, l, r) = (get(j), get(j - 1), get(j + 1));
        if h == NONE || (c == NONE && l == NONE && r == NONE) {
            unknown += 1;
            if run.is_some() && unknown > MAX_UNKNOWN {
                finish(&mut out, run.take());
                miss = 0;
            }
            continue;
        }
        unknown = 0;
        if near(h, c) || near(h, l) || near(h, r) {
            let r = run.get_or_insert(Run { first: i, last: i, hits: 0, seen: 0, shots: Vec::new() });
            r.seen += miss + 1;
            miss = 0;
            r.last = i;
            r.hits += 1;
            if !r.shots.iter().any(|&s| ham(s, h) < SCENE_BITS) {
                r.shots.push(h);
            }
        } else if run.is_some() {
            miss += 1;
            if miss > MAX_MISS {
                finish(&mut out, run.take());
                miss = 0;
            }
        }
    }
    finish(&mut out, run);
    out
}

/// Every stretch `a` shares with `b` (seconds from slot 0 of `a`),
/// overlapping finds collapsed to the longest.
#[must_use]
pub fn shared_ranges(a: &[u64], b: &[u64], min: f64, max: f64) -> Vec<(f64, f64)> {
    if known(a) < MIN_SCENES * 2 || known(b) < MIN_SCENES * 2 {
        return Vec::new();
    }
    let mut all: Vec<(f64, f64)> = candidate_shifts(a, b).into_iter().flat_map(|d| ranges_for_shift(a, b, d, min, max)).collect();
    all.sort_by(|x, y| (y.1 - y.0).total_cmp(&(x.1 - x.0)));
    let mut kept: Vec<(f64, f64)> = Vec::new();
    for r in all {
        if !kept.iter().any(|k| r.0 < k.1 && k.0 < r.1) {
            kept.push(r);
        }
    }
    kept
}

/// Hard shot cuts (time of the first frame of the new shot) in densely
/// decoded frames `(t, hash, mean)`.
#[must_use]
pub fn cuts(frames: &[(f64, u64, u8)]) -> Vec<f64> {
    frames
        .windows(2)
        .filter(|p| {
            let (a, b) = (p[0], p[1]);
            let jump = (i32::from(a.2) - i32::from(b.2)).abs() >= CUT_MEAN;
            let changed = a.1 != NONE && b.1 != NONE && ham(a.1, b.1) >= CUT_BITS;
            // Into or out of a flat (black/fade) picture counts as a cut.
            let flat_edge = (a.1 == NONE) != (b.1 == NONE) && (i32::from(a.2) - i32::from(b.2)).abs() >= 12;
            jump || changed || flat_edge
        })
        .map(|p| p[1].0)
        .collect()
}

/// Where the decoder reads from.
pub enum Input<'a> {
    /// `stream::dump_window`'s ffconcat list; time 0 = `start`.
    Concat(&'a str),
    /// A local file, sought to `start`.
    Local(&'a str),
}

/// Grey samples `(t, hash, mean)` of `[start, start + len]`: one per `step`
/// seconds, or every decoded frame when `step` is `None` (short boundary
/// windows only). Times are stream seconds.
pub async fn sample(input: Input<'_>, start: f64, len: f64, step: Option<f64>) -> Result<Vec<(f64, u64, u8)>, String> {
    let (Input::Concat(from) | Input::Local(from)) = &input;
    super::fingerprint::not_web(from)?;
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let sel = step.map(|s| format!("select='isnan(prev_selected_t)+gte(t-prev_selected_t,{:.3})',", s * 0.98)).unwrap_or_default();
    let vf = format!("{sel}scale={GW}:{GH}:flags=area,format=gray,showinfo");
    let mut c = cmd(&ff);
    c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-loglevel", "info", "-threads", "2", "-skip_frame:v", "noref"]);
    let file = match input {
        Input::Concat(list) => {
            c.args(["-copyts", "-f", "concat", "-safe", "0"]);
            list
        }
        Input::Local(path) => {
            c.args(["-ss", &format!("{start:.3}"), "-t", &format!("{len:.3}")]);
            path
        }
    };
    c.args(["-i", file, "-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &vf, "-fps_mode", "vfr", "-f", "rawvideo", "pipe:1"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("stdout yok")?;
    let mut err = child.stderr.take().ok_or("stderr yok")?;
    let (mut buf, mut log) = (Vec::new(), Vec::new());
    let work = async {
        let (r1, r2) = tokio::join!(out.read_to_end(&mut buf), err.read_to_end(&mut log));
        r1.and(r2).map_err(|e| e.to_string())
    };
    tokio::time::timeout(std::time::Duration::from_secs_f64(30.0 + len), work).await.map_err(|_| "görüntü çözme zaman aşımı")??;
    let st = child.wait().await.map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("ffmpeg: {st}"));
    }
    let pts = pts_times(&String::from_utf8_lossy(&log));
    let n = buf.len() / (GW * GH);
    if n != pts.len() {
        return Err(format!("kare zamanı eşleşmedi ({n}/{})", pts.len()));
    }
    Ok(buf
        .chunks_exact(GW * GH)
        .zip(pts)
        .map(|(f, p)| (start + p, f))
        .filter(|(t, _)| *t >= start - 0.05 && *t <= start + len + 0.05)
        .map(|(t, f)| {
            let (h, m) = hash_luma(f, GW, GH);
            (t, h, m)
        })
        .collect())
}

fn pts_times(log: &str) -> Vec<f64> {
    log.lines().filter(|l| l.contains("showinfo") && l.contains(" n:")).filter_map(|l| l.split("pts_time:").nth(1)?.split_whitespace().next()?.parse::<f64>().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A distinct textured grey frame per shot id.
    fn shot(id: u64) -> Vec<u8> {
        let mut z = id.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut cells = [0u8; 72];
        for c in &mut cells {
            z ^= z << 13;
            z ^= z >> 7;
            z ^= z << 17;
            *c = (z % 200) as u8 + 20;
        }
        let mut f = vec![0u8; GW * GH];
        for y in 0..GH {
            for x in 0..GW {
                f[y * GW + x] = cells[(y * 8 / GH) * 9 + x * 9 / GW];
            }
        }
        f
    }

    fn h(id: u64) -> u64 {
        hash_luma(&shot(id), GW, GH).0
    }

    /// `secs` of picture: a new shot every 2 s (`base` + n).
    fn run(base: u64, secs: f64) -> Vec<u64> {
        (0..(secs / STEP) as usize).map(|i| h(base + (i as f64 * STEP / 2.0) as u64)).collect()
    }

    fn episode(seed: u64, at: f64, total: f64, theme: &[u64]) -> Vec<u64> {
        let mut v = run(seed * 10_000, at);
        v.extend_from_slice(theme);
        let rest = total - at - theme.len() as f64 * STEP;
        v.extend(run(seed * 10_000 + 5000, rest));
        v
    }

    #[test]
    fn flat_frames_have_no_hash_and_textures_differ() {
        assert_eq!(hash_luma(&vec![0u8; GW * GH], GW, GH).0, NONE);
        assert_eq!(hash_luma(&vec![128u8; GW * GH], GW, GH).0, NONE);
        assert!(ham(h(1), h(2)) > MAX_BITS);
        // A light re-encode (noise ±2) stays within a few bits.
        let noisy: Vec<u8> = shot(7).iter().enumerate().map(|(i, &p)| p.saturating_add((i % 5) as u8).saturating_sub(2)).collect();
        assert!(ham(hash_luma(&noisy, GW, GH).0, h(7)) <= MAX_BITS);
    }

    #[test]
    fn same_opening_found_wherever_it_starts() {
        let theme = run(777_000, 60.0);
        for (at_a, at_b) in [(10.0, 220.0), (220.0, 480.0), (480.0, 10.0)] {
            let a = episode(1, at_a, 600.0, &theme);
            let b = episode(2, at_b, 600.0, &theme);
            let r = shared_ranges(&a, &b, 15.0, 180.0);
            assert_eq!(r.len(), 1, "{at_a}/{at_b}: {r:?}");
            assert!((r[0].0 - at_a).abs() <= 1.0 && (r[0].1 - (at_a + 60.0)).abs() <= 1.0, "{at_a}: {r:?}");
        }
    }

    #[test]
    fn half_step_phase_and_gaps_still_match() {
        let theme = run(555_000, 40.0);
        let a = episode(1, 30.0, 300.0, &theme);
        // Other episode sampled half a step later: every other slot shifted,
        // and a stretch never sampled (cache gap) inside the opening.
        let mut b = episode(2, 100.0, 300.0, &theme);
        b.insert(0, NONE);
        for s in b.iter_mut().skip(215).take(6) {
            *s = NONE;
        }
        let r = shared_ranges(&a, &b, 15.0, 180.0);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!((r[0].0 - 30.0).abs() <= 1.0 && (r[0].1 - 70.0).abs() <= 1.0, "{r:?}");
    }

    #[test]
    fn logo_black_and_strangers_are_no_opening() {
        // A 30 s held logo (one shot) and black in both: not enough shots.
        let logo: Vec<u64> = std::iter::repeat_n(h(42), 60).chain(std::iter::repeat_n(NONE, 20)).collect();
        let a = episode(1, 50.0, 300.0, &logo);
        let b = episode(2, 150.0, 300.0, &logo);
        assert!(shared_ranges(&a, &b, 15.0, 180.0).is_empty());
        // No shared picture at all (an episode without an opening).
        assert!(shared_ranges(&run(10_000, 300.0), &run(90_000, 300.0), 15.0, 180.0).is_empty());
    }

    #[test]
    fn splice_places_samples_and_cuts_find_shots() {
        let mut seq = Vec::new();
        splice(&mut seq, 0.0, 10.0, 12.0, &[(10.02, 5), (10.49, 6), (11.0, 7), (13.0, 9)]);
        assert_eq!(seq.len(), 24);
        assert_eq!((seq[20], seq[21], seq[22], seq[23]), (5, 6, 7, NONE));
        let f = [(1.0, h(1), 100), (1.04, h(1), 100), (1.08, h(2), 110), (1.12, NONE, 5), (1.16, NONE, 4), (1.2, h(3), 120)];
        assert_eq!(cuts(&f), vec![1.08, 1.12, 1.2]);
    }
}
