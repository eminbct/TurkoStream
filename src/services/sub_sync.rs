//! Smart subtitle timing synchronization reusing TurkoStream's Fusion PCM
//! pipeline, `rustfft`, `crates/media-timeline`, and pure-Rust ALASS-style
//! split-penalty dynamic programming.
//!
//! Handles:
//! - **Constant offset** (different studio logos, recaps)
//! - **FPS / PAL-NTSC tempo scaling** (`23.976 ↔ 25 ↔ 24` — lossless for subtitles!)
//! - **Piecewise cut / edition mismatches** (commercial breaks, trimmed scenes)
//! - **Silero VAD** on native 16 kHz cache audio or the Fusion adapter,
//!   with a mid/side energy fallback for legacy PCM.
//! - **Fail-closed safety**: low-confidence matches leave subtitle timing untouched.

use std::time::Duration;

use media_timeline::{Anchor, Timeline};
use rustfft::{num_complex::Complex, FftPlanner};

use crate::services::fusion::sync::{self, Pcm, Source, FRAME, RATE};
use crate::services::subtitle_extract::SubDoc;

mod steps;
pub(crate) mod adapter;
use adapter::PcmProvider;

/// Standard cinema / PAL / NTSC subtitle speed ratios (reuses Fusion's set).
pub const FPS_RATES: [f64; 7] = [
    1.0,
    23.976 / 25.0,
    25.0 / 23.976,
    24.0 / 25.0,
    25.0 / 24.0,
    23.976 / 24.0,
    24.0 / 23.976,
];

/// Minimum normalized cross-correlation peak required to accept a window match.
const MIN_PEAK: f32 = 0.22;
/// Minimum peak-over-runner-up margin (outside ±1.5s) to reject periodic music/false peaks.
const MIN_MARGIN: f32 = 0.04;
/// Maximum allowed target residual (seconds) for affine `media-timeline` verification.
const AFFINE_TOLERANCE_S: f64 = 0.35;

/// Why a sync run left the subtitle timing untouched (fail-closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnverifiedReason {
    /// Not enough buffered/readable audio, or read budget yielded to playback.
    InsufficientBuffer,
    /// Audio windows failed to read (network/HTTP/demux error).
    ReadFailed,
    /// One or more audio window reads timed out.
    Timeout,
    /// Audio/subtitle correlation fell below confidence or agreement gates.
    LowConfidence,
    /// Not enough dialogue cues, short video, or unusable text reference.
    NoReference,
    /// Cancelled by file change, seek, or user edit.
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyncPlan {
    /// Constant shift (seconds): `t_video = t_sub + offset_s`.
    Offset { offset_s: f64, matched: usize, max_error_s: f64 },
    /// Lossless affine FPS + shift: `t_video = rate * t_sub + offset_s`.
    Affine { rate: f64, offset_s: f64, matched: usize, max_error_s: f64 },
    /// Piecewise per-cut offsets (ALASS-style split-penalty alignment): `(sub_start_s, offset_s)`.
    Piecewise { segments: Vec<(f64, f64)> },
    /// Cut positions and residual offsets are on the FPS-normalized clock.
    RateCuts { rate: f64, segments: Vec<(f64, f64)> },
    /// Already aligned or insufficient evidence (fail-closed: untouched).
    Unchanged { reason: String, kind: UnverifiedReason },
}

impl SyncPlan {
    pub fn unchanged(kind: UnverifiedReason, reason: impl Into<String>) -> Self {
        Self::Unchanged { reason: reason.into(), kind }
    }

    pub fn unverified_reason(&self) -> Option<UnverifiedReason> {
        match self {
            Self::Unchanged { kind, .. } => Some(*kind),
            _ => None,
        }
    }
    /// Apply this plan losslessly to a parsed `SubDoc`.
    pub fn apply(&self, doc: &mut SubDoc) -> bool {
        match self {
            Self::Offset { offset_s, .. } => {
                if offset_s.abs() < 0.08 {
                    return false;
                }
                doc.apply_affine(1.0, *offset_s);
                true
            }
            Self::Affine { rate, offset_s, .. } => {
                if (rate - 1.0).abs() < 0.0003 && offset_s.abs() < 0.08 {
                    return false;
                }
                doc.apply_affine(*rate, *offset_s);
                true
            }
            Self::Piecewise { segments } | Self::RateCuts { segments, .. } => {
                let rate = match self { Self::RateCuts { rate, .. } => *rate, _ => 1.0 };
                if segments.is_empty() {
                    return false;
                }
                doc.transform_times(|ms| {
                    let s = rate * ms as f64 / 1000.0;
                    // Pick latest segment whose start <= s.
                    let off = segments
                        .iter()
                        .rev()
                        .find(|(start, _)| s >= *start)
                        .map_or(segments[0].1, |(_, o)| *o);
                    ((s + off).max(0.0) * 1000.0).round() as u64
                });
                true
            }
            Self::Unchanged { .. } => false,
        }
    }

    /// Whether the evidence fixed a timing (including "already in sync"):
    /// `Unchanged` means not verified, never "correct".
    pub fn verified(&self) -> bool {
        !matches!(self, Self::Unchanged { .. })
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Offset { offset_s, matched, .. } => format!("Ofset {:+.2} sn ({matched} pencere)", offset_s),
            Self::Affine { rate, offset_s, matched, .. } => {
                format!("FPS ×{rate:.5} · {:+.2} sn ({matched} pencere)", offset_s)
            }
            Self::Piecewise { segments } => format!("Parçalı senkron ({} kesit)", segments.len()),
            Self::RateCuts { rate, segments } => format!("FPS ×{rate:.5} · Parçalı senkron ({} kesit)", segments.len()),
            Self::Unchanged { reason, .. } => reason.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// 1. Center-Dominant Speech-Band VAD (`mid` vs `side`, 10 ms frames via rustfft)
// ---------------------------------------------------------------------------

/// Computes a 10 ms speech-activity envelope `[0.0 .. 1.0]` from `fusion::sync::Pcm`.
///
/// Exploits stereo mastering physics: film/TV dialogue is centre-panned (`mid`),
/// while stereo soundtrack music & ambience live heavily in `side`. Combining
/// 300–3400 Hz speech-band energy, spectral flatness (rejects broadband noise),
/// and `mid / (side + eps)` dominance isolates speech cleanly with zero ML models!
#[cfg(test)]
pub fn speech_envelope(pcm: &Pcm) -> Vec<f32> {
    threshold_envelope(&speech_scores(pcm))
}

/// Per-frame (10 ms) speech likelihood before thresholding.
fn speech_scores(pcm: &Pcm) -> Vec<f32> {
    const WIN: usize = 256; // 32 ms @ 8 kHz
    const HOP: usize = 80;  // 10 ms @ 8 kHz
    let n = pcm.mid.len();
    if n < WIN {
        return Vec::new();
    }
    let frames = (n - WIN) / HOP + 1;
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(WIN);

    // Hann window
    let hann: Vec<f32> = (0..WIN)
        .map(|i| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (WIN - 1) as f32).cos()))
        .collect();

    // Frequency bin range for human speech: 300 Hz .. 3400 Hz at 8 kHz (bin width = 31.25 Hz)
    let lo_bin = (300.0 * WIN as f32 / RATE as f32).round() as usize;   // ~10
    let hi_bin = (3400.0 * WIN as f32 / RATE as f32).round() as usize;  // ~109

    let mut mid_buf = vec![Complex::new(0.0f32, 0.0); WIN];
    let mut side_buf = vec![Complex::new(0.0f32, 0.0); WIN];
    let mut raw_scores = Vec::with_capacity(frames);

    for f in 0..frames {
        let base = f * HOP;
        for k in 0..WIN {
            mid_buf[k] = Complex::new(pcm.mid[base + k] * hann[k], 0.0);
            let s_val = pcm.side.get(base + k).copied().unwrap_or(0.0);
            side_buf[k] = Complex::new(s_val * hann[k], 0.0);
        }
        fft.process(&mut mid_buf);
        fft.process(&mut side_buf);

        let mut mid_speech = 0.0_f32;
        let mut side_speech = 0.0_f32;
        let mut log_sum = 0.0_f32;
        let mut count = 0u32;
        for k in lo_bin..=hi_bin.min(WIN / 2) {
            let pm = mid_buf[k].norm_sqr();
            let ps = side_buf[k].norm_sqr();
            mid_speech += pm;
            side_speech += ps;
            log_sum += (pm + 1e-12).ln();
            count += 1;
        }
        let mean_p = mid_speech / count.max(1) as f32;
        let geom_p = (log_sum / count.max(1) as f32).exp();
        let flatness = (geom_p / (mean_p + 1e-12)).clamp(0.0, 1.0);
        // Center-channel dominance: 1.0 for pure mono/centre dialogue, drops under wide stereo music.
        let center_dom = mid_speech / (mid_speech + side_speech * 1.5 + 1e-9);
        // Speech is tonal/harmonic (lower flatness than white noise) & center-dominant.
        let energy_db = 10.0 * (mean_p + 1e-12).log10();
        let active = if energy_db > -55.0 {
            ((energy_db + 55.0) / 35.0).clamp(0.0, 1.0) * (1.0 - flatness * 0.65) * (0.35 + 0.65 * center_dom)
        } else {
            0.0
        };
        raw_scores.push(active);
    }
    raw_scores
}

fn threshold_envelope(raw_scores: &[f32]) -> Vec<f32> {
    let frames = raw_scores.len();
    if frames == 0 {
        return Vec::new();
    }
    // Adaptive percentile thresholding + 7-frame (70 ms) smoothing
    let mut sorted = raw_scores.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p35 = sorted.get(sorted.len() * 35 / 100).copied().unwrap_or(0.0);
    let p85 = sorted.get(sorted.len() * 85 / 100).copied().unwrap_or(0.2);
    let thresh = p35 + (p85 - p35) * 0.42;

    let mut env = vec![0.0f32; frames];
    for i in 0..frames {
        let lo = i.saturating_sub(3);
        let hi = (i + 3).min(frames - 1);
        let avg = raw_scores[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
        env[i] = if avg > thresh && avg > 0.05 { 1.0 } else { 0.0 };
    }
    env
}

/// Smoothed continuous speech-activity score normalized per window to `[0.0, 1.0]`
/// via clipped z-score (`[-1.0, +3.0]` mapped linearly to `[0.0, 1.0]`).
/// Preserves relative speech dynamics instead of a hard 0/1 cut while keeping
/// `> 0.5` aligned with clear speech bursts above `mean + 1*std`.
fn continuous_envelope(raw_scores: &[f32]) -> Vec<f32> {
    let frames = raw_scores.len();
    if frames == 0 {
        return Vec::new();
    }
    let mut smooth = vec![0.0f32; frames];
    let mut sum = 0.0f64;
    for i in 0..frames {
        let lo = i.saturating_sub(3);
        let hi = (i + 3).min(frames - 1);
        let avg = raw_scores[lo..=hi].iter().sum::<f32>() / (hi - lo + 1) as f32;
        smooth[i] = avg;
        sum += f64::from(avg);
    }
    let mean = sum / frames as f64;
    let var = smooth.iter().map(|&v| {
        let d = f64::from(v) - mean;
        d * d
    }).sum::<f64>() / frames as f64;
    let std = var.sqrt();
    if std < 1e-4 {
        return vec![0.0f32; frames];
    }
    smooth
        .into_iter()
        .map(|v| {
            let z = ((f64::from(v) - mean) / std).clamp(-1.0, 3.0);
            ((z + 1.0) / 4.0) as f32
        })
        .collect()
}

/// `[speech likelihood, voiced]` per 10 ms frame: the Silero network, which
/// tells dialogue from a loud score; the energy heuristic if it cannot run.
fn speech_pairs(pcm: &Pcm) -> Vec<[f32; 2]> {
    if let Some(v) = crate::services::silero::speech_frames(&pcm.mid) {
        return v.into_iter().map(|p| [p, f32::from(u8::from(p > 0.5))]).collect();
    }
    let scores = speech_scores(pcm);
    continuous_envelope(&scores).into_iter().zip(threshold_envelope(&scores)).map(|(c, b)| [c, b]).collect()
}

const CUE_TAIL_WEIGHT: f32 = 0.5;

/// A 10 ms subtitle mask. Reduce reading time at the end of each cue,
/// preserving overlapping dialogue.
pub fn rasterize_sub_mask(cues: &[(f64, f64)], rate: f64, t0_s: f64, frames: usize) -> Vec<f32> {
    let mut mask = vec![0.0f32; frames];
    let t1_s = t0_s + frames as f64 * FRAME;
    for &(cs, ce) in cues {
        let s = cs * rate;
        let e = ce * rate;
        if e <= s || e <= t0_s || s >= t1_s {
            continue;
        }
        let a = (((s - t0_s) / FRAME).floor().max(0.0) as usize).min(frames);
        let b = (((e - t0_s) / FRAME).ceil().max(0.0) as usize).min(frames);
        let tail_s = e - (0.3 * (e - s)).min(0.6);
        let mid = (((tail_s - t0_s) / FRAME).round() as usize).clamp(a, b);
        mask[a..mid].fill(1.0);
        for v in &mut mask[mid..b] {
            *v = v.max(CUE_TAIL_WEIGHT);
        }
    }
    mask
}

// ---------------------------------------------------------------------------
// 2. FFT Normalized Cross-Correlation (`ffsubsync` $O(N \log N)$ method)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct LagMatch {
    /// Optimal shift in seconds (`t_audio ≈ rate * t_sub + shift_s`).
    pub shift_s: f64,
    pub peak: f32,
    pub margin: f32,
}

/// Computes normalized cross-correlation between `audio_env` (starting at `t_audio`)
/// and `sub_mask` (covering `[t_audio - max_lag_s, t_audio + audio_len + max_lag_s]`).
#[cfg(test)]
pub fn correlate_vad_and_sub(audio_env: &[f32], sub_mask: &[f32], max_lag_frames: usize) -> Option<LagMatch> {
    let audio = audio_spectrum(audio_env, sub_mask.len(), max_lag_frames)?;
    correlate_mask(&audio, sub_mask, max_lag_frames)
}

struct Spectrum {
    frames: usize,
    /// Frames where speech starts (envelope rising edges).
    onsets: Vec<usize>,
    variance: f32,
    bins: Vec<Complex<f32>>,
    forward: std::sync::Arc<dyn rustfft::Fft<f32>>,
    inverse: std::sync::Arc<dyn rustfft::Fft<f32>>,
}

fn audio_spectrum(audio_env: &[f32], ns: usize, max_lag_frames: usize) -> Option<Spectrum> {
    let na = audio_env.len();
    if na < 200 || ns < na + 2 * max_lag_frames {
        return None;
    }
    let a_mean = audio_env.iter().sum::<f32>() / na as f32;
    let a_var: f32 = audio_env.iter().map(|&x| (x - a_mean) * (x - a_mean)).sum();
    if a_var < 1e-4 {
        return None;
    }

    let nfft = (ns + na).next_power_of_two();
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(nfft);
    let inv = planner.plan_fft_inverse(nfft);

    let mut fa = vec![Complex::new(0.0f32, 0.0); nfft];
    for (i, &v) in audio_env.iter().enumerate() {
        fa[i] = Complex::new(v - a_mean, 0.0);
    }
    fwd.process(&mut fa);
    Some(Spectrum { frames: na, onsets: rising_edges(audio_env), variance: a_var, bins: fa, forward: fwd, inverse: inv })
}

#[cfg(test)]
fn correlate_mask(audio: &Spectrum, sub_mask: &[f32], max_lag_frames: usize) -> Option<LagMatch> {
    correlate_curve(audio, sub_mask, max_lag_frames).map(|(m, _)| m)
}

/// The best lag and the score of every lag (index `max_lag_frames` = no shift).
fn correlation_scores(audio: &Spectrum, sub_mask: &[f32], max_lag_frames: usize) -> Vec<f32> {
    let (na, ns, nfft) = (audio.frames, sub_mask.len(), audio.bins.len());
    let mut fs = vec![Complex::new(0.0f32, 0.0); nfft];
    for (i, &v) in sub_mask.iter().enumerate() {
        fs[i] = Complex::new(v, 0.0);
    }
    audio.forward.process(&mut fs);
    for i in 0..nfft {
        fs[i] *= audio.bins[i].conj();
    }
    audio.inverse.process(&mut fs);

    // Prefix sums of `sub_mask` and `sub_mask^2` for exact local variance at every shift
    // (required since cue tails are attenuated continuously rather than binary {0, 1}).
    let mut p1 = vec![0.0f64; ns + 1];
    let mut p2 = vec![0.0f64; ns + 1];
    for i in 0..ns {
        let v = f64::from(sub_mask[i]);
        p1[i + 1] = p1[i] + v;
        p2[i + 1] = p2[i] + v * v;
    }

    let search_end = (2 * max_lag_frames).min(ns.saturating_sub(na));
    let mut scores = Vec::with_capacity(search_end + 1);
    let a_std = f64::from(audio.variance).sqrt();
    let inv_nfft = 1.0 / nfft as f64;

    for lag in 0..=search_end {
        let s_sum = p1[lag + na] - p1[lag];
        let s_sq = p2[lag + na] - p2[lag];
        let s_var = (s_sq - (s_sum * s_sum) / na as f64).max(0.0);
        let score = if s_var > 1e-3 {
            let dot = f64::from(fs[lag].re) * inv_nfft;
            (dot / (a_std * s_var.sqrt())) as f32
        } else {
            0.0
        };
        scores.push(score);
    }

    scores
}

fn correlate_curve(audio: &Spectrum, sub_mask: &[f32], max_lag_frames: usize) -> Option<(LagMatch, Vec<f32>)> {
    let scores = correlation_scores(audio, sub_mask, max_lag_frames);
    let (best_idx, &best_peak) = scores
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;

    // Runner-up outside ±1.5s (150 frames)
    let exclude = 150usize;
    let runner_up = scores
        .iter()
        .enumerate()
        .filter(|&(i, _)| i.abs_diff(best_idx) >= exclude)
        .map(|(_, &v)| v)
        .fold(f32::NEG_INFINITY, f32::max);
    let margin = if runner_up.is_finite() { best_peak - runner_up } else { best_peak };

    // lag == max_lag_frames means zero shift; smaller lag means audio is earlier than sub -> positive shift_s
    // A cue stays on screen after the line ends (reading time), so overlap
    // alone has a near-flat top up to about a second wide, often with two
    // humps (starts aligned / ends aligned) that windows pick between at
    // random. Among the near-equal lags close by, take the one whose cue
    // starts meet speech onsets. Confidence (peak, margin) stays the
    // overlap's: only the position inside the top moves.
    let pick = onset_pick(audio, sub_mask, &scores, best_idx, best_peak).unwrap_or(best_idx);
    let shift_frames = max_lag_frames as isize - pick as isize;
    Some((LagMatch { shift_s: shift_frames as f64 * FRAME, peak: best_peak, margin }, scores))
}

/// Lags within this of the best one are refined by onsets (1 s).
const ONSET_REACH: usize = 100;
/// Share of the best overlap score a refined lag must keep.
const ONSET_KEEP: f32 = 0.96;
/// Onset match tolerance (150 ms, frames).
const ONSET_SIGMA: f64 = 15.0;

/// Onset debounce: a start counts after this much silence and when this much
/// speech follows (100 ms), so envelope flicker makes no onsets.
const ONSET_RUN: usize = 10;

fn rising_edges(v: &[f32]) -> Vec<usize> {
    let on = |i: usize| v[i] > 0.5;
    (ONSET_RUN..v.len().saturating_sub(ONSET_RUN))
        .filter(|&i| on(i) && !on(i - 1) && (i - ONSET_RUN..i).all(|j| !on(j)) && (i..i + ONSET_RUN).all(on))
        .collect()
}

/// The lag near `best` (score within `ONSET_KEEP`) where the most cue starts
/// sit on a speech onset; `None` without onsets on either side.
fn onset_pick(audio: &Spectrum, sub_mask: &[f32], scores: &[f32], best: usize, best_peak: f32) -> Option<usize> {
    if audio.onsets.is_empty() || best_peak <= 0.0 {
        return None;
    }
    let starts = rising_edges(sub_mask);
    let na = audio.frames;
    let fit = |lag: usize| -> f64 {
        starts
            .iter()
            .filter(|&&s| s >= lag && s < lag + na)
            .map(|&s| {
                let at = s - lag;
                let i = audio.onsets.partition_point(|&o| o < at);
                let d = [i.checked_sub(1), Some(i)].into_iter().flatten().filter_map(|j| audio.onsets.get(j)).map(|&o| o.abs_diff(at)).min().unwrap_or(usize::MAX);
                (-(d as f64 / ONSET_SIGMA).powi(2) / 2.0).exp()
            })
            .sum()
    };
    let lo = best.saturating_sub(ONSET_REACH);
    let hi = (best + ONSET_REACH).min(scores.len() - 1);
    let mut pick = (best, fit(best));
    for lag in lo..=hi {
        if scores[lag] >= best_peak * ONSET_KEEP {
            let f = fit(lag);
            if f > pick.1 + 1e-9 {
                pick = (lag, f);
            }
        }
    }
    Some(pick.0)
}

// ---------------------------------------------------------------------------
// 3. Pure-Rust ALASS-Style Split-Penalty Dynamic Programming (Piecewise Cuts)
// ---------------------------------------------------------------------------

/// Aligns per-window `(sub_t, measured_offset)` observations allowing discrete
/// cuts (commercial breaks / recaps) penalized by `split_penalty_s` seconds.
/// Returns compressed `(sub_start_s, offset_s)` segments.
pub fn alass_piecewise_segments(observations: &[(f64, f64)], split_penalty_s: f64) -> Vec<(f64, f64)> {
    let n = observations.len();
    if n == 0 {
        return Vec::new();
    }
    // Candidate discrete offsets are the observed offsets themselves.
    let cands: Vec<f64> = observations.iter().map(|&(_, o)| o).collect();
    let m = cands.len();

    let mut dp = vec![vec![f64::INFINITY; m]; n];
    let mut back = vec![vec![0usize; m]; n];

    for j in 0..m {
        dp[0][j] = (observations[0].1 - cands[j]).abs();
    }
    for i in 1..n {
        // Precompute best previous state for O(n*m) transition instead of O(n*m^2).
        let (mut best_prev_j, mut best_prev_val) = (0usize, f64::INFINITY);
        for j in 0..m {
            if dp[i - 1][j] < best_prev_val {
                best_prev_val = dp[i - 1][j];
                best_prev_j = j;
            }
        }
        for j in 0..m {
            let err = (observations[i].1 - cands[j]).abs();
            let stay = dp[i - 1][j];
            let switch = best_prev_val + split_penalty_s;
            if stay <= switch {
                dp[i][j] = stay + err;
                back[i][j] = j;
            } else {
                dp[i][j] = switch + err;
                back[i][j] = best_prev_j;
            }
        }
    }

    let mut cur = (0..m)
        .min_by(|&a, &b| dp[n - 1][a].total_cmp(&dp[n - 1][b]))
        .unwrap_or(0);
    let mut chosen = vec![0.0f64; n];
    for i in (0..n).rev() {
        chosen[i] = cands[cur];
        cur = back[i][cur];
    }

    // Compress runs of identical offset into piecewise segments.
    let mut segs: Vec<(f64, f64)> = Vec::new();
    for (i, &off) in chosen.iter().enumerate() {
        if segs.last().is_none_or(|(_, last_o)| (last_o - off).abs() > 0.15) {
            let start = if i == 0 { 0.0 } else { (observations[i - 1].0 + observations[i].0) * 0.5 };
            segs.push((start, off));
        }
    }
    segs
}

// ---------------------------------------------------------------------------
// 4. End-to-End Standalone & Cross-Source Orchestrator
// ---------------------------------------------------------------------------

/// Runs multi-window speech-activity sync against the playing video's audio.
/// `may_continue` is asked before and during every window read: it is false
/// once the run is cancelled or (for a remote video) playback's network
/// budget says helper reads must yield, so a sync never competes with the
/// player for bandwidth. `alive` is false only for a cancel (another file,
/// a newer run): a yield while alive pauses the run and the window is read
/// again once the budget admits it (`YIELD_WAIT` per window).
/// `reach`: what the source lets a helper read (`Reach`), the same for the
/// automatic and the manual run.
/// `cached_now`: what the player's buffer holds at the moment. While the
/// budget is shut, windows come from there instead of waiting for the network.
/// `heard`: windows of the same audio read for an earlier candidate; they
/// are judged first, and the ones read here are added.
#[allow(clippy::too_many_arguments)]
pub async fn sync_standalone_subtitle_with(
    doc: &SubDoc,
    video_source: &Source,
    reads: &sync::Reads,
    duration_s: f64,
    avoid_ranges: &[(f64, f64)],
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    reach: Reach,
    near: Option<f64>,
    cached_now: &(dyn Fn() -> Vec<(f64, f64)> + Send + Sync),
    heard: &mut Vec<(f64, Vec<f32>)>,
) -> SyncPlan {
    let provider = adapter::Ffmpeg { source: video_source, reads, rendition: None, clusters: None };
    sync_with_provider(doc, &provider, duration_s, avoid_ranges, may_continue, alive, reach, near, cached_now, heard, &mut |_| {}).await
}

#[allow(clippy::too_many_arguments, clippy::suboptimal_flops)]
pub(crate) async fn sync_with_provider(
    doc: &SubDoc,
    provider: &impl PcmProvider,
    duration_s: f64,
    avoid_ranges: &[(f64, f64)],
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    reach: Reach,
    near: Option<f64>,
    cached_now: &(dyn Fn() -> Vec<(f64, f64)> + Send + Sync),
    heard: &mut Vec<(f64, Vec<f32>)>,
    preview: &mut (dyn FnMut(f64) + Send),
) -> SyncPlan {
    let cues = dialogue_spans(doc);
    if cues.len() < 12 || duration_s < 60.0 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Yeterli diyalog veya süre yok");
    }

    let mut win_s = if provider.remote() { FIRST_WIN_S } else { WIN_S };
    // Start close to playback, preferably entirely in mpv's buffer.
    let Some(mut probe) = Probe::new_with(&cues, duration_s, avoid_ranges, reach, win_s, &cached_now()) else {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Sesle karşılaştırılacak diyalog bölgesi yok");
    };
    if provider.remote() && heard.is_empty() {
        let pos = near.unwrap_or_default();
        let ranges: Vec<_> = cached_now().into_iter().map(|(a, b)| (a.max(pos - win_s), b.min(pos + 2.0 * win_s))).collect();
        let local = pick_cached_first(&cues, duration_s, avoid_ranges, win_s, &ranges)
            .or_else(|| pick_cached_first(&cues, duration_s, avoid_ranges, win_s, &cached_now()))
            .or_else(|| pick_cached_first(&cues, duration_s, avoid_ranges, win_s, &[(pos - win_s, pos + 90.)]));
        if let Some(t) = local.filter(|_| reach == Reach::Full || pos + 90. <= FROM_START_REACH_S) {
            if probe.queue.iter().any(|q| (q - t).abs() >= win_s + 2.0 * PLAN_SLACK_S) {
                probe.queue.retain(|q| (q - t).abs() >= win_s + 2.0 * PLAN_SLACK_S);
                probe.queue.truncate(MAX_WINDOWS - 1);
                probe.queue.push_front(t);
                probe.evidence.planned = probe.queue.len();
            }
        }
    }
    tracing::info!(?reach, win_s, starts = ?probe.planned(), "sub_sync: planned windows");
    let dump = crate::brand::env("TURKOSTREAM_DEMO_SUB_DUMP", &["KASMAYANSTREAM_DEMO_SUB_DUMP"]).map(std::path::PathBuf::from);
    if let Some(dir) = dump.as_ref() {
        let _ = std::fs::create_dir_all(dir);
        let avoid: Vec<String> = avoid_ranges.iter().map(|(a, b)| format!("{a:.3}-{b:.3}")).collect();
        let _ = std::fs::write(dir.join("plan.txt"), format!("reach={reach:?}\navoid={}\nstarts={:?}\n", avoid.join(","), probe.planned()));
    }

    // Stream PCM windows via Fusion's low-priority 1-thread ffmpeg pipe.
    let _active = sync::ActiveAnalysis::start();
    let mut result: Option<SyncPlan> = None;
    let mut timed_out_windows = 0usize;
    let starved_until = std::time::Instant::now() + STARVED_WAIT;
    if !heard.is_empty() {
        result = probe.hear(heard);
        tracing::info!(heard = heard.len(), decided = result.is_some(), starts = ?probe.planned(), "sub_sync: windows already read");
    }
    while result.is_none() {
        let mut next = None;
        if provider.remote() && !may_continue() {
            // The line has nothing to spare: listen to what was played.
            while alive() && !may_continue() && std::time::Instant::now() < starved_until {
                next = probe.next_cached(&cached_now());
                if next.is_some() { break; }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        let from_cache = next.is_some();
        let Some(t0) = next.or_else(|| probe.next()) else {
            // Weak short windows need longer observations. Keep the same
            // confidence thresholds and exclude all previously heard spans.
            if provider.remote() && win_s < REMOTE_WIN_S && probe.evidence.voiced() > 0 {
                win_s = REMOTE_WIN_S;
                probe.win_s = win_s;
            }
            if probe.narrow() {
                tracing::info!(starts = ?probe.planned(), "sub_sync: shifts found, narrowing down a cut");
                continue;
            }
            // Planned windows used up without a sure answer: a couple more
            // at a time, first around the playing position, then spread.
            if let (true, Some(n)) = (probe.can_extend(), near) {
                let weak = probe.solve_now();
                if !probe.decided() && probe.extend(n, EXTRA_WINDOWS) {
                    tracing::info!(starts = ?probe.planned(), weak = %weak.summary(), "sub_sync: low confidence, extra windows around playback");
                    continue;
                }
                result = Some(weak);
            }
            break;
        };
        let read = if from_cache {
            read_window(provider, t0, win_s, reach, may_continue, alive, dump.as_deref()).await
        } else {
            read_window_yielding(provider, t0, win_s, reach, may_continue, alive, dump.as_deref()).await
        };
        match read {
            // Buffered, but the player stalled just now: try another.
            Err(()) if from_cache && alive() && std::time::Instant::now() < starved_until => {
                probe.forget_last();
                // The buffered range can outlive the selected audio track.
                // Avoid a tight retry loop while the network gate is shut.
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(()) => {
                let kind = if !alive() { UnverifiedReason::Cancelled } else { UnverifiedReason::InsufficientBuffer };
                return SyncPlan::unchanged(kind, "İptal edildi veya oynatma önceliği");
            }
            Ok(outcome) => {
                let w = match outcome {
                    WindowRead::Voiced(at, env) => {
                        heard.push((at, env.clone()));
                        Some((at, env))
                    }
                    WindowRead::Timeout => {
                        timed_out_windows += 1;
                        None
                    }
                    WindowRead::Failed => {
                        probe.record_failed();
                        None
                    }
                    WindowRead::Silent => None,
                };
                let decision = probe.feed(w);
                if provider.remote() && probe.evidence.voiced() == 1 && alive() {
                    if let Some(offset) = provisional_offset(&probe.evidence.windows[0], near.unwrap_or_default()) {
                        preview(offset);
                    }
                }
                if let Some(plan) = decision {
                    tracing::info!(windows = probe.tried().len(), summary = %plan.summary(), "sub_sync: early exit");
                    result = Some(plan);
                    break;
                }
            }
        }
    }
    if !alive() {
        return SyncPlan::unchanged(UnverifiedReason::Cancelled, "İptal edildi veya oynatma önceliği");
    }
    let mut done: Vec<f64> = probe.tried().to_vec();
    let voiced_count = probe.evidence.voiced();
    let mut plan = result.unwrap_or_else(|| probe.finish());
    if !plan.verified() && voiced_count < 2 && timed_out_windows > 0 {
        plan = SyncPlan::unchanged(UnverifiedReason::Timeout, "Ses penceresi zaman aşımına uğradı");
    }
    // Verification hook (tools/verify.ps1 -SubShiftMs only): the fixed D2 plan
    // and the whole planned run of every test variant (replanning included),
    // read after the result so the offline test replays both plans on the
    // same real audio.
    if let Some(dir) = dump.as_deref() {
        let shift = crate::brand::env("TURKOSTREAM_DEMO_SUB_SHIFT_MS", &["KASMAYANSTREAM_DEMO_SUB_SHIFT_MS"]).and_then(|v| v.into_string().ok()).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
        let mut seen: std::collections::HashMap<i64, Option<(f64, Vec<f32>)>> = std::collections::HashMap::new();
        let key = |t: f64| (t * 1000.0).round() as i64;
        let mut cancelled = false;
        for t0 in fixed_starts(duration_s, avoid_ranges, reach) {
            if cancelled || done.iter().any(|d| (d - t0).abs() < 1e-3) {
                continue;
            }
            match read_window_yielding(provider, t0, win_s, reach, may_continue, alive, Some(dir)).await {
                Ok(w) => {
                    seen.insert(key(t0), w.into_voiced());
                    done.push(t0);
                }
                Err(()) => cancelled = true,
            }
        }
        let variants = test_variants(&cues, duration_s, shift);
        let mut in_sync_offset = None;
        let mut runs: Vec<Vec<(f64, f64)>> = variants.iter().skip(1).map(|(_, v)| v.clone()).collect();
        let mut i = 0;
        while i < runs.len() && !cancelled {
            let v = runs[i].clone();
            if let Some(mut p) = Probe::new_with(&v, duration_s, avoid_ranges, reach, win_s, &[]) {
                let mut out = None;
                while let Some(t0) = p.next() {
                    let w = if let Some(w) = seen.get(&key(t0)) {
                        w.clone()
                    } else if let Ok(w) = read_window_yielding(provider, t0, win_s, reach, may_continue, alive, Some(dir)).await {
                        let voiced = w.into_voiced();
                        seen.insert(key(t0), voiced.clone());
                        done.push(t0);
                        voiced
                    } else {
                        cancelled = true;
                        break;
                    };
                    if let Some(plan) = p.feed(w) {
                        out = Some(plan);
                        break;
                    }
                }
                if i == 0 && !cancelled {
                    in_sync_offset = match out.unwrap_or_else(|| p.finish()) {
                        SyncPlan::Offset { offset_s, .. } => Some(offset_s),
                        _ => None,
                    };
                    // The correct control: the in-sync variant where its own
                    // run put it (the offline test checks it against all windows).
                    if let Some(d) = in_sync_offset {
                        runs.push(v.iter().map(|&(a, b)| (a + d, b + d)).collect());
                    }
                }
            }
            i += 1;
        }
        tracing::info!(reads = done.len(), ?in_sync_offset, "sub_sync: verification windows dumped");
    }
    plan
}

/// Outcome of reading a single audio window.
#[derive(Debug)]
enum WindowRead {
    Voiced(f64, Vec<f32>),
    Silent,
    Timeout,
    Failed,
}

impl WindowRead {
    fn into_voiced(self) -> Option<(f64, Vec<f32>)> {
        match self {
            Self::Voiced(at, env) => Some((at, env)),
            _ => None,
        }
    }
}

/// Windows added per round while the ones read leave no verified answer.
const EXTRA_WINDOWS: usize = 2;
const EXTRA_ROUNDS: usize = 4;
/// As far as it goes while the windows already share more than chance gives
/// (`steps::promising`): a subtitle in parts needs a few windows per part.
const HOPEFUL_ROUNDS: usize = 8;
/// Reads that place the cuts of a piecewise answer, and the stretch without
/// a window that is short enough to leave as it is.
const NARROW_WINDOWS: usize = 6;
const NARROW_S: f64 = 150.0;

/// How long a run on a line without spare bandwidth follows the playback for
/// audio the player already has.
const STARVED_WAIT: Duration = Duration::from_secs(300);

/// How long one window waits for the read budget to admit it again.
const YIELD_WAIT: Duration = Duration::from_secs(90);

/// Continuous refusal duration before an in-flight network window read is
/// cancelled, so a single 250 ms buffer dip does not kill a nearly-done ffmpeg.
const GATE_HYSTERESIS: Duration = Duration::from_millis(1500);

/// `read_window`, paused (not given up) while playback needs the network:
/// the same window is read again once `may_continue` holds. `Err`: `alive`
/// went false, or the budget stayed shut for `YIELD_WAIT`.
async fn read_window_yielding(
    provider: &impl PcmProvider,
    t0: f64,
    win_s: f64,
    reach: Reach,
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    dump: Option<&std::path::Path>,
) -> Result<WindowRead, ()> {
    if !alive() { return Err(()); }
    retry_when_admitted(t0, || read_window(provider, t0, win_s, reach, may_continue, alive, dump), may_continue, alive, YIELD_WAIT, Duration::from_millis(250)).await
}

/// The wait-and-read-again rule of `read_window_yielding`, on any read.
async fn retry_when_admitted<T, F, Fut>(
    t0: f64,
    mut read: F,
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    wait: Duration,
    poll: Duration,
) -> Result<T, ()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ()>>,
{
    let since = std::time::Instant::now();
    loop {
        match read().await {
            Err(()) => {
                let mut yielded = false;
                while alive() && !may_continue() && since.elapsed() < wait {
                    yielded = true;
                    tokio::time::sleep(poll).await;
                }
                if !alive() || !may_continue() || since.elapsed() >= wait {
                    return Err(());
                }
                if yielded {
                    tracing::info!(t0, waited_ms = since.elapsed().as_millis() as u64, "sub_sync: window read resumed after yielding to playback");
                }
            }
            r => return r,
        }
    }
}

/// Reads one PCM window: tries the local/mpv cache first (0 network bytes,
/// never blocked or interrupted by the network admission gate `may_continue`),
/// and falls back to the network-gated reader only on a cache miss.
/// Once a network read is in flight, `may_continue` must stay false continuously
/// for `GATE_HYSTERESIS` (1.5 s) before cancelling, while `alive == false` cancels immediately.
async fn read_pcm_cache_first<C, CFut, N, NFut>(
    try_cache: bool,
    cache_read: C,
    net_read: N,
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Result<std::sync::Arc<Pcm>, String>, ()>
where
    C: FnOnce() -> CFut,
    CFut: std::future::Future<Output = Result<std::sync::Arc<Pcm>, String>>,
    N: FnOnce() -> NFut,
    NFut: std::future::Future<Output = Result<std::sync::Arc<Pcm>, String>>,
{
    read_pcm_cache_first_with_hysteresis(try_cache, cache_read, net_read, may_continue, alive, GATE_HYSTERESIS, Duration::from_millis(250)).await
}

async fn read_pcm_cache_first_with_hysteresis<C, CFut, N, NFut>(
    try_cache: bool,
    cache_read: C,
    net_read: N,
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    hysteresis: Duration,
    poll: Duration,
) -> Result<Result<std::sync::Arc<Pcm>, String>, ()>
where
    C: FnOnce() -> CFut,
    CFut: std::future::Future<Output = Result<std::sync::Arc<Pcm>, String>>,
    N: FnOnce() -> NFut,
    NFut: std::future::Future<Output = Result<std::sync::Arc<Pcm>, String>>,
{
    if !alive() {
        return Err(());
    }
    if try_cache {
        let aborted = async {
            while alive() {
                tokio::time::sleep(poll).await;
            }
        };
        let cached = tokio::select! {
            r = cache_read() => r,
            () = aborted => return Err(()),
        };
        if let Ok(pcm) = cached {
            return Ok(Ok(pcm));
        }
    }
    if !may_continue() {
        return Err(());
    }
    let cancelled = async {
        let mut refused_since: Option<std::time::Instant> = None;
        loop {
            if !alive() {
                break;
            }
            if may_continue() {
                refused_since = None;
            } else {
                let since = *refused_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= hysteresis {
                    break;
                }
            }
            tokio::time::sleep(poll).await;
        }
    };
    tokio::select! {
        r = net_read() => Ok(r),
        () = cancelled => Err(()),
    }
}

/// One window's continuous speech envelope. `Err`: cancelled/yielded;
/// `Ok(WindowRead::Voiced(..))` when the thresholded envelope has >= 150 voiced frames.
async fn read_window(
    provider: &impl PcmProvider,
    t0: f64,
    win_s: f64,
    reach: Reach,
    may_continue: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    dump: Option<&std::path::Path>,
) -> Result<WindowRead, ()> {
    // Remote HTTP/HLS reads get a 35 s per-window limit (local stays 12 s);
    // a from-start host must stream everything before `t0` first.
    let base_limit = if provider.remote() { 35.0 } else { 12.0 };
    let limit = if reach == Reach::FromStart { (base_limit + t0 * 0.2).min(90.0) } else { base_limit };
    let end = std::time::Instant::now() + Duration::from_secs_f64(limit);
    let t = std::time::Instant::now();
    let result = read_pcm_cache_first(
        provider.remote(),
        || provider.pcm(true, t0, win_s, end),
        || provider.pcm(false, t0, win_s, end),
        may_continue,
        alive,
    )
    .await?;
    match result {
        Ok(pcm) => {
            use crate::services::smartskip::store::analysis;
            let (media, track) = provider.identity();
            let key = analysis::key(media, &track, t0 + pcm.lead, "silero5-v1", &[&pcm.mid, &pcm.side]);
            let frames = pcm.mid.len().saturating_sub(256) / 80 + 1;
            // About 0.2 s of one core per window.
            let audio = pcm.clone();
            let pairs = tokio::task::spawn_blocking(move || analysis::cached(key, frames, || speech_pairs(&audio))).await.map_err(|_| ())?;
            let voiced = pairs.iter().filter(|p| p[1] > 0.5).count();
            let env: Vec<f32> = pairs.into_iter().map(|p| p[0].clamp(0., 1.).sqrt()).collect();
            tracing::info!(t0, lead = pcm.lead, frames = env.len(), voiced, ms = t.elapsed().as_millis() as u64, "sub_sync: window read");
            if let Some(dir) = dump {
                let raw = |v: &[f32]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::write(dir.join(format!("w{:.3}_{:.3}.mid.f32", t0, pcm.lead)), raw(&pcm.mid));
                let _ = std::fs::write(dir.join(format!("w{:.3}_{:.3}.side.f32", t0, pcm.lead)), raw(&pcm.side));
            }
            if voiced >= 150 {
                Ok(WindowRead::Voiced(t0 + pcm.lead, env))
            } else {
                Ok(WindowRead::Silent)
            }
        }
        Err(e) => {
            let timed_out = t.elapsed() >= Duration::from_secs_f64(limit * 0.9)
                || e.to_lowercase().contains("süre doldu")
                || e.to_lowercase().contains("zaman aşımı");
            tracing::info!(t0, timed_out, error = %e, "sub_sync: window read failed");
            Ok(if timed_out { WindowRead::Timeout } else { WindowRead::Failed })
        }
    }
}

/// Dumped (shifted), in-sync, 25→23.976 drift and mirrored (wrong) variants
/// of a verification subtitle carrying a known `shift_s`.
pub fn test_variants(cues: &[(f64, f64)], duration_s: f64, shift_s: f64) -> [(&'static str, Vec<(f64, f64)>); 4] {
    let in_sync: Vec<(f64, f64)> = cues.iter().map(|&(a, b)| (a - shift_s, b - shift_s)).collect();
    let fps: Vec<(f64, f64)> = in_sync.iter().map(|&(a, b)| (a * 25.0 / 23.976, b * 25.0 / 23.976)).collect();
    let wrong: Vec<(f64, f64)> = cues.iter().rev().map(|&(a, b)| (duration_s - b, duration_s - a)).collect();
    [("shifted", cues.to_vec()), ("in-sync", in_sync), ("25→23.976", fps), ("wrong", wrong)]
}

/// The D2 plan this replaces: fixed early targets on a from-start host,
/// fixed fractions elsewhere.
pub fn fixed_starts(duration_s: f64, avoid: &[(f64, f64)], reach: Reach) -> Vec<f64> {
    match reach {
        Reach::FromStart => window_starts(duration_s, avoid, &[60.0, 150.0, 240.0]),
        Reach::Full => window_starts(duration_s, avoid, &[0.12, 0.36, 0.62, 0.84].map(|f| f * duration_s)),
    }
}

pub(crate) const WIN_S: f64 = 45.0;
pub(crate) const FIRST_WIN_S: f64 = 24.0;
/// Window length for remote HTTP/HLS sources. At 30 s only half as many right
/// subtitles could be proven as at 45 s (`vad_bench`).
pub(crate) const REMOTE_WIN_S: f64 = 45.0;
/// Margin kept inside each edge of an mpv buffered range when picking a cached window.
const CACHE_MARGIN_S: f64 = 2.0;
/// Search range of one window. A subtitle timed for another release of the
/// same episode is often a minute or more off (recap or cold open cut, a
/// longer logo): on a live D2.1 run the right answer was −93 s, outside the
/// earlier ±45 s, and every window agreed on it at ±150 s.
const MAX_LAG_S: f64 = 150.0;

/// What the playing source lets a helper read: any offset, or only by
/// streaming from the start (the server ignores ranges; the player can seek
/// only in its buffer). HLS is usually `Full` (segments are addressable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Full,
    FromStart,
}

/// How far into a from-start stream a window may sit: each read streams
/// everything before it.
const FROM_START_REACH_S: f64 = 420.0;
const MAX_WINDOWS: usize = 4;
const PLAN_STEP_S: f64 = 5.0;
/// Subtitle timing error the score tolerates (cues this far around a window
/// still count, at half weight).
const PLAN_SLACK_S: f64 = 10.0;
const OPENING_S: f64 = 8.0;
const OPENING_SLACK_S: f64 = 20.0;

/// Up to three 45 s window starts for the audio path, chosen from the
/// subtitle's own cues before any audio is read: 5 s candidates in the
/// reachable span (SmartSkip ranges excluded), scored by dialogue coverage
/// (with timing slack), irregularity of the line rhythm (a distinctive
/// pattern correlates at one lag only), dialogue around the opening, and, on
/// a from-start host, read cost. One best candidate per section keeps the
/// windows independent and spread. Fetch order: from-start hosts in time
/// order (each read passes the earlier ones), others middle first, then the
/// farthest from those taken (an early stop still leaves spread evidence).
///
/// Scoring and spread order adapted from NuvioTV `DialogueSpotPlanner`
/// (GPL-3.0, commit 60b3bd0; see THIRD_PARTY.md).
#[cfg(test)]
pub fn plan_windows(cues: &[(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], reach: Reach) -> Vec<f64> {
    plan_windows_with(cues, duration_s, avoid, reach, WIN_S, &[])
}

/// Best dialogue window inside an already-buffered mpv cache range (zero network),
/// requiring `range_len >= win_s + 2 * CACHE_MARGIN_S`.
fn pick_cached_first(
    cues: &[(f64, f64)],
    duration_s: f64,
    avoid: &[(f64, f64)],
    win_s: f64,
    cached_ranges: &[(f64, f64)],
) -> Option<f64> {
    if cues.is_empty() || cached_ranges.is_empty() {
        return None;
    }
    let min_cov = (8.0 * (win_s / WIN_S)).max(5.0);
    let min_lines = if win_s < WIN_S { 4 } else { 5 };
    let max_hi = duration_s - win_s - 5.0;
    let mut best: Option<(f64, f64)> = None;
    for &(s, e) in cached_ranges {
        let lo = (s + CACHE_MARGIN_S).max(5.0);
        let hi = (e - CACHE_MARGIN_S - win_s).min(max_hi);
        if hi < lo {
            continue;
        }
        let mut t = lo;
        loop {
            if !avoid.iter().any(|&(x, y)| t < y && t + win_s > x) {
                let (covered, lines, variation) = rhythm(cues, t, t + win_s);
                if covered >= min_cov && lines >= min_lines {
                    let q = covered * (1.0 + variation.min(1.0)) * (0.5 + opening_share(cues, t));
                    if best.is_none_or(|(_, bq)| q > bq) {
                        best = Some((t, q));
                    }
                }
            }
            if t >= hi {
                break;
            }
            t = (t + PLAN_STEP_S).min(hi);
        }
    }
    best.map(|(t, _)| t)
}

/// Plans up to `MAX_WINDOWS` windows of length `win_s`. When `cached_ranges`
/// contains a long-enough buffered range with dialogue, the first window is
/// chosen inside it (read via mpv cache, 0 network) and the remaining windows
/// use subtitle-cue section scoring.
pub fn plan_windows_with(
    cues: &[(f64, f64)],
    duration_s: f64,
    avoid: &[(f64, f64)],
    reach: Reach,
    win_s: f64,
    cached_ranges: &[(f64, f64)],
) -> Vec<f64> {
    let cached_first = pick_cached_first(cues, duration_s, avoid, win_s, cached_ranges);
    let Some((len, scored)) = section_candidates(cues, duration_s, avoid, reach, MAX_WINDOWS, win_s) else {
        return cached_first.into_iter().collect();
    };
    let sections = scored.len();
    // Far enough apart for independent peaks; elsewhere also spread, so a
    // frame-rate drift shows across them.
    let min_gap = if reach == Reach::Full { (win_s + 2.0 * PLAN_SLACK_S).max(len / 2.0) } else { win_s + 2.0 * PLAN_SLACK_S };
    // One window per section, strongest section first, each the best one
    // independent of those already kept.
    let mut order: Vec<usize> = (0..sections).filter(|&s| !scored[s].is_empty()).collect();
    order.sort_by(|&x, &y| scored[y][0].1.total_cmp(&scored[x][0].1));
    // A section without real dialogue gives a weak peak that can outvote a
    // good one: under half the strongest section's score, it is not read.
    let floor = order.first().map_or(0.0, |&s| scored[s][0].1 * 0.5);
    let mut kept: Vec<f64> = Vec::new();
    let max_rest = if cached_first.is_some() { MAX_WINDOWS - 1 } else { MAX_WINDOWS };
    for s in order {
        if kept.len() >= max_rest {
            break;
        }
        if let Some(&(t, _)) = scored[s].iter().find(|&&(t, q)| {
            q >= floor
                && cached_first.is_none_or(|c| (c - t).abs() >= min_gap)
                && kept.iter().all(|&k| (k - t).abs() >= min_gap)
        }) {
            kept.push(t);
        }
    }
    kept.sort_by(f64::total_cmp);
    if let Some(first) = cached_first {
        if reach == Reach::FromStart {
            let mut out = vec![first];
            out.extend(kept);
            return out;
        }
        let mut out = vec![first];
        while !kept.is_empty() {
            let (i, _) = kept
                .iter()
                .enumerate()
                .map(|(i, &k)| (i, out.iter().map(|&o| (o - k).abs()).fold(f64::INFINITY, f64::min)))
                .max_by(|x, y| x.1.total_cmp(&y.1))
                .unwrap_or((0, 0.0));
            out.push(kept.remove(i));
        }
        return out;
    }
    if reach == Reach::FromStart || kept.len() < 3 {
        return kept;
    }
    let mut order = vec![kept.remove(kept.len() / 2)];
    while !kept.is_empty() {
        let (i, _) = kept
            .iter()
            .enumerate()
            .map(|(i, &k)| (i, order.iter().map(|&o| (o - k).abs()).fold(f64::INFINITY, f64::min)))
            .max_by(|x, y| x.1.total_cmp(&y.1))
            .unwrap_or((0, 0.0));
        order.push(kept.remove(i));
    }
    order
}

/// Scored 5 s candidates of each of up to `max_sections` equal sections of
/// the reachable span (best first), and the section length.
fn section_candidates(cues: &[(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], reach: Reach, max_sections: usize, win_s: f64) -> Option<(f64, Vec<Vec<(f64, f64)>>)> {
    let lo = 20.0;
    let mut hi = duration_s - win_s - 15.0;
    if reach == Reach::FromStart {
        hi = hi.min(FROM_START_REACH_S);
    }
    if hi <= lo || cues.is_empty() {
        return None;
    }
    let min_cov = (8.0 * (win_s / WIN_S)).max(5.0);
    let min_lines = if win_s < WIN_S { 4 } else { 5 };
    let sections = (((hi - lo) / (2.0 * win_s)) as usize).clamp(1, max_sections);
    let len = (hi - lo) / sections as f64;
    let mut scored: Vec<Vec<(f64, f64)>> = Vec::with_capacity(sections);
    for s in 0..sections {
        let (a, b) = (lo + s as f64 * len, (lo + (s + 1) as f64 * len).min(hi));
        let mut cands = Vec::new();
        let mut t = a;
        while t <= b {
            if !avoid.iter().any(|&(x, y)| t < y && t + win_s > x) {
                let (covered, lines, variation) = rhythm(cues, t, t + win_s);
                // Too little speech or too few onsets for one sharp peak.
                if covered >= min_cov && lines >= min_lines {
                    let cost = if reach == Reach::FromStart { 1.0 / (1.0 + t / 240.0) } else { 1.0 };
                    cands.push((t, covered * (1.0 + variation.min(1.0)) * (0.5 + opening_share(cues, t)) * cost));
                }
            }
            t += PLAN_STEP_S;
        }
        cands.sort_by(|x, y| y.1.total_cmp(&x.1));
        scored.push(cands);
    }
    Some((len, scored))
}

/// `count` more windows around those already `taken`: the best candidate of
/// each of twice as many sections (half the strongest score at least), the
/// one farthest from all taken first, so the windows end up spread (a drift
/// is told from a cut only with a window between the outer two).
fn plan_more(cues: &[(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], reach: Reach, taken: &[f64], count: usize, win_s: f64) -> Vec<f64> {
    let sections = (2 * MAX_WINDOWS).max(2 * (taken.len() + count));
    let Some((_, scored)) = section_candidates(cues, duration_s, avoid, reach, sections, win_s) else { return Vec::new() };
    let gap = win_s + 2.0 * PLAN_SLACK_S;
    let floor = scored.iter().filter_map(|c| c.first()).map(|c| c.1).fold(0.0, f64::max) * 0.5;
    let mut pool: Vec<f64> = scored.iter().filter_map(|c| c.first()).filter(|c| c.1 >= floor).map(|c| c.0).collect();
    let mut all = taken.to_vec();
    let mut out = Vec::new();
    while out.len() < count {
        let dist = |t: f64| all.iter().map(|r| (r - t).abs()).fold(f64::INFINITY, f64::min);
        let Some((i, d)) = pool.iter().enumerate().map(|(i, &t)| (i, dist(t))).max_by(|a, b| a.1.total_cmp(&b.1)) else { break };
        if d < gap {
            break;
        }
        let t = pool.remove(i);
        all.push(t);
        out.push(t);
    }
    if reach == Reach::FromStart {
        out.sort_by(f64::total_cmp);
    }
    out
}

/// Dialogue seconds in `[from, to)` plus half of what lies within the slack
/// around it, the number of cue onsets there, and the coefficient of
/// variation of the gaps between onsets.
fn rhythm(cues: &[(f64, f64)], from: f64, to: f64) -> (f64, usize, f64) {
    let (outer_from, outer_to) = (from - PLAN_SLACK_S, to + PLAN_SLACK_S);
    let overlap = |a: f64, b: f64, x: f64, y: f64| (b.min(y) - a.max(x)).max(0.0);
    let first = cues.partition_point(|c| c.1 <= outer_from);
    let (mut covered, mut lines, mut sum, mut squares, mut prev) = (0.0, 0usize, 0.0, 0.0, f64::NAN);
    for &(a, b) in cues[first..].iter().take_while(|c| c.0 < outer_to) {
        let inner = overlap(a, b, from, to);
        covered += inner + 0.5 * (overlap(a, b, outer_from, outer_to) - inner);
        if !prev.is_nan() {
            let gap = a - prev;
            sum += gap;
            squares += gap * gap;
        }
        prev = a;
        lines += 1;
    }
    if lines < 3 {
        return (covered, lines, 0.0);
    }
    let mean = sum / (lines - 1) as f64;
    let var = (squares / (lines - 1) as f64 - mean * mean).max(0.0);
    (covered, lines, if mean > 0.0 { var.sqrt() / mean } else { 0.0 })
}

/// Share of the stretch around a window's opening that is dialogue.
fn opening_share(cues: &[(f64, f64)], start: f64) -> f64 {
    let (from, to) = (start - OPENING_SLACK_S, start + OPENING_S + OPENING_SLACK_S);
    let first = cues.partition_point(|c| c.1 <= from);
    let covered: f64 = cues[first..].iter().take_while(|c| c.0 < to).map(|&(a, b)| (b.min(to) - a.max(from)).max(0.0)).sum();
    (covered / (to - from)).min(1.0)
}

/// Windows gathered so far, and when they suffice.
pub struct Evidence<'a> {
    cues: &'a [(f64, f64)],
    duration_s: f64,
    planned: usize,
    windows: Vec<Measured>,
    failed: usize,
}

impl<'a> Evidence<'a> {
    pub fn new(cues: &'a [(f64, f64)], duration_s: f64, planned: usize) -> Self {
        Self { cues, duration_s, planned, windows: Vec::new(), failed: 0 }
    }

    /// Record a window that failed to read (network/HTTP/demux error).
    pub fn record_failed(&mut self) {
        self.failed += 1;
    }

    /// Adds a voiced window; `Some` once the evidence already decides.
    pub fn push(&mut self, t0: f64, env: Vec<f32>) -> Option<SyncPlan> {
        self.windows.push(measure(self.cues, t0, &env, MAX_LAG_S));
        if self.windows.len() < 2 || self.windows.len() >= self.planned {
            return None;
        }
        self.decided()
    }

    /// The answer, if more windows would not change it.
    fn decided(&self) -> Option<SyncPlan> {
        let plan = self.solve_now();
        let led = self.windows.len() < 3
            || matches!(plan, SyncPlan::Piecewise { .. })
            || joint(&self.windows, self.duration_s).is_some_and(|j| j.gap >= JOINT_GAP);
        (led && early_exit(&plan, &self.windows)).then_some(plan)
    }

    /// Windows with enough voice to count.
    pub fn voiced(&self) -> usize {
        self.windows.len()
    }

    /// Window by window first (it also sees cuts), then all windows together:
    /// dense or noisy dialogue rarely gives one window a clear peak, but the
    /// right lag is the one all of them share.
    #[allow(clippy::float_cmp)]
    fn solve_now(&self) -> SyncPlan {
        let steps = steps::solve(&self.windows);
        if let Some(steps) = steps.as_ref().filter(|s| s.clear()) {
            if steps.rate == 1.0 {
                return SyncPlan::Piecewise { segments: steps.segments(self.cues) };
            }
            let scaled = scale_cues(self.cues, steps.rate);
            return SyncPlan::RateCuts { rate: steps.rate, segments: steps.segments(&scaled) };
        }
        let plan = self.solve_each();
        if self.windows.len() < 3 || matches!(plan, SyncPlan::Piecewise { .. }) {
            return plan;
        }
        let Some(j) = joint(&self.windows, self.duration_s) else { return plan };
        if plan.verified() {
            let agrees = self.windows.iter().all(|w| {
                let t = (w.at - j.shift_s) / j.rate;
                (mapped(&plan, t) - w.at).abs() <= SAME_ANSWER_S
            });
            // Many windows, and still two answers alike: the few that agreed did so by chance.
            let backed = self.windows.len() < 6 || j.gap >= JOINT_GAP_LAST;
            return if agrees && backed { plan } else { SyncPlan::unchanged(UnverifiedReason::LowConfidence, "Pencereler birlikte başka bir farkı gösteriyor") };
        }
        tracing::info!(?j, "sub_sync: joint answer");
        if !j.clear(&self.windows, JOINT_GAP_LAST) {
            // Every window weighs the same here, and the answer is held
            // against what the same windows give by chance.
            return match steps.and_then(|s| s.single()) {
                Some(offset_s) => SyncPlan::Offset { offset_s, matched: self.windows.len(), max_error_s: AFFINE_TOLERANCE_S },
                None => plan,
            };
        }
        if j.rate == 1.0 {
            SyncPlan::Offset { offset_s: j.shift_s, matched: j.windows, max_error_s: AFFINE_TOLERANCE_S }
        } else {
            SyncPlan::Affine { rate: j.rate, offset_s: j.shift_s, matched: j.windows, max_error_s: AFFINE_TOLERANCE_S }
        }
    }

    /// The shifts of a subtitle made for another cut, when the windows show one.
    fn steps(&self) -> Option<steps::Steps> {
        steps::solve(&self.windows).filter(steps::Steps::clear)
    }

    fn solve_each(&self) -> SyncPlan {
        if self.windows.len() < 2 {
            if self.failed > 0 {
                return SyncPlan::unchanged(UnverifiedReason::ReadFailed, "Ses kaynağı okunamadı");
            }
            return SyncPlan::unchanged(UnverifiedReason::InsufficientBuffer, "Ses penceresi okunamadı");
        }
        solve_measured(&self.windows, self.duration_s)
    }

    /// `n` more windows are coming: the early-exit rule waits for them.
    pub fn expect_more(&mut self, n: usize) {
        self.planned += n;
    }

    pub fn finish(self) -> SyncPlan {
        self.solve_now()
    }
}

/// The window plan as it runs: windows are planned on the subtitle's
/// timeline but read on the video's. A subtitle from another release can be
/// a minute or more off, so the dense dialogue a plan aimed at is elsewhere
/// in the audio: once one window shows a clear shift beyond the planner's
/// slack, the windows still to read are planned again on the subtitle moved
/// by it (once; at most `MAX_WINDOWS` reads in all).
pub struct Probe<'a> {
    cues: &'a [(f64, f64)],
    duration_s: f64,
    avoid: Vec<(f64, f64)>,
    reach: Reach,
    win_s: f64,
    queue: std::collections::VecDeque<f64>,
    tried: Vec<f64>,
    evidence: Evidence<'a>,
    replanned: Option<f64>,
    /// `(rate, shift)` the first clear window showed, for planning on the video timeline.
    map: Option<(f64, f64)>,
    rounds: usize,
    /// Windows read to find where a cut lies.
    narrowed: usize,
}

impl<'a> Probe<'a> {
    /// `None`: fewer than two windows worth reading.
    #[cfg(test)]
    pub fn new(cues: &'a [(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], reach: Reach) -> Option<Self> {
        Self::new_with(cues, duration_s, avoid, reach, WIN_S, &[])
    }

    pub fn new_with(
        cues: &'a [(f64, f64)],
        duration_s: f64,
        avoid: &[(f64, f64)],
        reach: Reach,
        win_s: f64,
        cached_ranges: &[(f64, f64)],
    ) -> Option<Self> {
        let starts = plan_windows_with(cues, duration_s, avoid, reach, win_s, cached_ranges);
        (starts.len() >= 2).then(|| Self {
            cues,
            duration_s,
            avoid: avoid.to_vec(),
            reach,
            win_s,
            evidence: Evidence::new(cues, duration_s, starts.len()),
            queue: starts.into(),
            tried: Vec::new(),
            replanned: None,
            map: None,
            rounds: 0,
            narrowed: 0,
        })
    }

    pub fn planned(&self) -> Vec<f64> {
        self.queue.iter().copied().collect()
    }

    pub fn tried(&self) -> &[f64] {
        &self.tried
    }

    /// The shift the remaining windows were planned again with.
    #[cfg(test)]
    pub fn replanned(&self) -> Option<f64> {
        self.replanned
    }

    pub fn next(&mut self) -> Option<f64> {
        let t = self.queue.pop_front()?;
        self.tried.push(t);
        Some(t)
    }

    /// A window with dialogue the player holds now, apart from those tried.
    pub fn next_cached(&mut self, ranges: &[(f64, f64)]) -> Option<f64> {
        if self.tried.len() >= MAX_WINDOWS + self.rounds.max(EXTRA_ROUNDS) * EXTRA_WINDOWS {
            return None;
        }
        let mut taken = self.avoid.clone();
        taken.extend(self.tried.iter().map(|&t| (t - 1.0, t + self.win_s + 1.0)));
        let t = pick_cached_first(&self.moved(), self.duration_s, &taken, self.win_s, ranges)?;
        self.queue.retain(|&q| (q - t).abs() >= self.win_s + 1.0);
        self.tried.push(t);
        self.evidence.planned = self.tried.len() + self.queue.len();
        Some(t)
    }

    /// The window last given was not read after all.
    pub fn forget_last(&mut self) {
        self.tried.pop();
    }

    /// The window last given by `next`, read (`Some((start, envelope))`) or
    /// not; `Some(plan)` once the evidence already decides.
    pub fn feed(&mut self, window: Option<(f64, Vec<f32>)>) -> Option<SyncPlan> {
        let (at, env) = window?;
        let decision = self.evidence.push(at, env);
        if decision.is_none() && self.replanned.is_none() {
            // Moved by more than the planner's slack somewhere in the film.
            let far = |&(r, d): &(f64, f64)| [0.0, self.duration_s].iter().any(|&t| ((r - 1.0) * t + d).abs() > PLAN_SLACK_S);
            if let Some((r, d)) = self.evidence.windows.last().and_then(strong_map).filter(far) {
                self.replanned = Some(d);
                self.map = Some((r, d));
                if self.queue.is_empty() { return decision; }
                let moved: Vec<(f64, f64)> = self.cues.iter().map(|&(a, b)| (r * a + d, r * b + d)).collect();
                let left = self.queue.len();
                let next = plan_more(&moved, self.duration_s, &self.avoid, self.reach, &self.tried, left, self.win_s);
                self.queue = next.into();
                tracing::info!(rate = r, shift_s = d, starts = ?self.queue, "sub_sync: windows planned again on the video timeline");
            }
        }
        decision
    }

    /// The cues where the audio put them so far.
    fn moved(&self) -> Vec<(f64, f64)> {
        match self.map {
            Some((r, d)) => self.cues.iter().map(|&(a, b)| (r * a + d, r * b + d)).collect(),
            None => self.cues.to_vec(),
        }
    }

    /// Windows read before for another subtitle of the same audio: judged
    /// first. They count as reads, only the rest is planned.
    pub fn hear(&mut self, heard: &[(f64, Vec<f32>)]) -> Option<SyncPlan> {
        self.evidence.expect_more(heard.len());
        for (at, env) in heard {
            self.tried.push(*at);
            if let Some(plan) = self.feed(Some((*at, env.clone()))) {
                return Some(plan);
            }
        }
        let left = MAX_WINDOWS.saturating_sub(heard.len());
        self.rounds = heard.len().saturating_sub(MAX_WINDOWS).div_ceil(EXTRA_WINDOWS).min(HOPEFUL_ROUNDS);
        self.queue = if left == 0 { Default::default() } else {
            plan_more(&self.moved(), self.duration_s, &self.avoid, self.reach, &self.tried, left, self.win_s).into()
        };
        self.evidence.planned = heard.len() + self.queue.len();
        None
    }

    pub fn can_extend(&self) -> bool {
        self.evidence.voiced() > 0
            && (self.rounds < EXTRA_ROUNDS || (self.rounds < HOPEFUL_ROUNDS && steps::promising(&self.evidence.windows)))
    }

    /// Nothing more to gain from another window.
    pub fn decided(&self) -> bool {
        match self.solve_now() {
            SyncPlan::Piecewise { .. } | SyncPlan::RateCuts { .. } => true,
            plan => {
                plan.verified()
                    && (self.evidence.voiced() < 3
                        || joint(&self.evidence.windows, self.duration_s).is_some_and(|j| j.gap >= JOINT_GAP)
                        || steps::solve(&self.evidence.windows).is_some_and(|s| s.single().is_some()))
            }
        }
    }

    /// The answer the windows read so far give.
    pub fn solve_now(&self) -> SyncPlan {
        self.evidence.solve_now()
    }

    /// Low-confidence rescue, `EXTRA_ROUNDS` times (`HOPEFUL_ROUNDS` when it pays): up to `count` more windows around `near`
    /// (the playing position: dialogue the viewer is on, and on a from-start
    /// host a cheaper read than a far one), independent of those already read.
    /// `false`: used up, no voiced evidence yet (a source that read
    /// nothing is not asked again), or no candidate left.
    pub fn extend(&mut self, near: f64, count: usize) -> bool {
        if !self.can_extend() {
            return false;
        }
        self.rounds += 1;
        let moved = self.moved();
        // First around the viewer, then spread out: distance is what tells
        // a frame rate from a shift.
        let next = if self.rounds == 1 {
            plan_near(&moved, self.duration_s, &self.avoid, self.reach, &self.tried, near, count, self.win_s)
        } else {
            plan_more(&moved, self.duration_s, &self.avoid, self.reach, &self.tried, count, self.win_s)
        };
        if next.is_empty() {
            return false;
        }
        self.evidence.expect_more(next.len());
        self.queue = next.into();
        true
    }

    /// The shifts are known, but a cut could lie anywhere in minutes of
    /// film: one more window inside the widest such stretch. `false`: every
    /// cut is close enough, or the reads for it are used up.
    #[allow(clippy::suboptimal_flops)]
    pub fn narrow(&mut self) -> bool {
        if self.narrowed >= NARROW_WINDOWS {
            return false;
        }
        let Some(steps) = self.evidence.steps() else { return false };
        for (from, to) in steps.open() {
            if to - from < NARROW_S {
                break;
            }
            let shift = steps.parts.iter().rev().find(|p| p.from < to - 1.0).map_or(0.0, |p| p.shift_s);
            let moved: Vec<(f64, f64)> = self.cues.iter().map(|&(a, b)| (steps.rate * a + shift, steps.rate * b + shift)).collect();
            let (mid, half) = ((from + to - self.win_s) * 0.5, (to - from - self.win_s) * 0.5);
            let mut best: Option<(f64, f64)> = None;
            let mut t = from + 1.0;
            while t + self.win_s < to {
                let free = !self.avoid.iter().any(|&(x, y)| t < y && t + self.win_s > x)
                    && self.tried.iter().all(|r| (r - t).abs() >= self.win_s + 1.0);
                let (covered, lines, _) = rhythm(&moved, t, t + self.win_s);
                if free && covered >= 8.0 && lines >= 5 {
                    let q = covered * (1.0 - 0.8 * (t - mid).abs() / half);
                    if best.is_none_or(|b| q > b.1) {
                        best = Some((t, q));
                    }
                }
                t += PLAN_STEP_S;
            }
            if let Some((t, _)) = best {
                self.narrowed += 1;
                self.evidence.expect_more(1);
                self.queue.push_back(t);
                return true;
            }
        }
        false
    }

    /// Record a window that failed to read (`WindowRead::Failed`).
    pub fn record_failed(&mut self) {
        self.evidence.record_failed();
    }

    pub fn finish(self) -> SyncPlan {
        self.evidence.finish()
    }
}

/// Windows for `extend`: the best candidate of each of twice as many
/// sections, nearest `near` first (score over distance), each at least one
/// independent window from everything taken or chosen.
fn plan_near(cues: &[(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], reach: Reach, taken: &[f64], near: f64, count: usize, win_s: f64) -> Vec<f64> {
    let Some((_, scored)) = section_candidates(cues, duration_s, avoid, reach, 2 * MAX_WINDOWS, win_s) else { return Vec::new() };
    let gap = win_s + 2.0 * PLAN_SLACK_S;
    let floor = scored.iter().filter_map(|c| c.first()).map(|c| c.1).fold(0.0, f64::max) * 0.5;
    let mut pool: Vec<(f64, f64)> = scored.iter().flatten().filter(|c| c.1 >= floor).map(|&(t, q)| (t, q / (1.0 + (t - near).abs() / 300.0))).collect();
    pool.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut all = taken.to_vec();
    let mut out = Vec::new();
    for (t, _) in pool {
        if out.len() >= count {
            break;
        }
        if all.iter().all(|&r| (r - t).abs() >= gap) {
            all.push(t);
            out.push(t);
        }
    }
    if reach == Reach::FromStart {
        out.sort_by(f64::total_cmp);
    }
    out
}

/// Cache-only results describe the current scene, never the whole release.
/// Only the multi-window solver can verify an FPS change or an edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPhase {
    Listening,
    Matching,
    Preview,
    Locked,
    Unverified,
}

#[derive(Clone, Copy, Debug)]
pub struct SyncProgress {
    pub phase: SyncPhase,
    pub analyzed_secs: f64,
    pub progress: f32,
    pub offset_secs: Option<f64>,
    pub locked: bool,
}

/// Choose a dense first listen inside a single buffered interval. Keep
/// the surrounding contiguous extent for expansion without a second dump
/// of the same bytes. Intro/credits and cache discontinuities are barriers.
#[allow(clippy::similar_names, clippy::suboptimal_flops)]
pub(crate) fn live_window(
    cues: &[(f64, f64)], ranges: &[(f64, f64)], avoid: &[(f64, f64)], pos: f64,
) -> Option<(f64, f64, f64, f64)> {
    let mut best = None;
    for &(a, b) in ranges {
        let mut lo = a.max(pos - 90.).max(0.);
        let hi = b.min(pos + 90.);
        if hi - lo < FIRST_WIN_S { continue; }
        let mut cuts: Vec<_> = avoid.iter().copied().filter(|&(x, y)| x < hi && y > lo && x < y).collect();
        cuts.sort_unstable_by(|x, y| x.0.total_cmp(&y.0));
        for (start, end) in cuts.into_iter().chain([(hi, hi)]) {
            let stop = start.min(hi);
            if stop - lo >= FIRST_WIN_S {
                let len = (stop - lo).min(30.);
                let mut t = lo;
                loop {
                    let (covered, _, variation) = rhythm(cues, t, t + len);
                    let distance = (t + len * 0.5 - pos).abs();
                    let score = (1. + covered) * (1. + variation.min(1.)) / (1. + distance / 30.);
                    if best.is_none_or(|(s, _)| score > s) {
                        let extent = (stop - lo).min(90.);
                        let left = (t - (extent - len) * 0.5).clamp(lo, (stop - extent).max(lo));
                        best = Some((score, (t, len, left, left + extent)));
                    }
                    if t >= stop - len { break; }
                    t = (t + 2.).min(stop - len);
                }
            }
            lo = lo.max(end);
        }
    }
    best.map(|(_, window)| window)
}

/// Average 10 ms blocks before decimating, on both sides of the FFT.
fn coarse_grid(values: &[f32]) -> Vec<f32> {
    values.as_chunks::<10>().0.iter().map(|v| v.iter().sum::<f32>() * 0.1).collect()
}

fn cache_match(cues: &[(f64, f64)], at: f64, position: f64, prob: &[f32]) -> Option<(f64, bool)> {
    const LAG: usize = 3000; // ±300 s at 100 ms
    const FINE: usize = 200; // ±2 s at 10 ms
    if prob.iter().filter(|&&p| p >= 0.5).count() < 150 { return None; }
    let env: Vec<_> = prob.iter().map(|p| p.clamp(0., 1.).sqrt()).collect();
    let coarse = coarse_grid(&env);
    let n = coarse.len() + 2 * LAG;
    let spectrum = audio_spectrum(&coarse, n, LAG)?;
    let mut center = 0.;
    let mut unit_peak = 0.;
    for (r, rate) in FPS_RATES.into_iter().enumerate() {
        let mask = rasterize_sub_mask(cues, rate, at - 300., n * 10);
        let scores = correlation_scores(&spectrum, &coarse_grid(&mask), LAG);
        let (idx, &peak) = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
        let shift = (LAG as f64 - idx as f64) * 0.1;
        if r == 0 {
            // The distant runner-up must lose before searching a small
            // neighbourhood. A fine-only margin would hide distant aliases.
            if peak < 0.45 || scores.iter().enumerate().any(|(i, &p)| i.abs_diff(idx) >= 15 && peak - p < 0.12) {
                return None;
            }
            center = shift;
            unit_peak = peak;
        } else if peak >= unit_peak - MIN_MARGIN {
            // Compare clocks at playback, not their intercepts at time zero.
            let projected = (position - shift) / rate;
            if (position - projected - center).abs() > AFFINE_TOLERANCE_S {
                return None;
            }
        }
    }
    let frames = env.len() + 2 * FINE;
    let mask = rasterize_sub_mask(cues, 1., at - center - 2., frames);
    let spectrum = audio_spectrum(&env, frames, FINE)?;
    let (hit, scores) = correlate_curve(&spectrum, &mask, FINE)?;
    if hit.peak < 0.45 || hit.margin < 0.12 { return None; }
    let mut shift = ((center + hit.shift_s) / FRAME).round() * FRAME;
    let mut support = 0;
    if let Some((mean, count)) = steps::onset_cluster(cues, &steps::speech_onsets(prob), at, shift) {
        let idx = (FINE as f64 - (mean - center) / FRAME).round() as usize;
        if scores.get(idx).is_some_and(|&v| v >= hit.peak * ONSET_KEEP) {
            shift = (mean / FRAME).round() * FRAME;
            support = count;
        }
    }
    if !(0.03..=300.).contains(&shift.abs()) { return None; }
    // Count independent spoken lines, not overlapping ASS layers or SDH.
    let mut lines = 0;
    let mut last = f64::NEG_INFINITY;
    for &(a, b) in cues {
        let start = a + shift - at;
        if start < 0. || start < last || start >= prob.len() as f64 * FRAME { continue; }
        let i = (start / FRAME) as usize;
        let j = (((b + shift - at) / FRAME).ceil() as usize).min(prob.len());
        if i < j && prob[i..j].iter().filter(|&&p| p >= 0.5).take(8).count() >= 8 {
            lines += 1;
            last = b + shift - at;
        }
    }
    if lines < 6 { return None; }
    let strong_onsets = support >= 5 && support * 2 >= lines;
    let locked = strong_onsets || (lines >= 8 && (support >= 3 || hit.peak >= 0.7));
    // A large single-scene jump needs independent onset and overlap evidence.
    if shift.abs() > 12. && (!strong_onsets || lines < 8) { return None; }
    Some((shift, locked))
}

pub(crate) async fn match_cache_pcm(
    cues: std::sync::Arc<Vec<(f64, f64)>>,
    at: f64,
    position: f64,
    pcm: Vec<f32>,
) -> Option<(f64, bool)> {
    tokio::task::spawn_blocking(move || {
        let prob = crate::services::silero::speech_frames_16k(&pcm)?;
        cache_match(&cues, at, position, &prob)
    }).await.ok().flatten()
}

/// One near-playback match can preview a delay, never verify the subtitle.
#[allow(clippy::suboptimal_flops)]
fn provisional_offset(window: &Measured, position: f64) -> Option<f64> {
    if (window.at - position).abs() > 90.0 { return None; }
    let hit = window.hits[0]?;
    if hit.peak < 0.45 || hit.margin < 0.12 || !(0.03..=12.0).contains(&hit.shift_s.abs()) { return None; }
    // Do not preview competing clocks that disagree at playback.
    let (rate, shift) = strong_map(window)?;
    (((rate - 1.) * position + shift - hit.shift_s).abs() <= AFFINE_TOLERANCE_S).then_some(hit.shift_s)
}

/// A single window's clear mapping at the rate with the strongest peak.
fn strong_map(window: &Measured) -> Option<(f64, f64)> {
    FPS_RATES
        .iter()
        .zip(window.hits)
        .filter_map(|(&rate, hit)| {
            hit
                .filter(|m| m.peak >= STRONG_PEAK && m.margin >= STRONG_MARGIN)
                .map(|m| (rate, m.shift_s, m.peak))
        })
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(rate, shift, _)| (rate, shift))
}

/// Window starts near `targets`, moved past `avoid_ranges` (SmartSkip intro,
/// recap, credits: music and no dialogue) and at least one window apart.
pub fn window_starts(duration_s: f64, avoid_ranges: &[(f64, f64)], targets: &[f64]) -> Vec<f64> {
    let last = (duration_s - WIN_S - 15.0).max(20.0);
    let mut starts: Vec<f64> = Vec::new();
    for &at in targets {
        let mut t = at.clamp(20.0, last);
        // Ranges may chain (intro then recap): move until no overlap is left.
        for _ in 0..4 {
            let Some(&(_, b)) = avoid_ranges.iter().find(|&&(a, b)| t < b && t + WIN_S > a) else { break };
            t = (b + 5.0).min(last);
        }
        if starts.iter().all(|&prev| (prev - t).abs() > WIN_S) {
            starts.push(t);
        }
    }
    starts
}

/// Two windows agreeing on "no change", or three on one line: stop reading.
/// A non-zero shift from two windows waits for a third (a cut or drift
/// further in would otherwise be missed).
/// A non-zero shift from two windows also stops when both are strong and
/// independent: far enough apart that a frame-rate drift would have split
/// their offsets (24↔23.976 over 600 s: 0.6 s).
fn early_exit(plan: &SyncPlan, windows: &[Measured]) -> bool {
    match plan {
        SyncPlan::Offset { offset_s, matched, max_error_s } => {
            *matched >= 3 || (*matched >= 2 && (offset_s.abs() < 0.15 || (*max_error_s <= 0.15 && strong_pair(windows))))
        }
        SyncPlan::Affine { matched, .. } => *matched >= 3,
        _ => false,
    }
}

/// Smallest |rate - 1| a two-anchor line may claim. Two anchors cannot tell a
/// drift from a cut: 23.976↔24 (0.1 %) over 1600 s is a 1.6 s step, a common
/// scene trim. Only the PAL speed-ups (~4 %, tens of seconds) are accepted.
const TWO_ANCHOR_MIN_RATE_DEV: f64 = 0.03;

/// A line through exactly two strong anchors is kept only on a PAL-class
/// `FPS_RATES` ratio whose drift over `span_s` is past the tolerance.
fn two_anchor_fps(rate: f64, span_s: f64) -> bool {
    span_s > 1.0
        && FPS_RATES[1..].iter().any(|r| {
            (r - 1.0).abs() >= TWO_ANCHOR_MIN_RATE_DEV
                && (r - 1.0).abs() * span_s >= 2.0 * AFFINE_TOLERANCE_S
                && (rate - r).abs() * span_s <= 2.0 * AFFINE_TOLERANCE_S
        })
}

const STRONG_PEAK: f32 = 0.30;
const STRONG_MARGIN: f32 = 0.08;
const INDEPENDENT_S: f64 = 600.0;

/// At least two strong windows `INDEPENDENT_S` apart.
fn strong_pair(windows: &[Measured]) -> bool {
    let strong: Vec<&Measured> = windows
        .iter()
        .filter(|w| w.hits[0].is_some_and(|m| m.peak >= STRONG_PEAK && m.margin >= STRONG_MARGIN))
        .collect();
    strong.iter().enumerate().any(|(i, a)| {
        strong[i + 1..].iter().any(|b| (a.at - b.at).abs() >= INDEPENDENT_S)
    })
}

/// Normalize only the evidence. Never rewrite the user's display text.
fn dialogue_key(text: &str) -> Option<String> {
    let plain = crate::services::subtitle_extract::anchor_markup(text, true).plain;
    let mut key = String::new();
    for line in plain.lines() {
        let mut depth = 0u32;
        let mut words = String::new();
        for ch in line.chars() {
            match ch {
                '[' | '(' | '{' | '<' => depth += 1,
                ']' | ')' | '}' | '>' => depth = depth.saturating_sub(1),
                'İ' | 'ı' if depth == 0 => words.push('i'),
                c if depth == 0 => words.extend(c.to_lowercase()),
                _ => {}
            }
        }
        let line = words.trim_start_matches(|c: char| c.is_whitespace() || "-–—".contains(c));
        if line.starts_with('#') || line.contains(['♪', '♫', '♬']) || line.chars().filter(|c| c.is_alphabetic()).take(2).count() < 2 {
            continue;
        }
        let compact: String = line.split_whitespace().collect();
        if ["turkcealtyazi", "türkçealtyazi", "opensubtitles", "subscene", "yify", "addic7ed", "www.", "http://", "https://"]
            .iter().any(|s| compact.contains(*s))
            || ["altyazi:", "çeviri:", "ceviri:", "senkron:", "senkronizasyon:", "altyaziçeviri:", "çeviren:",
                "subtitles:", "translation:", "sync:", "syncedby", "translatedby", "subtitlesby", "subtitleby", "syncby"]
                .iter().any(|s| compact.starts_with(*s))
        {
            continue;
        }
        key.push_str(&compact);
    }
    (!key.is_empty()).then_some(key)
}

#[cfg(test)]
pub fn is_dialogue_text(text: &str) -> bool {
    dialogue_key(text).is_some()
}

/// One timing vote per overlapping copy, even across ASS layers.
pub fn dialogue_spans(doc: &SubDoc) -> Vec<(f64, f64)> {
    let mut rows: Vec<_> = doc.cues.iter().filter_map(|c| {
        if !(80..=15_000).contains(&c.end_ms.saturating_sub(c.start_ms)) { return None; }
        Some((c.start_ms, c.end_ms, dialogue_key(&c.text)?))
    }).collect();
    rows.sort_unstable_by_key(|r| r.0);
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(rows.len());
    let mut last = std::collections::HashMap::<String, usize>::new();
    for (a, b, key) in rows {
        if let Some(&i) = last.get(&key) {
            if a < spans[i].1 {
                spans[i].1 = spans[i].1.max(b);
                continue;
            }
        }
        last.insert(key, spans.len());
        spans.push((a, b));
    }
    spans.into_iter().filter(|&(a, b)| b - a <= 15_000)
        .map(|(a, b)| (a as f64 / 1000., b as f64 / 1000.)).collect()
}

/// Aligns `cues` to another subtitle of the same file (an embedded text
/// track: its timing is the video's). Sub-to-sub over 8 spread windows, the
/// same solver and safety rules as the audio path; no audio is read.
/// Unreliable references (few cues, short coverage) give `Unchanged`.
pub fn sync_to_reference(cues: &[(f64, f64)], reference: &[(f64, f64)], duration_s: f64, avoid_ranges: &[(f64, f64)]) -> SyncPlan {
    if cues.len() < 12 || duration_s < 60.0 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Yeterli diyalog veya süre yok");
    }
    let span = reference.last().map_or(0.0, |l| l.1) - reference.first().map_or(0.0, |f| f.0);
    if reference.len() < 40 || span < duration_s * 0.5 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Gömülü referans yetersiz");
    }
    if let Some(plan) = fast_offset(cues, reference, duration_s, avoid_ranges) {
        return plan;
    }
    let frames = (WIN_S / FRAME).round() as usize;
    let windows: Vec<(f64, Vec<f32>)> = reference_starts(duration_s, avoid_ranges)
        .into_iter()
        .map(|t0| (t0, rasterize_sub_mask(reference, 1.0, t0, frames)))
        .filter(|(_, m)| m.iter().filter(|&&v| v > 0.5).count() >= 150)
        .collect();
    if windows.len() < 2 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Gömülü referans yetersiz");
    }
    let mut plan = solve_from_envelopes(cues, &windows, MAX_LAG_S, duration_s);
    if !plan.verified() {
        // The whole film is known, so a doubt costs only arithmetic.
        let step = (duration_s / DENSE_WINDOWS as f64).max(WIN_S);
        let all: Vec<f64> = (0..DENSE_WINDOWS).map(|i| i as f64 * step).filter(|t| t + WIN_S <= duration_s).collect();
        let dense: Vec<(f64, Vec<f32>)> = all
            .into_iter()
            .filter(|t| !avoid_ranges.iter().any(|&(a, b)| *t < b && t + WIN_S > a))
            .map(|t0| (t0, rasterize_sub_mask(reference, 1.0, t0, frames)))
            .filter(|(_, m)| m.iter().filter(|&&v| v > 0.5).count() >= 150)
            .collect();
        if dense.len() > windows.len() {
            plan = solve_from_envelopes(cues, &dense, MAX_LAG_S, duration_s);
        }
    }
    match plan {
        SyncPlan::Piecewise { segments } => SyncPlan::Piecewise { segments: refine_cuts(cues, reference, &segments) },
        SyncPlan::RateCuts { rate, segments } => SyncPlan::RateCuts {
            rate, segments: refine_cuts(&scale_cues(cues, rate), reference, &segments),
        },
        plan => plan,
    }
}

/// Windows of the second look at a whole reference.
const DENSE_WINDOWS: usize = 32;

fn scale_cues(cues: &[(f64, f64)], rate: f64) -> Vec<(f64, f64)> {
    cues.iter().map(|&(a, b)| (a * rate, b * rate)).collect()
}

// Vote on onset differences with matching durations. Only take the shortcut
// for a unique shift supported across the complete dialogue, including ends.
fn fast_offset(cues: &[(f64, f64)], reference: &[(f64, f64)], duration: f64, avoid: &[(f64, f64)]) -> Option<SyncPlan> {
    if cues.len() < 40 || cues.len().max(reference.len()) > 20_000
        || [cues, reference].iter().any(|s| !s.windows(2).all(|w| w[0].0 < w[1].0)) {
        return None;
    }
    let mut bins = vec![0usize; (MAX_LAG_S * 40.0) as usize + 1];
    for &(a, b) in cues.iter().step_by(cues.len().div_ceil(96)) {
        let start = reference.partition_point(|r| r.0 < a - MAX_LAG_S);
        for &(x, y) in reference[start..].iter().take_while(|r| r.0 <= a + MAX_LAG_S).take(256) {
            if ((y - x) - (b - a)).abs() <= 0.15 {
                let i = ((x - a + MAX_LAG_S) * 20.0).round() as usize;
                *bins.get_mut(i)? += 1;
            }
        }
    }
    let (best, &votes) = bins.iter().enumerate().max_by_key(|(_, n)| **n)?;
    if votes < 20 || bins.iter().enumerate().any(|(i, &n)| i.abs_diff(best) > 3 && n * 2 >= votes) {
        return None;
    }
    let shift = best as f64 / 20.0 - MAX_LAG_S;
    let mut hits = Vec::new();
    let mut last = None;
    let mut eligible = 0;
    let mut missed = 0;
    for &(a, b) in cues {
        let at = a + shift;
        if avoid.iter().any(|&(x, y)| at < y && b + shift > x) { continue; }
        eligible += 1;
        let i = reference.partition_point(|r| r.0 < at - 0.08);
        if let Some(&(x, y)) = reference.get(i).filter(|r| (r.0 - at).abs() <= 0.08
            && (r.1 - b - shift).abs() <= 0.15 && last != Some(i)) {
            hits.push((x, (x - a + y - b) * 0.5));
            last = Some(i);
            missed = 0;
        } else {
            missed += 1;
            if missed >= 3 { return None; }
        }
    }
    if hits.len() < 36 || hits.len() * 10 < eligible.max(reference.len()) * 9
        || hits.last()?.0 - hits.first()?.0 < duration * 0.5 { return None; }
    hits.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    let offset_s = hits[hits.len() / 2].1;
    let max_error_s = hits.iter().map(|h| (h.1 - offset_s).abs()).fold(0.0, f64::max);
    Some(SyncPlan::Offset { offset_s, matched: hits.len(), max_error_s })
}

/// The 8 spread windows a subtitle reference is compared in.
pub fn reference_starts(duration_s: f64, avoid_ranges: &[(f64, f64)]) -> Vec<f64> {
    window_starts(duration_s, avoid_ranges, &[0.08, 0.2, 0.32, 0.44, 0.56, 0.68, 0.8, 0.9].map(|f| f * duration_s))
}

/// Aligns `cues` to a reference known only inside the 45 s windows at
/// `starts` (bounded HLS WebVTT sampling): sub-to-sub, the same solver and
/// safety rules; cut boundaries stay at window resolution (no full reference
/// to refine them). A reference that matches `cues` cue for cue is the same
/// subtitle, no evidence about the video: `Unchanged`.
/// Reference windows (`starts`, `WIN_S` long) holding at least 150 voiced frames.
fn sampled_reference_windows(reference: &[(f64, f64)], starts: &[f64]) -> Vec<(f64, Vec<f32>)> {
    let frames = (WIN_S / FRAME).round() as usize;
    starts
        .iter()
        .map(|&t0| (t0, rasterize_sub_mask(reference, 1.0, t0, frames)))
        .filter(|(_, m)| m.iter().filter(|&&v| v > 0.5).count() >= 150)
        .collect()
}

/// Whether a sampled text reference is dense enough for `sync_to_sampled_reference`.
pub fn sampled_reference_usable(reference: &[(f64, f64)], starts: &[f64]) -> bool {
    sampled_reference_windows(reference, starts).len() >= 2
}

pub fn sync_to_sampled_reference(cues: &[(f64, f64)], reference: &[(f64, f64)], starts: &[f64], duration_s: f64) -> SyncPlan {
    if cues.len() < 12 || duration_s < 60.0 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Yeterli diyalog veya süre yok");
    }
    if same_subtitle(cues, reference) {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Referans aynı altyazı");
    }
    let windows = sampled_reference_windows(reference, starts);
    if windows.len() < 2 {
        return SyncPlan::unchanged(UnverifiedReason::NoReference, "Akış altyazı referansı yetersiz");
    }
    solve_from_envelopes(cues, &windows, MAX_LAG_S, duration_s)
}

/// Most reference cues start within 50 ms of a cue of `cues`.
pub fn same_subtitle(cues: &[(f64, f64)], reference: &[(f64, f64)]) -> bool {
    if reference.is_empty() {
        return false;
    }
    let hit = reference
        .iter()
        .filter(|r| {
            let i = cues.partition_point(|c| c.0 < r.0 - 0.05);
            cues.get(i).is_some_and(|c| (c.0 - r.0).abs() <= 0.05)
        })
        .count();
    hit * 10 >= reference.len() * 8
}

/// Windows only bracket a cut; the reference covers the whole file, so each
/// boundary moves to the cue split that best fits the reference: cues before
/// it with the earlier offset, after it with the later one.
fn refine_cuts(cues: &[(f64, f64)], reference: &[(f64, f64)], segs: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let end = reference.iter().map(|r| r.1).fold(0.0, f64::max) + 120.0;
    let frames = (end / FRAME).ceil() as usize;
    let mask = rasterize_sub_mask(reference, 1.0, 0.0, frames);
    let mut prefix = vec![0.0f64; frames + 1];
    for i in 0..frames {
        prefix[i + 1] = prefix[i] + f64::from(mask[i]);
    }
    let overlap = |s: f64, e: f64| {
        let a = ((s / FRAME).max(0.0) as usize).min(frames);
        let b = ((e / FRAME).max(0.0) as usize).min(frames);
        prefix[b] - prefix[a.min(b)]
    };
    let mut out = segs.to_vec();
    for k in 1..segs.len() {
        let (lo, hi) = (segs[k - 1].0, segs.get(k + 1).map_or(f64::INFINITY, |n| n.0));
        let (a, b) = (segs[k - 1].1, segs[k].1);
        let inside: Vec<&(f64, f64)> = cues.iter().filter(|c| c.0 >= lo && c.0 < hi).collect();
        if inside.is_empty() {
            continue;
        }
        // Split before cue `i`: sum of fits with `a` before, `b` from `i` on.
        let fa: Vec<f64> = inside.iter().map(|c| overlap(c.0 + a, c.1 + a)).collect();
        let fb: Vec<f64> = inside.iter().map(|c| overlap(c.0 + b, c.1 + b)).collect();
        let mut score: f64 = fb.iter().sum();
        let (mut best, mut best_i) = (score, 0usize);
        for i in 0..inside.len() {
            score += fa[i] - fb[i];
            if score > best {
                (best, best_i) = (score, i + 1);
            }
        }
        out[k].0 = match (best_i.checked_sub(1).map(|i| inside[i]), inside.get(best_i)) {
            (Some(p), Some(n)) => 0.5 * (p.1 + n.0),
            (None, Some(n)) => n.0,
            (Some(p), None) => p.1,
            (None, None) => out[k].0,
        };
    }
    out
}

/// Pure solver separated from FFmpeg I/O so it is 100% deterministically unit-testable.
#[allow(clippy::float_cmp)]
pub fn solve_from_envelopes(
    cues: &[(f64, f64)],
    windows: &[(f64, Vec<f32>)],
    max_lag_s: f64,
    duration_s: f64,
) -> SyncPlan {
    let windows: Vec<_> = windows.iter().map(|(at, env)| measure(cues, *at, env, max_lag_s)).collect();
    let plan = solve_measured(&windows, duration_s);
    if plan.verified() {
        // A fit to one side of a cut can be valid in isolation. Give a
        // strongly supported mixed clock a chance to explain both halves.
        if windows.len() >= 6 {
            if let Some(s) = steps::solve(&windows).filter(|s| s.rate != 1.0 && s.clear()) {
                return SyncPlan::RateCuts { rate: s.rate, segments: s.segments(&scale_cues(cues, s.rate)) };
            }
        }
        return plan;
    }
    Evidence { cues, duration_s, planned: windows.len(), windows, failed: 0 }.solve_now()
}

// One immutable result per window and rate, shared by planning, the
// two-window check and every subsequent fit for this subtitle.
struct Measured {
    at: f64,
    frames: usize,
    hits: [Option<LagMatch>; FPS_RATES.len()],
    /// Score of every lag at every rate, for the joint answer.
    curves: [Vec<f32>; FPS_RATES.len()],
}

/// The one map all windows support best together.
#[derive(Clone, Copy, Debug)]
struct Joint {
    rate: f64,
    shift_s: f64,
    /// Height of the summed peak in standard deviations of the summed curve.
    z: f32,
    /// Lead over the best lag elsewhere (any rate), same unit.
    gap: f32,
    /// Answers that stay when one window is left out.
    stable: usize,
    windows: usize,
}

/// Two maps this close are one answer (the peak is about this wide).
const SAME_ANSWER_S: f64 = 1.5;
/// Gates of the joint answer, measured on six films against 156 wrong
/// subtitles per setting (`vad_bench`).
/// Wrong subtitles reached 4.9; right ones mostly lie above 5.3.
const JOINT_Z: f32 = 5.3;
/// Lead that ends the reading early, and the one accepted once every window
/// was read: a rhythm repeated a few seconds off loses it with more audio.
const JOINT_GAP: f32 = 1.0;
const JOINT_GAP_LAST: f32 = 0.5;

impl Joint {
    fn clear(&self, windows: &[Measured], gap: f32) -> bool {
        // One clear window elsewhere is chance; two that agree are a cut.
        let elsewhere: Vec<f64> = windows
            .iter()
            .filter_map(|w| {
                let (r, d) = strong_map(w)?;
                let t = (w.at - self.shift_s) / self.rate;
                Some(r * t + d - w.at).filter(|e| e.abs() > SAME_ANSWER_S)
            })
            .collect();
        let contradicted = elsewhere.iter().enumerate().any(|(i, a)| elsewhere[i + 1..].iter().any(|b| (a - b).abs() <= SAME_ANSWER_S));
        self.windows >= 4 && self.z >= JOINT_Z && self.gap >= gap && self.stable == self.windows && !contradicted
    }
}

fn joint(windows: &[Measured], duration_s: f64) -> Option<Joint> {
    // A window without any change in it has no curve.
    let windows: Vec<&Measured> = windows.iter().filter(|w| w.curves.iter().all(|c| !c.is_empty())).collect();
    let n = windows.iter().map(|w| w.curves[0].len()).min().filter(|&n| n > 1000)?;
    let lag = (n - 1) as f64 / 2.0;
    let mut sums: Vec<Vec<f32>> = (0..FPS_RATES.len())
        .map(|r| {
            let mut sum = vec![0.0f32; n];
            for w in &windows {
                sum.iter_mut().zip(&w.curves[r]).for_each(|(s, c)| *s += c);
            }
            sum
        })
        .collect();
    let map = |r: usize, l: usize, t: f64| FPS_RATES[r] * t + (lag - l as f64) * FRAME;
    // Mean and deviation of a curve, and its best point outside `skip`.
    let top = |sums: &[Vec<f32>], skip: Option<(usize, usize)>| {
        let mut best = (0usize, 0usize, f32::NEG_INFINITY);
        for (r, sum) in sums.iter().enumerate() {
            let mean = sum.iter().sum::<f32>() / n as f32;
            let std = (sum.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / n as f32).sqrt().max(1e-6);
            // The same answer: close to it wherever a window was read. At one
            // rate that is a range of lags.
            let (mut lo, mut hi) = (n, 0usize);
            if let Some((r0, l0)) = skip {
                let (mut a, mut b) = (f64::NEG_INFINITY, f64::INFINITY);
                for w in &windows {
                    let t = (w.at - (lag - l0 as f64) * FRAME) / FPS_RATES[r0];
                    let centre = lag - (map(r0, l0, t) - FPS_RATES[r] * t) / FRAME;
                    a = a.max(centre - SAME_ANSWER_S / FRAME);
                    b = b.min(centre + SAME_ANSWER_S / FRAME);
                }
                if a <= b {
                    (lo, hi) = (a.max(0.0) as usize, b.max(0.0) as usize);
                }
            }
            for (l, v) in sum.iter().enumerate() {
                if l >= lo && l <= hi {
                    continue;
                }
                let z = (v - mean) / std;
                if z > best.2 {
                    best = (r, l, z);
                }
            }
        }
        best
    };
    let (r, l, z) = top(&sums, None);
    let gap = z - top(&sums, Some((r, l))).2;
    let mut stable = 0;
    if z >= JOINT_Z && gap >= JOINT_GAP_LAST {
        for w in &windows {
            for (sum, c) in sums.iter_mut().zip(&w.curves) {
                sum.iter_mut().zip(c).for_each(|(s, c)| *s -= c);
            }
            let (r2, l2, _) = top(&sums, None);
            for (sum, c) in sums.iter_mut().zip(&w.curves) {
                sum.iter_mut().zip(c).for_each(|(s, c)| *s += c);
            }
            stable += usize::from([0.1, 0.9].iter().all(|f| (map(r, l, f * duration_s) - map(r2, l2, f * duration_s)).abs() < SAME_ANSWER_S));
        }
    }
    Some(Joint { rate: FPS_RATES[r], shift_s: (lag - l as f64) * FRAME, z, gap, stable, windows: windows.len() })
}

/// Where `plan` puts subtitle time `t` (the same mapping `apply` uses).
fn mapped(plan: &SyncPlan, t: f64) -> f64 {
    match plan {
        SyncPlan::Offset { offset_s, .. } if offset_s.abs() >= 0.08 => t + offset_s,
        SyncPlan::Affine { rate, offset_s, .. } if (rate - 1.0).abs() >= 0.0003 || offset_s.abs() >= 0.08 => rate * t + offset_s,
        SyncPlan::RateCuts { rate, segments } if !segments.is_empty() => {
            let t = t * rate;
            t + segments.iter().rev().find(|(s, _)| t >= *s).map_or(segments[0].1, |(_, o)| *o)
        }
        SyncPlan::Piecewise { segments } if !segments.is_empty() => {
            t + segments.iter().rev().find(|(s, _)| t >= *s).map_or(segments[0].1, |(_, o)| *o)
        }
        _ => t,
    }
}

fn measure(cues: &[(f64, f64)], at: f64, env: &[f32], max_lag_s: f64) -> Measured {
    let lag = (max_lag_s / FRAME).round() as usize;
    let frames = env.len() + 2 * lag + 8;
    let audio = audio_spectrum(env, frames, lag);
    let mut curves: [Vec<f32>; FPS_RATES.len()] = Default::default();
    let mut index = 0;
    let hits = FPS_RATES.map(|rate| {
        let slot = &mut curves[index];
        index += 1;
        let audio = audio.as_ref()?;
        // Leave the pre-zero part silent. Clipping the start displaced
        // the search interval and admitted offsets outside ±max_lag_s.
        let mask = rasterize_sub_mask(cues, rate, at - lag as f64 * FRAME, frames);
        let (hit, curve) = correlate_curve(audio, &mask, lag)?;
        *slot = curve;
        Some(hit)
    });
    tracing::info!(t0 = at, peak = hits[0].map(|m| m.peak), margin = hits[0].map(|m| m.margin),
        shift_s = hits[0].map(|m| m.shift_s), "sub_sync: window correlation");
    Measured { at, frames: env.len(), hits, curves }
}

fn solve_measured(windows: &[Measured], duration_s: f64) -> SyncPlan {
    for (i, w) in windows.iter().enumerate() {
        if windows[..i].iter().any(|v| w.at < v.at + v.frames as f64 * FRAME && v.at < w.at + w.frames as f64 * FRAME) {
            return SyncPlan::unchanged(UnverifiedReason::LowConfidence, "Bağımsız olmayan ses pencereleri");
        }
    }

    let mut best_affine: Option<(f64, SyncPlan)> = None;
    let mut base_observations: Vec<(f64, f64)> = Vec::new();
    // A rate is told apart from 1.0 only when, over the windows' span, it
    // moves the timing by more than twice the fit tolerance: windows close
    // together cannot prove a drift.
    let mids: Vec<f64> = windows.iter().map(|w| w.at + w.frames as f64 * FRAME * 0.5).collect();
    let span = mids.iter().copied().fold(f64::NEG_INFINITY, f64::max) - mids.iter().copied().fold(f64::INFINITY, f64::min);

    for (index, &rate) in FPS_RATES.iter().enumerate() {
        if (rate - 1.0).abs() > 1e-6 && (rate - 1.0).abs() * span < 2.0 * AFFINE_TOLERANCE_S {
            continue;
        }
        let mut anchors = Vec::new();
        let mut anchor_strong = Vec::new();
        let mut score_sum = 0.0_f64;
        // (window start, shift, peak, margin) of every window's best lag.
        let mut found_all: Vec<(f64, usize, f64, f32, f32)> = Vec::new();
        for w in windows {
            if let Some(m) = w.hits[index] {
                found_all.push((w.at, w.frames, m.shift_s, m.peak, m.margin));
            }
        }
        // Dense dialogue repeats its rhythm, so the right lag of a real window
        // can win by only a hair over a near one (low margin). Such a peak
        // counts when a clear window, read elsewhere, puts the subtitle at the
        // same shift: chance agreement within the tolerance across the whole
        // lag range is rare, and the clear window alone never suffices.
        let clear: Vec<f64> = found_all.iter().filter(|w| w.3 >= STRONG_PEAK && w.4 >= STRONG_MARGIN).map(|w| w.2).collect();
        for &(t0, len, eff_shift, peak, margin) in &found_all {
            let corroborated = clear.iter().any(|c| (c - eff_shift).abs() <= AFFINE_TOLERANCE_S);
            if peak >= MIN_PEAK && (margin >= MIN_MARGIN || corroborated) {
                let mid_audio = t0 + len as f64 * FRAME * 0.5;
                let mid_sub = ((mid_audio - eff_shift) / rate).max(0.0);
                anchors.push(Anchor { source: mid_sub, target: mid_audio });
                anchor_strong.push(peak >= STRONG_PEAK && margin >= STRONG_MARGIN);
                score_sum += f64::from(peak);
                if (rate - 1.0).abs() < 1e-6 {
                    base_observations.push((mid_sub, eff_shift));
                }
            }
        }

        if anchors.len() >= 3 {
            // Three spread windows leave gaps up to ~3/4 of the run (the
            // middle one must sit at 25-75 %), stretched by a PAL rate.
            let max_gap = (duration_s * 0.8).max(600.0);
            if let Ok(tl) = Timeline::fit(&anchors, AFFINE_TOLERANCE_S, max_gap) {
                let ev = tl.evidence();
                let plan = if (tl.rate() - 1.0).abs() < 0.0005 {
                    SyncPlan::Offset {
                        offset_s: tl.offset(),
                        matched: ev.matched,
                        max_error_s: ev.max_error,
                    }
                } else {
                    // A cut can mimic a slope over a short section. Require
                    // support for a known cadence across the matched span.
                    // Two anchors are allowed only when both matched anchors are strong.
                    let inliers: Vec<(Anchor, bool)> = anchors
                        .iter()
                        .zip(&anchor_strong)
                        .filter(|(a, _)| (tl.rate() * a.source + tl.offset() - a.target).abs() <= AFFINE_TOLERANCE_S)
                        .map(|(&a, &s)| (a, s))
                        .collect();
                    let lo = inliers.iter().map(|(a, _)| a.source).fold(f64::INFINITY, f64::min);
                    let hi = inliers.iter().map(|(a, _)| a.source).fold(f64::NEG_INFINITY, f64::max);
                    let two_strong = ev.matched == 2 && inliers.len() == 2 && inliers.iter().all(|(_, s)| *s);
                    let known_fps = FPS_RATES[1..].iter().any(|r| {
                        (r - 1.).abs() * (hi - lo) >= 2. * AFFINE_TOLERANCE_S
                            && (tl.rate() - r).abs() * (hi - lo) <= 2. * AFFINE_TOLERANCE_S
                    });
                    let fps_ok = if ev.matched >= 3 { known_fps } else { two_strong && two_anchor_fps(tl.rate(), hi - lo) };
                    if !fps_ok {
                        continue;
                    }
                    SyncPlan::Affine {
                        rate: tl.rate(),
                        offset_s: tl.offset(),
                        matched: ev.matched,
                        max_error_s: ev.max_error,
                    }
                };
                // Prefer rate == 1.0 slightly when scores tie to avoid false tempo shifts.
                let quality = score_sum + if (rate - 1.0).abs() < 1e-6 { 0.05 } else { 0.0 };
                if best_affine.as_ref().is_none_or(|(best_q, _)| quality > *best_q) {
                    best_affine = Some((quality, plan));
                }
            }
        } else if anchors.len() == 2
            && (rate - 1.0).abs() < 1e-6
            // Every extra window read is another pair that may agree by
            // chance (a wrong subtitle, 4 windows: 6 pairs over ±150 s). Past
            // two windows, two agreeing ones count only when both are clear.
            && (windows.len() <= 2 || anchor_strong.iter().all(|&s| s))
        {
            let o0 = anchors[0].target - anchors[0].source;
            let o1 = anchors[1].target - anchors[1].source;
            if (o0 - o1).abs() <= AFFINE_TOLERANCE_S {
                let plan = SyncPlan::Offset {
                    offset_s: 0.5 * (o0 + o1),
                    matched: 2,
                    max_error_s: (o0 - o1).abs() * 0.5,
                };
                let quality = score_sum + 0.05;
                if best_affine.as_ref().is_none_or(|(best_q, _)| quality > *best_q) {
                    best_affine = Some((quality, plan));
                }
            }
        } else if anchors.len() == 2 && anchor_strong.iter().all(|&s| s) {
            // Exactly two strong anchors: fit a line only if it matches a known
            // FPS_RATES ratio over a long enough span that the drift exceeds 2*AFFINE_TOLERANCE_S.
            let (a, b) = if anchors[0].source <= anchors[1].source {
                (anchors[0], anchors[1])
            } else {
                (anchors[1], anchors[0])
            };
            let span_s = b.source - a.source;
            if span_s > 1.0 {
                let fit_rate = (b.target - a.target) / span_s;
                let fit_offset = a.target - fit_rate * a.source;
                if two_anchor_fps(fit_rate, span_s) {
                    let plan = SyncPlan::Affine {
                        rate: fit_rate,
                        offset_s: fit_offset,
                        matched: 2,
                        max_error_s: 0.0,
                    };
                    if best_affine.as_ref().is_none_or(|(best_q, _)| score_sum > *best_q) {
                        best_affine = Some((score_sum, plan));
                    }
                }
            }
        }
    }

    if let Some((_, plan)) = best_affine {
        return plan;
    }

    // Fallback: ALASS-style piecewise alignment when different cuts/commercials break a single affine line.
    if base_observations.len() >= 3 {
        base_observations.sort_by(|a, b| a.0.total_cmp(&b.0));
        let segs = alass_piecewise_segments(&base_observations, 1.2);
        // A cut counts only when every side is seen by two windows that agree:
        // one window alone may be a false peak, and drift fits no steps.
        let supported = segs.iter().enumerate().all(|(i, &(start, off))| {
            let end = segs.get(i + 1).map_or(f64::INFINITY, |n| n.0);
            base_observations.iter().filter(|&&(t, o)| t >= start && t < end && (o - off).abs() <= AFFINE_TOLERANCE_S).count() >= 2
        });
        let consistent = base_observations.iter().all(|&(t, off)| {
            segs.iter().rev().find(|s| s.0 <= t).is_some_and(|s| (s.1 - off).abs() <= AFFINE_TOLERANCE_S)
        });
        if segs.len() >= 2 && supported && consistent {
            return SyncPlan::Piecewise { segments: segs };
        }
    }

    SyncPlan::unchanged(UnverifiedReason::LowConfidence, "Belirgin senkron farkı doğrulanamadı (güvenli koruma)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_lock_finds_ninety_ms_and_rejects_repeated_rhythm() {
        let cues = [(1., 2.25), (3.6, 5.5), (6.2, 7.), (9., 10.9),
            (13.2, 14.1), (15., 17.7), (20., 21.8), (24.6, 26.)];
        let mut prob = vec![0.; 3000];
        for &(start, stop) in &cues {
            // First high bin at +80 ms. Crossing halfway between bins
            // plus the 16 ms Silero centre gives a +91 ms onset.
            let i = (start * 100.) as usize + 8;
            let j = (stop * 100.) as usize + 8;
            prob[i..j].fill(1.);
        }
        let onsets = steps::speech_onsets(&prob);
        let (mean, n) = steps::onset_cluster(&cues, &onsets, 0., 0.1).unwrap();
        assert_eq!(n, 8);
        assert!((mean - 0.091).abs() < 0.002);
        let (shift, locked) = cache_match(&cues, 0., 10., &prob).unwrap();
        assert!(locked && (shift - 0.09).abs() < 1e-6);
        let mut repeated = cues.to_vec();
        repeated.extend(cues.iter().map(|&(a, b)| (a + 230., b + 230.)));
        assert!(cache_match(&repeated, 0., 10., &prob).is_none());
        assert!(cache_match(&cues, 0., 10., &[0.; 3000]).is_none());

        // Raise the quiet floor so the overlap is still strong but there
        // are no clean starts. Six lines may preview, five cannot.
        let mut noisy: Vec<_> = prob.iter().map(|&p| p.max(0.31)).collect();
        noisy[1800..].fill(0.31);
        assert!(cache_match(&cues[..6], 0., 10., &noisy[..2400]).is_some_and(|(_, locked)| !locked));
        assert!(cache_match(&cues[..5], 0., 10., &noisy[..2400]).is_none());
    }

    #[test]
    fn cache_onset_votes_require_clean_starts_and_ignore_outliers() {
        let cues = [(1., 2.), (2.1, 3.), (4., 5.), (6., 7.), (9., 10.)];
        let audio = [1.04, 2.18, 4.09, 6.14, 9.34];
        let (mean, n) = steps::onset_cluster(&cues, &audio, 0., 0.1).unwrap();
        assert_eq!(n, 3);
        assert!((mean - 0.09).abs() < 1e-6);
        let mut prob = vec![0.; 19];
        prob.extend([0.6, 0.7]);
        assert!(steps::speech_onsets(&prob).is_empty());
    }

    #[test]
    fn live_window_cannot_cross_a_hole_or_intro() {
        let cues = [(71., 73.), (74., 76.), (78., 81.), (87., 92.)];
        assert!(live_window(&cues, &[(0., 15.), (16., 36.)], &[], 10.).is_none());
        let (start, len, left, right) = live_window(&cues, &[(0., 160.)], &[(10., 65.)], 72.).unwrap();
        assert!(left >= 65. && start >= left && start + len <= right);
        assert_eq!((len, right - left), (30., 90.));
    }

    #[test]
    fn dialogue_filters_credits_and_merges_tagged_copies() {
        for line in [r"{\an8}<i>[müzik]</i>", "(iç çeker)", "♪ şarkı", "ALTYAZI : kişi",
            "ÇEVİRİ: kişi", "Senkron: ekip", "turkcealtyazi.org", "OpenSubtitles",
            "Synced by Jane", "Subtitles by Jane", "YIFY", "Subscene"] {
            assert!(!is_dialogue_text(line), "{line}");
        }
        assert!(is_dialogue_text("<i>[kapı]</i> Neredesin?"));
        let doc = SubDoc::parse_bytes(b"1\n00:00:00,000 --> 00:00:00,079\nNo\n\n2\n00:00:01,000 --> 00:00:01,080\nYes\n\n3\n00:00:02,000 --> 00:00:03,000\n<i>Hello</i>\n\n4\n00:00:02,900 --> 00:00:04,000\nHello\n\n5\n00:00:05,000 --> 00:00:20,000\nLong\n\n6\n00:00:21,000 --> 00:00:36,001\nSkip\n", Some("srt"), "", true).unwrap();
        assert_eq!(dialogue_spans(&doc), vec![(1., 1.08), (2., 4.), (5., 20.)]);
    }

    #[test]
    fn a_starved_run_follows_the_played_part() {
        let cues: Vec<(f64, f64)> = (0..600).map(|i| (i as f64 * 5.0 + (i % 7) as f64 * 0.3, i as f64 * 5.0 + 2.5 + (i % 7) as f64 * 0.3)).collect();
        let mut p = Probe::new_with(&cues, 3000.0, &[], Reach::Full, WIN_S, &[]).unwrap();
        assert_eq!(p.next_cached(&[(1000.0, 1030.0)]), None, "not enough played yet");
        let a = p.next_cached(&[(1000.0, 1060.0)]).unwrap();
        assert!(a >= 1000.0 && a + WIN_S <= 1060.0);
        assert_eq!(p.next_cached(&[(1000.0, 1060.0)]), None, "the same audio is no new evidence");
        let b = p.next_cached(&[(1000.0, 1120.0)]).unwrap();
        assert!(b >= a + WIN_S);
        p.forget_last();
        assert_eq!(p.next_cached(&[(1000.0, 1120.0)]), Some(b), "an unread window may be tried again");
    }

    #[test]
    fn a_whole_reference_settles_what_eight_windows_leave_open() {
        // Dialogue only in stretches the eight fixed windows mostly miss.
        let d = 3000.0;
        let mut seed = 7u64;
        let mut r = || { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) as f64 / (1u64 << 31) as f64 };
        let mut reference = Vec::new();
        let mut t = 100.0;
        while t < d - 20.0 {
            let len = 1.0 + 3.0 * r();
            if ((t / 60.0) as u64) % 2 == 1 { reference.push((t, t + len)); }
            t += len + 0.3 + 4.0 * r();
        }
        let moved: Vec<(f64, f64)> = reference.iter().map(|c| (c.0 + 89.0, c.1 + 89.0)).collect();
        match sync_to_reference(&moved, &reference, d, &[]) {
            SyncPlan::Offset { offset_s, .. } => assert!((offset_s + 89.0).abs() < 0.05, "{offset_s}"),
            p => panic!("{p:?}"),
        }
        let other: Vec<(f64, f64)> = reference.iter().rev().map(|c| (d - c.1, d - c.0)).collect();
        assert!(!sync_to_reference(&other, &reference, d, &[]).verified());
    }

    /// Offline check on a dump of a live run (`toolserify.ps1 -SubShiftMs`):
    /// `KS_SUBDUMP=<run>\subdump cargo test sub_sync_dump -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a live run's dump"]
    fn sub_sync_dump() {
        let dir = std::path::PathBuf::from(std::env::var("KS_SUBDUMP").expect("KS_SUBDUMP"));
        let meta = std::fs::read_to_string(dir.join("meta.txt")).unwrap();
        let dur: f64 = meta.lines().find_map(|l| l.strip_prefix("duration=")).unwrap().parse().unwrap();
        let doc = crate::services::subtitle_extract::extract_doc_from_file(&dir.join("sub.srt").to_string_lossy(), "", true).unwrap();
        let cues: Vec<(f64, f64)> = doc.cues.iter().map(|c| (c.start_ms as f64 / 1000.0, c.end_ms as f64 / 1000.0)).collect();
        let read = |p: std::path::PathBuf| std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<f32>>();
        let mut wins = Vec::new();
        for e in std::fs::read_dir(&dir).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            let Some(stem) = name.strip_suffix(".mid.f32") else { continue };
            let (t0, lead) = stem[1..].split_once('_').unwrap();
            let (t0, lead): (f64, f64) = (t0.parse().unwrap(), lead.parse().unwrap());
            let pcm = Pcm { mid: read(dir.join(&name)), side: read(dir.join(format!("{stem}.side.f32"))), lead };
            wins.push((t0 + lead, pcm));
        }
        wins.sort_by(|a, b| a.0.total_cmp(&b.0));
        let lag = (45.0 / FRAME).round() as usize;
        let variants: [(&str, fn(&Pcm) -> Vec<f32>); 2] = [("binary", speech_envelope), ("scores", speech_scores)];
        for (name, f) in variants {
            let mut envs = Vec::new();
            for (t0, pcm) in &wins {
                let env = f(pcm);
                let mask = rasterize_sub_mask(&cues, 1.0, (t0 - 45.0).max(0.0), env.len() + 2 * lag + 8);
                let m = correlate_vad_and_sub(&env, &mask, lag);
                println!("{name} t0={t0:.1} {:?}", m.map(|m| (m.shift_s, m.peak, m.margin)));
                envs.push((*t0, threshold_envelope(&f(pcm))));
                if name == "scores" { envs.last_mut().unwrap().1 = env; }
            }
            println!("{name} plan={:?}", solve_from_envelopes(&cues, &envs, 45.0, dur));
        }
    }

    /// Score curve around the peak on a dump (truth subtitle in KS_TRUTH).
    #[test]
    #[ignore = "probe"]
    fn plateau_probe() {
        let dir = std::path::PathBuf::from(std::env::var("KS_SUBDUMP").expect("KS_SUBDUMP"));
        let doc = crate::services::subtitle_extract::extract_doc_from_file(&std::env::var("KS_TRUTH").unwrap(), "", true).unwrap();
        let cues = dialogue_spans(&doc);
        let read = |p: std::path::PathBuf| std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<f32>>();
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.ends_with(".mid.f32")).collect();
        names.sort();
        for name in names {
            let stem = name.strip_suffix(".mid.f32").unwrap();
            let t0: f64 = stem[1..].split_once('_').unwrap().0.parse().unwrap();
            let pcm = Pcm { mid: read(dir.join(&name)), side: read(dir.join(format!("{stem}.side.f32"))), lead: 0.0 };
            let env = speech_envelope(&pcm);
            let a0 = audio_spectrum(&env, env.len(), 0).unwrap();
            let score = |sh: f64| correlate_mask(&a0, &rasterize_sub_mask(&cues, 1.0, t0 - sh, env.len()), 0).map_or(0.0, |m| m.peak);
            let pts: Vec<(f64, f32)> = (-150..=60).map(|d| (d as f64 / 100.0, score(d as f64 / 100.0))).collect();
            let best = pts.iter().cloned().fold((0.0, f32::MIN), |b, p| if p.1 >= b.1 { p } else { b });
            let near: Vec<f64> = pts.iter().filter(|p| p.1 >= best.1 - 0.01).map(|p| p.0).collect();
            let lag = 300usize;
            let mask = rasterize_sub_mask(&cues, 1.0, t0 - 3.0, env.len() + 2 * lag + 8);
            let r = correlate_mask(&audio_spectrum(&env, mask.len(), lag).unwrap(), &mask, lag).unwrap();
            println!("t0={t0:7.1} best={:+.2} peak={:.3} within0.01=[{:+.2},{:+.2}] at0={:.3} refined={:+.2}", best.0, best.1, near[0], near[near.len()-1], score(0.0), r.shift_s);
        }
    }

    /// Wide-lag probe of one dump: does any consistent offset exist?
    #[test]
    #[ignore = "probe"]
    fn d2_1_probe() {
        let dir = std::path::PathBuf::from(std::env::var("KS_SUBDUMP").expect("KS_SUBDUMP"));
        let doc = crate::services::subtitle_extract::extract_doc_from_file(&dir.join("sub.srt").to_string_lossy(), "", true).unwrap();
        let all: Vec<(f64, f64)> = doc.cues.iter().map(|c| (c.start_ms as f64 / 1000.0, c.end_ms as f64 / 1000.0)).collect();
        let spans = dialogue_spans(&doc);
        println!("cues={} spans={} first={:?} last={:?}", all.len(), spans.len(), all.first(), all.last());
        let read = |p: std::path::PathBuf| std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<f32>>();
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.ends_with(".mid.f32")).collect();
        names.sort();
        for name in names {
            let stem = name.strip_suffix(".mid.f32").unwrap();
            let t0: f64 = stem[1..].split_once('_').unwrap().0.parse().unwrap();
            let pcm = Pcm { mid: read(dir.join(&name)), side: read(dir.join(format!("{stem}.side.f32"))), lead: 0.0 };
            let env = speech_envelope(&pcm);
            for (lbl, cues) in [("all", &all), ("spans", &spans)] {
                for lag_s in [45.0, 150.0] {
                    let lag = (lag_s / FRAME).round() as usize;
                    let ms = (t0 - lag_s).max(0.0);
                    let mask = rasterize_sub_mask(cues, 1.0, ms, env.len() + 2 * lag + 8);
                    let m = correlate_vad_and_sub(&env, &mask, lag).map(|m| (m.shift_s - (ms - (t0 - lag_s)), m.peak, m.margin));
                    let cov: f64 = mask.iter().map(|&v| v as f64).sum::<f64>() / mask.len() as f64;
                    println!("t0={t0:7.1} {lbl:5} lag={lag_s:3} voiced={:.2} subcov={cov:.2} {m:?}", env.iter().filter(|&&v| v > 0.5).count() as f64 / env.len() as f64);
                }
            }
        }
    }

    fn synthetic_dialogue(seed: u64, count: usize, span_s: f64) -> Vec<(f64, f64)> {
        let mut s = seed;
        let mut out = Vec::with_capacity(count);
        let mut t = 15.0;
        while out.len() < count && t < span_s - 10.0 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let dur = 1.2 + ((s >> 32) % 28) as f64 * 0.1;
            let gap = 0.6 + ((s >> 48) % 35) as f64 * 0.15;
            out.push((t, t + dur));
            t += dur + gap;
        }
        out
    }

    #[test]
    fn preview_requires_a_strong_nearby_match() {
        let mut window = Measured { at: 50., frames: 2400, hits: Default::default(), curves: Default::default() };
        window.hits[0] = Some(LagMatch { shift_s: 2.5, peak: 0.6, margin: 0.15 });
        assert_eq!(provisional_offset(&window, 45.), Some(2.5));
        assert_eq!(provisional_offset(&window, 600.), None);
        window.hits[0].as_mut().unwrap().shift_s = 0.02;
        assert_eq!(provisional_offset(&window, 45.), None);
        window.hits[0].as_mut().unwrap().shift_s = 0.09;
        assert_eq!(provisional_offset(&window, 45.), Some(0.09));
        window.hits[0].as_mut().unwrap().margin = 0.03;
        assert_eq!(provisional_offset(&window, 45.), None);
    }

    #[test]
    fn fast_offset_accepts_clean_shift_but_rejects_a_cut() {
        let cues = synthetic_dialogue(77, 500, 1800.0);
        let mut reference: Vec<_> = cues.iter().map(|&(a, b)| (a + 4.32, b + 4.32)).collect();
        assert!(matches!(fast_offset(&cues, &reference, 1800.0, &[]),
            Some(SyncPlan::Offset { offset_s, .. }) if (offset_s - 4.32).abs() < 0.001));
        for r in &mut reference[100..] { r.0 += 17.; r.1 += 17.; }
        assert!(fast_offset(&cues, &reference, 1800.0, &[]).is_none());
    }

    #[test]
    #[allow(clippy::suboptimal_flops)]
    fn normalizes_fps_before_a_commercial_cut() {
        let cues = synthetic_dialogue(91, 900, 3600.0);
        let rate = 25.0 / 23.976;
        let reference: Vec<_> = cues.iter().map(|&(a, b)| {
            let shift = if a < 1700.0 { 3.0 } else { 15.0 };
            (a * rate + shift, b * rate + shift)
        }).collect();
        let windows: Vec<_> = (0..20).map(|i| {
            let t = 90.0 + f64::from(i) * 170.0;
            (t, rasterize_sub_mask(&reference, 1.0, t, (WIN_S / FRAME) as usize))
        }).collect();
        let plan = solve_from_envelopes(&cues, &windows, 30.0, 3700.0);
        assert!(matches!(plan, SyncPlan::RateCuts { .. }), "{plan:?}");
        for (t, shift) in [(300., 3.), (1400., 3.), (2000., 15.), (3100., 15.)] {
            assert!((mapped(&plan, t) - (t * rate + shift)).abs() < 0.1, "{plan:?}");
        }
    }

    #[test]
    fn recovers_constant_offset_accurately() {
        let true_cues = synthetic_dialogue(42, 320, 2400.0);
        // Subtitle is shifted -4.30s earlier than audio (needs +4.30s shift).
        let shifted_subs: Vec<(f64, f64)> = true_cues.iter().map(|&(a, b)| ((a - 4.30).max(0.0), (b - 4.30).max(0.1))).collect();
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 900.0, 1500.0, 2000.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&true_cues, 1.0, t0, 4500)))
            .collect();
        let plan = solve_from_envelopes(&shifted_subs, &windows, 25.0, 2400.0);
        match plan {
            SyncPlan::Offset { offset_s, matched, .. } => {
                assert!(matched >= 3);
                assert!((offset_s - 4.30).abs() < 0.08, "got offset {offset_s}");
            }
            other => panic!("expected Offset, got {other:?}"),
        }
    }

    #[test]
    fn recovers_pal_25fps_to_23976fps_drift_losslessly() {
        let true_cues = synthetic_dialogue(99, 360, 2400.0);
        // Subtitle was timed at 25 fps while video plays at 23.976 fps (sub timestamps are faster by 23.976/25).
        let pal_ratio = 23.976 / 25.0;
        let pal_subs: Vec<(f64, f64)> = true_cues.iter().map(|&(a, b)| (a * pal_ratio, b * pal_ratio)).collect();
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 900.0, 1500.0, 2000.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&true_cues, 1.0, t0, 4500)))
            .collect();
        let plan = solve_from_envelopes(&pal_subs, &windows, 20.0, 2400.0);
        match plan {
            SyncPlan::Affine { rate, offset_s, matched, .. } => {
                assert!(matched >= 3);
                assert!((rate - (25.0 / 23.976)).abs() < 0.002, "got rate {rate}");
                assert!(offset_s.abs() < 0.4, "got offset {offset_s}");
            }
            other => panic!("expected Affine PAL->NTSC, got {other:?}"),
        }
    }

    #[test]
    fn recovers_plus_and_minus_four_seconds() {
        let true_cues = synthetic_dialogue(7, 320, 2400.0);
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 900.0, 1500.0, 2000.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&true_cues, 1.0, t0, 4500)))
            .collect();
        for want in [4.0, -4.0] {
            let subs: Vec<(f64, f64)> = true_cues.iter().map(|&(a, b)| (a - want, b - want)).collect();
            match solve_from_envelopes(&subs, &windows, 25.0, 2400.0) {
                SyncPlan::Offset { offset_s, matched, .. } => {
                    assert!(matched >= 3);
                    assert!((offset_s - want).abs() < 0.08, "want {want}, got {offset_s}");
                }
                other => panic!("want Offset {want}, got {other:?}"),
            }
        }
    }

    #[test]
    fn unrelated_audio_leaves_subtitle_unchanged() {
        // Speech from another episode: no window may produce a trusted plan.
        let subs = synthetic_dialogue(11, 320, 2400.0);
        let other = synthetic_dialogue(12345, 320, 2400.0);
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 900.0, 1500.0, 2000.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&other, 1.0, t0, 4500)))
            .collect();
        let plan = solve_from_envelopes(&subs, &windows, 25.0, 2400.0);
        assert!(matches!(plan, SyncPlan::Unchanged { .. }), "got {plan:?}");
    }

    #[test]
    fn alass_piecewise_recovers_mid_episode_commercial_cut() {
        // First half offset +2.0s, commercial break inserts +14.0s jump in second half.
        let obs = vec![(180.0, 2.0), (520.0, 2.05), (1100.0, 14.0), (1650.0, 13.95)];
        let segs = alass_piecewise_segments(&obs, 1.5);
        assert_eq!(segs.len(), 2);
        assert!((segs[0].1 - 2.0).abs() < 0.1);
        assert!((segs[1].1 - 14.0).abs() < 0.1);
    }

    // ------------------------------------------------------------------
    // D2: dialogue filter, embedded reference, evidence rules, measurement
    // ------------------------------------------------------------------

    /// Deterministic LCG in [0, 1).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Speech activity a real VAD would see for `speech` (seconds): 6 % of
    /// frames flipped, speech the subtitle never shows (unsubtitled lines).
    fn noisy_env(speech: &[(f64, f64)], extra: &[(f64, f64)], t0: f64, frames: usize, rng: &mut Rng) -> Vec<f32> {
        let mut env = rasterize_sub_mask(speech, 1.0, t0, frames);
        let more = rasterize_sub_mask(extra, 1.0, t0, frames);
        for (v, m) in env.iter_mut().zip(more) {
            if m > 0.5 { *v = 1.0; }
            if rng.next() < 0.06 { *v = 1.0 - *v; }
        }
        env
    }

    /// The subtitle's view of `truth`: 15 % of lines missing, ±80 ms jitter, `map` applied.
    fn subtitle_of(truth: &[(f64, f64)], rng: &mut Rng, map: impl Fn(f64) -> Option<f64>) -> Vec<(f64, f64)> {
        let mut out = Vec::new();
        for &(a, b) in truth {
            let (keep, j) = (rng.next() >= 0.15, (rng.next() - 0.5) * 0.16);
            if let (true, Some(sa), Some(sb)) = (keep, map(a), map(b)) {
                out.push((sa + j, sb + j));
            }
        }
        out
    }

    #[derive(Clone, Copy)]
    enum Case { InSync, Shift(f64), Pal, IntroCut, MidCut, Wrong }

    /// Truth (video time of each subtitle time) for a case; `None`: cue not in the video.
    fn truth_map(case: Case) -> impl Fn(f64) -> Option<f64> {
        move |t| match case {
            Case::InSync | Case::Wrong => Some(t),
            Case::Shift(d) => Some(t - d),            // sub early by d → needs +d
            Case::Pal => Some(t * 23.976 / 25.0),     // timed for 25 fps, video 23.976
            Case::IntroCut => Some(t + 30.0),         // video lacks 30 s the sub has… sub = video+30
            Case::MidCut => Some(if t < 1200.0 { t } else { t + 12.0 }),
        }
    }

    /// Runs one case on the audio solver or the embedded reference;
    /// returns (plan, max abs error at checkpoints in s, changed timings, µs).
    fn run_case(case: Case, seed: u64, reference: bool) -> (SyncPlan, f64, bool, u128) {
        let mut rng = Rng(seed);
        let truth = synthetic_dialogue(seed, 420, 2500.0);
        // Sub time of each true (video-time) cue: invert the truth map numerically per case.
        let to_sub = |v: f64| -> Option<f64> {
            match case {
                Case::InSync | Case::Wrong => Some(v),
                Case::Shift(d) => Some(v + d),
                Case::Pal => Some(v * 25.0 / 23.976),
                Case::IntroCut => Some(v - 30.0).filter(|&s| s >= 0.0),
                Case::MidCut => if v < 1200.0 { Some(v) } else if v < 1212.0 { None } else { Some(v - 12.0) },
            }
        };
        let subs = if let Case::Wrong = case {
            subtitle_of(&synthetic_dialogue(seed ^ 0xBADC0DE, 420, 2500.0), &mut rng, Some)
        } else {
            subtitle_of(&truth, &mut rng, to_sub)
        };
        let extra: Vec<(f64, f64)> = synthetic_dialogue(seed.wrapping_add(77), 60, 2500.0);
        let dur = 2500.0;
        let t = std::time::Instant::now();
        let plan = if reference {
            // An embedded track of the same file: the video's timing, its own segmentation.
            let reference: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a + (rng.next() - 0.5) * 0.1, b)).collect();
            sync_to_reference(&subs, &reference, dur, &[(0.0, 50.0), (2400.0, 2500.0)])
        } else {
            let frames = (WIN_S / FRAME).round() as usize;
            let windows: Vec<(f64, Vec<f32>)> = window_starts(dur, &[(0.0, 50.0), (2400.0, 2500.0)], &[0.12, 0.36, 0.62, 0.84].map(|f| f * dur))
                .into_iter()
                .map(|t0| (t0, noisy_env(&truth, &extra, t0, frames, &mut rng)))
                .collect();
            solve_from_envelopes(&subs, &windows, MAX_LAG_S, dur)
        };
        let us = t.elapsed().as_micros();
        let tm = truth_map(case);
        let mut err: f64 = 0.0;
        for &(s, _) in subs.iter().step_by(7) {
            if let (Case::Wrong, _) = (case, ()) { break; }
            if let Some(v) = tm(s) {
                if matches!(case, Case::MidCut) && (1150.0..1250.0).contains(&s) { continue; } // at the cut itself
                err = err.max((mapped(&plan, s) - v).abs());
            }
        }
        let changed = subs.iter().take(50).any(|&(s, _)| (mapped(&plan, s) - s).abs() > 1e-6);
        (plan, err, changed, us)
    }

    #[test]
    fn dialogue_filter_drops_sdh_music_and_effects() {
        for t in ["[kapı çarpar]", "(GÜLER)", "♪ la la la ♪", "♫ müzik", "", "- [sighs]", "{\\an8}"] {
            assert!(!is_dialogue_text(t), "{t:?}");
        }
        for t in ["Merhaba.", "[JOHN] Nereye?", "- Evet.\n- Hayır!", "(fısıltı) Gel buraya."] {
            assert!(is_dialogue_text(t), "{t:?}");
        }
    }

    #[test]
    fn windows_skip_known_intro_and_credits() {
        let w = window_starts(2400.0, &[(250.0, 340.0), (340.0, 380.0)], &[288.0, 1200.0]);
        assert!(w[0] >= 385.0, "{w:?}");
        assert_eq!(w.len(), 2);
    }

    #[test]
    fn single_window_jump_is_not_a_cut() {
        // Three windows agree, one disagrees: no proven cut, no piecewise plan.
        let truth = synthetic_dialogue(5, 400, 2500.0);
        let subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a - 2.0, b - 2.0)).collect();
        let other = synthetic_dialogue(6, 400, 2500.0);
        let windows: Vec<(f64, Vec<f32>)> = vec![
            (300.0, rasterize_sub_mask(&truth, 1.0, 300.0, 4500)),
            (900.0, rasterize_sub_mask(&truth, 1.0, 900.0, 4500)),
            (1500.0, rasterize_sub_mask(&truth.iter().map(|&(a, b)| (a + 9.0, b + 9.0)).collect::<Vec<_>>(), 1.0, 1500.0, 4500)),
            (2000.0, rasterize_sub_mask(&other, 1.0, 2000.0, 4500)),
        ];
        let plan = solve_from_envelopes(&subs, &windows, 45.0, 2500.0);
        assert!(!matches!(plan, SyncPlan::Piecewise { .. }), "{plan:?}");
    }

    #[test]
    fn embedded_reference_cases() {
        for (case, name) in [(Case::Shift(4.0), "+4"), (Case::Shift(-4.0), "-4"), (Case::Pal, "pal"), (Case::IntroCut, "intro"), (Case::MidCut, "cut")] {
            let (plan, err, _, _) = run_case(case, 21, true);
            assert!(plan.verified() && err < 0.25, "{name}: err {err:.3} {plan:?}");
        }
        let (plan, _, changed, _) = run_case(Case::InSync, 21, true);
        assert!(plan.verified() && !changed, "in sync: {plan:?}");
        let (plan, _, changed, _) = run_case(Case::Wrong, 21, true);
        assert!(!plan.verified() && !changed, "wrong: {plan:?}");
        // Too thin a reference (forced-only track) is not used.
        let few: Vec<(f64, f64)> = synthetic_dialogue(3, 20, 2500.0);
        assert!(!sync_to_reference(&synthetic_dialogue(3, 400, 2500.0), &few, 2500.0, &[]).verified());
    }

    /// D2 measurement on controlled samples (noisy VAD for the audio path):
    /// `cargo test d2_measure -- --ignored --nocapture`. Asserts the acceptance
    /// bounds; checkpoints within 50 s of the mid cut are left out (the audio
    /// path places a cut only between its windows).
    #[test]
    #[ignore = "measurement (~2 min in dev)"]
    fn d2_measure() {
        let cases = [
            ("in-sync", Case::InSync), ("+4 s", Case::Shift(4.0)), ("-4 s", Case::Shift(-4.0)),
            ("25→23.976", Case::Pal), ("intro cut 30 s", Case::IntroCut), ("mid cut +12 s", Case::MidCut), ("wrong sub", Case::Wrong),
        ];
        const N: u64 = 20;
        println!("| path | case | verified | wrong fix | median err ms | max err ms | median µs |");
        println!("|---|---|---:|---:|---:|---:|---:|");
        for reference in [false, true] {
            for (name, case) in cases {
                let (mut ok, mut wrong_fix, mut errs, mut us) = (0, 0, Vec::new(), Vec::new());
                for seed in 0..N {
                    let (plan, err, changed, t) = run_case(case, 1000 + seed, reference);
                    us.push(t);
                    let should_change = !matches!(case, Case::InSync | Case::Wrong);
                    if plan.verified() { ok += 1; errs.push(err); }
                    // A wrong correction: changed timings where none was due, or left > 0.5 s off.
                    if (changed && !should_change) || (changed && err > 0.5) { wrong_fix += 1; }
                }
                errs.sort_by(f64::total_cmp);
                us.sort_unstable();
                let med = errs.get(errs.len() / 2).map_or(f64::NAN, |e| e * 1000.0);
                let max = errs.last().map_or(f64::NAN, |e| e * 1000.0);
                println!("| {} | {name} | {ok}/{N} | {wrong_fix}/{N} | {med:.0} | {max:.0} | {} |", if reference { "gömülü" } else { "ses" }, us[us.len() / 2]);
                assert_eq!(wrong_fix, 0, "{name} reference={reference}");
                if matches!(case, Case::Wrong) { assert_eq!(ok, 0, "wrong sub accepted"); }
            }
        }
    }

    /// D2 on real live dumps (`tools\verify.ps1 -SubShiftMs`: real audio
    /// windows + the real, shifted Turkish subtitle). Variants: as dumped
    /// (needs `-shift`), shift removed (in sync), 25→23.976 drift, a wrong
    /// subtitle (cue times mirrored). `KS_SUBDUMPS=<dir>;<dir> cargo test
    /// d2_real_dumps -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs live dumps"]
    fn d2_real_dumps() {
        println!("| dump | variant | plan | error ms | µs |");
        println!("|---|---|---|---:|---:|");
        for dir in std::env::var("KS_SUBDUMPS").expect("KS_SUBDUMPS").split(';') {
            let dir = std::path::PathBuf::from(dir);
            let meta = std::fs::read_to_string(dir.join("meta.txt")).unwrap();
            let get = |k: &str| meta.lines().find_map(|l| l.strip_prefix(k)).unwrap().parse::<f64>().unwrap();
            let (dur, shift) = (get("duration="), get("shift_ms=") / 1000.0);
            let doc = crate::services::subtitle_extract::extract_doc_from_file(&dir.join("sub.srt").to_string_lossy(), "", true).unwrap();
            let dumped = dialogue_spans(&doc);
            let read = |p: std::path::PathBuf| std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<f32>>();
            let mut wins = Vec::new();
            for e in std::fs::read_dir(&dir).unwrap() {
                let name = e.unwrap().file_name().into_string().unwrap();
                let Some(stem) = name.strip_suffix(".mid.f32") else { continue };
                let (t0, lead) = stem[1..].split_once('_').unwrap();
                let (t0, lead): (f64, f64) = (t0.parse().unwrap(), lead.parse().unwrap());
                let pcm = Pcm { mid: read(dir.join(&name)), side: read(dir.join(format!("{stem}.side.f32"))), lead };
                wins.push((t0 + lead, speech_envelope(&pcm)));
            }
            wins.sort_by(|a, b| a.0.total_cmp(&b.0));
            let truth = |t: f64| t - shift; // video time of a dumped cue time
            let variants: [(&str, Vec<(f64, f64)>, Box<dyn Fn(f64) -> f64>); 4] = [
                ("dumped", dumped.clone(), Box::new(truth)),
                ("in-sync", dumped.iter().map(|&(a, b)| (a - shift, b - shift)).collect(), Box::new(|t| t)),
                ("25→23.976", dumped.iter().map(|&(a, b)| ((a - shift) * 23.976 / 25.0, (b - shift) * 23.976 / 25.0)).collect(), Box::new(|t| t * 25.0 / 23.976)),
                ("wrong", dumped.iter().map(|&(a, b)| (dur - b, dur - a)).rev().collect(), Box::new(|t| t)),
            ];
            for (name, cues, want) in variants {
                let t = std::time::Instant::now();
                let plan = solve_from_envelopes(&cues, &wins, MAX_LAG_S, dur);
                let us = t.elapsed().as_micros();
                let err = if name == "wrong" { f64::NAN } else { cues.iter().step_by(5).map(|&(s, _)| (mapped(&plan, s) - want(s)).abs()).fold(0.0, f64::max) * 1000.0 };
                println!("| {} | {name} | {} | {err:.0} | {us} |", dir.parent().unwrap().file_name().unwrap().to_string_lossy(), plan.summary());
            }
        }
    }

    /// Synthetic film whose first 6 minutes and a middle stretch are sparse
    /// (music, action): the planner must find dense dialogue, the fixed
    /// targets of a from-start host land in the sparse part.
    fn sparse_film(seed: u64) -> Vec<(f64, f64)> {
        synthetic_dialogue(seed, 900, 2600.0)
            .into_iter()
            .enumerate()
            .filter(|&(i, (a, _))| !(((40.0..150.0).contains(&a) || (1000.0..1500.0).contains(&a)) && i % 9 != 0))
            .map(|(_, c)| c)
            .collect()
    }

    fn run_plan(truth: &[(f64, f64)], subs: &[(f64, f64)], starts: &[f64], seed: u64) -> (SyncPlan, usize) {
        let mut rng = Rng(seed);
        let extra = synthetic_dialogue(seed.wrapping_add(77), 60, 2600.0);
        let frames = (WIN_S / FRAME).round() as usize;
        let mut ev = Evidence::new(subs, 2600.0, starts.len());
        for (n, &t0) in starts.iter().enumerate() {
            let env = noisy_env(truth, &extra, t0, frames, &mut rng);
            if env.iter().filter(|&&v| v > 0.5).count() < 150 {
                continue;
            }
            if let Some(p) = ev.push(t0, env) {
                return (p, n + 1);
            }
        }
        (ev.finish(), starts.len())
    }

    #[test]
    fn op107_duplicate_window_is_not_independent_evidence() {
        let cues = synthetic_dialogue(8, 900, 2600.0);
        let w = (600., rasterize_sub_mask(&cues, 1., 600., 4500));
        assert!(!solve_from_envelopes(&cues, &[w.clone(), w], MAX_LAG_S, 2600.).verified());
    }

    #[test]
    fn op107_last_window_can_guide_extra_reads() {
        let cues = synthetic_dialogue(8, 900, 2600.0);
        let mut p = Probe::new(&cues, 2600., &[], Reach::Full).unwrap();
        while let Some(t) = p.next() {
            if p.queue.is_empty() {
                p.feed(Some((t, rasterize_sub_mask(&cues, 1., t + 90., 4500))));
                break;
            }
            p.feed(None);
        }
        assert!((p.replanned().unwrap() + 90.).abs() < 0.1);
        assert!(!p.finish().verified());
    }

    /// A weak first stage (windows of other speech) gets one rescue of two
    /// windows around the playing position; the thresholds stay: a second
    /// call, or a run that read nothing, adds none.
    #[test]
    fn weak_evidence_extends_a_bounded_number_of_rounds() {
        let (truth, other, extra) = (synthetic_dialogue(21, 900, 2600.0), synthetic_dialogue(9999, 900, 2600.0), synthetic_dialogue(22, 60, 2600.0));
        let mut rng = Rng(5);
        let frames = (WIN_S / FRAME).round() as usize;
        let subs = subtitle_of(&truth, &mut rng, |v| Some(v + 4.0));
        let mut p = Probe::new(&subs, 2600.0, &[], Reach::Full).unwrap();
        assert!(!p.can_extend(), "nothing read yet");
        while let Some(t0) = p.next() {
            let env = noisy_env(&other, &extra, t0, frames, &mut rng);
            assert!(p.feed(Some((t0, env))).is_none());
        }
        assert!(!p.solve_now().verified());
        let first = p.tried().to_vec();
        assert!(p.extend(1800.0, EXTRA_WINDOWS));
        let more = p.planned();
        assert!((1..=EXTRA_WINDOWS).contains(&more.len()));
        assert!(more.iter().all(|m| first.iter().all(|f| (f - m).abs() >= WIN_S)), "independent of the read ones: {first:?} {more:?}");
        let mut rounds = 1;
        loop {
            while let Some(t0) = p.next() {
                let env = noisy_env(&other, &extra, t0, frames, &mut rng);
                assert!(p.feed(Some((t0, env))).is_none(), "another film's dialogue");
            }
            if !p.extend(1800.0, EXTRA_WINDOWS) { break; }
            rounds += 1;
        }
        assert_eq!(rounds, EXTRA_ROUNDS);
        assert!(!p.can_extend() && p.tried().len() <= MAX_WINDOWS + EXTRA_ROUNDS * EXTRA_WINDOWS);
        assert!(!p.finish().verified());
        // Nothing voiced: a failing source is not asked again.
        let mut q = Probe::new(&subs, 2600.0, &[], Reach::Full).unwrap();
        while q.next().is_some() {
            assert!(q.feed(None).is_none());
        }
        assert!(!q.can_extend() && !q.extend(1800.0, EXTRA_WINDOWS));
    }

    /// Speech as a detector hears a noisy film: lines lost, speech the
    /// subtitle has not, frames flipped.
    fn poor_env(truth: &[(f64, f64)], t0: f64, frames: usize, rng: &mut Rng) -> Vec<f32> {
        let heard: Vec<(f64, f64)> = truth.iter().filter_map(|&(a, b)| (rng.next() >= 0.35).then(|| (a + (rng.next() - 0.5) * 0.8, b + (rng.next() - 0.5) * 1.2))).collect();
        let extra: Vec<(f64, f64)> = (0..6).map(|_| { let a = t0 + rng.next() * frames as f64 * FRAME; (a, a + 1.5) }).collect();
        noisy_env(&heard, &extra, t0, frames, rng)
    }

    /// Windows none of which proves the shift alone prove it together; the
    /// same windows prove nothing for another film's subtitle, and a film
    /// cut in the middle never gets one shift for both halves.
    #[test]
    fn weak_windows_answer_together() {
        let frames = (WIN_S / FRAME).round() as usize;
        let (mut alone, mut together) = (0, 0);
        for seed in 0..12u64 {
            let truth = synthetic_dialogue(100 + seed, 900, 2600.0);
            let mut rng = Rng(77 + seed);
            let subs = subtitle_of(&truth, &mut rng, |v| Some(v + 7.0));
            let wrong = synthetic_dialogue(5000 + seed, 900, 2600.0);
            let cut = subtitle_of(&truth, &mut rng, |v| Some(if v < 1300.0 { v } else { v + 20.0 }));
            let starts: Vec<f64> = (0..10).map(|i| 60.0 + 245.0 * i as f64).collect();
            let windows: Vec<(f64, Vec<f32>)> = starts.iter().map(|&t| (t, poor_env(&truth, t, frames, &mut rng))).collect();
            let solve = |cues: &[(f64, f64)]| {
                let mut e = Evidence::new(cues, 2600.0, windows.len());
                for (t, env) in &windows { e.push(*t, env.clone()); }
                (e.solve_each().verified(), e.solve_now())
            };
            let (each, plan) = solve(&subs);
            alone += usize::from(each);
            if plan.verified() {
                together += 1;
                assert!((mapped(&plan, 1000.0) - 993.0).abs() < 0.5 && (mapped(&plan, 2400.0) - 2393.0).abs() < 0.5, "seed {seed}: {}", plan.summary());
            }
            assert!(!solve(&wrong).1.verified(), "seed {seed}: another film");
            let halves = solve(&cut).1;
            assert!(!halves.verified() || matches!(halves, SyncPlan::Piecewise { .. }), "seed {seed}: one shift for a cut film, {}", halves.summary());
        }
        println!("alone={alone} together={together}");
        assert!(together >= 9 && together > alone, "alone={alone} together={together}");
    }

    /// The second candidate is judged on the audio read for the first.
    #[test]
    fn windows_already_read_judge_the_next_candidate() {
        let frames = (WIN_S / FRAME).round() as usize;
        let truth = synthetic_dialogue(21, 900, 2600.0);
        let mut rng = Rng(5);
        let heard: Vec<(f64, Vec<f32>)> = [200.0, 700.0, 1200.0, 1700.0, 2200.0].iter().map(|&t| (t, noisy_env(&truth, &[], t, frames, &mut rng))).collect();
        let subs = subtitle_of(&truth, &mut rng, |v| Some(v + 4.0));
        let mut p = Probe::new(&subs, 2600.0, &[], Reach::Full).unwrap();
        let plan = p.hear(&heard).expect("decided without a read");
        assert!((mapped(&plan, 1000.0) - 996.0).abs() < 0.3, "{}", plan.summary());
        let wrong = synthetic_dialogue(9999, 900, 2600.0);
        let mut p = Probe::new(&wrong, 2600.0, &[], Reach::Full).unwrap();
        assert!(p.hear(&heard).is_none() && p.next().is_none(), "only the rescue rounds are left");
        assert!(p.can_extend() && p.extend(1000.0, EXTRA_WINDOWS));
        // One window heard: the plan is filled up to its size.
        let mut p = Probe::new(&wrong, 2600.0, &[], Reach::Full).unwrap();
        assert!(p.hear(&heard[..1]).is_none());
        assert_eq!(p.planned().len(), MAX_WINDOWS - 1);
    }

    fn no_read() -> std::future::Ready<Result<Option<(f64, Vec<f32>)>, ()>> {
        std::future::ready(Ok(None))
    }

    /// D2.1's last-budget wait: a shut budget pauses the same window and it
    /// is read again when admitted; a budget shut for the whole wait, or a
    /// cancel, gives up (reading nothing more).
    #[tokio::test]
    async fn yielded_window_waits_then_reads_again() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (wait, poll) = (Duration::from_millis(400), Duration::from_millis(10));
        // Shut for three polls, then open: first read yields, second reads.
        let (reads, polls) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let open = || polls.fetch_add(1, SeqCst) >= 3;
        let r = retry_when_admitted(
            10.0,
            || {
                let n = reads.fetch_add(1, SeqCst);
                std::future::ready(if n == 0 { Err(()) } else { Ok(None::<()>) })
            },
            &open,
            &|| true,
            wait,
            poll,
        )
        .await;
        assert!(matches!(r, Ok(None)));
        assert_eq!(reads.load(SeqCst), 2);
        // Never admitted: gives up after the wait, one read only.
        let reads = AtomicUsize::new(0);
        let t = std::time::Instant::now();
        let r = retry_when_admitted(10.0, || { reads.fetch_add(1, SeqCst); std::future::ready(Err::<(), ()>(())) }, &|| false, &|| true, wait, poll).await;
        assert!(r.is_err() && reads.load(SeqCst) == 1 && t.elapsed() >= wait);
        // Cancelled while waiting: no further read, no full wait.
        let t = std::time::Instant::now();
        let r = retry_when_admitted(10.0, || std::future::ready(Err::<(), ()>(())), &|| false, &|| false, wait, poll).await;
        assert!(r.is_err() && t.elapsed() < wait);
        // Admitted read passes straight through.
        assert!(matches!(retry_when_admitted(10.0, no_read, &|| true, &|| true, wait, poll).await, Ok(None)));
    }

    #[tokio::test]
    async fn cache_hit_bypasses_network_gate_while_miss_respects_it() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let sample = std::sync::Arc::new(Pcm { mid: vec![0.1; 16], side: vec![0.0; 16], lead: 0.0 });

        // Network gate closed (`may_continue == false`), cache hit: succeeds with 0 network reads.
        let net_called = AtomicBool::new(false);
        let s = sample.clone();
        let r = read_pcm_cache_first(
            true,
            || std::future::ready(Ok(s)),
            || {
                net_called.store(true, SeqCst);
                std::future::ready(Err("unexpected".into()))
            },
            &|| false,
            &|| true,
        )
        .await;
        assert!(matches!(r, Ok(Ok(_))));
        assert!(!net_called.load(SeqCst));

        // Network gate closed, cache miss: yields (`Err(())`), never opens network read.
        let net_called = AtomicBool::new(false);
        let r = read_pcm_cache_first(
            true,
            || std::future::ready(Err("miss".into())),
            || {
                net_called.store(true, SeqCst);
                std::future::ready(Err("unexpected".into()))
            },
            &|| false,
            &|| true,
        )
        .await;
        assert!(r.is_err());
        assert!(!net_called.load(SeqCst));

        // Network gate open, cache miss: falls through to network read.
        let net_called = AtomicBool::new(false);
        let s = sample.clone();
        let r = read_pcm_cache_first(
            true,
            || std::future::ready(Err("miss".into())),
            || {
                net_called.store(true, SeqCst);
                std::future::ready(Ok(s))
            },
            &|| true,
            &|| true,
        )
        .await;
        assert!(matches!(r, Ok(Ok(_))));
        assert!(net_called.load(SeqCst));
    }

    #[test]
    fn planner_picks_dense_independent_windows() {
        let truth = sparse_film(3);
        for reach in [Reach::Full, Reach::FromStart] {
            let w = plan_windows(&truth, 2600.0, &[(0.0, 90.0)], reach);
            assert!((2..=MAX_WINDOWS).contains(&w.len()), "{reach:?} {w:?}");
            for (i, a) in w.iter().enumerate() {
                assert!(*a >= 90.0, "SmartSkip range: {w:?}");
                assert!(w.iter().skip(i + 1).all(|b| (a - b).abs() >= WIN_S + 2.0 * PLAN_SLACK_S), "independent: {w:?}");
                let (covered, lines, _) = rhythm(&truth, *a, a + WIN_S);
                assert!(covered >= 15.0 && lines >= 8, "dense: {a} {covered} {lines}");
                if reach == Reach::FromStart {
                    assert!(*a <= FROM_START_REACH_S, "reach: {w:?}");
                } else {
                    assert!(!(1000.0..1455.0).contains(a), "sparse middle: {w:?}");
                }
            }
            if reach == Reach::FromStart {
                assert!(w.windows(2).all(|p| p[0] < p[1]), "time order on a from-start host: {w:?}");
            }
        }
        // Spread order elsewhere: the middle window first.
        let w = plan_windows(&synthetic_dialogue(4, 900, 2600.0), 2600.0, &[], Reach::Full);
        assert_eq!(w.len(), MAX_WINDOWS);
        let lo = w.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = w.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(w[0] > lo && w[0] < hi, "{w:?}");
        // Too little dialogue anywhere: nothing to read.
        assert!(plan_windows(&synthetic_dialogue(5, 15, 2600.0), 2600.0, &[], Reach::Full).len() < 2);
    }

    /// Planner vs the fixed D2 targets on the same synthetic audio: shift,
    /// drift, in sync and wrong subtitle, from-start and full hosts.
    #[test]
    fn planner_recovers_where_fixed_targets_fail() {
        let (mut new_ok, mut fixed_ok, mut wrong) = (0, 0, 0);
        for seed in 0..6u64 {
            let truth = sparse_film(100 + seed);
            let mut rng = Rng(seed);
            for reach in [Reach::FromStart, Reach::Full] {
                for (name, shift, rate) in [("+4", 4.0, 1.0), ("-3", -3.0, 1.0), ("pal", 0.0, 25.0 / 23.976), ("in-sync", 0.0, 1.0)] {
                    if reach == Reach::FromStart && name == "pal" {
                        continue; // 7 min of reach: a drift is not provable, fail-closed is right
                    }
                    let subs = subtitle_of(&truth, &mut rng, |v| Some(v * rate + shift));
                    let want = |s: f64| (s - shift) / rate;
                    for (fixed, starts) in [(false, plan_windows(&subs, 2600.0, &[], reach)), (true, fixed_starts(2600.0, &[], reach))] {
                        let (plan, _) = run_plan(&truth, &subs, &starts, seed);
                        let err = subs.iter().step_by(5).map(|&(s, _)| (mapped(&plan, s) - want(s)).abs()).fold(0.0, f64::max);
                        let changed = subs.iter().take(50).any(|&(s, _)| (mapped(&plan, s) - s).abs() > 1e-6);
                        // The synthetic sound fills each cue to its end; the mask
                        // trims that reading tail, which may read as ~0.1 s.
                        if (changed && err > 0.5) || (name == "in-sync" && changed && err > 0.15) {
                            wrong += 1;
                        }
                        if plan.verified() && err <= 0.3 {
                            if fixed { fixed_ok += 1 } else { new_ok += 1 }
                        }
                    }
                }
                let other = synthetic_dialogue(900 + seed, 900, 2600.0);
                let (plan, _) = run_plan(&truth, &other, &plan_windows(&other, 2600.0, &[], reach), seed);
                assert!(!plan.verified(), "wrong subtitle accepted: {plan:?}");
            }
        }
        println!("planner {new_ok} vs fixed {fixed_ok} recovered (of 42), wrong fixes {wrong}");
        assert_eq!(wrong, 0);
        assert!(new_ok >= 35 && new_ok > fixed_ok, "planner {new_ok} fixed {fixed_ok}");
    }

    /// A subtitle from another release, a minute and a half off, alone and
    /// with a 25→23.976 drift on top: the plan moves to the video timeline
    /// after the first clear window and the result is right.
    #[test]
    fn probe_replans_for_a_release_offset() {
        for seed in 0..4u64 {
            let truth = synthetic_dialogue(300 + seed, 900, 2600.0);
            let extra = synthetic_dialogue(400 + seed, 60, 2600.0);
            let mut rng = Rng(seed);
            for (rate, shift) in [(1.0, 93.0), (25.0 / 23.976, 89.0)] {
                let subs = subtitle_of(&truth, &mut rng, |v| Some(v * rate + shift));
                let mut p = Probe::new(&subs, 2600.0, &[], Reach::Full).unwrap();
                let mut out = None;
                while let Some(t0) = p.next() {
                    let env = noisy_env(&truth, &extra, t0, (WIN_S / FRAME).round() as usize, &mut rng);
                    if let Some(plan) = p.feed(Some((t0, env))) {
                        out = Some(plan);
                        break;
                    }
                }
                assert!(p.replanned().is_some(), "seed {seed} rate {rate}");
                assert!(p.tried().len() <= MAX_WINDOWS);
                let plan = out.unwrap_or_else(|| p.finish());
                let err = subs.iter().step_by(7).map(|&(s, _)| (mapped(&plan, s) - (s - shift) / rate).abs()).fold(0.0, f64::max);
                assert!(plan.verified() && err <= 0.3, "seed {seed} rate {rate}: {plan:?} err {err}");
            }
        }
    }

    #[test]
    fn close_windows_never_prove_a_drift() {
        // Three windows 100 s apart: 24 vs 23.976 moves timing by 0.25 s
        // there, inside the fit tolerance: no rate may be claimed.
        let truth = synthetic_dialogue(8, 900, 2600.0);
        let subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a * 24.0 / 23.976, b * 24.0 / 23.976)).collect();
        let windows: Vec<(f64, Vec<f32>)> = [600.0, 700.0, 800.0].iter().map(|&t0| (t0, rasterize_sub_mask(&truth, 1.0, t0, 4500))).collect();
        let plan = solve_from_envelopes(&subs, &windows, 45.0, 2600.0);
        assert!(!matches!(plan, SyncPlan::Affine { .. }), "{plan:?}");
        // Spread far apart, the same drift is found.
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 1300.0, 2300.0].iter().map(|&t0| (t0, rasterize_sub_mask(&truth, 1.0, t0, 4500))).collect();
        let plan = solve_from_envelopes(&subs, &windows, 45.0, 2600.0);
        assert!(matches!(plan, SyncPlan::Affine { .. }), "{plan:?}");
    }

    #[test]
    fn two_strong_independent_windows_exit_early() {
        let truth = synthetic_dialogue(9, 900, 2600.0);
        let subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a + 3.0, b + 3.0)).collect();
        let frames = 4500;
        let mut ev = Evidence::new(&subs, 2600.0, 3);
        assert!(ev.push(1300.0, rasterize_sub_mask(&truth, 1.0, 1300.0, frames)).is_none());
        let plan = ev.push(400.0, rasterize_sub_mask(&truth, 1.0, 400.0, frames)).expect("two strong, 900 s apart");
        assert!(matches!(plan, SyncPlan::Offset { offset_s, .. } if (offset_s + 3.0).abs() < 0.1), "{plan:?}");
        // Close together: a third window is still read.
        let mut ev = Evidence::new(&subs, 2600.0, 3);
        ev.push(1300.0, rasterize_sub_mask(&truth, 1.0, 1300.0, frames));
        assert!(ev.push(1500.0, rasterize_sub_mask(&truth, 1.0, 1500.0, frames)).is_none());
    }

    #[test]
    fn sampled_reference_and_same_subtitle() {
        let truth = synthetic_dialogue(12, 900, 2600.0);
        let subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a - 2.5, b - 2.5)).collect();
        let starts = reference_starts(2600.0, &[]);
        let sampled: Vec<(f64, f64)> = truth.iter().copied().filter(|c| starts.iter().any(|&t| c.0 < t + 45.0 && c.1 > t)).collect();
        let plan = sync_to_sampled_reference(&subs, &sampled, &starts, 2600.0);
        assert!(matches!(plan, SyncPlan::Offset { offset_s, .. } if (offset_s - 2.5).abs() < 0.1), "{plan:?}");
        // The subtitle itself as reference proves nothing.
        assert!(!sync_to_sampled_reference(&truth, &sampled, &starts, 2600.0).verified());
        assert!(same_subtitle(&truth, &sampled) && !same_subtitle(&subs, &sampled));
        // A wrong subtitle is not accepted.
        assert!(!sync_to_sampled_reference(&synthetic_dialogue(13, 900, 2600.0), &sampled, &starts, 2600.0).verified());
    }

    /// D2.1 on real dumps (`tools\verify.ps1 -SubShiftMs`, D2.1 build: the
    /// planner's reads plus the fixed D2 windows and each variant's planned
    /// windows): fixed vs planner, from window choice to the applied result,
    /// on the same real audio. A missing window is reported, never a success.
    /// `KS_SUBDUMPS=<dir>;<dir> cargo test d2_1_real -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs D2.1 live dumps"]
    fn d2_1_real() {
        println!("| dump | variant | plan | windows | result | error ms |");
        println!("|---|---|---|---:|---|---:|");
        let mut tally = std::collections::BTreeMap::<(&str, &str, &str), usize>::new();
        for dir in std::env::var("KS_SUBDUMPS").expect("KS_SUBDUMPS").split(';') {
            let dir = std::path::PathBuf::from(dir);
            let meta = std::fs::read_to_string(dir.join("meta.txt")).unwrap();
            let get = |k: &str| meta.lines().find_map(|l| l.strip_prefix(k)).unwrap().parse::<f64>().unwrap();
            let (dur, shift) = (get("duration="), get("shift_ms=") / 1000.0);
            let plan_txt = std::fs::read_to_string(dir.join("plan.txt")).expect("D2.1 dump (plan.txt)");
            let reach = if plan_txt.contains("reach=FromStart") { Reach::FromStart } else { Reach::Full };
            let avoid: Vec<(f64, f64)> = plan_txt
                .lines()
                .find_map(|l| l.strip_prefix("avoid="))
                .unwrap_or("")
                .split(',')
                .filter_map(|r| r.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))))
                .collect();
            let sub = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).find(|p| p.file_stem().is_some_and(|s| s == "sub")).unwrap();
            let doc = crate::services::subtitle_extract::extract_doc_from_file(&sub.to_string_lossy(), "", true).unwrap();
            let read = |p: std::path::PathBuf| std::fs::read(p).unwrap().chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect::<Vec<f32>>();
            let mut dumps = std::collections::HashMap::<i64, (f64, Vec<f32>)>::new();
            for e in std::fs::read_dir(&dir).unwrap() {
                let name = e.unwrap().file_name().into_string().unwrap();
                let Some(stem) = name.strip_suffix(".mid.f32") else { continue };
                let (t0, lead) = stem[1..].split_once('_').unwrap();
                let (t0, lead): (f64, f64) = (t0.parse().unwrap(), lead.parse().unwrap());
                let pcm = Pcm { mid: read(dir.join(&name)), side: read(dir.join(format!("{stem}.side.f32"))), lead };
                dumps.insert((t0 * 1000.0).round() as i64, (t0 + lead, speech_envelope(&pcm)));
            }
            let label = dir.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned();
            // Ground truth: the downloaded subtitle need not fit this release.
            // Every dumped window (planned and verification reads, 8–15) at
            // once decides where the unshifted file belongs; the plans under
            // test see only 2–4 of them.
            let variants = test_variants(&dialogue_spans(&doc), dur, shift);
            let mut all: Vec<(f64, Vec<f32>)> = dumps.values().filter(|(_, e)| e.iter().filter(|&&v| v > 0.5).count() >= 150).cloned().collect();
            all.sort_by(|a, b| a.0.total_cmp(&b.0));
            let oracle = solve_from_envelopes(&variants[1].1, &all, MAX_LAG_S, dur);
            let solid = match &oracle {
                SyncPlan::Offset { matched, .. } | SyncPlan::Affine { matched, .. } => *matched * 2 > all.len() && *matched >= 5,
                _ => false,
            };
            println!("| {label} | referans | tüm pencereler | {} | {} | |", all.len(), if solid { oracle.summary() } else { format!("YOK ({})", oracle.summary()) });
            if !solid {
                tally.entry(("-", "referans", "yok")).and_modify(|n| *n += 1).or_insert(1);
                continue;
            }
            let truth = |s: f64| mapped(&oracle, s);
            let aligned: Vec<(f64, f64)> = variants[1].1.iter().map(|&(a, b)| (truth(a), truth(b))).collect();
            let mut cases: Vec<(&str, Vec<(f64, f64)>)> = variants.into_iter().collect();
            cases.push(("correct", aligned));
            // A window as dumped; the correct control was planned live from
            // the in-sync run's own offset, so its grid may differ by a step.
            let lookup = |t: f64, exact: bool| -> Option<&(f64, Vec<f32>)> {
                dumps.get(&((t * 1000.0).round() as i64)).or_else(|| {
                    (!exact).then(|| dumps.iter().filter(|(k, _)| (**k as f64 / 1000.0 - t).abs() <= PLAN_STEP_S * 0.5).map(|(_, v)| v).next()).flatten()
                })
            };
            let voiced = |w: &(f64, Vec<f32>)| (w.1.iter().filter(|&&v| v > 0.5).count() >= 150).then(|| w.clone());
            for (name, cues) in cases {
                let want = |s: f64| match name {
                    "shifted" => truth(s - shift),
                    "in-sync" => truth(s),
                    "25→23.976" => truth(s * 23.976 / 25.0),
                    _ => s,
                };
                for which in ["fixed", "planner"] {
                    let (plan, used, planned, missing, note) = if which == "fixed" {
                        // D2: every fixed window, one solve.
                        let starts = fixed_starts(dur, &avoid, reach);
                        let wins: Vec<_> = starts.iter().filter_map(|&t| lookup(t, true)).filter_map(voiced).collect();
                        let missing = starts.iter().filter(|&&t| lookup(t, true).is_none()).count();
                        (solve_from_envelopes(&cues, &wins, MAX_LAG_S, dur), starts.len(), starts.len(), missing, String::new())
                    } else {
                        let Some(mut p) = Probe::new(&cues, dur, &avoid, reach) else {
                            println!("| {label} | {name} | planner | 0 | plan yok | |");
                            tally.entry((which, name, "plan yok")).and_modify(|n| *n += 1).or_insert(1);
                            continue;
                        };
                        let planned = p.planned().len();
                        let (mut out, mut missing) = (None, 0);
                        while let Some(t0) = p.next() {
                            let Some(w) = lookup(t0, name != "correct") else {
                                missing += 1;
                                break;
                            };
                            if let Some(plan) = p.feed(voiced(w)) {
                                out = Some(plan);
                                break;
                            }
                        }
                        let note = p.replanned().map_or(String::new(), |d| format!(" · yeniden plan {d:+.1} sn"));
                        let used = p.tried().len();
                        (out.unwrap_or_else(|| p.finish()), used, planned, missing, note)
                    };
                    if missing > 0 {
                        tally.entry((which, name, "eksik")).and_modify(|n| *n += 1).or_insert(1);
                        println!("| {label} | {name} | {which} | {used}/{planned} | eksik ({missing}) | |");
                        continue;
                    }
                    let changed = cues.iter().take(50).any(|&(s, _)| (mapped(&plan, s) - s).abs() > 1e-6);
                    let err = cues.iter().step_by(5).map(|&(s, _)| (mapped(&plan, s) - want(s)).abs()).fold(0.0, f64::max);
                    let verdict = match name {
                        "shifted" | "25→23.976" | "in-sync" if changed && err <= 0.3 => "kurtarıldı",
                        "shifted" | "25→23.976" | "in-sync" if changed => "YANLIŞ",
                        "shifted" | "25→23.976" | "in-sync" => "dokunulmadı",
                        "correct" if changed && err <= 0.3 => "küçük oynatma (≤300 ms, referans payı)",
                        _ if changed => "YANLIŞ",
                        _ if plan.verified() => "doğrulandı",
                        _ => "dokunulmadı",
                    };
                    tally.entry((which, name, verdict)).and_modify(|n| *n += 1).or_insert(1);
                    let err_ms = if name == "wrong" { String::new() } else { format!("{:.0}", err * 1000.0) };
                    println!("| {label} | {name} | {which} | {used}/{planned} | {verdict} · {}{note} | {err_ms} |", plan.summary());
                }
            }
        }
        for ((which, name, verdict), n) in tally {
            println!("{which} {name} {verdict}: {n}");
        }
    }

    #[test]
    fn continuous_envelope_and_tail_attenuation_recover_and_reject_wrong() {
        // Long cues taper for 600 ms, short cues for 30% of their duration.
        let mask = rasterize_sub_mask(&[(1.0, 7.0)], 1.0, 0.0, 800);
        assert!((mask[150] - 1.0).abs() < 1e-6);
        assert!((mask[440] - 1.0).abs() < 1e-6);
        assert_eq!((mask[639], mask[640]), (1.0, 0.5));
        let short = rasterize_sub_mask(&[(0., 1.), (0.9, 1.5)], 1., 0., 160);
        assert_eq!((short[69], short[70], short[90]), (1., 0.5, 1.));
        assert!((mask[750] - 0.0).abs() < 1e-6);

        // Continuous speech score envelope recovers shift and rejects mirrored/wrong cues.
        let truth = synthetic_dialogue(77, 420, 2500.0);
        let mut rng = Rng(77);
        let subs = subtitle_of(&truth, &mut rng, |v| Some(v - 3.2));
        let wrong: Vec<(f64, f64)> = truth.iter().rev().map(|&(a, b)| (2500.0 - b, 2500.0 - a)).collect();
        let make_cont = |t0: f64, rng: &mut Rng| {
            let base = rasterize_sub_mask(&truth, 1.0, t0, 3000);
            let raw: Vec<f32> = base.iter().map(|&v| {
                let noise = (rng.next() as f32) * 0.18;
                (v * 0.72 + noise).clamp(0.0, 1.0)
            }).collect();
            continuous_envelope(&raw)
        };
        let windows: Vec<(f64, Vec<f32>)> = [300.0, 1100.0, 1900.0].into_iter().map(|t0| (t0, make_cont(t0, &mut rng))).collect();
        match solve_from_envelopes(&subs, &windows, MAX_LAG_S, 2500.0) {
            SyncPlan::Offset { offset_s, .. } => assert!((offset_s - 3.2).abs() < 0.15, "got {offset_s}"),
            other => panic!("expected Offset, got {other:?}"),
        }
        let bad = solve_from_envelopes(&wrong, &windows, MAX_LAG_S, 2500.0);
        assert!(!bad.verified(), "wrong/mirrored must be rejected: {bad:?}");
        assert_eq!(bad.unverified_reason(), Some(UnverifiedReason::LowConfidence));
    }

    #[test]
    fn two_anchor_affine_accepts_known_fps_and_rejects_arbitrary_or_short_span() {
        let truth = synthetic_dialogue(123, 500, 2600.0);
        let frames = (REMOTE_WIN_S / FRAME).round() as usize;

        // 1) 2 strong anchors at 25/23.976 over a long span (1600 s) -> Affine.
        let pal_ratio = 23.976 / 25.0;
        let pal_subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a * pal_ratio, b * pal_ratio)).collect();
        let long_wins: Vec<(f64, Vec<f32>)> = [300.0, 1900.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&truth, 1.0, t0, frames)))
            .collect();
        match solve_from_envelopes(&pal_subs, &long_wins, MAX_LAG_S, 2600.0) {
            SyncPlan::Affine { rate, matched, .. } => {
                assert_eq!(matched, 2);
                assert!((rate - 25.0 / 23.976).abs() < 0.002, "got rate {rate}");
            }
            other => panic!("expected 2-anchor Affine, got {other:?}"),
        }

        // 2) 2 strong anchors with an arbitrary non-FPS rate (1.013) -> rejected.
        let arb_subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a / 1.013, b / 1.013)).collect();
        let arb_plan = solve_from_envelopes(&arb_subs, &long_wins, MAX_LAG_S, 2600.0);
        assert!(!matches!(arb_plan, SyncPlan::Affine { .. }), "arbitrary rate must be rejected: {arb_plan:?}");

        // 2b) 23.976/24 (0.1 %) from two anchors: a 1.6 s step a cut also gives -> not a line.
        let ntsc_subs: Vec<(f64, f64)> = truth.iter().map(|&(a, b)| (a * (23.976 / 24.0), b * (23.976 / 24.0))).collect();
        let ntsc_plan = solve_from_envelopes(&ntsc_subs, &long_wins, MAX_LAG_S, 2600.0);
        assert!(!matches!(ntsc_plan, SyncPlan::Affine { .. }), "0.1 % rate from two anchors must be rejected: {ntsc_plan:?}");

        // 3) 2 strong anchors at 25/23.976 over a short span (15 s: drift = 0.64 s < 0.70 s) -> rejected.
        let short_wins: Vec<(f64, Vec<f32>)> = [500.0, 515.0]
            .into_iter()
            .map(|t0| (t0, rasterize_sub_mask(&truth, 1.0, t0, 1000)))
            .collect();
        let short_plan = solve_from_envelopes(&pal_subs, &short_wins, MAX_LAG_S, 2600.0);
        assert!(!matches!(short_plan, SyncPlan::Affine { .. }), "short span must be rejected: {short_plan:?}");
    }

    #[test]
    fn planner_prefers_cached_range_first_with_remote_window_len() {
        let truth = synthetic_dialogue(55, 900, 2600.0);
        // Buffered range [100, 160] is 60 s >= 30 + 4 s -> first window must lie inside it.
        let w = plan_windows_with(&truth, 2600.0, &[], Reach::Full, REMOTE_WIN_S, &[(100.0, 170.0)]);
        assert_eq!(w.len(), MAX_WINDOWS);
        assert!(w[0] >= 102.0 && w[0] + REMOTE_WIN_S <= 168.0, "first window should be cached: {w:?}");
        // Remaining windows are independent of w[0].
        assert!(w[1..].iter().all(|&t| (t - w[0]).abs() >= REMOTE_WIN_S + 2.0 * PLAN_SLACK_S), "{w:?}");

        // Too-short cached range (20 s < 30 + 4 s) falls back to normal cue-based planning.
        let w2 = plan_windows_with(&truth, 2600.0, &[], Reach::Full, REMOTE_WIN_S, &[(100.0, 120.0)]);
        assert_eq!(w2.len(), MAX_WINDOWS);
        assert!(w2[0] > 200.0, "short cache ignored: {w2:?}");
    }

    #[tokio::test]
    async fn network_gate_hysteresis_ignores_brief_dip_and_cancels_sustained_refusal() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let sample = std::sync::Arc::new(Pcm { mid: vec![0.1; 16], side: vec![0.0; 16], lead: 0.0 });

        // Brief dip (< hysteresis): read finishes cleanly without being killed.
        let open = std::sync::Arc::new(AtomicBool::new(true));
        let open_c = open.clone();
        let s = sample.clone();
        let r = read_pcm_cache_first_with_hysteresis(
            false,
            || std::future::ready(Err("no".into())),
            move || async move {
                open_c.store(false, SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                open_c.store(true, SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(s)
            },
            &|| open.load(SeqCst),
            &|| true,
            Duration::from_millis(120),
            Duration::from_millis(15),
        )
        .await;
        assert!(matches!(r, Ok(Ok(_))), "brief dip must not cancel");

        // Sustained refusal (>= hysteresis): read is cancelled.
        let open2 = std::sync::Arc::new(AtomicBool::new(true));
        let open2_c = open2.clone();
        let r2 = read_pcm_cache_first_with_hysteresis(
            false,
            || std::future::ready(Err("no".into())),
            move || async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                open2_c.store(false, SeqCst);
                tokio::time::sleep(Duration::from_millis(400)).await;
                Ok(sample)
            },
            &|| open2.load(SeqCst),
            &|| true,
            Duration::from_millis(80),
            Duration::from_millis(15),
        )
        .await;
        assert!(r2.is_err(), "sustained refusal must cancel");
    }

    /// Real films (KS_VADBENCH: `<name>.8k.f32`, `<name>.16k.f32`, `<name>.srt`):
    /// how often each speech detector verifies a shifted subtitle, how far
    /// off it lands, and how often it "verifies" another film's.
    #[test]
    #[ignore = "needs KS_VADBENCH"]
    fn vad_bench() {
        let dir = std::path::PathBuf::from(std::env::var("KS_VADBENCH").expect("KS_VADBENCH"));
        let floats = |p: std::path::PathBuf| -> Vec<f32> { std::fs::read(p).unwrap().chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()?.strip_suffix(".8k.f32").map(str::to_owned)).collect();
        names.sort();
        let subs: Vec<Vec<(f64, f64)>> = names.iter().map(|n| dialogue_spans(&crate::services::subtitle_extract::extract_doc_from_file(&dir.join(format!("{n}.srt")).to_string_lossy(), "", true).unwrap())).collect();
        let rows: Vec<String> = std::thread::scope(|sc| {
            let jobs: Vec<_> = names.iter().enumerate().map(|(i, n)| {
                let (dir, subs, names) = (&dir, &subs, &names);
                sc.spawn(move || {
                    let a8 = floats(dir.join(format!("{n}.8k.f32")));
                    let dur = a8.len() as f64 / 8000.0;
                    // The whole film once (kept between runs); windows are cut from it.
                    let sil = dir.join(format!("{n}.sil.f32"));
                    if !sil.exists() {
                        let v = crate::services::silero::speech_frames(&a8).unwrap();
                        std::fs::write(&sil, v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
                    }
                    let sil = floats(sil);
                    let mut rows = Vec::new();
                    for win in [WIN_S] {
                        for mode in ["energy", "silero"] {
                            let env = |t: f64| {
                                let a = (t * 8000.0) as usize;
                                let b = (a + (win * 8000.0) as usize).min(a8.len());
                                if mode == "silero" { return sil[a / 80..(b / 80).min(sil.len())].to_vec(); }
                                continuous_envelope(&speech_scores(&Pcm { mid: a8[a..b].to_vec(), side: vec![0.0; b - a], lead: 0.0 }))
                            };
                            let solve = |cues: &[(f64, f64)]| -> (SyncPlan, usize, Option<Joint>) {
                                let Some(mut p) = Probe::new_with(cues, dur, &[], Reach::Full, win, &[]) else { return (SyncPlan::unchanged(UnverifiedReason::NoReference, ""), 0, None) };
                                loop {
                                    let Some(t) = p.next() else {
                                        if p.can_extend() && !p.decided() && p.extend(dur * 0.1, EXTRA_WINDOWS) { continue; }
                                        break;
                                    };
                                    if let Some(plan) = p.feed(Some((t, env(t)))) { return (plan, p.tried().len(), joint(&p.evidence.windows, dur)); }
                                }
                                let (n, j) = (p.tried().len(), joint(&p.evidence.windows, dur));
                                (p.finish(), n, j)
                            };
                            for (rate, d) in [(1.0, 0.0), (1.0, 1.7), (1.0, -4.0), (1.0, 12.5), (1.0, -38.0), (1.0, 73.0), (25.0 / 23.976, 0.0), (23.976 / 25.0, 3.0), (1.001, 0.0)] {
                                let moved: Vec<(f64, f64)> = subs[i].iter().map(|&(a, b)| ((a - d) / rate, (b - d) / rate)).filter(|c| c.0 >= 0.0).collect();
                                let (plan, n, j) = solve(&moved);
                                let worst = |f: &dyn Fn(f64) -> f64| [0.1, 0.5, 0.9].iter().map(|f| f * dur).map(|t| f((t - d) / rate) - t).fold(0.0f64, |m, e| if e.abs() > m.abs() { e } else { m });
                                let old = if plan.verified() { format!("{:.2}", worst(&|t| mapped(&plan, t))) } else { "-".into() };
                                let (je, j) = j.map_or((f64::NAN, "-".into()), |j| (worst(&|t| j.rate * t + j.shift_s), format!("{:.2} {:.2} {}/{}", j.z, j.gap, j.stable, j.windows)));
                                rows.push(format!("RIGHT {n} {} {mode} {rate:.3}/{d} old={old} joint_err={je:.2} {j} reads", win as i32) + &format!("={n}"));
                            }
                            let mut wrong: Vec<Vec<(f64, f64)>> = vec![subs[i].iter().rev().map(|&(a, b)| (dur - b, dur - a)).filter(|c| c.0 >= 0.0).collect()];
                            for (_, s) in subs.iter().enumerate().filter(|(j, _)| *j != i) {
                                for d in [0.0, 21.0, -57.0, 180.0, 400.0] {
                                    wrong.push(s.iter().map(|&(a, b)| (a + d, b + d)).filter(|c| c.0 >= 0.0).collect());
                                }
                            }
                            for w in &wrong {
                                let (plan, n, j) = solve(w);
                                let j = j.map_or("-".into(), |j| format!("{:.2} {:.2} {}/{}", j.z, j.gap, j.stable, j.windows));
                                rows.push(format!("WRONG {} {} {mode} - old={} joint_err=nan {j} reads={n}", names[i], win as i32, if plan.verified() { "FALSE" } else { "-" }));
                            }
                        }
                    }
                    rows
                })
            }).collect();
            jobs.into_iter().flat_map(|j| j.join().unwrap()).collect()
        });
        std::fs::write(dir.join("rows.txt"), rows.join("\n")).unwrap();
        println!("rows={}", rows.len());
    }

    /// The films of `vad_bench` with subtitles of another cut: how much of
    /// the dialogue ends up in place, and how often another film's subtitle
    /// is given one. Prints one row per case; `KS_CUTBENCH=<folder>`.
    #[test]
    #[ignore = "needs KS_CUTBENCH"]
    fn cut_bench() {
        let dir = std::path::PathBuf::from(std::env::var("KS_CUTBENCH").expect("KS_CUTBENCH"));
        let floats = |p: std::path::PathBuf| -> Vec<f32> { std::fs::read(p).unwrap().chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect() };
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()?.strip_suffix(".sil.f32").map(str::to_owned)).collect();
        names.sort();
        let subs: Vec<Vec<(f64, f64)>> = names.iter().map(|n| dialogue_spans(&crate::services::subtitle_extract::extract_doc_from_file(&dir.join(format!("{n}.srt")).to_string_lossy(), "", true).unwrap())).collect();
        // (share of the film, shift from there on: video time = subtitle time + shift)
        let cuts: [&[(f64, f64)]; 9] = [
            &[(0.0, -5.9), (0.25, -3.2), (0.5, -0.7), (0.75, -0.3)],
            &[(0.0, 0.0), (0.5, 12.0)],
            &[(0.0, 2.0), (0.33, -28.0), (0.66, -61.0)],
            &[(0.0, 1.0), (0.4, 6.0), (0.7, 3.0)],
            &[(0.0, 0.0), (0.2, -3.0)],
            &[(0.0, -20.0), (0.8, -12.0)],
            &[(0.0, 4.0), (0.3, 1.5), (0.45, 9.0), (0.6, 14.0), (0.85, 8.0)],
            &[(0.0, 0.0)],
            &[(0.0, -9.0)],
        ];
        let rows: Vec<String> = std::thread::scope(|sc| {
            let jobs: Vec<_> = (0..names.len()).flat_map(|i| [0, 1].map(|half| (i, half))).map(|(i, half)| {
                let (dir, subs, names, cuts) = (&dir, &subs, &names, &cuts);
                sc.spawn(move || {
                    let sil = floats(dir.join(format!("{}.sil.f32", names[i])));
                    let dur = sil.len() as f64 / 100.0;
                    let solve = |cues: &[(f64, f64)]| -> (SyncPlan, usize, String) {
                        let Some(mut p) = Probe::new_with(cues, dur, &[], Reach::Full, WIN_S, &[]) else { return (SyncPlan::unchanged(UnverifiedReason::NoReference, ""), 0, "-".into()) };
                        let mut early = None;
                        loop {
                            let Some(t) = p.next() else {
                                if p.narrow() || (p.can_extend() && !p.decided() && p.extend(dur * 0.1, EXTRA_WINDOWS)) { continue; }
                                break;
                            };
                            let a = (t * 100.0) as usize;
                            early = p.feed(Some((t, sil[a..(a + (WIN_S * 100.0) as usize).min(sil.len())].to_vec())));
                            if early.is_some() { break; }
                        }
                        let s = steps::solve(&p.evidence.windows).map_or("-".into(), |s| {
                            format!("odds={:.2} gain={:.2} part={:.2} lead={:.2} parts={}", s.odds, s.gain, s.parts.iter().map(|p| p.z).fold(f32::MAX, f32::min), s.parts.iter().map(|p| p.lead).fold(f32::MAX, f32::min), s.parts.len())
                        });
                        let n = p.tried().len();
                        (early.unwrap_or_else(|| p.finish()), n, s)
                    };
                    let mut rows = Vec::new();
                    if half == 0 {
                        for (c, cut) in cuts.iter().enumerate() {
                            let shift = |t: f64| cut.iter().rev().find(|p| p.0 * dur <= t).unwrap().1;
                            // A line inside material the other cut lacks is not in its subtitle.
                            let mut own: Vec<(f64, f64, f64)> = subs[i].iter().filter(|q| !cut.windows(2).any(|w| w[1].1 > w[0].1 && q.1 > w[1].0 * dur && q.0 < w[1].0 * dur + w[1].1 - w[0].1)).map(|&(a, b)| (a - shift(a), b - shift(a), a)).filter(|q| q.0 >= 0.0).collect();
                            own.sort_by(|a, b| a.0.total_cmp(&b.0));
                            let moved: Vec<(f64, f64)> = own.iter().map(|q| (q.0, q.1)).collect();
                            let (plan, n, s) = solve(&moved);
                            let good = own.iter().filter(|q| (mapped(&plan, q.0) - q.2).abs() <= 0.5).count() as f64 / own.len() as f64;
                            let before = own.iter().filter(|q| (q.0 - q.2).abs() <= 0.5).count() as f64 / own.len() as f64;
                            rows.push(format!("RIGHT {} cut{c} before={before:.2} after={good:.2} {} reads={n} {s}", names[i], plan.summary()));
                        }
                    } else {
                        let mut wrong: Vec<Vec<(f64, f64)>> = vec![subs[i].iter().rev().map(|&(a, b)| (dur - b, dur - a)).filter(|c| c.0 >= 0.0).collect()];
                        for (_, s) in subs.iter().enumerate().filter(|(j, _)| *j != i) {
                            for d in [0.0, 21.0, -57.0, 180.0, 400.0, -333.0, 755.0] {
                                wrong.push(s.iter().map(|&(a, b)| (a + d, b + d)).filter(|c| c.0 >= 0.0).collect());
                            }
                        }
                        for w in &wrong {
                            let (plan, n, s) = solve(w);
                            rows.push(format!("WRONG {} {} reads={n} {s}", names[i], if plan.verified() { format!("FALSE {}", plan.summary()) } else { "-".into() }));
                        }
                    }
                    rows
                })
            }).collect();
            jobs.into_iter().flat_map(|j| j.join().unwrap()).collect()
        });
        for r in &rows { println!("{r}"); }
    }

    #[test]
    fn failed_windows_return_read_failed_instead_of_insufficient_buffer() {
        let cues = synthetic_dialogue(7, 200, 1200.0);
        let mut ev = Evidence::new(&cues, 1200.0, 3);
        ev.record_failed();
        ev.record_failed();
        let plan = ev.finish();
        assert!(!plan.verified());
        assert_eq!(plan.unverified_reason(), Some(UnverifiedReason::ReadFailed));
        assert_ne!(plan.unverified_reason(), Some(UnverifiedReason::InsufficientBuffer));

        // Same through Probe::record_failed.
        let mut probe = Probe::new(&cues, 1200.0, &[], Reach::Full).expect("probe");
        let _ = probe.next();
        probe.record_failed();
        let _ = probe.next();
        probe.record_failed();
        let p = probe.finish();
        assert_eq!(p.unverified_reason(), Some(UnverifiedReason::ReadFailed));
        assert_ne!(p.unverified_reason(), Some(UnverifiedReason::InsufficientBuffer));

        // Without failed windows (e.g. silent/unbuffered), InsufficientBuffer stays intact.
        let ev_empty = Evidence::new(&cues, 1200.0, 3);
        assert_eq!(ev_empty.finish().unverified_reason(), Some(UnverifiedReason::InsufficientBuffer));
    }
}
