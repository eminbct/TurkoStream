//! Single-episode audio structure analysis, directly reusing Fusion's 8 kHz
//! stereo mid/side split and 20-band log-mel onset DSP (`fusion::sync`).
//!
//! Capabilities (zero ML dependency, zero extra network):
//! - Music vs dialogue scoring from stereo side/mid ratio (SMR), short-term
//!   energy stability, speech-band (~4 Hz) envelope modulation, and onset flux
//!   (gracefully degrades on mono).
//! - Audio Self-Similarity Novelty Curve (Foote checkerboard kernel on 0.5 s
//!   pooled log-mel vectors) + adaptive RMS drops: pinpoints structural music ↔
//!   dialogue boundaries even when there is no −50 dB silence (e.g. GoT S1E1).
//! - Standalone intro/outro music-block candidates (`Confidence::Medium`) and
//!   post-credits spoken-dialogue detection.

use std::process::Stdio;
use std::time::Duration;

use super::fingerprint::TIMELINE;
use super::segment::{Confidence, Kind, Segment, Source};
use crate::services::fusion::sync::{self, FRAME, RATE};
use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};

/// Analysis step in seconds (50 frames of Fusion's 10 ms log-mel hop).
pub const STEP: f64 = 0.5;
const SAMPLES_PER_STEP: usize = (RATE as f64 * STEP) as usize;
const BANDS: usize = 20;
/// Feature dimension for self-similarity novelty: 16 log-mel onset bands +
/// 4 acoustic-regime cues (SMR, stability, speech modulation, level).
pub const NOV_DIM: usize = 20;

/// Per-0.5 s acoustic summary.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameStats {
    pub t: f64,
    pub mid_db: f64,
    pub side_db: f64,
    /// Side / Mid RMS ratio (0 on mono, higher on wide stereo music).
    pub smr: f32,
    /// 0..=1 envelope smoothness (music = high, choppy speech with pauses = low).
    pub stability: f32,
    /// 0..=1 speech-rate (~3–6 Hz) modulation energy (dialogue = high).
    pub speech_mod: f32,
    /// Mean log-mel onset flux in this step.
    pub flux: f32,
    pub mono: bool,
}

impl FrameStats {
    /// Whether this step is effectively quiet.
    #[must_use]
    pub fn quiet(&self) -> bool {
        self.mid_db < -48.0
    }

    /// 0..=1 heuristic likelihood that this 0.5 s slice is sustained music
    /// (intro theme, anime OP/ED, closing score) rather than dialogue.
    #[must_use]
    pub fn music_score(&self) -> f32 {
        if self.quiet() {
            return 0.0;
        }
        let flux_n = (self.flux / 6.0).clamp(0.0, 1.0);
        let not_speech = (1.0 - self.speech_mod).clamp(0.0, 1.0);
        if self.mono {
            (0.45 * self.stability + 0.35 * not_speech + 0.20 * flux_n).clamp(0.0, 1.0)
        } else {
            let wide = ((self.smr - 0.12) / 0.45).clamp(0.0, 1.0);
            (0.40 * wide + 0.30 * self.stability + 0.20 * not_speech + 0.10 * flux_n).clamp(0.0, 1.0)
        }
    }

    /// 0..=1 heuristic likelihood of active spoken dialogue (centre-panned,
    /// choppy syllable/pause envelope).
    #[must_use]
    pub fn dialogue_score(&self) -> f32 {
        if self.mid_db < -42.0 {
            return 0.0;
        }
        let choppy = (1.0 - self.stability).clamp(0.0, 1.0);
        if self.mono {
            (0.55 * self.speech_mod + 0.45 * choppy).clamp(0.0, 1.0)
        } else {
            let centred = (1.0 - (self.smr / 0.35).clamp(0.0, 1.0)).clamp(0.0, 1.0);
            (0.40 * centred + 0.35 * self.speech_mod + 0.25 * choppy).clamp(0.0, 1.0)
        }
    }
}

/// Extract per-0.5 s `FrameStats` and 0.5 s pooled log-mel vectors from 8 kHz
/// `mid` and `side` PCM (anchored at `base_t`).
#[must_use]
#[cfg(test)]
pub fn analyse_pcm(mid: &[f32], side: &[f32], base_t: f64) -> (Vec<FrameStats>, Vec<[f32; BANDS]>) {
    analyse(mid, side, base_t, sync::features(mid))
}

pub fn analyse_window(path: &str, map: &str, mid: &[f32], side: &[f32], base_t: f64) -> (Vec<FrameStats>, Vec<[f32; BANDS]>) {
    analyse(mid, side, base_t, sync::prepared_features(path, map, base_t, sync::Mode::Mid, mid))
}

fn analyse(mid: &[f32], side: &[f32], base_t: f64, mel: sync::Feat) -> (Vec<FrameStats>, Vec<[f32; BANDS]>) {
    let n_steps = mid.len().min(side.len()) / SAMPLES_PER_STEP;
    if n_steps == 0 {
        return (Vec::new(), Vec::new());
    }
    let mono = sync::level_db(side) < -80.0;
    let frames_per_step = (STEP / FRAME).round() as usize;

    let mut stats = Vec::with_capacity(n_steps);
    let mut pooled = Vec::with_capacity(n_steps);

    for i in 0..n_steps {
        let a = i * SAMPLES_PER_STEP;
        let b = a + SAMPLES_PER_STEP;
        let m = &mid[a..b];
        let s = &side[a..b];
        let mid_db = sync::level_db(m);
        let side_db = sync::level_db(s);
        let rms_m = 10f64.powf(mid_db / 20.0);
        let rms_s = 10f64.powf(side_db / 20.0);
        let smr = if mono || rms_m < 1e-6 { 0.0 } else { (rms_s / rms_m) as f32 };

        // 25 ms sub-frame RMS envelope (20 sub-frames per 0.5 s): measures
        // pause choppiness (`stability`) and ~4 Hz syllable modulation.
        let sub = SAMPLES_PER_STEP / 20;
        let mut env = [0f32; 20];
        let mut mean_e = 0f32;
        for (k, e) in env.iter_mut().enumerate() {
            let sl = &m[k * sub..(k + 1) * sub];
            let v = (sl.iter().map(|x| x * x).sum::<f32>() / sub as f32).sqrt();
            *e = v;
            mean_e += v;
        }
        mean_e /= 20.0;
        let (stability, speech_mod) = if mean_e < 1e-5 {
            (0.0, 0.0)
        } else {
            let var: f32 = env.iter().map(|&v| (v - mean_e).powi(2)).sum::<f32>() / 20.0;
            let cv = var.sqrt() / mean_e;
            let stab = (1.0 - (cv / 1.1).clamp(0.0, 1.0)).clamp(0.0, 1.0);
            // 4 Hz modulation on a 40 Hz envelope = 2 cycles over 20 samples.
            let mut re = 0f32;
            let mut im = 0f32;
            for (k, &v) in env.iter().enumerate() {
                let d = v - mean_e;
                let ang = std::f32::consts::TAU * 2.0 * k as f32 / 20.0;
                re += d * ang.cos();
                im += d * ang.sin();
            }
            let mod4 = ((re * re + im * im).sqrt() / (10.0 * mean_e)).clamp(0.0, 1.0);
            (stab, mod4)
        };

        // Pool Fusion's 20-band log-mel onset rows (down-grouped into 16 bands)
        // plus 4 acoustic-regime features (SMR, stability, speech_mod, level) so
        // steady-state music vs choppy dialogue produce distinct SSM blocks even
        // when steady harmonic music has low frame-to-frame onset flux!
        let fa = i * frames_per_step;
        let fb = ((i + 1) * frames_per_step).min(mel.len());
        let mut vec20 = [0f32; NOV_DIM];
        let mut flux_sum = 0f32;
        let cnt = fb.saturating_sub(fa);
        if cnt > 0 {
            for row in &mel[fa..fb] {
                for (b, &v) in row.iter().enumerate() {
                    let slot = (b * 16) / BANDS;
                    vec20[slot] += v;
                    flux_sum += v;
                }
            }
            let inv = 1.0 / cnt as f32;
            for dst in &mut vec20[..16] {
                *dst *= inv;
            }
            flux_sum *= inv;
        }
        // Normalise onset sub-vector separately so regime cues carry balanced weight.
        let onset_norm = vec20[..16].iter().map(|v| v * v).sum::<f32>().sqrt();
        if onset_norm > 1e-6 {
            for v in &mut vec20[..16] {
                *v /= onset_norm;
            }
        }
        vec20[16] = (smr * 1.5).clamp(0.0, 1.5);
        vec20[17] = stability * 1.2;
        vec20[18] = speech_mod * 1.4;
        vec20[19] = ((mid_db + 60.0) / 60.0).clamp(0.0, 1.0) as f32;
        // L2-normalise for cosine self-similarity.
        let norm = vec20.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 1e-6 {
            for v in &mut vec20 {
                *v /= norm;
            }
        }
        pooled.push(vec20);
        stats.push(FrameStats { t: base_t + i as f64 * STEP, mid_db, side_db, smr, stability, speech_mod, flux: flux_sum, mono });
    }
    (stats, pooled)
}

fn cos(a: &[f32; BANDS], b: &[f32; BANDS]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Audio Self-Similarity Novelty Curve (Foote checkerboard kernel of half-width
/// `half` steps = `half * 0.5 s`). Spikes sharply at structural transitions
/// (dialogue ↔ theme music) even without silence.
#[must_use]
pub fn novelty_curve(pooled: &[[f32; BANDS]], base_t: f64, half: usize) -> Vec<(f64, f32)> {
    let n = pooled.len();
    if n < half * 2 + 1 || half == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n);
    let area = (half * half) as f32;
    for i in 0..n {
        if i < half || i + half >= n {
            out.push((base_t + i as f64 * STEP, 0.0));
            continue;
        }
        let mut same = 0f32;
        let mut cross = 0f32;
        for a in (i - half)..i {
            for b in (i - half)..i {
                same += cos(&pooled[a], &pooled[b]);
            }
            for b in i..(i + half) {
                cross += cos(&pooled[a], &pooled[b]);
            }
        }
        for a in i..(i + half) {
            for b in i..(i + half) {
                same += cos(&pooled[a], &pooled[b]);
            }
        }
        // Positive when each side is internally coherent and different from the other.
        let score = ((same / (2.0 * area)) - (cross / area)).max(0.0);
        out.push((base_t + i as f64 * STEP, score));
    }
    out
}

/// Add one analysed stretch to what is held: `stats` and `mel` stay paired
/// step for step and in time order whatever order the pieces arrive in (a
/// resume, a cache hole filled later), and a step already held is not added
/// twice.
pub fn merge_frames(stats: &mut Vec<FrameStats>, mel: &mut Vec<[f32; BANDS]>, new_stats: Vec<FrameStats>, new_mel: Vec<[f32; BANDS]>) {
    let held = stats.len().min(mel.len());
    stats.truncate(held);
    mel.truncate(held);
    let mut v: Vec<(FrameStats, [f32; BANDS])> = stats.drain(..).zip(mel.drain(..)).chain(new_stats.into_iter().zip(new_mel)).collect();
    v.sort_by(|a, b| a.0.t.total_cmp(&b.0.t));
    v.dedup_by(|later, kept| later.0.t - kept.0.t < STEP * 0.5);
    for (st, m) in v {
        stats.push(st);
        mel.push(m);
    }
}

/// `novelty_curve` over each contiguous stretch of `stats`/`mel` (paired,
/// time order) separately, timed by the steps' own times. A hole in what was
/// heard is not a transition, and the steps past it are not shifted back by
/// its length (the curve assumes one step every 0.5 s).
#[must_use]
pub fn novelty_runs(stats: &[FrameStats], mel: &[[f32; BANDS]], half: usize) -> Vec<(f64, f32)> {
    let n = stats.len().min(mel.len());
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && stats[j].t - stats[j - 1].t <= STEP * 1.5 {
            j += 1;
        }
        let curve = novelty_curve(&mel[i..j], stats[i].t, half);
        if curve.is_empty() {
            out.extend(stats[i..j].iter().map(|s| (s.t, 0.0)));
        } else {
            out.extend(curve.into_iter().zip(&stats[i..j]).map(|((_, v), s)| (s.t, v)));
        }
        i = j;
    }
    out
}

/// Strong acoustic transition timestamps: Foote novelty peaks AND adaptive
/// energy drops (>= 12 dB below the preceding 5 s median, catching fade-outs
/// that never hit −50 dB).
#[must_use]
pub fn boundary_peaks(stats: &[FrameStats], novelty: &[(f64, f32)]) -> Vec<f64> {
    let mut peaks = Vec::new();
    // 1. Local maxima of novelty curve above adaptive threshold.
    if novelty.len() >= 5 {
        let nonzero: Vec<f32> = novelty.iter().map(|(_, v)| *v).filter(|&v| v > 0.0).collect();
        if !nonzero.is_empty() {
            let mean = nonzero.iter().sum::<f32>() / nonzero.len() as f32;
            let thr = (mean * 1.45).max(0.14);
            for i in 2..novelty.len() - 2 {
                let (t, v) = novelty[i];
                if v >= thr && v >= novelty[i - 1].1 && v >= novelty[i + 1].1 && v > novelty[i - 2].1 && v >= novelty[i + 2].1 {
                    peaks.push(t);
                }
            }
        }
    }
    // 2. Adaptive level drop (>= 12 dB below prior 5 s median).
    if stats.len() >= 12 {
        for i in 10..stats.len() {
            let mut prev: Vec<f64> = stats[i - 10..i].iter().map(|s| s.mid_db).collect();
            prev.sort_by(f64::total_cmp);
            let med = prev[prev.len() / 2];
            if med > -32.0 && stats[i].mid_db <= med - 12.0 && stats[i - 1].mid_db > med - 10.0 {
                peaks.push(stats[i].t);
            }
        }
    }
    peaks.sort_by(f64::total_cmp);
    // Dedup peaks within 1.5 s.
    let mut out: Vec<f64> = Vec::new();
    for t in peaks {
        if out.last().is_none_or(|&p| t - p > 1.5) {
            out.push(t);
        }
    }
    out
}

/// Find sustained continuous music blocks (`min_len..=max_len` s) with low
/// spoken dialogue, snapped to nearby novelty boundaries (`±4 s`).
#[must_use]
pub fn find_music_runs(stats: &[FrameStats], peaks: &[f64], min_len: f64, max_len: f64) -> Vec<(f64, f64, f32)> {
    const MAX_GAP: f64 = 3.0;
    let mut runs: Vec<(f64, f64, f32, usize)> = Vec::new();
    let mut cur: Option<(f64, f64, f32, usize)> = None;
    let mut last_t = f64::NEG_INFINITY;
    for s in stats {
        let contiguous = s.t - last_t <= 2.0;
        last_t = s.t;
        let ms = s.music_score();
        let ds = s.dialogue_score();
        let is_music = ms >= 0.52 && ds <= 0.48;
        if let Some(c) = cur.as_mut() {
            if !contiguous || (!is_music && s.t - c.1 > MAX_GAP) {
                runs.push(*c);
                cur = None;
            }
        }
        if is_music {
            let r = cur.get_or_insert((s.t, s.t, 0.0, 0));
            r.1 = s.t + STEP;
            r.2 += ms;
            r.3 += 1;
        }
    }
    runs.extend(cur);
    let snap = |edge: f64| -> f64 {
        peaks
            .iter()
            .copied()
            .filter(|&p| (p - edge).abs() <= 4.0)
            .min_by(|a, b| (a - edge).abs().total_cmp(&(b - edge).abs()))
            .unwrap_or(edge)
    };
    runs.into_iter()
        .filter_map(|(a, b, sum, n)| {
            let (sa, sb) = (snap(a), snap(b));
            let len = sb - sa;
            if n == 0 || !(min_len..=max_len).contains(&len) {
                return None;
            }
            Some((sa, sb, sum / n as f32))
        })
        .collect()
}

/// Single-episode intro candidate from head audio alone: sustained music run
/// with strong start/end novelty boundaries (anime ~90 s prior boosted).
/// Always `Confidence::Medium`, and never a segment by itself: `segment::merge`
/// uses it only to back or bound an intro that another source found.
#[must_use]
pub fn detect_intro(stats: &[FrameStats], peaks: &[f64], anime: bool, duration: f64, content: &str, version: &str) -> Option<Segment> {
    let min_len = if anime { 60.0 } else { 20.0 };
    let max_len = if anime { 120.0 } else { 180.0 };
    let runs = find_music_runs(stats, peaks, min_len, max_len);
    let best = runs
        .into_iter()
        .filter(|(a, b, score)| {
            // Require at least one acoustic transition boundary at start or end
            // so a long instrumental action scene is not mistaken for an intro.
            let near_start = peaks.iter().any(|&p| (p - *a).abs() <= 4.0);
            let near_end = peaks.iter().any(|&p| (p - *b).abs() <= 4.0);
            *score >= 0.58 && (near_start || near_end)
        })
        .max_by(|a, b| {
            let score = |(s, e, sc): &(f64, f64, f32)| {
                let len = e - s;
                let prior = if anime && (80.0..=98.0).contains(&len) { 0.25 } else if (30.0..=110.0).contains(&len) { 0.08 } else { 0.0 };
                *sc + prior
            };
            score(a).total_cmp(&score(b))
        })?;
    Some(Segment {
        kind: Kind::Intro,
        start: best.0.max(0.0),
        end: best.1.min(duration),
        source: Source::AudioVisual,
        confidence: Confidence::Medium,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end: true,
    })
}

/// Single-episode outro candidate from tail music (useful for anime EDs and
/// styled/animated outros where visual rolling text may be absent). Always
/// `Confidence::Medium`; checks for returning spoken dialogue (`PostCredits`).
#[must_use]
pub fn detect_outro(stats: &[FrameStats], peaks: &[f64], anime: bool, duration: f64, content: &str, version: &str) -> Vec<Segment> {
    let min_len = if anime { 60.0 } else { 25.0 };
    // Long film/drama credits run well past 5 min (the tail window reaches 15).
    let max_len = 900.0;
    let runs = find_music_runs(stats, peaks, min_len, max_len);
    // The end is seen only when the music stops inside what was heard, or the
    // analysis reached the end of the file; a run cut by the edge of an
    // unfinished tail scan has an implied end.
    let heard_to = stats.last().map_or(0.0, |x| x.t + STEP);
    let Some((s, e, _)) = runs
        .into_iter()
        .filter(|(_, _, sc)| *sc >= 0.58)
        .max_by(|a, b| {
            let score = |(s, e, sc): &(f64, f64, f32)| {
                let len = e - s;
                let prior = if anime && (80.0..=98.0).contains(&len) { 0.25 } else { 0.0 };
                *sc + prior
            };
            score(a).total_cmp(&score(b))
        })
    else {
        return Vec::new();
    };
    let mut out = vec![Segment {
        kind: Kind::Outro,
        start: s.max(0.0),
        end: e.min(duration),
        source: Source::AudioVisual,
        confidence: Confidence::Medium,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end: e <= heard_to - 3.0 || heard_to >= duration - 3.0,
    }];
    if let Some(post) = dialogue_after(stats, e + 1.0) {
        out.push(Segment {
            kind: Kind::PostCredits,
            start: post,
            end: duration,
            source: Source::AudioVisual,
            confidence: Confidence::Medium,
            content: content.to_owned(),
            version: version.to_owned(),
            duration,
            audio: String::new(),
            duration_checked: true,
            explicit_end: false,
        });
    }
    out
}

/// Earliest time at or after `from` where sustained spoken dialogue (`>= 4 s`)
/// returns in the audio track — protects post-credits scenes even without subs.
#[must_use]
pub fn dialogue_after(stats: &[FrameStats], from: f64) -> Option<f64> {
    let mut run_start = None;
    let mut last = f64::NEG_INFINITY;
    for s in stats.iter().filter(|s| s.t >= from) {
        if s.t - last > STEP * 1.5 {
            run_start = None;
        }
        last = s.t;
        if s.dialogue_score() >= 0.60 && s.music_score() < 0.48 {
            let a = *run_start.get_or_insert(s.t);
            if s.t + STEP - a >= 4.0 {
                return Some(a);
            }
        } else {
            run_start = None;
        }
    }
    None
}

/// Share of `[a, b]`'s heard steps that are spoken dialogue: credits are
/// music or silence, a still story scene talks.
#[must_use]
pub fn dialogue_share(stats: &[FrameStats], a: f64, b: f64) -> Option<f32> {
    let v: Vec<&FrameStats> = stats.iter().filter(|s| s.t >= a && s.t < b).collect();
    if v.len() < 8 {
        return None;
    }
    Some(v.iter().filter(|s| s.dialogue_score() >= 0.60 && s.music_score() < 0.48).count() as f32 / v.len() as f32)
}

/// Decode stereo 8 kHz PCM (`mid`, `side`) from a local file or dumped slice.
/// Single thread, below-normal priority, nothing written to disk.
pub async fn decode_stereo(path: &str, start: Option<f64>, len: f64, concat: bool, audio_stream: Option<&str>) -> Result<(Vec<f32>, Vec<f32>), String> {
    super::fingerprint::not_web(path)?;
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let mut c = cmd(&ff);
    c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-loglevel", "error"]);
    if concat {
        c.args(["-copyts", "-f", "concat", "-safe", "0", "-i", path]);
    } else {
        if let Some(s) = start.filter(|&x| x > 0.0) {
            c.args(["-ss", &format!("{s:.3}")]);
        }
        c.args(["-t", &format!("{len:.3}"), "-i", path]);
    }
    let map = audio_stream.unwrap_or("0:a:0");
    let af = if concat {
        format!("{TIMELINE},aformat=channel_layouts=stereo")
    } else {
        "aformat=channel_layouts=stereo".to_owned()
    };
    c.args(["-map", map, "-vn", "-sn", "-dn", "-af", &af, "-ar", &RATE.to_string(), "-t", &format!("{len:.3}"), "-f", "f32le", "-threads", "1", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs_f64(20.0 + len / 3.0), c.output())
        .await
        .map_err(|_| "ses analiz zaman aşımı")?
        .map_err(|e| e.to_string())?;
    if out.stdout.len() < SAMPLES_PER_STEP * 8 {
        return Err("ses çok kısa veya yok".into());
    }
    let n = out.stdout.len() / 8;
    let (mut mid, mut side) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for fr in out.stdout.chunks_exact(8) {
        let l = f32::from_le_bytes([fr[0], fr[1], fr[2], fr[3]]);
        let r = f32::from_le_bytes([fr[4], fr[5], fr[6], fr[7]]);
        mid.push(0.5 * (l + r));
        side.push(0.5 * (l - r));
    }
    Ok((mid, side))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthesise wide stereo music (rich harmonics, steady envelope).
    fn synth_music(secs: f64) -> (Vec<f32>, Vec<f32>) {
        let n = (secs * f64::from(RATE)) as usize;
        let (mut m, mut s) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let l = 0.25 * (std::f32::consts::TAU * 220.0 * t).sin() + 0.18 * (std::f32::consts::TAU * 440.0 * t).sin() + 0.12 * (std::f32::consts::TAU * 660.0 * t).sin();
            let r = 0.25 * (std::f32::consts::TAU * 277.0 * t).sin() + 0.18 * (std::f32::consts::TAU * 554.0 * t).sin() - 0.12 * (std::f32::consts::TAU * 330.0 * t).sin();
            m.push(0.5 * (l + r));
            s.push(0.5 * (l - r));
        }
        (m, s)
    }

    /// Synthesise centre-panned choppy dialogue (4 Hz syllable bursts, zero side).
    fn synth_dialogue(secs: f64) -> (Vec<f32>, Vec<f32>) {
        let n = (secs * f64::from(RATE)) as usize;
        let (mut m, mut s) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            // 4 Hz bursts with silent gaps between words.
            let burst = if (t * 4.0).fract() < 0.45 { 1.0 } else { 0.0 };
            let voice = burst * (0.28 * (std::f32::consts::TAU * 180.0 * t).sin() + 0.15 * (std::f32::consts::TAU * 920.0 * t).sin());
            m.push(voice);
            s.push(0.0);
        }
        (m, s)
    }

    #[test]
    fn music_and_dialogue_separate_and_novelty_finds_continuous_transition() {
        // 20 s dialogue -> 40 s continuous music -> 20 s dialogue (NO silence gap!)
        let (d1m, d1s) = synth_dialogue(20.0);
        let (mm, ms) = synth_music(40.0);
        let (d2m, d2s) = synth_dialogue(20.0);
        let mid: Vec<f32> = [d1m, mm, d2m].concat();
        let side: Vec<f32> = [d1s, ms, d2s].concat();
        let (stats, pooled) = analyse_pcm(&mid, &side, 0.0);
        let nov = novelty_curve(&pooled, 0.0, 10);
        let peaks = boundary_peaks(&stats, &nov);

        // Music scores high in [22..58], dialogue high in [2..18] and [62..78].
        let music_avg: f32 = stats.iter().filter(|s| (22.0..58.0).contains(&s.t)).map(FrameStats::music_score).sum::<f32>() / 72.0;
        let dlg_avg: f32 = stats.iter().filter(|s| (2.0..18.0).contains(&s.t)).map(FrameStats::dialogue_score).sum::<f32>() / 32.0;
        assert!(music_avg > 0.65, "music_avg={music_avg}");
        assert!(dlg_avg > 0.60, "dlg_avg={dlg_avg}");

        // Novelty detects transitions near 20 s and 60 s despite zero silence!
        assert!(peaks.iter().any(|&p| (p - 20.0).abs() <= 3.0), "peaks={peaks:?}");
        assert!(peaks.iter().any(|&p| (p - 60.0).abs() <= 3.0), "peaks={peaks:?}");

        let intro = detect_intro(&stats, &peaks, false, 1400.0, "c", "v").expect("standalone intro");
        assert!((intro.start - 20.0).abs() <= 4.0 && (intro.end - 60.0).abs() <= 4.0, "{intro:?}");
        assert_eq!(intro.confidence, Confidence::Medium);
        assert!(dialogue_after(&stats, 60.0).is_some_and(|t| (t - 60.0).abs() <= 3.0));
    }

    #[test]
    fn late_intro_from_out_of_order_pieces_with_a_gap() {
        // Cache pieces arrive late-first: [600, 680] (dialogue, music, dialogue),
        // then [0, 60] dialogue, then an overlapping repeat of [660, 680].
        let (d1m, d1s) = synth_dialogue(20.0);
        let (mm, ms) = synth_music(40.0);
        let (d2m, d2s) = synth_dialogue(20.0);
        let (late, late_mel) = analyse_pcm(&[d1m, mm, d2m.clone()].concat(), &[d1s, ms, d2s.clone()].concat(), 600.0);
        let (em, es) = synth_dialogue(60.0);
        let (early, early_mel) = analyse_pcm(&em, &es, 0.0);
        let (rep, rep_mel) = analyse_pcm(&d2m, &d2s, 660.0);
        let (mut st, mut mel) = (Vec::new(), Vec::new());
        merge_frames(&mut st, &mut mel, late, late_mel);
        merge_frames(&mut st, &mut mel, early, early_mel);
        let n = st.len();
        merge_frames(&mut st, &mut mel, rep, rep_mel);
        assert_eq!(st.len(), n, "overlap deduplicated");
        assert_eq!(st.len(), mel.len());
        assert!(st.windows(2).all(|w| w[1].t > w[0].t), "sorted");
        // Every mel row still belongs to its own frame: music rows only in the music.
        let loud = |m: &[f32; BANDS]| m.iter().sum::<f32>();
        let music_mel = st.iter().zip(&mel).filter(|(x, _)| (625.0..655.0).contains(&x.t)).map(|(_, m)| loud(m)).sum::<f32>() / 60.0;
        let early_mel_avg = st.iter().zip(&mel).filter(|(x, _)| x.t < 60.0).map(|(_, m)| loud(m)).sum::<f32>() / 120.0;
        assert!((music_mel - early_mel_avg).abs() > 1e-3, "mel follows its frame");
        let nov = novelty_runs(&st, &mel, 10);
        assert_eq!(nov.len(), st.len());
        // No peak in the 60..600 hole, the transitions land on their real time.
        let peaks = boundary_peaks(&st, &nov);
        assert!(peaks.iter().all(|p| !(62.0..598.0).contains(p)), "peaks={peaks:?}");
        assert!(peaks.iter().any(|&p| (p - 620.0).abs() <= 3.0), "peaks={peaks:?}");
        assert!(peaks.iter().any(|&p| (p - 660.0).abs() <= 3.0), "peaks={peaks:?}");
        let intro = detect_intro(&st, &peaks, false, 2700.0, "c", "v").expect("late intro");
        assert!((intro.start - 620.0).abs() <= 4.0 && (intro.end - 660.0).abs() <= 4.0, "{intro:?}");
        // The gap never joins two runs of dialogue into one.
        assert!(dialogue_share(&st, 0.0, 60.0).is_some_and(|d| d > 0.5));
        assert!(dialogue_share(&st, 625.0, 655.0).is_some_and(|d| d < 0.2));
    }

    #[test]
    fn outro_end_is_explicit_only_when_heard_past_it() {
        let d = 1500.0;
        let (d1m, d1s) = synth_dialogue(20.0);
        let (mm, ms) = synth_music(60.0);
        let (d2m, d2s) = synth_dialogue(20.0);
        // Music still playing where the heard audio stops: the end is implied.
        let (st, mel) = analyse_pcm(&[d1m.clone(), mm.clone()].concat(), &[d1s.clone(), ms.clone()].concat(), 1300.0);
        let nov = novelty_runs(&st, &mel, 10);
        let o = detect_outro(&st, &boundary_peaks(&st, &nov), false, d, "c", "v");
        let o = o.iter().find(|x| x.kind == Kind::Outro).expect("music outro");
        assert!(!o.explicit_end, "{o:?}");
        // Dialogue heard after the music: the end is given.
        let (st, mel) = analyse_pcm(&[d1m, mm, d2m].concat(), &[d1s, ms, d2s].concat(), 1300.0);
        let nov = novelty_runs(&st, &mel, 10);
        let o = detect_outro(&st, &boundary_peaks(&st, &nov), false, d, "c", "v");
        let o = o.iter().find(|x| x.kind == Kind::Outro).expect("music outro");
        assert!(o.explicit_end && (o.end - 1380.0).abs() <= 4.0, "{o:?}");
    }

    #[test]
    fn mono_still_separates_steady_music_from_choppy_speech() {
        let (mm, _) = synth_music(30.0);
        let (dm, _) = synth_dialogue(30.0);
        let zeros = vec![0.0; mm.len()];
        let (ms, _) = analyse_pcm(&mm, &zeros, 0.0);
        let (ds, _) = analyse_pcm(&dm, &zeros, 0.0);
        assert!(ms[10].mono && ds[10].mono);
        assert!(ms[10].music_score() > ds[10].music_score() + 0.25, "m={} d={}", ms[10].music_score(), ds[10].music_score());
    }
}
