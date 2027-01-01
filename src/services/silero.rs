//! Speech probability of short audio windows: Silero VAD v5 (16 kHz branch),
//! plain Rust inference, no runtime library. The energy/centre heuristic it
//! replaces for subtitle sync cannot tell dialogue from a loud score.
//!
//! Ported from NuvioDesktop `SileroVad.kt` (GPL-3.0, commit 92357078); weights
//! converted from the official ONNX export (MIT, Silero Team). See
//! `THIRD_PARTY.md`.

use rustfft::{num_complex::Complex, FftPlanner};
use std::sync::OnceLock;

static WEIGHTS: &[u8] = include_bytes!("../../assets/silero/silero_vad_v5_16k.bin");

/// Samples per step at 16 kHz (32 ms).
const CHUNK: usize = 512;
const CONTEXT: usize = 64;
const PADDED: usize = CONTEXT + CHUNK + 64;
const FFT: usize = 256;
const FFT_HOP: usize = 128;
const BINS: usize = FFT / 2 + 1;
const FRAMES: usize = (PADDED - FFT) / FFT_HOP + 1;
const HIDDEN: usize = 128;

struct Net {
    enc: [(Vec<f32>, Vec<f32>); 4],
    /// `[4 * HIDDEN][input | hidden]`, gates in the order i, f, g, o.
    lstm: Vec<f32>,
    lstm_bias: Vec<f32>,
    dec: Vec<f32>,
    dec_bias: f32,
}

fn half(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (e, m) = (i32::from((h >> 10) & 0x1f), f32::from(h & 0x3ff));
    match e {
        0 => sign * m * 2f32.powi(-24),
        _ => sign * (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

fn parse(bytes: &[u8]) -> Option<Net> {
    let mut rest = bytes.strip_prefix(b"NSVAD16\0")?;
    let int = |rest: &mut &[u8]| -> Option<usize> {
        let (a, b) = rest.split_first_chunk::<4>()?;
        *rest = b;
        Some(u32::from_le_bytes(*a) as usize)
    };
    if int(&mut rest)? != 14 {
        return None;
    }
    let mut t: Vec<Vec<f32>> = Vec::with_capacity(14);
    for want in [128 * BINS * 3, 128, 64 * 128 * 3, 64, 64 * 64 * 3, 64, 128 * 64 * 3, 128, 512 * 128, 512 * 128, 512, 512, 128, 1] {
        let n = int(&mut rest)?;
        if n != want || rest.len() < n * 2 {
            return None;
        }
        let (a, b) = rest.split_at(n * 2);
        rest = b;
        t.push(a.chunks_exact(2).map(|c| half(u16::from_le_bytes([c[0], c[1]]))).collect());
    }
    let mut lstm = Vec::with_capacity(512 * 256);
    for g in 0..512 {
        lstm.extend_from_slice(&t[8][g * 128..][..128]);
        lstm.extend_from_slice(&t[9][g * 128..][..128]);
    }
    let lstm_bias = t[10].iter().zip(&t[11]).map(|(a, b)| a + b).collect();
    let dec_bias = t[13][0];
    let dec = t.swap_remove(12);
    let mut t = t.into_iter();
    let mut pair = || Some((t.next()?, t.next()?));
    Some(Net { enc: [pair()?, pair()?, pair()?, pair()?], lstm, lstm_bias, dec, dec_bias })
}

fn net() -> Option<&'static Net> {
    static N: OnceLock<Option<Net>> = OnceLock::new();
    N.get_or_init(|| parse(WEIGHTS)).as_ref()
}

/// Eight independent sums, so the compiler can use vector registers.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0.0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca.remainder().iter().zip(cb.remainder()).map(|(x, y)| x * y).sum();
    for (x, y) in ca.zip(cb) {
        for k in 0..8 {
            s[k] += x[k] * y[k];
        }
    }
    s.iter().sum::<f32>() + tail
}

/// Kernel 3, padding 1, ReLU. `input`/result are `[channel * len + t]`.
fn conv(input: &[f32], channels: usize, stride: usize, (w, bias): &(Vec<f32>, Vec<f32>)) -> Vec<f32> {
    let len = input.len() / channels;
    let out_len = (len - 1) / stride + 1;
    let width = channels * 3;
    let mut out = vec![0.0; bias.len() * out_len];
    let mut col = vec![0.0f32; width];
    for t in 0..out_len {
        let c = t * stride;
        for (row, k) in input.chunks_exact(len).zip(col.chunks_exact_mut(3)) {
            k[0] = if c > 0 { row[c - 1] } else { 0.0 };
            k[1] = row[c];
            k[2] = row.get(c + 1).copied().unwrap_or(0.0);
        }
        for (o, b) in bias.iter().enumerate() {
            out[o * out_len + t] = (b + dot(&w[o * width..][..width], &col)).max(0.0);
        }
    }
    out
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// Speech probability of every whole 32 ms of 16 kHz mono audio.
fn run(net: &Net, pcm: &[f32]) -> Vec<f32> {
    let fft = FftPlanner::<f32>::new().plan_fft_forward(FFT);
    let hann: Vec<f32> = (0..FFT).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos()).collect();
    let mut scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
    let mut buf = vec![Complex::default(); FFT];
    let mut padded = vec![0.0f32; PADDED];
    let mut mag = vec![0.0f32; BINS * FRAMES];
    let mut state = vec![0.0f32; HIDDEN * 2]; // encoder output | hidden
    let mut cell = vec![0.0f32; HIDDEN];
    let mut gates = vec![0.0f32; 4 * HIDDEN];
    let mut out = Vec::with_capacity(pcm.len() / CHUNK);
    for chunk in pcm.chunks_exact(CHUNK) {
        padded.copy_within(CHUNK..CHUNK + CONTEXT, 0);
        padded[CONTEXT..CONTEXT + CHUNK].copy_from_slice(chunk);
        // The exported model reflects the right edge.
        let end = CONTEXT + CHUNK;
        for j in 0..PADDED - end {
            padded[end + j] = padded[end - 2 - j];
        }
        for f in 0..FRAMES {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = Complex::new(padded[f * FFT_HOP + i] * hann[i], 0.0);
            }
            fft.process_with_scratch(&mut buf, &mut scratch);
            for (k, b) in buf[..BINS].iter().enumerate() {
                mag[k * FRAMES + f] = b.norm();
            }
        }
        let x = conv(&mag, BINS, 1, &net.enc[0]);
        let x = conv(&x, 128, 2, &net.enc[1]);
        let x = conv(&x, 64, 2, &net.enc[2]);
        let x = conv(&x, 64, 1, &net.enc[3]);
        state[..HIDDEN].copy_from_slice(&x);
        for (g, v) in gates.iter_mut().enumerate() {
            *v = net.lstm_bias[g] + dot(&net.lstm[g * 2 * HIDDEN..][..2 * HIDDEN], &state);
        }
        let mut logit = net.dec_bias;
        for j in 0..HIDDEN {
            cell[j] = sigmoid(gates[HIDDEN + j]) * cell[j] + sigmoid(gates[j]) * gates[2 * HIDDEN + j].tanh();
            let h = sigmoid(gates[3 * HIDDEN + j]) * cell[j].tanh();
            state[HIDDEN + j] = h;
            logit += net.dec[j] * h.max(0.0);
        }
        out.push(sigmoid(logit));
    }
    out
}

/// 8 kHz → 16 kHz: the missing samples from a windowed-sinc half-band filter.
fn upsample(pcm: &[f32]) -> Vec<f32> {
    const HALF: usize = 8;
    let taps: Vec<f32> = (0..HALF)
        .map(|i| {
            let x = i as f32 + 0.5;
            let w = 0.5 + 0.5 * (std::f32::consts::PI * x / HALF as f32).cos();
            (std::f32::consts::PI * x).sin() / (std::f32::consts::PI * x) * w
        })
        .collect();
    let at = |i: isize| usize::try_from(i).ok().and_then(|i| pcm.get(i)).copied().unwrap_or(0.0);
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for i in 0..pcm.len() as isize {
        out.push(at(i));
        out.push(taps.iter().enumerate().map(|(k, w)| w * (at(i - k as isize) + at(i + 1 + k as isize))).sum());
    }
    out
}

/// Speech probability on the sync engine's grid: one value per 10 ms frame of
/// 8 kHz audio, each centred 16 ms after its start. `None`: unusable weights
/// or too little audio.
pub fn speech_frames(pcm_8k: &[f32]) -> Option<Vec<f32>> {
    speech_frames_16k(&upsample(pcm_8k))
}

/// Native mono input. One recurrent pass over consecutive 512-sample
/// chunks, interpolated onto the same 10 ms grid as the legacy adapter.
pub fn speech_frames_16k(pcm_16k: &[f32]) -> Option<Vec<f32>> {
    let probs = run(net()?, pcm_16k);
    let last = probs.len().checked_sub(1)?;
    let frames = pcm_16k.len().checked_sub(CHUNK)? / 160 + 1;
    Some(
        (0..frames)
            .map(|f| {
                let x = f as f32 * 10.0 / 32.0;
                let i = (x as usize).min(last);
                let (a, b) = (probs[i], probs[(i + 1).min(last)]);
                a + (b - a) * (x - i as f32).clamp(0.0, 1.0)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_grid_tracks_one_recurrent_pass() {
        assert!(speech_frames_16k(&[0.; CHUNK - 1]).is_none());
        let pcm: Vec<_> = (0..6 * CHUNK).map(|i| (i as f32 * 1.89).sin() * 0.1).collect();
        let raw = run(net().unwrap(), &pcm);
        let grid = speech_frames_16k(&pcm).unwrap();
        assert_eq!(grid.len(), 17);
        assert_eq!(grid[0], raw[0]);
        assert_eq!(grid[16], raw[5]);
        assert!((grid[1] - (raw[1] - raw[0]).mul_add(0.3125, raw[0])).abs() < 1e-6);
    }

    #[test]
    fn weights_load_and_noise_or_silence_is_no_speech() {
        let n = net().expect("bundled weights");
        assert_eq!(n.enc[0].0.len(), 128 * 129 * 3);
        assert!(parse(&WEIGHTS[..WEIGHTS.len() - 1]).is_none(), "truncated weights are refused");
        assert!((half(0x3c00) - 1.0).abs() < 1e-6 && (half(0xc000) + 2.0).abs() < 1e-6);
        assert!(speech_frames(&[0.0; 100]).is_none());
        let mut s = 7u32;
        let noise: Vec<f32> = (0..16_000 * 4).map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 16) as f32 / 65_536.0 * 0.1 - 0.05
        }).collect();
        for pcm in [vec![0.0f32; 32_000], noise] {
            let p = speech_frames(&pcm).unwrap();
            assert_eq!(p.len(), (pcm.len() - 256) / 80 + 1);
            assert!(p.iter().all(|v| (0.0..=1.0).contains(v)));
            assert!(p[100..].iter().sum::<f32>() / ((p.len() - 100) as f32) < 0.2);
        }
    }
}
