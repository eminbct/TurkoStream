//! A subtitle from another cut of the same programme: constant shifts that
//! change at a few places (an advert break, a recap, a trimmed scene).
//!
//! One window rarely has a clear best lag, so the windows are not reduced to
//! one lag each before they are compared. The whole score curve of every
//! window is kept, and dynamic programming finds the cheapest series of
//! shifts through all of them; a cut has to pay for itself.

use super::{Measured, FPS_RATES, FRAME};

/// Lag grid (50 ms) and how far around a grid point its score is taken from
/// (±150 ms): windows of one part never peak on exactly the same frame.
const STEP: usize = 5;
const REACH: usize = 15;
/// A right shift is a narrow peak. Talk and silence taking turns by the
/// minute match anywhere the turns do, as a hump many seconds wide: what lies
/// this far around a lag is taken off it.
const HUMP: usize = (4.0 / FRAME) as usize;
/// One window is worth no more than this many deviations, and one that hears
/// nothing at the right place (music, a crowd) costs no more than this.
const Z_MAX: f32 = 6.0;
const Z_MIN: f32 = -1.0;
/// Price of a cut, in deviations. A shift that moves by a few seconds is far
/// likelier than one that lands anywhere in five minutes.
const NEAR_CUT: f32 = 4.5;
const FAR_CUT: f32 = 6.5;
const NEAR: usize = (15.0 / FRAME) as usize / STEP;
/// Shorter changes are one part.
const MIN_JUMP_S: f64 = 0.5;
/// Two lags this close are the same answer.
const SAME_S: f64 = 1.5;

/// Gates, measured with `cut_bench`: subtitles of another film reach 3.9
/// standard deviations above chance, a summed score alone (over 13 with 32
/// windows of text) tells nothing.
pub(super) const MIN_WINDOWS: usize = 5;
const MIN_PART: f32 = 3.0;
const MIN_LEAD: f32 = 0.5;
const MIN_ODDS: f32 = 6.0;
const MIN_END: f32 = 2.0;
/// With 12 windows read no wrong subtitle passed 2.0, nearly every right one did.
const HOPE_ODDS: f32 = 2.2;
const CHANCE_RUNS: usize = 24;

/// One stretch with a constant shift.
#[derive(Clone, Copy, Debug)]
pub(super) struct Part {
    pub shift_s: f64,
    /// Audio time from the start of its first window to the end of its last.
    pub from: f64,
    pub to: f64,
    /// Summed score in deviations, and its lead over the best lag elsewhere.
    pub z: f32,
    pub lead: f32,
}

#[derive(Clone, Debug)]
pub(super) struct Steps {
    pub rate: f64,
    pub parts: Vec<Part>,
    /// What the cuts gained over the best single line at any frame rate.
    pub gain: f32,
    /// The weaker of the first and the last window at its own shift.
    pub ends: f32,
    /// Standing above chance (`above_chance`); 0 where it was not asked for.
    pub odds: f32,
}

impl Steps {
    pub fn clear(&self) -> bool {
        self.parts.len() >= 2 && self.gain > 0.0 && self.sure()
    }

    /// The one shift of the whole film, when no cut and no other frame rate
    /// explains the windows better. It has to be heard from the first window
    /// to the last: a cut leaves one of the ends without a match.
    #[allow(clippy::float_cmp)]
    pub fn single(&self) -> Option<f64> {
        (self.rate == 1.0 && self.parts.len() == 1 && self.gain >= 0.0 && self.ends >= MIN_END && self.sure()).then(|| self.parts[0].shift_s)
    }

    fn sure(&self) -> bool {
        self.plausible() && self.odds >= MIN_ODDS
    }

    fn plausible(&self) -> bool {
        self.parts.iter().all(|p| p.z >= MIN_PART && p.lead >= MIN_LEAD)
    }

    /// `(subtitle time, shift)` of every part: the change sits in the longest
    /// pause between the last window of one part and the first of the next.
    pub fn segments(&self, cues: &[(f64, f64)]) -> Vec<(f64, f64)> {
        let mut out = vec![(0.0, self.parts[0].shift_s)];
        for pair in self.parts.windows(2) {
            let (a, b) = (pair[0].to - pair[0].shift_s, pair[1].from - pair[1].shift_s);
            let at = if b <= a { (a + b) * 0.5 } else { longest_pause(cues, a, b).unwrap_or((a + b) * 0.5) };
            out.push((at, pair[1].shift_s));
        }
        out
    }

    /// Audio stretches a change lies in, widest first.
    pub fn open(&self) -> Vec<(f64, f64)> {
        let mut out: Vec<(f64, f64)> = self.parts.windows(2).map(|p| (p[0].to, p[1].from)).collect();
        out.sort_by(|x, y| (y.1 - y.0).total_cmp(&(x.1 - x.0)));
        out
    }
}

/// The middle of the longest pause with an edge inside `[a, b]`.
fn longest_pause(cues: &[(f64, f64)], a: f64, b: f64) -> Option<f64> {
    cues.windows(2)
        .filter(|w| w[1].0 > a && w[0].1 < b && w[1].0 > w[0].1)
        .map(|w| (w[0].1, w[1].0))
        .max_by(|x, y| (x.1 - x.0).total_cmp(&(y.1 - y.0)))
        // Just before the line after it: a line must never be cut in two.
        .map(|(x, y)| (y - 0.05).max((x + y) * 0.5))
}

/// The curve without its humps (`HUMP`).
fn flat(curve: &[f32]) -> Vec<f32> {
    let mut sums = Vec::with_capacity(curve.len() + 1);
    let mut total = 0.0f64;
    sums.push(total);
    for &v in curve {
        total += f64::from(v);
        sums.push(total);
    }
    curve
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let (a, b) = (i.saturating_sub(HUMP), (i + HUMP + 1).min(curve.len()));
            v - ((sums[b] - sums[a]) / (b - a) as f64) as f32
        })
        .collect()
}

/// Deviations above the curve's mean, on the coarse grid.
fn coarse(curve: &[f32]) -> Vec<f32> {
    let curve = flat(curve);
    let n = curve.len() as f32;
    let mean = curve.iter().sum::<f32>() / n;
    let std = (curve.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n).sqrt().max(1e-6);
    (0..curve.len())
        .step_by(STEP)
        .map(|i| {
            let top = curve[i.saturating_sub(REACH)..(i + REACH + 1).min(curve.len())].iter().copied().fold(f32::NEG_INFINITY, f32::max);
            ((top - mean) / std).clamp(Z_MIN, Z_MAX)
        })
        .collect()
}

/// A clean speech start must leave a quiet floor for at least 200 ms
/// before crossing 0.5. Silero timestamps refer to the 32 ms frame centre.
#[allow(clippy::suboptimal_flops)]
pub(super) fn speech_onsets(prob: &[f32]) -> Vec<f64> {
    let mut out = Vec::new();
    let mut quiet = 0;
    let mut armed = false;
    for (i, &v) in prob.iter().enumerate() {
        if v < 0.3 {
            quiet += 1;
            armed |= quiet >= 20;
        } else {
            quiet = 0;
        }
        if v >= 0.5 {
            if armed {
                let prev = prob[i - 1];
                let fraction = f64::from((0.5 - prev) / (v - prev));
                out.push(0.016 + (i as f64 - 1.0 + fraction) * FRAME);
            }
            armed = false;
        }
    }
    out
}

/// Keep distinct starts only. The minimum gaps on both sides exceed
/// the cluster width, so no onset can vote twice within one cluster.
#[allow(clippy::while_float)]
pub(super) fn onset_cluster(cues: &[(f64, f64)], audio: &[f64], at: f64, shift: f64) -> Option<(f64, usize)> {
    let mut offsets = Vec::new();
    let mut end = f64::NEG_INFINITY;
    for &(start, stop) in cues {
        let clean = start - end >= 0.25;
        end = end.max(stop);
        if !clean { continue; }
        let expected = start + shift - at;
        let lo = audio.partition_point(|&t| t < expected - 0.35);
        for &t in audio[lo..].iter().take_while(|&&t| t <= expected + 0.35) {
            offsets.push(at + t - start);
        }
    }
    offsets.sort_unstable_by(f64::total_cmp);
    let (mut left, mut best, mut mean) = (0, 0, shift);
    let mut sum = 0.;
    for (right, &x) in offsets.iter().enumerate() {
        sum += x;
        while x - offsets[left] > 0.120 + 1e-9 {
            sum -= offsets[left];
            left += 1;
        }
        let n = right + 1 - left;
        let candidate = sum / n as f64;
        if n > best || (n == best && (candidate - shift).abs() < (mean - shift).abs()) {
            (best, mean) = (n, candidate);
        }
    }
    (best >= 3).then_some((mean, best))
}

/// Best value within `reach` of every place, with where it is.
fn sliding_max(v: &[f32], reach: usize) -> Vec<(f32, usize)> {
    let mut out = Vec::with_capacity(v.len());
    let mut queue: std::collections::VecDeque<usize> = Default::default();
    let mut next = 0;
    for i in 0..v.len() {
        while next < v.len() && next <= i + reach {
            while queue.back().is_some_and(|&q| v[q] <= v[next]) {
                queue.pop_back();
            }
            queue.push_back(next);
            next += 1;
        }
        while queue.front().is_some_and(|&q| q + reach < i) {
            queue.pop_front();
        }
        let q = queue[0];
        out.push((v[q], q));
    }
    out
}

fn argmax(v: &[f32]) -> (usize, f32) {
    v.iter().copied().enumerate().fold((0, f32::NEG_INFINITY), |m, x| if x.1 > m.1 { x } else { m })
}

/// The cheapest series of lags through the curves `z` (in film order), every
/// part seen by at least two of them: its value, and the lag of each curve.
fn path(z: &[Vec<f32>], n: usize) -> (f32, Vec<usize>) {
    let count = z.len();
    // `open`: the part ending here has one window so far; `full`: two or more.
    let mut open: Vec<Vec<f32>> = vec![z[0][..n].to_vec()];
    let mut full: Vec<Vec<f32>> = vec![vec![f32::NEG_INFINITY; n]];
    // Where the part opened at `i` came from.
    let mut from: Vec<Vec<usize>> = vec![vec![usize::MAX; n]];
    let mut grown: Vec<Vec<bool>> = vec![vec![false; n]];
    for i in 1..count {
        let (far_at, far) = argmax(&full[i - 1]);
        let near = sliding_max(&full[i - 1], NEAR);
        let (mut o, mut f, mut src, mut g) = (vec![0.0; n], vec![0.0; n], vec![0; n], vec![false; n]);
        for l in 0..n {
            let (value, place) = if near[l].0 - NEAR_CUT >= far - FAR_CUT { (near[l].0 - NEAR_CUT, near[l].1) } else { (far - FAR_CUT, far_at) };
            o[l] = z[i][l] + value;
            src[l] = place;
            g[l] = full[i - 1][l] >= open[i - 1][l];
            f[l] = z[i][l] + full[i - 1][l].max(open[i - 1][l]);
        }
        open.push(o);
        full.push(f);
        from.push(src);
        grown.push(g);
    }
    let (mut l, total) = argmax(&full[count - 1]);
    let mut lags = vec![0usize; count];
    let mut i = count - 1;
    // Walk back: `full` until the part's second window, then its first.
    loop {
        lags[i] = l;
        let stays = grown[i][l];
        i -= 1;
        lags[i] = l;
        if stays {
            continue;
        }
        if i == 0 {
            break;
        }
        l = from[i][l];
        i -= 1;
    }
    (total, lags)
}

/// How far the real series stands above the ones the same curves give when
/// each is slid by a random amount: those share no shift, so all they find is
/// chance. In standard deviations; grows neither with the number of windows
/// nor with how spiky their curves are.
fn above_chance(z: &[Vec<f32>], n: usize, total: f32) -> f32 {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let runs: Vec<f32> = (0..CHANCE_RUNS)
        .map(|_| {
            let slid: Vec<Vec<f32>> = z.iter().map(|c| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let mut c = c[..n].to_vec();
                c.rotate_left((seed >> 33) as usize % n);
                c
            }).collect();
            path(&slid, n).0
        })
        .collect();
    let mean = runs.iter().sum::<f32>() / runs.len() as f32;
    let sd = (runs.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / runs.len() as f32).sqrt();
    (total - mean) / sd.max(0.5)
}

/// The best series of shifts through `windows` (any order), every part seen
/// by at least two of them. `None`: too few windows.
pub(super) fn solve(windows: &[Measured]) -> Option<Steps> {
    solve_with(windows, false)
}

/// The shifts are not settled, but the windows share more than chance gives:
/// the subtitle belongs to this programme, and more windows will settle it.
pub(super) fn promising(windows: &[Measured]) -> bool {
    solve_with(windows, true).is_some_and(|s| s.odds >= HOPE_ODDS)
}

#[allow(clippy::suboptimal_flops)]
fn solve_with(windows: &[Measured], always: bool) -> Option<Steps> {
    let mut windows: Vec<&Measured> = windows.iter().filter(|w| w.curves.iter().all(|c| c.len() > 1000)).collect();
    if windows.len() < MIN_WINDOWS {
        return None;
    }
    windows.sort_by(|a, b| a.at.total_cmp(&b.at));
    let count = windows.len();
    if windows.windows(2).any(|w| w[1].at < w[0].at + w[0].frames as f64 * FRAME) {
        return None;
    }
    // measure() already rasterized the subtitle on each FPS clock. Only
    // admit another clock when independent strong hits repeat on BOTH sides.
    // This keeps the chance test from becoming seven free guesses.
    let mut rate_index = 0;
    let mut z: Vec<Vec<f32>> = windows.iter().map(|w| coarse(&w.curves[0])).collect();
    let n = z.iter().map(Vec::len).min()?;
    let centre = (windows[0].curves[0].len() - 1) as f64 / 2.0;
    let shift = |l: usize| (centre - (l * STEP) as f64) * FRAME;
    let (mut total, mut lags) = path(&z, n);

    // The same windows on one line, at every frame rate: a drift looks like
    // a staircase, and must not be taken for one.
    let mut line = f32::NEG_INFINITY;
    for (r, &rate) in FPS_RATES.iter().enumerate() {
        let other;
        let curves = if r == 0 { &z } else {
            other = windows.iter().map(|w| coarse(&w.curves[r])).collect::<Vec<_>>();
            &other
        };
        let mut sum = vec![0.0f32; n];
        for c in curves {
            sum.iter_mut().zip(c).for_each(|(s, v)| *s += v);
        }
        line = line.max(argmax(&sum).1);
        if r == 0 || count < 6 || (rate - 1.0).abs() * (windows[count - 1].at - windows[0].at) < 1.0 {
            continue;
        }
        let strong: Vec<_> = windows.iter().filter_map(|w| w.hits[r])
            .filter(|m| m.peak >= super::STRONG_PEAK && m.margin >= super::STRONG_MARGIN)
            .map(|m| m.shift_s).collect();
        let repeated = |s: f64| strong.iter().filter(|&&d| (s - d).abs() <= super::AFFINE_TOLERANCE_S).count() >= 3;
        if !strong.iter().any(|&a| repeated(a) && strong.iter().any(|&b| (b - a).abs() > SAME_S && repeated(b))) {
            continue;
        }
        let (score, candidate) = path(curves, n);
        if score > total + if rate_index == 0 { 1.0 } else { 0.0 } {
            rate_index = r;
            total = score;
            lags = candidate;
            z = curves.clone();
        }
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut i = 0;
    while i < count {
        // Neighbouring parts a hair apart are one.
        let mut j = i + 1;
        while j < count && (shift(lags[j]) - shift(lags[j - 1])).abs() < MIN_JUMP_S {
            j += 1;
        }
        let k = j - i;
        let mut sum = vec![0.0f32; n];
        z[i..j].iter().for_each(|c| sum.iter_mut().zip(c).for_each(|(s, v)| *s += v));
        let same = (SAME_S / FRAME) as usize / STEP;
        let own: f32 = (i..j).map(|w| z[w][lags[w]]).sum();
        let other = sum.iter().enumerate().filter(|(l, _)| lags[i..j].iter().all(|a| a.abs_diff(*l) > same)).map(|(_, v)| *v).fold(f32::NEG_INFINITY, f32::max);
        let root = (k as f32).sqrt();
        parts.push(Part {
            shift_s: fine_shift(&windows[i..j], shift(lags[i + k / 2]), rate_index),
            from: windows[i].at,
            to: windows[j - 1].at + windows[j - 1].frames as f64 * FRAME,
            z: own / root,
            lead: (own - other) / root,
        });
        i = j;
    }
    let mut steps = Steps { rate: FPS_RATES[rate_index], parts, gain: total - line, ends: z[0][lags[0]].min(z[count - 1][lags[count - 1]]), odds: 0.0 };
    if always || (steps.gain >= 0.0 && steps.plausible()) {
        steps.odds = above_chance(&z, n, total);
        if rate_index != 0 {
            // Extra margin for slope selection. Each cut must have support
            // on the chosen clock, including intermediate cuts.
            if steps.parts.iter().any(|p| windows.iter().filter(|w| w.at >= p.from && w.at < p.to
                && w.hits[rate_index].is_some_and(|m| m.peak >= super::STRONG_PEAK && m.margin >= super::STRONG_MARGIN
                    && (m.shift_s - p.shift_s).abs() <= super::AFFINE_TOLERANCE_S)).count() < 2) {
                return None;
            }
            steps.odds -= 1.0;
        }
    }
    Some(steps)
}

/// The part's shift to the frame: the middle of its windows' own best lags
/// (placed on speech onsets) that lie here, else the top of their sum.
fn fine_shift(windows: &[&Measured], near: f64, r: usize) -> f64 {
    let mut own: Vec<f64> = windows.iter().filter_map(|w| w.hits[r]).map(|m| m.shift_s).filter(|s| (s - near).abs() <= 0.6).collect();
    if own.len() >= 2 {
        own.sort_by(f64::total_cmp);
        let m = own.len() / 2;
        return if own.len() % 2 == 1 { own[m] } else { (own[m - 1] + own[m]) * 0.5 };
    }
    let centre = (windows[0].curves[r].len() - 1) as f64 / 2.0;
    let at = (centre - near / FRAME).round().max(0.0) as usize;
    let last = windows.iter().map(|w| w.curves[r].len()).min().unwrap_or(1) - 1;
    let best = (at.saturating_sub(30)..=(at + 30).min(last))
        .map(|l| (l, windows.iter().map(|w| w.curves[r][l]).sum::<f32>()))
        .fold((at, f32::NEG_INFINITY), |m, x| if x.1 > m.1 { x } else { m });
    (centre - best.0 as f64) * FRAME
}
