//! Live Visual Sync: the constant offset between the playing video and a dub
//! candidate's picture, from mpv's `fingerprint` filter (16×16 gray, one per
//! frame). The playing side is captured live; the candidate side is read
//! headless over a bounded range (`bridge::fusion_visual`).
//!
//! Method (validated on synthetic fixtures, `fixtures/`):
//! - per frame 736 bits: above-median cells (256), horizontal (240) and
//!   vertical (240) gradient signs; monotone, so a different encode, scale,
//!   crop or transfer (PQ vs SDR) moves few bits;
//! - frames are placed on the playing side's own frame grid from their real
//!   PTS (no frame rate is assumed; the candidate is resampled onto that grid);
//! - per diagonal (`live slot − candidate slot`) prefix sums of the Hamming
//!   distance; 8 s windows every 2 s; a window votes when its best mean
//!   distance is low and clearly beats every offset more than 2 s away;
//! - one offset needs at least two agreeing windows over 6 s and no rival half
//!   as strong: a recap scene or a shared title card matches somewhere else
//!   for real, and a single window cannot tell.
//!
//! The offset is the median `candidate PTS − live PTS` of the matched frames
//! (`t_dub = t_video + offset`). Film-rate rounding needs distant confirmation.
//! PAL speedup, variable frame rate and drift are never fitted.

use std::collections::BTreeMap;

/// Bits per frame and the words holding them.
pub const BITS: u32 = 736;
const WORDS: usize = 12;
pub type Feat = [u64; WORDS];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub pts: f64,
    /// Features of the whole 16×16 image (no bar removed).
    pub f: Feat,
    /// The gray image of a parsed frame: `votes` removes black bars once
    /// for a whole window from it (`window_bars`), never frame by frame.
    pub g: Option<[u8; 256]>,
}

/// 512 hex digits → the 16×16 gray image.
pub fn gray(hex: &str) -> Option<[u8; 256]> {
    let h = hex.trim().as_bytes();
    if h.len() != 512 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut g = [0u8; 256];
    for (i, px) in g.iter_mut().enumerate() {
        *px = (nib(h[2 * i])? << 4) | nib(h[2 * i + 1])?;
    }
    Some(g)
}

/// The 736 feature bits, first bit most significant (the order the fixtures
/// were written in; only Hamming distances are ever taken).
pub fn features(g: &[u8; 256]) -> Feat {
    let mut s = *g;
    s.sort_unstable();
    let med = s[128];
    let mut f = [0u64; WORDS];
    let mut k = 0usize;
    let mut put = |b: bool| {
        if b {
            f[k / 64] |= 1 << (63 - k % 64);
        }
        k += 1;
    };
    for &x in g {
        put(x > med);
    }
    for y in 0..16 {
        for x in 0..15 {
            put(g[y * 16 + x + 1] > g[y * 16 + x]);
        }
    }
    for y in 0..15 {
        for x in 0..16 {
            put(g[(y + 1) * 16 + x] > g[y * 16 + x]);
        }
    }
    f
}

pub(crate) fn ham(a: &Feat, b: &Feat) -> u32 {
    a.iter().zip(b).map(|(x, y)| (x ^ y).count_ones()).sum()
}

// Normalise only symmetric, flat black borders. Work on the fingerprint,
// never the decoded picture. The median/gradient bits remain rank based,
// so a monotone change of luminance does not require an HDR conversion.
/// Flat black (left/right, top/bottom) bars of one frame, 0..=3 each.
fn bars_of(g: &[u8; 256]) -> (usize, usize) {
    let bars = |vertical: bool| {
        let range = |n: usize| {
            let mut lo = 255;
            let mut hi = 0;
            let mut sum = 0u16;
            for i in 0..16 {
                let p = g[if vertical { i * 16 + n } else { n * 16 + i }];
                lo = lo.min(p);
                hi = hi.max(p);
                sum += u16::from(p);
            }
            (hi, hi - lo, sum / 16)
        };
        let flat = |n| { let (hi, spread, _) = range(n); hi <= 24 && spread <= 4 };
        let solid = (0..3).take_while(|&i| flat(i) && flat(15 - i)).count();
        // mpv averages the inner edge with the picture. Allow one blended
        // row only behind a solid bar and with a clear step on both sides.
        let edge = |n, next| {
            let (hi, _, mean) = range(n);
            hi <= 40 && mean <= 25 && range(next).2 >= mean + 32
        };
        if (1..3).contains(&solid) && edge(solid, solid + 1) && edge(15 - solid, 14 - solid) {
            solid + 1
        } else {
            solid
        }
    };
    (bars(true), bars(false))
}

/// `g` without `left` columns and `top` rows on each side, rescaled to 16×16.
fn crop(g: &[u8; 256], left: usize, top: usize) -> [u8; 256] {
    if left + top == 0 { return *g; }
    let coord = |i: usize, border: usize| {
        let n = i * (15 - 2 * border);
        (border + n / 15, n % 15)
    };
    std::array::from_fn(|i| {
        let (x, dx) = coord(i % 16, left);
        let (y, dy) = coord(i / 16, top);
        let row = |j: usize| usize::from(g[j*16+x]) * (15-dx) + usize::from(g[j*16+(x+1).min(15)]) * dx;
        ((row(y) * (15-dy) + row((y+1).min(15)) * dy + 112) / 225) as u8
    })
}

#[cfg(test)]
fn active_picture(g: &[u8; 256]) -> [u8; 256] {
    let (left, top) = bars_of(g);
    crop(g, left, top)
}

/// The bars of a whole capture. A frame decides only when its centre is
/// clearly brighter than any bar; a bar counts when at least 85 % of those
/// frames show it. A dark scene's flat top rows are no letterbox, and live
/// and candidate frames of one scene must never be cropped differently.
fn window_bars(fr: &[Frame]) -> (usize, usize) {
    const BRIGHT: u32 = 40;
    let seen: Vec<(usize, usize)> = fr
        .iter()
        .filter_map(|f| f.g)
        .filter(|g| {
            let centre: u32 = (4..12).flat_map(|y| (4..12).map(move |x| u32::from(g[y * 16 + x]))).sum();
            centre / 64 >= BRIGHT
        })
        .map(|g| bars_of(&g))
        .collect();
    let need = (seen.len() * 17).div_ceil(20).max(4);
    let side = |pick: fn(&(usize, usize)) -> usize| {
        (1..=3).rev().find(|&b| seen.iter().filter(|s| pick(s) >= b).count() >= need).unwrap_or(0)
    };
    (side(|s| s.0), side(|s| s.1))
}

/// Features with the capture's common bars removed (`window_bars`).
fn cropped(mut fr: Vec<Frame>) -> Vec<Frame> {
    let (left, top) = window_bars(&fr);
    if left + top > 0 {
        for f in &mut fr {
            if let Some(g) = f.g {
                f.f = features(&crop(&g, left, top));
            }
        }
    }
    fr
}

pub fn frame(pts: f64, hex: &str) -> Option<Frame> {
    pts.is_finite().then_some(())?;
    let g = gray(hex)?;
    Some(Frame { pts, f: features(&g), g: Some(g) })
}

/// One `print=yes` log line of the filter: `<pts>: <512 hex>`.
pub fn parse_print(line: &str) -> Option<Frame> {
    let (p, h) = line.trim().split_once(": ")?;
    frame(p.trim().parse().ok()?, h)
}

/// `vf-metadata/<label>` (`fpN.pts`, `fpN.hex`; the ring's last frames).
pub fn parse_metadata(json: &str) -> Vec<Frame> {
    let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    m.iter()
        .filter_map(|(k, v)| {
            let base = k.strip_suffix(".hex")?;
            let pts = m.get(&format!("{base}.pts"))?.as_str()?.parse().ok()?;
            frame(pts, v.as_str()?)
        })
        .collect()
}

/// Frames keyed by real PTS (µs): a frame seen twice (the ring is read again
/// before it turned over) is one frame; a missing one stays missing.
#[derive(Default, Clone)]
pub struct Capture(BTreeMap<i64, Frame>);

/// Frames within 5 ms are the same frame (e.g. live exact PTS vs Matroska
/// 1 ms-rounded cache-dump PTS). Even 120 fps frames are 8.33 ms apart.
const DEDUP_US: i64 = 5_000;

impl Capture {
    /// Adds frames; returns how many were new.
    pub fn add(&mut self, frames: impl IntoIterator<Item = Frame>) -> usize {
        let n = self.0.len();
        for f in frames {
            let key = (f.pts * 1e6).round() as i64;
            if self.0.range(key.saturating_sub(DEDUP_US)..=key.saturating_add(DEDUP_US)).next().is_none() {
                self.0.insert(key, f);
            }
        }
        self.0.len() - n
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn frames(&self) -> Vec<Frame> {
        self.0.values().copied().collect()
    }

    /// Frames at or after `min_pts` (with a small 50 ms tolerance).
    pub fn frames_since(&self, min_pts: f64) -> Vec<Frame> {
        let lo = ((min_pts - 0.05) * 1e6).floor() as i64;
        self.0.range(lo..).map(|(_, f)| *f).collect()
    }

    /// Count and `(first, last)` PTS of frames at or after `min_pts`.
    pub fn window_since(&self, min_pts: f64) -> (usize, Option<(f64, f64)>) {
        let lo = ((min_pts - 0.05) * 1e6).floor() as i64;
        let mut it = self.0.range(lo..);
        let Some((_, first)) = it.next() else { return (0, None) };
        let mut count = 1usize;
        let mut last = first.pts;
        for (_, f) in it {
            count += 1;
            last = f.pts;
        }
        (count, Some((first.pts, last)))
    }

    /// Drop frames older than `max_age_s` before the newest frame so a reused
    /// capture stays bounded in memory across candidates.
    pub fn prune_older_than(&mut self, max_age_s: f64) {
        let Some((&newest, _)) = self.0.iter().next_back() else { return };
        let keep_from = newest - (max_age_s * 1e6).round() as i64;
        self.0.retain(|&k, _| k >= keep_from);
    }

    /// First and last PTS.
    pub fn span(&self) -> Option<(f64, f64)> {
        Some((self.0.values().next()?.pts, self.0.values().next_back()?.pts))
    }

    /// Frames missing between captured ones, given the frame period: a gap of
    /// `k` periods is `k − 1` lost frames.
    pub fn lost(&self, period: f64) -> usize {
        self.0.values().zip(self.0.values().skip(1)).map(|(a, b)| (((b.pts - a.pts) / period).round() as usize).saturating_sub(1)).sum()
    }
}

/// Frame period from real PTS: the mean of the ordinary steps (a missing
/// frame's double step left out). Containers round timestamps (Matroska: 1 ms),
/// so a step is ordinary within 2 ms. Too many steps that are no multiple of
/// the period: variable frame rate.
pub fn period(pts: &[f64]) -> Result<f64, String> {
    let d: Vec<f64> = pts.windows(2).map(|w| w[1] - w[0]).filter(|x| *x > 0.0).collect();
    if d.len() < 24 {
        return Err("çok az kare".into());
    }
    let mut s = d.clone();
    s.sort_by(f64::total_cmp);
    let med = s[s.len() / 2];
    let base: Vec<f64> = d.iter().copied().filter(|x| *x < 1.5 * med).collect();
    let t = base.iter().sum::<f64>() / base.len() as f64;
    let tol = 0.002 + 0.02 * t;
    let odd = d.iter().filter(|x| {
        let k = (*x / t).round();
        k < 1.0 || (*x - k * t).abs() > tol
    });
    if odd.count() * 10 > d.len() {
        return Err("değişken kare hızı".into());
    }
    Ok(t)
}

#[derive(Clone, Debug)]
pub struct Params {
    /// Window and step (s).
    pub win: f64,
    pub step: f64,
    /// Share of a window's frames that must be present, and paired.
    pub cover: f64,
    /// Best mean distance a voting window may have…
    pub max_s1: f64,
    /// …and its lead over any offset farther than `exclude` seconds.
    pub min_margin: f64,
    pub exclude: f64,
    /// Mean change between consecutive frames: a still picture matches anything.
    pub min_motion: f64,
    /// Agreeing windows (offsets within one frame) and the time they span (s).
    pub min_windows: usize,
    pub min_span: f64,
}

impl Default for Params {
    /// The synthetic set's zero-wrong point (32 s sessions); start values,
    /// to be confirmed on real releases.
    fn default() -> Self {
        Self { win: 8.0, step: 2.0, cover: 0.8, max_s1: 0.20, min_margin: 0.16, exclude: 2.0, min_motion: 0.02, min_windows: 2, min_span: 6.0 }
    }
}

/// One window's vote.
#[derive(Clone, Debug)]
pub struct Vote {
    /// Live PTS where the window starts.
    pub start: f64,
    /// Best diagonal (live slots) and its offset from the matched frames' PTS.
    pub d: i64,
    pub offset: f64,
    pub s1: f64,
    /// Best distance more than `exclude` away (1.0: none).
    pub s2: f64,
    pub motion: f64,
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// One constant offset (`t_dub = t_video + offset`).
    Lock { offset: f64, windows: usize, span: f64, s1: f64, margin: f64 },
    /// No claim yet: nothing clear, too little, or rival offsets.
    Open(&'static str),
    /// Matched content that a constant offset cannot play: speed, VFR, drift.
    Unsupported(String),
}

/// A side's grid from its first PTS: per slot, the frame there.
struct Grid {
    slots: Vec<Option<usize>>,
}

/// Live frames on their own grid.
fn live_grid(fr: &[Frame], t: f64) -> Grid {
    let l0 = fr[0].pts;
    let n = ((fr[fr.len() - 1].pts - l0) / t).round() as usize + 1;
    let mut slots = vec![None; n];
    for (i, f) in fr.iter().enumerate() {
        let k = ((f.pts - l0) / t).round() as usize;
        if k < n && slots[k].is_none() {
            slots[k] = Some(i);
        }
    }
    Grid { slots }
}

/// Candidate frames resampled onto a grid of period `t` from its first PTS:
/// each slot takes the nearest frame within half the coarser period.
fn ref_grid(fr: &[Frame], t: f64, t_ref: f64) -> Grid {
    let r0 = fr[0].pts;
    let n = ((fr[fr.len() - 1].pts - r0) / t).round() as usize + 1;
    let tol = t.max(t_ref) / 2.0 + 0.001;
    let mut slots = vec![None; n];
    let mut j = 0;
    for (k, s) in slots.iter_mut().enumerate() {
        let at = r0 + k as f64 * t;
        while j + 1 < fr.len() && (fr[j + 1].pts - at).abs() <= (fr[j].pts - at).abs() {
            j += 1;
        }
        if (fr[j].pts - at).abs() <= tol {
            *s = Some(j);
        }
    }
    Grid { slots }
}

fn sorted(fr: &[Frame]) -> Vec<Frame> {
    let mut v = fr.to_vec();
    v.sort_by(|a, b| a.pts.total_cmp(&b.pts));
    v.dedup_by(|a, b| (a.pts - b.pts).abs() < 0.005);
    v
}

/// Window votes of `live` against `cand`. `Err`: the two cannot be compared
/// with a constant offset (another speed, a variable frame rate).
pub fn votes(live: &[Frame], cand: &[Frame], p: &Params) -> Result<Vec<Vote>, String> {
    let (live, cand) = (cropped(sorted(live)), cropped(sorted(cand)));
    let t = period(&live.iter().map(|f| f.pts).collect::<Vec<_>>()).map_err(|e| format!("oynatılan video: {e}"))?;
    let t_ref = period(&cand.iter().map(|f| f.pts).collect::<Vec<_>>()).map_err(|e| format!("aday: {e}"))?;
    let ratio = t_ref / t;
    // Rounded PTS and 1000/1001 film cadence are close enough for a
    // local measurement. Keep real timestamps for the distant drift check.
    if (ratio - 1.0).abs() > 0.0015 && (ratio - 1.0).abs() < 0.1 {
        return Err(format!("kare hızı {:.3} / {:.3} fps: hız farkı (PAL ya da kayma) desteklenmiyor", 1.0 / t, 1.0 / t_ref));
    }
    // A discontinuous HLS timestamp must not size an unbounded grid.
    let slots = |fr: &[Frame]| (fr[fr.len()-1].pts - fr[0].pts) / t;
    if slots(&live) > 32_768.0 || slots(&cand) > 65_536.0 {
        return Err("görüntü zaman çizgisi kesintili".into());
    }
    let lg = live_grid(&live, t);
    let rg = ref_grid(&cand, t, t_ref);
    let (nl, nr) = (lg.slots.len() as i64, rg.slots.len() as i64);
    let w = (p.win / t).round() as i64;
    let step = ((p.step / t).round() as i64).max(1);
    let ex = (p.exclude / t).round() as i64;
    let feat_l = |i: i64| lg.slots[i as usize].map(|k| &live[k].f);
    let feat_r = |j: i64| rg.slots[j as usize].map(|k| &cand[k].f);

    // Windows with enough live frames.
    let mut wins: Vec<(i64, usize)> = Vec::new();
    let mut s = 0;
    while s + w <= nl {
        let present = (s..s + w).filter(|&i| lg.slots[i as usize].is_some()).count();
        if present as f64 >= p.cover * w as f64 {
            wins.push((s, present));
        }
        s += step;
    }
    if wins.is_empty() {
        return Ok(Vec::new());
    }
    // Per diagonal d (live slot − candidate slot): prefix sums over live slots.
    let (d_lo, d_hi) = (-(nr - 1), nl - 1);
    let nd = (d_hi - d_lo + 1) as usize;
    if wins.len().saturating_mul(nd) > 8_000_000 {
        return Err("görüntü zaman çizgisi kesintili".into());
    }
    let mut score = vec![f32::NAN; wins.len() * nd];
    let mut hp = vec![0u32; nl as usize + 1];
    let mut cp = vec![0u32; nl as usize + 1];
    for d in d_lo..=d_hi {
        let (lo, hi) = (d.max(0), nl.min(nr + d));
        if lo >= hi {
            continue;
        }
        let (mut h, mut c) = (0u32, 0u32);
        for i in 0..nl {
            if i >= lo && i < hi {
                if let (Some(a), Some(b)) = (feat_l(i), feat_r(i - d)) {
                    h += ham(a, b);
                    c += 1;
                }
            }
            hp[i as usize + 1] = h;
            cp[i as usize + 1] = c;
        }
        let di = (d - d_lo) as usize;
        for (wi, &(s, present)) in wins.iter().enumerate() {
            let (a, b) = (s as usize, (s + w) as usize);
            let n = cp[b] - cp[a];
            if n > 0 && f64::from(n) >= p.cover * present as f64 {
                score[wi * nd + di] = (f64::from(hp[b] - hp[a]) / f64::from(n) / f64::from(BITS)) as f32;
            }
        }
    }
    let mut out = Vec::with_capacity(wins.len());
    for (wi, &(s, _)) in wins.iter().enumerate() {
        let row = &score[wi * nd..(wi + 1) * nd];
        let start = live[0].pts + s as f64 * t;
        let motion = {
            let m: Vec<f64> = (s + 1..s + w).filter_map(|i| Some(f64::from(ham(feat_l(i)?, feat_l(i - 1)?)) / f64::from(BITS))).collect();
            if m.is_empty() { 0.0 } else { m.iter().sum::<f64>() / m.len() as f64 }
        };
        let Some((b1, s1)) = row.iter().enumerate().filter(|(_, x)| !x.is_nan()).min_by(|a, b| a.1.total_cmp(b.1)).map(|(i, x)| (i, f64::from(*x))) else {
            out.push(Vote { start, d: 0, offset: f64::NAN, s1: 1.0, s2: 1.0, motion, ok: false });
            continue;
        };
        let d1 = b1 as i64 + d_lo;
        let s2 = row.iter().enumerate().filter(|(i, x)| !x.is_nan() && (*i as i64 + d_lo - d1).abs() > ex).map(|(_, x)| f64::from(*x)).fold(1.0, f64::min);
        // The offset from the frames themselves, not from the grid.
        let mut offs: Vec<f64> = (s..s + w).filter(|&i| i - d1 >= 0 && i - d1 < nr).filter_map(|i| Some(cand[rg.slots[(i - d1) as usize]?].pts - live[lg.slots[i as usize]?].pts)).collect();
        offs.sort_by(f64::total_cmp);
        let offset = offs.get(offs.len() / 2).copied().unwrap_or(f64::NAN);
        // For ultra-strong normal-mode matches (<= 0.10, i.e. >= 90% bit-identical
        // in slow/dim dialogue scenes where runner-up frames sit near ~0.20),
        // require a >= 0.11 gap (> 2x runner-up) instead of 0.16; strict quick
        // mode (min_margin = 0.25) keeps its full margin.
        let min_margin = if s1 <= 0.10 && p.min_margin <= 0.16 { 0.11 } else { p.min_margin };
        let ok = s1 <= p.max_s1 && s2 - s1 >= min_margin && motion >= p.min_motion && offset.is_finite();
        out.push(Vote { start, d: d1, offset, s1, s2, motion, ok });
    }
    Ok(out)
}

/// The session's answer from its window votes; `period` is the live frame period.
pub fn decide(votes: &[Vote], period: f64, p: &Params) -> Outcome {
    let acc: Vec<&Vote> = votes.iter().filter(|v| v.ok).collect();
    if acc.is_empty() {
        return Outcome::Open("görüntüde belirgin eşleşme yok");
    }
    // Offsets within one frame of a cluster's first one join it, in order.
    let mut cl: Vec<(i64, Vec<&Vote>)> = Vec::new();
    for v in acc {
        match cl.iter_mut().find(|(k, _)| (k - v.d).abs() <= 1) {
            Some((_, c)) => c.push(v),
            None => cl.push((v.d, vec![v])),
        }
    }
    cl.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    let top = &cl[0].1;
    let ru = cl.get(1).map_or(0, |c| c.1.len());
    let span = top[top.len() - 1].start - top[0].start;
    if ru * 2 >= top.len() {
        return Outcome::Open("birden çok olası ofset (tekrar eden sahne?)");
    }
    if top.len() < p.min_windows || span + 1e-9 < p.min_span {
        return Outcome::Open("yetersiz kanıt");
    }
    let mut offs: Vec<f64> = top.iter().map(|v| v.offset).collect();
    offs.sort_by(f64::total_cmp);
    if offs[offs.len() - 1] - offs[0] > 1.5 * period {
        return Outcome::Unsupported(format!("ofset kayıyor ({:+.3} → {:+.3} s)", offs[0], offs[offs.len() - 1]));
    }
    Outcome::Lock {
        offset: offs[offs.len() / 2],
        windows: top.len(),
        span,
        s1: top.iter().map(|v| v.s1).fold(0.0, f64::max),
        margin: top.iter().map(|v| v.s2 - v.s1).fold(1.0, f64::min),
    }
}

/// Candidate seconds per second on the main clock. Snap only to known
/// film rates: estimating a slope from rounded packet PTS accumulates drift.
pub fn film_ratio(live: &[Frame], cand: &[Frame]) -> Option<f64> {
    let fps = |frames: &[Frame]| {
        let measured = period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>()).ok()?.recip();
        [25., 24., 24000. / 1001.].into_iter().find(|f| (measured - f).abs() < 0.009)
    };
    let ratio = fps(live)? / fps(cand)?;
    (ratio != 1.).then_some(ratio)
}

pub fn on_main_clock(frames: &mut [Frame], rate: f64) {
    for f in frames { f.pts /= rate; }
}

/// Minimum live span for the stricter early pass.
pub const QUICK_SPAN: f64 = 8.0;

/// Three high-contrast votes across eight seconds, or the normal longer
/// pass once enough frames arrive. An early miss must not widen the search.
pub fn live_match(live: &[Frame], cand: &[Frame]) -> (Outcome, Vec<Vote>, bool) {
    let cadence = |fr: &[Frame]| period(&fr.iter().map(|f| f.pts).collect::<Vec<_>>()).ok();
    let verify_rate = cadence(live).zip(cadence(cand))
        .is_some_and(|(a,b)| (b/a - 1.0).abs() > 0.0005 && (b/a - 1.0).abs() <= 0.0015);
    let quick = live.first().zip(live.last()).is_some_and(|(a,b)| b.pts - a.pts < 14.0);
    let params = if quick {
        Params { win: 4., min_span: 3.95, min_windows: 3, max_s1: 0.12, min_margin: 0.25, ..Params::default() }
    } else { Params::default() };
    let (out, votes) = analyse(live, cand, &params);
    (out, votes, verify_rate)
}

pub fn analyse(live: &[Frame], cand: &[Frame], p: &Params) -> (Outcome, Vec<Vote>) {
    // A short or empty reference is missing evidence. Only a measured
    // cadence or drift conflict can veto an independently verified audio map.
    if live.len() < 25 || cand.len() < 25 {
        return (Outcome::Open("görüntü yetersiz"), Vec::new());
    }
    let t = period(&sorted(live).iter().map(|f| f.pts).collect::<Vec<_>>());
    match (votes(live, cand, p), t) {
        (Ok(v), Ok(t)) => (decide(&v, t, p), v),
        (Err(e), _) | (_, Err(e)) => (Outcome::Unsupported(e), Vec::new()),
    }
}

#[cfg(test)]
/// `fixtures/*.bin`: u32 LE PTS (µs) + the 92 feature bytes, written by
/// the feasibility probe's `match.py` feature function.
pub(crate) fn fixture(b: &[u8]) -> Vec<Frame> {
    b.chunks_exact(96)
        .map(|c| {
            let pts = f64::from(u32::from_le_bytes(c[..4].try_into().unwrap())) / 1e6;
            let mut x = [0u8; 96];
            x[..92].copy_from_slice(&c[4..]);
            let mut f = [0u64; WORDS];
            for (k, w) in f.iter_mut().enumerate() {
                *w = u64::from_be_bytes(x[k * 8..k * 8 + 8].try_into().unwrap());
            }
            Frame { pts, f, g: None }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::fixture as load;

    macro_rules! fx {
        ($n:literal) => {
            load(include_bytes!(concat!("fixtures/", $n, ".bin")))
        };
    }

    const T: f64 = 1001.0 / 24000.0;

    #[test]
    fn features_match_the_probe() {
        let txt = include_str!("fixtures/features.txt");
        let mut n = 0;
        for l in txt.lines() {
            let (hex, want) = l.split_once(' ').unwrap();
            let f = features(&gray(hex).unwrap());
            let got: String = f.iter().flat_map(|w| w.to_be_bytes()).take(92).map(|b| format!("{b:02x}")).collect();
            assert_eq!(got, want);
            n += 1;
        }
        assert_eq!(n, 5);
    }

    #[test]
    fn parses_metadata_and_log_lines() {
        let hex = include_str!("fixtures/features.txt").split(' ').next().unwrap();
        let j = format!(r#"{{"fp0.pts":"12.345000","fp0.hex":"{hex}","fp1.pts":"12.386708","fp1.hex":"{hex}","type":"gray-hex-16x16"}}"#);
        let mut v = parse_metadata(&j);
        v.sort_by(|a, b| a.pts.total_cmp(&b.pts));
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].pts, 12.345);
        assert!(parse_print(&format!("3.003000: {hex}")).is_some_and(|f| f.pts == 3.003));
        assert!(parse_print("3.0: abc").is_none());
        let mut c = Capture::default();
        assert_eq!(c.add(v.clone()), 2);
        assert_eq!(c.add(v), 0, "the same PTS again is one frame");
    }

    #[test]
    fn capture_window_since_and_pruning_keep_recent_frames() {
        let mut c = Capture::default();
        c.add((0..120).map(|k| Frame { pts: k as f64, f: [0; WORDS], g: None }));
        let (n, sp) = c.window_since(100.0);
        assert_eq!(n, 20);
        assert_eq!(sp, Some((100.0, 119.0)));
        assert_eq!(c.frames_since(110.0).len(), 10);
        c.prune_older_than(90.0);
        let (a, b) = c.span().unwrap();
        assert!((a - 29.0).abs() < 1e-6 && (b - 119.0).abs() < 1e-6, "kept last 90 s: {a}..{b}");
    }

    #[test]
    fn period_from_rounded_pts_and_missing_frames() {
        // Matroska rounds to 1 ms; frames 10 and 11 are missing.
        let pts: Vec<f64> = (0..200).filter(|k| *k != 10 && *k != 11).map(|k| (k as f64 * T * 1000.0).round() / 1000.0).collect();
        let t = period(&pts).unwrap();
        assert!((t - T).abs() < 1e-4, "{t}");
        let mut c = Capture::default();
        c.add(pts.iter().map(|&p| Frame { pts: p, f: [0; WORDS], g: None }));
        assert_eq!(c.lost(t), 2);
        // Irregular steps: variable frame rate.
        let vfr: Vec<f64> = (0..200).map(|k| k as f64 * 0.033 + if k % 3 == 0 { 0.011 } else { 0.0 }).collect();
        assert!(period(&vfr).is_err());
    }

    #[test]
    fn capture_dedups_matroska_rounded_dump_against_live_exact_pts() {
        // Simulate forward RAM-cache dump (Matroska 1 ms rounded PTS) followed
        // by live playback arriving through the same frames with exact 1001/24000 PTS.
        let mut c = Capture::default();
        let dumped: Vec<Frame> = (0..200)
            .map(|k| Frame { pts: (k as f64 * T * 1000.0).round() / 1000.0, f: [k as u64; WORDS], g: None })
            .collect();
        let live: Vec<Frame> = (0..200)
            .map(|k| Frame { pts: k as f64 * T, f: [k as u64; WORDS], g: None })
            .collect();
        assert_eq!(c.add(dumped), 200);
        assert_eq!(c.add(live), 0, "live exact PTS must not duplicate 1 ms-rounded dump frames");
        let pts: Vec<f64> = c.frames().into_iter().map(|f| f.pts).collect();
        assert_eq!(pts.len(), 200);
        let t = period(&pts).expect("must not falsely report variable frame rate");
        assert!((t - T).abs() < 1e-4, "{t}");
    }

    /// Every 32 s stretch of the live capture (13 windows), as playback would
    /// see it: a lock is always the true offset; locks where the candidate
    /// covers the stretch.
    fn sessions(live: &[Frame], cand: &[Frame], truth: Option<f64>, p: &Params) -> (usize, usize, usize) {
        let v = votes(live, cand, p).unwrap();
        let (mut lock, mut wrong, mut n) = (0, 0, 0);
        for s0 in 0..v.len().saturating_sub(12) {
            n += 1;
            if let Outcome::Lock { offset, .. } = decide(&v[s0..s0 + 13], T, p) {
                match truth {
                    Some(t) if (offset - t).abs() <= T / 2.0 => lock += 1,
                    _ => {
                        wrong += 1;
                        eprintln!("wrong lock {offset:+.3} at {:.1} s", v[s0].start);
                    }
                }
            }
        }
        (lock, wrong, n)
    }

    #[test]
    fn regression_on_probe_fixtures() {
        let p = Params::default();
        let lives = [("1080", fx!("live_v1080")), ("4kHDR", fx!("live_v4k_hdr"))];
        // (name, frames, truth offset in seconds: t_dub = t_video + offset)
        let cands = [
            ("r720 hevc +72", fx!("ref_r720_p72"), Some(-72.0 * T)),
            ("r480 h264 −48", fx!("ref_r480_m48"), Some(48.0 * T)),
            ("r544 crop +36", fx!("ref_r544crop_p36"), Some(-36.0 * T)),
            ("4K HDR 20–60 s", fx!("ref_v4k_hdr_20_60"), Some(0.0)),
            ("wrong video", fx!("ref_wrong720"), None),
        ];
        let mut total_wrong = 0;
        for (ln, live) in &lives {
            for (cn, cand, truth) in &cands {
                let t = std::time::Instant::now();
                let (lock, wrong, n) = sessions(live, cand, *truth, &p);
                eprintln!("{ln} vs {cn}: {lock} locks, {wrong} wrong of {n} sessions ({:?})", t.elapsed());
                total_wrong += wrong;
                if truth.is_none() {
                    assert_eq!(lock, 0);
                } else {
                    assert!(lock > 0, "{ln} vs {cn}: never locked");
                }
            }
        }
        assert_eq!(total_wrong, 0, "a lock on a wrong offset");
    }

    #[test]
    fn whole_capture_locks_and_reports_pts_offset() {
        let p = Params::default();
        let live = fx!("live_v1080");
        // The first 30 s of playback against the +72 candidate: one lock, the PTS offset.
        let part: Vec<Frame> = live.iter().copied().filter(|f| f.pts < 32.0).collect();
        match analyse(&part, &fx!("ref_r720_p72"), &p).0 {
            Outcome::Lock { offset, windows, .. } => {
                assert!((offset + 72.0 * T).abs() < 0.002, "{offset}");
                assert!(windows >= 2);
            }
            o => panic!("{o:?}"),
        }
        // The wrong video never locks, over the whole capture.
        assert!(!matches!(analyse(&live, &fx!("ref_wrong720"), &p).0, Outcome::Lock { .. }));
    }

    #[test]
    fn op12_fast_lock_rejects_wrong_and_static_video() {
        let live = fx!("live_v1080");
        let wrong = fx!("ref_wrong720");
        let mut locks = 0;
        for part in live.chunks_exact(200).take(8) {
            if let Outcome::Lock { offset, .. } = live_match(part, part).0 {
                assert!(offset.abs() < 0.001);
                locks += 1;
            }
            assert!(!matches!(live_match(part, &wrong[..400]).0, Outcome::Lock { .. }));
        }
        assert!(locks > 0);
        let still: Vec<_> = live[..200].iter().map(|f| Frame { pts: f.pts, f: live[0].f, g: None }).collect();
        assert!(!matches!(live_match(&still, &still).0, Outcome::Lock { .. }));
    }

    #[test]
    fn op12_letterbox_and_luminance() {
        let picture = |x: usize, y: f64| (45. + 5. * x as f64 + 4. * y + 22. * (y*0.65+x as f64*0.5).sin()) as u8;
        let plain = std::array::from_fn(|i| picture(i%16, (i/16) as f64));
        let bars = std::array::from_fn(|i| {
            let y = i/16;
            if !(2..14).contains(&y) { return 16; }
            picture(i%16, (y-2) as f64 * 15./11.) / 2 + 30
        });
        let distance = |g| ham(&features(&plain), &features(g));
        assert!(distance(&active_picture(&bars)) < distance(&bars) / 2);
        let mut blended = bars;
        for x in 0..16 {
            blended[16 + x] = (5 + x * 9 % 28) as u8;
            blended[224 + x] = (7 + x * 7 % 25) as u8;
        }
        assert_eq!(active_picture(&blended), active_picture(&bars));
        assert_eq!(active_picture(&plain), plain);
    }

    /// A dark scene's flat top/bottom rows look like a letterbox frame by
    /// frame; a slightly brighter release of the same scene does not. The
    /// window decision never crops either one, so both keep the same
    /// features. A real letterbox stays cropped through a few dark frames.
    #[test]
    fn dark_scene_is_not_cropped_but_steady_letterbox_is() {
        let at = |k: usize, lift: u8| -> [u8; 256] {
            std::array::from_fn(|i| {
                let (x, y) = (i % 16, i / 16);
                if !(3..13).contains(&y) { return 10 + ((x + k) % 3) as u8 + lift; }
                (6 + 2 * x + y + (k * 5 + x * y) % 9) as u8 + lift
            })
        };
        let live: Vec<Frame> = (0..48).map(|k| { let g = at(k, 0); Frame { pts: k as f64 / 24.0, f: features(&g), g: Some(g) } }).collect();
        let cand: Vec<Frame> = (0..48).map(|k| { let g = at(k, 14); Frame { pts: k as f64 / 24.0, f: features(&g), g: Some(g) } }).collect();
        // Frame by frame the dark live scene looked letterboxed, the brighter one not.
        assert_ne!(bars_of(&live[0].g.unwrap()).1, 0);
        assert_eq!(bars_of(&cand[0].g.unwrap()).1, 0);
        assert_ne!(features(&active_picture(&live[0].g.unwrap())), features(&active_picture(&cand[0].g.unwrap())));
        assert_eq!(window_bars(&live), (0, 0));
        assert_eq!(window_bars(&cand), (0, 0));
        let (l, c) = (cropped(live.clone()), cropped(cand.clone()));
        assert!(l.iter().zip(&live).all(|(a, b)| a.f == b.f));
        let mean = l.iter().zip(&c).map(|(a, b)| ham(&a.f, &b.f)).sum::<u32>() / l.len() as u32;
        assert!(mean < BITS / 10, "same scene, other grading: {mean}");

        // 2.39:1 in 16:9: two black rows each side; six dark frames in between.
        let picture = |k: usize, x: usize, y: usize| (60 + 6 * x + 5 * y + (k * 7 + x * y) % 23) as u8;
        let boxed: Vec<Frame> = (0..40).map(|k| {
            let dark = (17..23).contains(&k);
            let g: [u8; 256] = std::array::from_fn(|i| {
                let (x, y) = (i % 16, i / 16);
                if !(2..14).contains(&y) { 16 } else if dark { 18 + (x % 3) as u8 } else { picture(k, x, y) }
            });
            Frame { pts: k as f64 / 24.0, f: features(&g), g: Some(g) }
        }).collect();
        assert_eq!(window_bars(&boxed), (0, 2));
        let out = cropped(boxed.clone());
        assert_eq!(out[0].f, features(&crop(&boxed[0].g.unwrap(), 0, 2)));
        assert_eq!(out[20].f, features(&crop(&boxed[20].g.unwrap(), 0, 2)));
    }

    #[test]
    fn op12_film_rates_can_match_locally() {
        let live = fx!("live_v1080");
        let part: Vec<_> = live.iter().copied().take(480).collect();
        let film: Vec<_> = part.iter().map(|f| Frame { pts: f.pts * 1000.0 / 1001.0 + 2.0, f: f.f, g: None }).collect();
        for (a, b, expected) in [(&part, &film, 2.0), (&film, &part, -2.0)] {
            let out = analyse(a, b, &Params::default()).0;
            assert!(matches!(out, Outcome::Lock { offset, .. } if (offset-expected).abs() < 0.025), "{out:?}");
        }
    }

    #[test]
    fn op13_pal_clock_roundtrip() {
        let live = fx!("live_v1080");
        let live = &live[..480];
        let mut pal = live.to_vec();
        for f in &mut pal { f.pts = (f.pts + 1.25) * 960. / 1001.; }
        let rate = film_ratio(live, &pal).unwrap();
        assert!((rate - 960. / 1001.).abs() < 1e-8);
        assert!((film_ratio(&pal, live).unwrap() * rate - 1.).abs() < 1e-8);
        on_main_clock(&mut pal, rate);
        assert!(matches!(live_match(live, &pal).0, Outcome::Lock { offset, .. } if (offset-1.25).abs() < 0.025));
    }

    #[test]
    fn another_speed_is_refused() {
        let p = Params::default();
        let live = fx!("live_v1080");
        // The candidate's frames re-timed to 25 fps (PAL speed-up).
        let pal: Vec<Frame> = fx!("ref_r720_p72").iter().map(|f| Frame { pts: f.pts * (24000.0 / 1001.0) / 25.0, f: f.f, g: None }).collect();
        assert!(matches!(analyse(&live, &pal, &p).0, Outcome::Unsupported(_)));
        // 24.000 vs 23.976: 0.1 % faster, 2.7 s over 45 min.
        // Even film cadence cannot override actual offset drift.
        let film: Vec<_> = live.iter().map(|f| Frame { pts: f.pts * 1000.0 / 1001.0, f: f.f, g: None }).collect();
        assert!(live_match(&live[..480], &film[..480]).2);
    }

    #[test]
    fn another_frame_rate_at_the_same_speed_still_locks() {
        // Every frame of the candidate shown twice at twice the rate (47.952 fps).
        let p = Params::default();
        let live: Vec<Frame> = fx!("live_v1080").into_iter().filter(|f| f.pts < 32.0).collect();
        let dbl: Vec<Frame> = fx!("ref_r720_p72").iter().flat_map(|f| [*f, Frame { pts: f.pts + T / 2.0, f: f.f, g: None }]).collect();
        match analyse(&live, &dbl, &p).0 {
            Outcome::Lock { offset, .. } => assert!((offset + 72.0 * T).abs() <= T / 2.0, "{offset}"),
            o => panic!("{o:?}"),
        }
    }
}
