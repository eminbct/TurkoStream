//! Single-episode visual analysis: no database, no chapter, no sibling needed.
//!
//! Small RGB frames (decoded at low priority on CPU from what mpv already
//! buffered — zero GPU readback) are reduced to page facts inspired by
//! intro-skipper 12.0 (GPL-3.0; `PageFacts`, `KeyframeVisualTraits`,
//! `CardRunFinder`, `CutStart`, `CreditsCandidateCombiner`; original Rust
//! implementation):
//! - Classic dark roll credits (`lettered`, `rolling`) and flat cards (`card_like`),
//! - Coloured credit cards (`colored_card`: uniform vivid backdrop + sharp text),
//! - Moving-scene overlay credits (`overlay_rolling`, `overlay_card`: chroma-neutral
//!   high-contrast text strokes over colourful moving video — anime ED, Turkish TV),
//! - Split-screen / PiP credits (`pip`: independent vertical strips + bottom band),
//! - Fusion 736-bit perceptual fingerprints (`fusion::visual::features`) on an
//!   in-memory 16×16 luma downsample for shot-cut detection (CutStart snapping
//!   and rapid-montage recap detection),
//! - Two-tier 4K decoding (`decode_keyframes` I-frame scout + `decode` 2 fps confirm)
//!   and gap-advancing cache slice planning (`next_slice`) so 4K remuxes and seeks
//!   never stall on evicted back-buffer timestamps.

use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use super::segment::{Confidence, Kind, Segment, Source};
use super::stream::CacheState;
use crate::services::fusion::visual::{self as fvis, Feat as Fp736};
use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};

/// Analysis frame size: enough for credit text lines, tiny to process.
pub const W: usize = 192;
pub const H: usize = 108;
/// Frames per second analysed in dense/confirm mode.
pub const FPS: f64 = 2.0;
/// Bit-rate threshold (bytes/s) above which 4K keyframe scouting is used first (~32 Mbps).
pub const HI_RATE_BPS: f64 = 4.0 * 1024.0 * 1024.0;

/// Previous-frame state carried between consecutive `facts` calls.
#[derive(Clone, Debug)]
pub struct Prev {
    pub luma: Vec<u8>,
    pub rows: Vec<f32>,
    pub strips: [Vec<f32>; 3],
    pub bright_rows: Vec<f32>,
    pub fp: Fp736,
}

/// What one frame shows, reduced to numbers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    pub t: f64,
    pub ymin: u8,
    pub y10: u8,
    pub y90: u8,
    pub ymax: u8,
    /// Share of pixels with luma < 32.
    pub pblack: f32,
    /// Mean of max(rgb) - min(rgb), 0–255.
    pub sat: f32,
    /// Share of pixels on a strong horizontal luma step (text strokes).
    pub edges: f32,
    /// Mean absolute luma change from the previous frame, 0–255.
    pub motion: f32,
    /// Upward roll from the previous frame in rows (+ = content moves up),
    /// and how well the shifted profiles agree (0–1).
    pub dy: i32,
    pub corr: f32,
    /// Split-screen / PiP zone detected (one vertical strip or bottom band
    /// shows dark/card/scrolling credits while another zone may show live video).
    #[serde(default)]
    pub pip: bool,
    /// Share of pixels on bright chroma-neutral sharp text strokes (survives
    /// over colourful moving scenes).
    #[serde(default)]
    pub bright_edges: f32,
    /// Fraction of image rows that hold bright text strokes (banded = 0.05..0.68).
    #[serde(default)]
    pub bright_row_share: f32,
    /// Vertical shift and correlation of the bright-text row profile.
    #[serde(default)]
    pub overlay_dy: i32,
    #[serde(default)]
    pub overlay_corr: f32,
    /// Normalized Hamming distance (0..=1) of Fusion's 736-bit perceptual
    /// fingerprint from the previous frame (shot-cut detector).
    #[serde(default)]
    pub cut_diff: f32,
}

impl Facts {
    /// Near-solid black (fade, card change).
    #[must_use]
    pub fn black(&self) -> bool {
        self.pblack > 0.97 && self.ymax < 48
    }

    /// A dark, low-colour scene (night shot): not text even if it has edges.
    fn dark_scene(&self) -> bool {
        self.ymax < 200 && self.sat >= 1.0 && self.sat <= 8.0 && self.edges < 0.01
    }

    /// Light text on a dark page (roll or card credits): dark background,
    /// bright strokes, little colour, a sparse set of sharp edges.
    #[must_use]
    pub fn lettered(&self) -> bool {
        !self.dark_scene() && (self.y10 < 40 || self.pblack > 0.55) && self.ymax >= 150 && i32::from(self.ymax) - i32::from(self.y10) >= 60 && self.sat < 40.0 && (0.004..0.30).contains(&self.edges)
    }

    /// intro-skipper's card: one flat background colour with a few strong
    /// marks on it (dark text on light, or light on dark), not solid white.
    #[must_use]
    pub fn card_like(&self) -> bool {
        let flat = i32::from(self.y90) - i32::from(self.y10) <= 8;
        let marks = (i32::from(self.ymax) - i32::from(self.y90)).max(i32::from(self.y10) - i32::from(self.ymin)) >= 60;
        let solid_white = self.y10 > 235;
        flat && marks && !solid_white && self.sat < 96.0 && self.edges >= 0.002
    }

    /// Vivid/coloured uniform credit card (e.g. red/blue/gold branded end card
    /// with sharp lettering, low frame-to-frame motion).
    #[must_use]
    pub fn colored_card(&self) -> bool {
        let flat = i32::from(self.y90) - i32::from(self.y10) <= 12;
        let marks = (i32::from(self.ymax) - i32::from(self.y90)).max(i32::from(self.y10) - i32::from(self.ymin)) >= 60;
        let solid_white = self.y10 > 235;
        flat && marks && !solid_white && self.sat >= 96.0 && (0.003..0.28).contains(&self.edges) && self.motion <= 2.5
    }

    /// A steady vertical roll between this frame and the previous one. Either
    /// sign: evenly spaced credit lines alias at 2 fps, so an upward roll can
    /// read as a smaller downward one.
    #[must_use]
    pub fn rolling(&self) -> bool {
        self.dy != 0 && self.dy.abs() <= 14 && self.corr >= 0.55
    }

    /// Scrolling bright/chroma-neutral text overlaid on a colourful or moving
    /// scene (anime ED, styled TV/Netflix/Turkish ending credits).
    #[must_use]
    pub fn overlay_rolling(&self) -> bool {
        self.overlay_dy != 0 && self.overlay_dy.abs() <= 14 && self.overlay_corr >= 0.52 && (0.0025..0.25).contains(&self.bright_edges)
    }

    /// Static/fading bright text block overlaid on a colourful/moving scene
    /// (e.g. anime ED / Turkish drama cast credits over ending artwork).
    #[must_use]
    pub fn overlay_card(&self) -> bool {
        self.overlay_dy == 0 && self.overlay_corr >= 0.72 && (0.003..0.22).contains(&self.bright_edges) && (0.06..=0.68).contains(&self.bright_row_share)
    }

    /// Any overlaid/styled credit signal on a non-black scene.
    #[must_use]
    pub fn overlay(&self) -> bool {
        self.overlay_rolling() || self.overlay_card()
    }

    /// Part of a credits run: text page, card, coloured card, roll, PiP, or
    /// moving-scene overlay. Black frames are neutral (between cards).
    #[must_use]
    pub fn credit(&self) -> bool {
        self.lettered()
            || self.card_like()
            || self.colored_card()
            || (self.rolling() && self.edges >= 0.004 && self.sat < 60.0)
            || self.pip
            || self.overlay()
    }

    /// A live scene: colour, light, movement, not credits.
    #[must_use]
    pub fn live(&self) -> bool {
        !self.credit() && !self.black() && self.sat > 14.0 && self.y90 > 50 && self.pblack < 0.5
    }

    /// Hard shot cut between this frame and the previous one.
    #[must_use]
    pub fn is_cut(&self) -> bool {
        self.cut_diff >= 0.28 || self.motion >= 32.0
    }
}

/// Downsample `W`×`H` luma to 16×16 in memory and compute Fusion's 736-bit
/// perceptual fingerprint (`fusion::visual::features`).
fn luma_fp736(luma: &[u8]) -> Fp736 {
    let mut g = [0u8; 256];
    for gy in 0..16 {
        let y0 = gy * H / 16;
        let y1 = ((gy + 1) * H / 16).max(y0 + 1);
        for gx in 0..16 {
            let x0 = gx * W / 16;
            let x1 = ((gx + 1) * W / 16).max(x0 + 1);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for y in y0..y1 {
                let row = &luma[y * W..];
                for &px in &row[x0..x1] {
                    sum += u32::from(px);
                    cnt += 1;
                }
            }
            g[gy * 16 + gx] = (sum / cnt.max(1)) as u8;
        }
    }
    fvis::features(&g)
}

fn fp_diff(a: &Fp736, b: &Fp736) -> f32 {
    let ham: u32 = a.iter().zip(b).map(|(x, y)| (x ^ y).count_ones()).sum();
    ham as f32 / fvis::BITS as f32
}

fn percentile_from_hist(hist: &[u32; 256], total: usize, p: f64) -> u8 {
    let want = (p * total as f64).ceil().max(1.0) as u32;
    let mut acc = 0;
    for (v, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= want {
            return v as u8;
        }
    }
    255
}

/// Facts of one `W`×`H` RGB24 frame. `prev` carries the previous frame's luma,
/// edge profiles, and 736-bit fingerprint.
#[must_use]
pub fn facts(t: f64, rgb: &[u8], prev: Option<&Prev>) -> (Facts, Prev) {
    let n = W * H;
    let mut luma = vec![0u8; n];
    let mut px_sat = vec![0u8; n];
    let mut hist = [0u32; 256];
    let (mut black, mut sat) = (0u32, 0f64);

    // 3 vertical strips for split-screen / PiP detection.
    let s1 = W / 3;
    let s2 = (2 * W) / 3;
    let mut shist = [[0u32; 256]; 3];
    let mut sblack = [0u32; 3];
    let mut ssat = [0f64; 3];
    let scount = [s1 * H, (s2 - s1) * H, (W - s2) * H];

    for (i, px) in rgb.chunks_exact(3).take(n).enumerate() {
        let (r, g, b) = (u32::from(px[0]), u32::from(px[1]), u32::from(px[2]));
        let y = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).min(255) as u8;
        let ps = px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]);
        luma[i] = y;
        px_sat[i] = ps;
        hist[usize::from(y)] += 1;
        if y < 32 {
            black += 1;
        }
        sat += f64::from(ps);

        let x = i % W;
        let si = if x < s1 { 0 } else if x < s2 { 1 } else { 2 };
        shist[si][usize::from(y)] += 1;
        if y < 32 {
            sblack[si] += 1;
        }
        ssat[si] += f64::from(ps);
    }

    // Text strokes: horizontal luma steps (general + bright chroma-neutral overlay).
    let mut rows = vec![0f32; H];
    let mut strips = [vec![0f32; H], vec![0f32; H], vec![0f32; H]];
    let mut sedges = [0u32; 3];
    let mut bright_rows = vec![0f32; H];
    let mut edges = 0u32;
    let mut bright_edges = 0u32;
    let mut bright_active_rows = 0u32;

    for y in 0..H {
        let base = y * W;
        let line = &luma[base..base + W];
        let sline = &px_sat[base..base + W];
        let mut row_bright = 0u32;
        for x in 1..W - 1 {
            let d = (i32::from(line[x + 1]) - i32::from(line[x - 1])).unsigned_abs();
            if d >= 48 {
                edges += 1;
                rows[y] += 1.0;
                let si = if x < s1 { 0 } else if x < s2 { 1 } else { 2 };
                sedges[si] += 1;
                strips[si][y] += 1.0;

                // Bright chroma-neutral text stroke (white/light-grey overlaid text,
                // optionally bordered): survives vivid coloured backgrounds.
                let hi_y = line[x].max(line[x - 1]).max(line[x + 1]);
                let neutral_at_peak = (line[x] >= 190 && sline[x] <= 44)
                    || (line[x - 1] >= 190 && sline[x - 1] <= 44)
                    || (line[x + 1] >= 190 && sline[x + 1] <= 44);
                if hi_y >= 190 && neutral_at_peak {
                    bright_edges += 1;
                    row_bright += 1;
                    bright_rows[y] += 1.0;
                }
            }
        }
        if row_bright >= 2 {
            bright_active_rows += 1;
        }
    }

    let fp = luma_fp736(&luma);
    let (motion, dy, corr, overlay_dy, overlay_corr, cut_diff, strip_roll) = match prev {
        Some(p) if p.luma.len() == n && p.rows.len() == H => {
            let m = luma.iter().zip(&p.luma).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / n as f64;
            let (dy, c) = roll(&p.rows, &rows);
            let (ody, oc) = roll(&p.bright_rows, &bright_rows);
            let cd = fp_diff(&p.fp, &fp);
            let mut sr = [false; 3];
            for si in 0..3 {
                let (sdy, sc) = roll(&p.strips[si], &strips[si]);
                sr[si] = sdy != 0 && sdy.abs() <= 14 && sc >= 0.58;
            }
            (m as f32, dy, c, ody, oc, cd, sr)
        }
        _ => (0.0, 0, 0.0, 0, 0.0, 0.0, [false; 3]),
    };

    // Split-screen / PiP check: one vertical strip looks like dark roll/card
    // credits while another plays live video (left/right half credits). A
    // centred roll between black side bars has no live strip: it is a roll,
    // not a PiP preview.
    let mut credit_strip = [false; 3];
    let mut live_strip = [false; 3];
    for si in 0..3 {
        let sn = scount[si];
        let sy10 = percentile_from_hist(&shist[si], sn, 0.10);
        let sy90 = percentile_from_hist(&shist[si], sn, 0.90);
        let symax = percentile_from_hist(&shist[si], sn, 0.995);
        let symin = percentile_from_hist(&shist[si], sn, 0.005);
        let spb = sblack[si] as f32 / sn as f32;
        let ssat_m = (ssat[si] / sn as f64) as f32;
        let sedge = sedges[si] as f32 / sn as f32;

        let strip_lettered = (sy10 < 40 || spb > 0.55) && symax >= 150 && i32::from(symax) - i32::from(sy10) >= 60 && ssat_m < 40.0 && (0.004..0.30).contains(&sedge);
        let strip_card = i32::from(sy90) - i32::from(sy10) <= 8 && (i32::from(symax) - i32::from(sy90)).max(i32::from(sy10) - i32::from(symin)) >= 60 && sy10 <= 235 && ssat_m < 96.0 && sedge >= 0.003;
        let strip_rolling = strip_roll[si] && sedge >= 0.004 && ssat_m < 55.0;
        credit_strip[si] = (strip_lettered && strip_roll[si]) || strip_rolling || (strip_card && strip_lettered);
        live_strip[si] = !credit_strip[si] && !strip_lettered && !strip_card && ssat_m > 14.0 && sy90 > 50 && spb < 0.5;
    }
    let pip = (0..3).any(|i| credit_strip[i] && (0..3).any(|j| j != i && live_strip[j]));

    let f = Facts {
        t,
        ymin: percentile_from_hist(&hist, n, 0.005),
        y10: percentile_from_hist(&hist, n, 0.10),
        y90: percentile_from_hist(&hist, n, 0.90),
        ymax: percentile_from_hist(&hist, n, 0.995),
        pblack: black as f32 / n as f32,
        sat: (sat / n as f64) as f32,
        edges: edges as f32 / n as f32,
        motion,
        dy,
        corr,
        pip,
        bright_edges: bright_edges as f32 / n as f32,
        bright_row_share: bright_active_rows as f32 / H as f32,
        overlay_dy,
        overlay_corr,
        cut_diff,
    };
    (f, Prev { luma, rows, strips, bright_rows, fp })
}

/// Best vertical shift `dy` (rows, + = up) between two text-edge row
/// profiles, by normalised correlation over the overlap.
#[must_use]
pub fn roll(prev: &[f32], cur: &[f32]) -> (i32, f32) {
    let h = prev.len().min(cur.len());
    let (mut best, mut best_c) = (0, 0f32);
    // Smallest shift first: a periodic profile matches at several shifts
    // equally, and only a clearly better match may take a larger one.
    for dy in (0..=14i32).flat_map(|d| if d == 0 { vec![0] } else { vec![d, -d] }) {
        let (mut sxy, mut sxx, mut syy, mut sx, mut sy, mut k) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
        for y in 0..h as i32 {
            let py = y + dy;
            if py < 0 || py >= h as i32 {
                continue;
            }
            let (a, b) = (f64::from(prev[py as usize]), f64::from(cur[y as usize]));
            sxy += a * b;
            sxx += a * a;
            syy += b * b;
            sx += a;
            sy += b;
            k += 1.0;
        }
        if k < h as f64 * 0.6 {
            continue;
        }
        let cov = sxy - sx * sy / k;
        let va = sxx - sx * sx / k;
        let vb = syy - sy * sy / k;
        if va <= 1e-6 || vb <= 1e-6 {
            continue;
        }
        let c = (cov / (va * vb).sqrt()) as f32;
        if c > best_c + 1e-3 {
            (best, best_c) = (dy, c);
        }
    }
    (best, best_c)
}

/// How a credits run looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Style {
    Roll,
    Cards,
    Pip,
    Overlay,
}

/// What follows the credits run inside what was analysed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum After {
    /// Credits (or black) to the end of the file.
    Nothing,
    /// A live scene from this time: post-credits scene or preview.
    Scene(f64),
    /// The analysis has not reached the end yet.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Credits {
    pub start: f64,
    pub end: f64,
    pub style: Style,
    pub after: After,
}

/// Longest stride `slice_plan` leaves between sampled slices.
const MAX_STRIDE: f64 = 12.0;
/// Shortest run that counts as credits (positive frames, gaps excluded).
const MIN_RUN: f64 = 8.0;
/// Non-credit frames a run may contain (a card change, a logo) without ending.
const MAX_GAP: f64 = 3.0;
/// Runs closer than this are one block (`CreditsCandidateCombiner`'s 20 s).
const JOIN: f64 = 20.0;
/// A live stretch at least this long after a run is a scene.
const SCENE: f64 = 4.0;

/// Credits in the analysed frames (`frames` in time order). `covered_to` is
/// how far the analysis reached; `duration` the file's. Supports classic roll/
/// card credits, coloured cards, split-screen/PiP credits, and bright-text
/// overlays over colourful moving scenes. Any live scene >= 4 s after the
/// block (including a mid-credits scene between two credit runs) yields
/// `After::Scene`, vetoing automatic advance.
#[must_use]
pub fn find_credits(frames: &[Facts], covered_to: f64, duration: f64) -> Option<Credits> {
    let step = 1.0 / FPS;
    // Runs: (start, end, positive seconds, roll s, pip s, overlay s, frames).
    // Seconds are the real spacing of the frames: keyframe-only or strided
    // decodes sample sparser than `FPS`, and counting `step` per frame would
    // undercount them (a 30 s roll seen every 2 s is still 30 s).
    type Run = (f64, f64, f64, f64, f64, f64, usize);
    let mut runs: Vec<Run> = Vec::new();
    let mut cur: Option<Run> = None;
    let mut last_t = f64::NEG_INFINITY;
    for f in frames {
        let gap = f.t - last_t;
        let contiguous = gap <= MAX_STRIDE + step;
        last_t = f.t;
        if let Some(c) = cur.as_mut() {
            if !contiguous || (!f.credit() && !f.black() && f.t - c.1 > MAX_GAP) {
                runs.push(*c);
                cur = None;
            }
        }
        if f.credit() {
            // Time since the run's previous frame, never more than a sampling
            // gap a run may hold; the first frame counts one step.
            let dt = cur.map_or(step, |c| (f.t + step - c.1).clamp(step, MAX_GAP.max(step)));
            let r = cur.get_or_insert((f.t, f.t, 0.0, 0.0, 0.0, 0.0, 0));
            r.1 = f.t + step;
            r.2 += dt;
            r.6 += 1;
            if f.rolling() || f.overlay_rolling() {
                r.3 += dt;
            }
            if f.pip && !f.lettered() && !f.card_like() && !f.colored_card() {
                r.4 += dt;
            }
            if f.overlay() && !f.lettered() && !f.card_like() && !f.colored_card() {
                r.5 += dt;
            }
        }
    }
    runs.extend(cur);
    let runs: Vec<_> = runs.into_iter().filter(|r| r.2 >= MIN_RUN).collect();

    // Join runs into blocks across short breaks (<= 20 s).
    let mut blocks: Vec<Run> = Vec::new();
    for r in &runs {
        match blocks.last_mut() {
            Some(b) if r.0 - b.1 <= JOIN => *b = (b.0, r.1, b.2 + r.2, b.3 + r.3, b.4 + r.4, b.5 + r.5, b.6 + r.6),
            _ => blocks.push(*r),
        }
    }
    // A block made only of PiP/overlay frames is the weakest picture signal
    // (a still scene with bright detail can look like it). When a classic
    // text block (page, card, roll) follows, that one is the credits; a weak
    // block before it is a scene of the story.
    let weak = |b: &Run| b.4.max(b.5) >= b.2 * 0.5;
    let block = *blocks.iter().find(|b| !weak(b)).or_else(|| blocks.first())?;
    let first = *runs.iter().find(|r| r.0 >= block.0 - 0.01)?;

    // CutStart snapping: if a sharp visual cut occurred within 1 s before the
    // first detected credit frame (e.g. a 1-frame fade or roll-lag), snap start.
    let start = frames
        .iter()
        .filter(|f| f.t >= first.0 - 1.0 && f.t <= first.0 && f.is_cut())
        .map(|f| f.t)
        .next_back()
        .unwrap_or(first.0);

    // A live scene after the block (or between it and a later run: mid-credits)
    // is a scene the user may want.
    let live_from = |from: f64| -> Option<f64> {
        let mut run_start = None;
        for f in frames.iter().filter(|f| f.t >= from) {
            if f.live() {
                let s = *run_start.get_or_insert(f.t);
                if f.t + step - s >= SCENE {
                    return Some(s);
                }
            } else {
                run_start = None;
            }
        }
        None
    };
    let after = match live_from(block.1) {
        Some(s) => After::Scene(s),
        None if covered_to >= duration - 3.0 => After::Nothing,
        None => After::Unknown,
    };

    // A steady whole-frame roll is a roll even if one strip also reads as
    // credits: PiP needs live video beside the credits (`facts`).
    // Sparse frames (keyframes ~2 s apart) see a roll only where the shift
    // between two frames stays inside the search range: fewer roll frames
    // carry the same roll, so the share asked for is lower.
    let sparse = block.6 > 0 && block.2 / block.6 as f64 > 2.0 * step;
    let roll_share = if sparse { 0.25 } else { 0.4 };
    let style = if block.3 >= block.2 * roll_share && block.4.max(block.5) < block.3 {
        Style::Roll
    } else if block.4 >= block.2 * 0.4 {
        Style::Pip
    } else if block.5 >= block.2 * 0.5 {
        Style::Overlay
    } else if block.3 >= block.2 * roll_share {
        Style::Roll
    } else {
        Style::Cards
    };
    Some(Credits { start, end: block.1, style, after })
}

/// Detect a rapid-montage recap in head frames (`frames` in time order, within
/// the opening minutes): sustained high shot-cut rate (>= 0.35 cuts/s over at
/// least 15 s) ending at a black frame or transition gap. Always `Medium`.
#[must_use]
pub fn detect_recap_montage(frames: &[Facts], duration: f64, content: &str, version: &str) -> Option<Segment> {
    if frames.len() < 30 || duration < 180.0 {
        return None;
    }
    let first_t = frames[0].t;
    if first_t > 60.0 {
        return None;
    }
    // Slide 12 s windows across the first 4 min looking for rapid montage cuts.
    let mut montage_start: Option<f64> = None;
    let mut montage_end: Option<f64> = None;
    let mut i = 0;
    while i < frames.len() {
        let t0 = frames[i].t;
        if t0 > 240.0 {
            break;
        }
        let win_end = t0 + 12.0;
        let mut cuts = 0usize;
        let mut blacks = 0usize;
        let mut last_t = t0;
        let mut last_cut_t = t0;
        let mut j = i;
        while j < frames.len() && frames[j].t <= win_end {
            if frames[j].is_cut() {
                cuts += 1;
                last_cut_t = frames[j].t;
            }
            if frames[j].black() {
                blacks += 1;
            }
            last_t = frames[j].t;
            j += 1;
        }
        let span = (last_t - t0).max(1.0);
        if span >= 10.0 && cuts as f64 / span >= 0.35 && blacks < (j - i) / 2 {
            montage_start.get_or_insert(t0);
            montage_end = Some(last_cut_t.max(t0));
        } else if montage_end.is_some() {
            break;
        }
        i += 4;
    }
    let (s, mut e) = (montage_start?, montage_end?);
    // Snap end to the first black frame within 4 s after the montage slows down.
    if let Some(bt) = frames.iter().find(|f| f.t >= e && f.t <= e + 4.0 && f.black()).map(|f| f.t) {
        e = bt;
    }
    let len = e - s;
    (len >= 15.0 && len <= 300.0).then(|| Segment {
        kind: Kind::Recap,
        start: s,
        end: e,
        source: Source::Visual,
        confidence: Confidence::Medium,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end: true,
    })
}

/// Seconds to analyse per slice of mpv's cache, and the stride between
/// slices.
#[must_use]
pub fn slice_plan(byte_rate: f64, budget: f64) -> (f64, f64) {
    if byte_rate <= 0.0 {
        return (8.0, 8.0);
    }
    let len = (budget / byte_rate).clamp(4.0, 20.0);
    let stride = if len >= 8.0 { len } else { MAX_STRIDE };
    (len, stride)
}

/// Plan the next cached slice inside `[tail_start, dur)` starting from
/// `cursor`. If `cursor` fell behind mpv's current `cs.ranges` (common on 4K
/// remuxes with ~20 s total cache or after a seek), advances automatically to
/// the earliest cached timestamp `>= cursor` instead of stalling forever!
/// Returns `(from, to, next_cursor, skipped_gap)`.
#[must_use]
pub fn next_slice(cs: &CacheState, cursor: f64, dur: f64, budget: f64) -> Option<(f64, f64, f64, bool)> {
    let (len, stride) = slice_plan(cs.byte_rate, budget);
    let cap = dur - 0.25;
    if cursor >= cap - 1.0 {
        return None;
    }
    let mut from = cursor;
    let mut skipped = stride > len;
    if !cs.covers(from, (from + len).min(cap)) {
        // Jump ahead to the first cached range that reaches past `cursor`
        // with at least 2 s of usable video.
        let r = cs
            .ranges
            .iter()
            .copied()
            .filter(|&(_, e)| e >= cursor + 2.0)
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        let candidate = r.0.max(cursor);
        let to = (candidate + len).min(cap).min(r.1);
        if to - candidate < 2.0 {
            return None;
        }
        skipped |= candidate > cursor + 0.5;
        from = candidate;
        return Some((from, to, from + stride.max(to - from), skipped));
    }
    let to = (from + len).min(cap);
    (to - from >= 1.0).then_some((from, to, from + stride, skipped))
}

/// Whether keyframe-only scout frames show any hint of credits (text, card,
/// PiP, or bright overlay) worth confirming at 2 fps.
#[must_use]
pub fn scout_hit(frames: &[Facts]) -> bool {
    frames.iter().any(|f| f.credit() || f.bright_edges >= 0.0025 || f.pblack > 0.75)
}

/// Segments for found credits. Classic roll/card credits advance automatically
/// (`High`) only when every second after them was densely inspected (`dense`),
/// no dialogue veto fired, and nothing but credits/black follows. PiP and
/// moving-scene overlays stay `Medium` (manual button). A dense scan's end is
/// explicit and counts as independent evidence in `segment::merge`; a coarse
/// or unfinished one's is implied and is never lifted by agreement.
#[must_use]
pub fn to_segments(c: &Credits, dense: bool, content: &str, version: &str, duration: f64) -> Vec<Segment> {
    let mk = |kind, start: f64, end: f64, confidence, explicit_end| Segment {
        kind,
        start,
        end,
        source: Source::Visual,
        confidence,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end,
    };
    let can_auto = dense && matches!(c.style, Style::Roll | Style::Cards);
    // PiP/overlay credits never give an explicit end: an agreeing music run
    // from the same slice is not independent proof that no preview plays in
    // the picture, so `merge` must not lift them to an automatic advance.
    match c.after {
        After::Nothing => vec![mk(Kind::Outro, c.start, duration, if can_auto { Confidence::High } else { Confidence::Medium }, can_auto)],
        After::Scene(s) => vec![mk(Kind::Outro, c.start, s, Confidence::Medium, true), mk(Kind::PostCredits, s, duration, Confidence::Medium, false)],
        After::Unknown => vec![mk(Kind::Outro, c.start, c.end, Confidence::Medium, false)],
    }
}

/// Decode `file` (dumped cache slice ending at `end`) to `W`×`H` RGB frames at
/// `FPS`, low priority on CPU (`-skip_frame:v noref`, zero GPU readback).
/// `audio_end`: where the dump's audio stops in the file's own timeline
/// (`stream::mkv_audio`), which is `end`; the file's video runs on to the
/// next keyframe, so its `Duration:` is not `end`.
pub async fn decode(file: &str, start: f64, end: f64, audio_end: Option<f64>, hdr: bool) -> Result<Vec<(f64, Vec<u8>)>, String> {
    decode_impl(file, None, start, end, false, audio_end, hdr).await
}

/// Fast 4K-friendly keyframe-only scout (`-skip_frame nokey`): decodes only
/// I-frames (~0.2–0.5 fps, 5–10× less CPU on 4K HEVC).
pub async fn decode_keyframes(file: &str, start: f64, end: f64, audio_end: Option<f64>, hdr: bool) -> Result<Vec<(f64, Vec<u8>)>, String> {
    decode_impl(file, None, start, end, true, audio_end, hdr).await
}

/// Decode `[start, end]` directly from a local media file on disk.
pub async fn decode_local(file: &str, start: f64, end: f64, keyframes_only: bool, hdr: bool) -> Result<Vec<(f64, Vec<u8>)>, String> {
    decode_impl(file, Some((start, end - start)), start, end, keyframes_only, None, hdr).await
}

/// The frame filter: `W`×`H` rgb24. HDR10/HLG is tone-mapped (hable, as the
/// seek thumbnails) before the 8-bit conversion: a straight PQ→rgb24 squeezes
/// white credit text into mid-grey and the text/page tests miss it.
#[must_use]
pub fn frame_filter(keyframes_only: bool, hdr: bool) -> String {
    let rate = if keyframes_only { String::new() } else { format!("fps={FPS},") };
    let size = if hdr {
        format!("zscale=w={W}:h={H}:t=linear:npl=203,format=gbrpf32le,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:p=bt709:r=pc")
    } else {
        format!("scale={W}:{H}:flags=area")
    };
    format!("{rate}{size},format=rgb24,showinfo")
}

async fn decode_impl(file: &str, local_seek: Option<(f64, f64)>, start: f64, end: f64, keyframes_only: bool, audio_end: Option<f64>, hdr: bool) -> Result<Vec<(f64, Vec<u8>)>, String> {
    match decode_with(file, local_seek, start, end, keyframes_only, audio_end, hdr).await {
        // An ffmpeg without zimg cannot tone-map: the SDR path still sees
        // bright credits (only dimmer).
        Err(e) if hdr => {
            tracing::info!("smartskip: HDR tone-map unavailable ({e}), plain decode");
            decode_with(file, local_seek, start, end, keyframes_only, audio_end, false).await
        }
        r => r,
    }
}

async fn decode_with(file: &str, local_seek: Option<(f64, f64)>, start: f64, end: f64, keyframes_only: bool, audio_end: Option<f64>, hdr: bool) -> Result<Vec<(f64, Vec<u8>)>, String> {
    super::fingerprint::not_web(file)?;
    let ff = find_ffmpeg_cached().ok_or("ffmpeg yok")?;
    let skip = if keyframes_only { "nokey" } else { "noref" };
    // `showinfo` reports each output frame's real PTS on stderr (one short
    // line a frame); the input's own start/duration anchor them.
    let vf = frame_filter(keyframes_only, hdr);
    let mut c = cmd(&ff);
    c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-loglevel", "info", "-threads", "2", "-skip_frame:v", skip]);
    if let Some((ss, len)) = local_seek {
        c.args(["-ss", &format!("{ss:.3}"), "-t", &format!("{len:.3}")]);
    }
    c.args(["-i", file, "-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &vf, "-fps_mode", "vfr", "-f", "rawvideo", "-threads", "2", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("stdout yok")?;
    let mut err = child.stderr.take().ok_or("stderr yok")?;
    let (mut buf, mut log) = (Vec::new(), Vec::new());
    let (r1, r2) = tokio::join!(out.read_to_end(&mut buf), err.read_to_end(&mut log));
    r1.map_err(|e| e.to_string())?;
    r2.map_err(|e| e.to_string())?;
    let st = child.wait().await.map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("ffmpeg: {st}"));
    }
    let frame_bytes = W * H * 3;
    let n = buf.len() / frame_bytes;
    if n == 0 {
        return Ok(Vec::new());
    }
    let times = frame_times(&String::from_utf8_lossy(&log), n, local_seek.is_some(), start, end, keyframes_only, audio_end);
    Ok(buf
        .chunks_exact(frame_bytes)
        .zip(times)
        .map(|(f, t)| (t, f.to_vec()))
        .filter(|(t, _)| *t >= start - 0.25 && *t <= end + 0.25)
        .collect())
}

/// Stream time of each of `n` output frames from ffmpeg's `showinfo` log.
/// A local file sought with `-ss` starts its timeline at `start`; a slice
/// dumped from mpv's cache ends at `end` (it may begin at a keyframe before
/// the requested start), so its frames are placed back from the input's
/// audio end (`audio_end`: the dump cuts audio at `end` but writes video on
/// to the next keyframe), else from the input's own end (`start:` +
/// `Duration:`, which runs late by that keyframe gap). Without a usable log:
/// the old estimate (even spacing for keyframes, `FPS` steps otherwise).
#[must_use]
pub fn frame_times(log: &str, n: usize, sought: bool, start: f64, end: f64, keyframes_only: bool, audio_end: Option<f64>) -> Vec<f64> {
    let pts: Vec<f64> = log
        .lines()
        .filter(|l| l.contains("showinfo") && l.contains(" n:"))
        .filter_map(|l| {
            let v = l.split("pts_time:").nth(1)?.split_whitespace().next()?;
            v.parse::<f64>().ok()
        })
        .collect();
    let span = input_span(log);
    if pts.len() == n {
        if sought {
            return pts.iter().map(|p| start + p).collect();
        }
        if let Some(ae) = audio_end.filter(|x| x.is_finite() && *x > 0.0) {
            return pts.iter().map(|p| end - (ae - p)).collect();
        }
        if let Some((s0, d)) = span {
            return pts.iter().map(|p| end - (s0 + d - p)).collect();
        }
    }
    (0..n)
        .map(|i| {
            if keyframes_only {
                start + (i as f64 + 0.5) * ((end - start).max(0.5) / n as f64)
            } else if sought {
                start + i as f64 / FPS
            } else {
                end - (n - i) as f64 / FPS
            }
        })
        .collect()
}

/// `(start, duration)` of the input from ffmpeg's `Duration: …, start: …`.
fn input_span(log: &str) -> Option<(f64, f64)> {
    let l = log.lines().find(|l| l.trim_start().starts_with("Duration:"))?;
    let d = l.split("Duration:").nth(1)?.split(',').next()?.trim();
    let mut hms = d.split(':').map(|x| x.parse::<f64>().ok());
    let secs = hms.next()?? * 3600.0 + hms.next()?? * 60.0 + hms.next()??;
    let s0 = l.split("start:").nth(1).and_then(|x| x.split(',').next()).and_then(|x| x.trim().parse::<f64>().ok()).unwrap_or(0.0);
    Some((s0, secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with white text lines on black, shifted up by `shift` rows.
    fn text_page(shift: usize) -> Vec<u8> {
        let mut v = vec![8u8; W * H * 3];
        for y in 0..H {
            let src = (y + shift) % 36;
            if matches!(src, 0 | 1 | 7 | 8 | 19 | 20 | 27 | 28) {
                for x in (20..W - 20).filter(|x| (x / 3) % 2 == 0) {
                    let i = (y * W + x) * 3;
                    v[i..i + 3].copy_from_slice(&[235, 235, 235]);
                }
            }
        }
        v
    }

    /// A colourful moving scene.
    fn scene(seed: usize) -> Vec<u8> {
        let mut v = vec![0u8; W * H * 3];
        for y in 0..H {
            for x in 0..W {
                let i = (y * W + x) * 3;
                v[i] = ((x * 3 + seed * 7) % 200 + 40) as u8;
                v[i + 1] = ((y * 2 + seed * 5) % 150 + 60) as u8;
                v[i + 2] = (((x + y) + seed) % 90 + 20) as u8;
            }
        }
        v
    }

    /// Vivid colourful moving scene with bright white scrolling text overlaid.
    fn overlay_roll(seed: usize, shift: usize) -> Vec<u8> {
        let mut v = scene(seed);
        for y in 0..H {
            let src = (y + shift) % 36;
            if matches!(src, 0 | 1 | 8 | 9 | 21 | 22) {
                for x in (30..W - 30).filter(|x| (x / 3) % 2 == 0) {
                    let i = (y * W + x) * 3;
                    v[i..i + 3].copy_from_slice(&[245, 245, 245]);
                }
            }
        }
        v
    }

    /// Split-screen / PiP: left third dark rolling credits, right two-thirds colourful moving scene.
    fn pip_roll(seed: usize, shift: usize) -> Vec<u8> {
        let mut v = scene(seed);
        let split = W / 3;
        for y in 0..H {
            for x in 0..split {
                let i = (y * W + x) * 3;
                v[i..i + 3].copy_from_slice(&[10, 10, 10]);
            }
            let src = (y + shift) % 36;
            if matches!(src, 0 | 1 | 7 | 8 | 19 | 20) {
                for x in (6..split - 6).filter(|x| (x / 2) % 2 == 0) {
                    let i = (y * W + x) * 3;
                    v[i..i + 3].copy_from_slice(&[240, 240, 240]);
                }
            }
        }
        v
    }

    /// Vivid coloured flat card (saturated red backdrop + white text).
    fn vivid_card() -> Vec<u8> {
        let mut v = vec![0u8; W * H * 3];
        for px in v.chunks_exact_mut(3) {
            px.copy_from_slice(&[190, 22, 24]);
        }
        for y in [30, 31, 44, 45, 60, 61] {
            for x in (40..W - 40).filter(|x| (x / 3) % 2 == 0) {
                let i = (y * W + x) * 3;
                v[i..i + 3].copy_from_slice(&[248, 248, 248]);
            }
        }
        v
    }

    fn run_frames(gen: &dyn Fn(usize) -> Vec<u8>, from: f64, n: usize, prev: &mut Option<Prev>) -> Vec<Facts> {
        (0..n)
            .map(|i| {
                let (f, p) = facts(from + i as f64 / FPS, &gen(i), prev.as_ref());
                *prev = Some(p);
                f
            })
            .collect()
    }

    #[test]
    fn roll_is_found_and_scene_is_not_credits() {
        let mut prev = None;
        let rolls = run_frames(&|i| text_page(i * 3), 0.0, 6, &mut prev);
        assert!(rolls[1..].iter().all(|f| f.lettered() && f.rolling() && f.dy == 3), "{:?}", rolls[2]);
        let mut prev = None;
        let live = run_frames(&scene, 0.0, 6, &mut prev);
        assert!(live.iter().all(|f| !f.credit() && f.live()), "{:?}", live[2]);
    }

    #[test]
    fn overlay_pip_and_vivid_colored_credits_detected() {
        // 1. Bright scrolling text over a vivid moving scene
        let mut prev = None;
        let mut ov = run_frames(&scene, 480.0, 20, &mut prev);
        ov.extend(run_frames(&|i| overlay_roll(i + 20, i * 3), 490.0, 40, &mut prev));
        let c = find_credits(&ov, 510.0, 510.0).expect("overlay credits");
        assert_eq!(c.style, Style::Overlay);
        assert!((c.start - 490.0).abs() <= 1.0, "start {}", c.start);
        // Overlay alone stays Medium (manual button), never blind auto-advance.
        let segs = to_segments(&c, true, "c", "v", 510.0);
        assert_eq!(segs[0].confidence, Confidence::Medium);

        // 2. Split-screen / PiP rolling credits next to a moving preview
        let mut prev = None;
        let mut pp = run_frames(&scene, 480.0, 20, &mut prev);
        pp.extend(run_frames(&|i| pip_roll(i + 20, i * 3), 490.0, 40, &mut prev));
        let c = find_credits(&pp, 510.0, 510.0).expect("pip credits");
        assert_eq!(c.style, Style::Pip);
        assert!((c.start - 490.0).abs() <= 1.0);

        // 3. Vivid coloured card credits
        let mut prev = None;
        let cards = run_frames(&|_| vivid_card(), 500.0, 24, &mut prev);
        assert!(cards[1..].iter().all(|f| f.colored_card() && f.credit()), "{:?}", cards[2]);
        let c = find_credits(&cards, 512.0, 512.0).expect("colored card");
        assert_eq!(c.style, Style::Cards);
    }

    #[test]
    fn credits_start_and_post_credits_shield() {
        let dur = 600.0;
        let mut prev = None;
        let mut v = run_frames(&scene, 440.0, 120, &mut prev);
        v.extend(run_frames(&|i| text_page(i * 2), 500.0, 120, &mut prev));
        v.extend(run_frames(&|_| vec![0u8; W * H * 3], 560.0, 80, &mut prev));
        let c = find_credits(&v, dur, dur).expect("credits");
        assert!((c.start - 500.0).abs() <= 0.5, "start {}", c.start);
        assert_eq!(c.style, Style::Roll);
        assert_eq!(c.after, After::Nothing);
        assert_eq!(find_credits(&v[..200], 540.0, dur).unwrap().after, After::Unknown);

        // Mid-credits / post-credits live scene returns -> After::Scene
        let mut prev = None;
        let mut w = run_frames(&scene, 440.0, 120, &mut prev);
        w.extend(run_frames(&|i| text_page(i * 2), 500.0, 60, &mut prev));
        w.extend(run_frames(&scene, 530.0, 40, &mut prev));
        let c = find_credits(&w, dur, dur).expect("credits");
        assert!(matches!(c.after, After::Scene(s) if (s - 530.0).abs() <= 1.0), "{:?}", c.after);

        // Short text (3 s title card) is not credits.
        let mut prev = None;
        let mut x = run_frames(&scene, 440.0, 20, &mut prev);
        x.extend(run_frames(&|_| text_page(0), 450.0, 6, &mut prev));
        x.extend(run_frames(&scene, 453.0, 20, &mut prev));
        assert!(find_credits(&x, 470.0, dur).is_none());
    }

    #[test]
    fn sparse_keyframe_credits_count_real_seconds() {
        // A 30 s roll seen only every 2 s (keyframe decode): 15 frames. At the
        // old 0.5 s per frame that was 7.5 s < MIN_RUN and the roll was lost.
        let mut prev = None;
        let mut v: Vec<Facts> = run_frames(&|i| text_page(i * 3), 0.0, 16, &mut prev);
        for (i, f) in v.iter_mut().enumerate() {
            f.t = 900.0 + i as f64 * 2.0;
        }
        let c = find_credits(&v, 932.0, 1000.0).expect("sparse roll");
        assert!((c.start - 900.0).abs() <= 0.5, "start {}", c.start);
        assert!(c.end >= 930.0, "end {}", c.end);
        // A 4 s title card seen twice is still not credits.
        let mut prev = None;
        let mut w: Vec<Facts> = run_frames(&|_| text_page(0), 0.0, 3, &mut prev);
        for (i, f) in w.iter_mut().enumerate() {
            f.t = 900.0 + i as f64 * 2.0;
        }
        assert!(find_credits(&w, 1000.0, 1000.0).is_none());
    }

    /// A roll only in the middle third, black side bars (no live video).
    fn centred_roll(shift: usize) -> Vec<u8> {
        let mut v = text_page(shift);
        for y in 0..H {
            for x in (0..W / 3).chain(2 * W / 3..W) {
                let i = (y * W + x) * 3;
                v[i..i + 3].copy_from_slice(&[8, 8, 8]);
            }
        }
        v
    }

    #[test]
    fn centred_roll_long_credits_and_a_false_overlay_block() {
        let dur = 1200.0;
        // Centred roll between black bars: a roll, never PiP (no live strip).
        let mut prev = None;
        let mut v = run_frames(&scene, 680.0, 40, &mut prev);
        v.extend(run_frames(&|i| centred_roll(i * 2), 700.0, 120, &mut prev));
        assert!(v[45..].iter().all(|f| !f.pip), "no PiP without live video beside");
        let c = find_credits(&v, 760.0, dur).expect("centred roll");
        assert_eq!(c.style, Style::Roll);

        // Long credits (7 min roll) to the end of the file.
        let mut prev = None;
        let mut v = run_frames(&scene, 760.0, 20, &mut prev);
        v.extend(run_frames(&|i| text_page(i * 2), 770.0, 840, &mut prev));
        v.extend(run_frames(&|_| vec![0u8; W * H * 3], 1190.0, 20, &mut prev));
        let c = find_credits(&v, dur, dur).expect("long credits");
        assert!((c.start - 770.0).abs() <= 0.5 && c.end >= 1189.0, "{c:?}");
        assert_eq!((c.style, c.after), (Style::Roll, After::Nothing));
        assert!(crate::services::smartskip::segment::nothing_after(&to_segments(&c, true, "c", "v", dur), dur));

        // Overlay text over a story scene, then (> 20 s later) the real roll:
        // the roll block is the credits.
        let mut prev = None;
        let mut v = run_frames(&scene, 860.0, 20, &mut prev);
        v.extend(run_frames(&|i| overlay_roll(i + 20, i * 3), 870.0, 30, &mut prev));
        v.extend(run_frames(&|i| scene(i + 60), 885.0, 60, &mut prev));
        v.extend(run_frames(&|i| text_page(i * 2), 915.0, 120, &mut prev));
        let c = find_credits(&v, 975.0, dur).expect("credits");
        assert!((c.start - 915.0).abs() <= 0.5, "{c:?}");
        assert_eq!(c.style, Style::Roll);

        // A lone PiP/overlay block never ends the episode by itself.
        let weak = Credits { start: 870.0, end: 885.0, style: Style::Overlay, after: After::Nothing };
        assert!(to_segments(&weak, true, "c", "v", dur).iter().all(|s| !s.explicit_end || s.confidence < Confidence::High));
    }

    #[test]
    fn segments_only_advance_when_proven() {
        let c = |after| Credits { start: 500.0, end: 560.0, style: Style::Roll, after };
        let o = to_segments(&c(After::Nothing), true, "c", "v", 600.0);
        assert!(crate::services::smartskip::segment::nothing_after(&o, 600.0));
        let o = to_segments(&c(After::Nothing), false, "c", "v", 600.0);
        assert!(!crate::services::smartskip::segment::nothing_after(&o, 600.0));
        let o = to_segments(&c(After::Scene(570.0)), true, "c", "v", 600.0);
        assert_eq!(o[1].kind, Kind::PostCredits);
        assert!(!crate::services::smartskip::segment::nothing_after(&o, 600.0));
        let o = to_segments(&c(After::Unknown), true, "c", "v", 600.0);
        assert!(!crate::services::smartskip::segment::nothing_after(&o, 600.0));
    }

    #[test]
    fn sampled_slices_still_make_a_run() {
        let mut v = Vec::new();
        let mut prev = None;
        for k in 0..8 {
            let from = 500.0 + 12.0 * f64::from(k);
            v.extend(run_frames(&|i| text_page(i * 2), from, 8, &mut prev));
        }
        let c = find_credits(&v, 600.0, 600.0).expect("credits");
        assert!((c.start - 500.0).abs() < 0.5);
    }

    #[test]
    fn slices_fit_the_rate_and_advance_past_evicted_4k_cache() {
        let mib = 1024.0 * 1024.0;
        assert_eq!(slice_plan(0.75 * mib, 16.0 * mib), (20.0, 20.0));
        assert_eq!(slice_plan(10.0 * mib, 16.0 * mib), (4.0, 12.0));

        // 4K remux after seek: cursor was 2400 s, cache only holds [2540, 2560].
        // Must jump ahead to 2540 (marked skipped=true) rather than stalling!
        let cs = CacheState { ranges: vec![(2540.0, 2560.0)], eof_cached: false, idle: false, byte_rate: 10.0 * mib };
        let (from, to, next, skipped) = next_slice(&cs, 2400.0, 2700.0, 16.0 * mib).expect("jumps ahead");
        assert_eq!((from, to, next, skipped), (2540.0, 2544.0, 2552.0, true));
    }

    #[test]
    fn rapid_montage_recap_detected_in_head() {
        // 24 s of rapid shot cuts (every 1.5 s) followed by black screen and calm scene.
        let mut v = Vec::new();
        for i in 0..80 {
            let t = i as f64 / FPS;
            let in_recap = t < 24.0;
            let is_black = (24.0..25.5).contains(&t);
            v.push(Facts {
                t,
                y90: if is_black { 16 } else { 180 },
                ymax: if is_black { 20 } else { 220 },
                pblack: if is_black { 1.0 } else { 0.1 },
                sat: if is_black { 0.0 } else { 45.0 },
                cut_diff: if in_recap && i % 3 == 0 { 0.45 } else { 0.05 },
                ..Facts::default()
            });
        }
        let recap = detect_recap_montage(&v, 1400.0, "c", "v").expect("recap montage");
        assert_eq!(recap.kind, Kind::Recap);
        assert_eq!(recap.confidence, Confidence::Medium);
        assert!(recap.start <= 1.0 && (recap.end - 24.0).abs() <= 2.5, "{recap:?}");
    }

    #[test]
    fn keyframe_times_come_from_pts() {
        let log = "  Duration: 00:00:21.50, start: 100.000000, bitrate: 1 kb/s\n\
[Parsed_showinfo_2 @ 0x1] n:   0 pts:   0 pts_time:100.0 duration: 1\n\
[Parsed_showinfo_2 @ 0x1] n:   1 pts:   0 pts_time:107.3 duration: 1\n\
[Parsed_showinfo_2 @ 0x1] n:   2 pts:   0 pts_time:118.9 duration: 1\n";
        // A dumped slice ending at 520: file end 121.5 maps to 520.
        let t = frame_times(log, 3, false, 500.0, 520.0, true, None);
        assert_eq!(t.iter().map(|x| (x * 10.0).round() / 10.0).collect::<Vec<_>>(), vec![498.5, 505.8, 517.4]);
        // Sought local file: PTS from the seek point.
        let log2 = "[Parsed_showinfo_2 @ 0x1] n:   0 pts:   0 pts_time:0.4 x\n[Parsed_showinfo_2 @ 0x1] n:   1 pts:   0 pts_time:6.1 x\n";
        assert_eq!(frame_times(log2, 2, true, 300.0, 330.0, true, None), vec![300.4, 306.1]);
        // No usable log: the old even estimate.
        assert_eq!(frame_times("", 2, true, 0.0, 10.0, true, None), vec![2.5, 7.5]);
        // The dump's video runs 4.5 s past the audio (next keyframe): the
        // audio end, not the file's Duration, is `end`.
        let t = frame_times(log, 3, false, 500.0, 517.0, true, Some(117.0));
        assert_eq!(t.iter().map(|x| (x * 10.0).round() / 10.0).collect::<Vec<_>>(), vec![500.0, 507.3, 518.9]);
    }

    /// Real decode + detector on ffmpeg-generated fixtures (skipped without
    /// ffmpeg): 30 s story (moving testsrc, sparse keyframes), 40 s white text
    /// rolling up on black with a variable GOP, then a 12 s post-credits
    /// scene. Run: `cargo test fixture_ -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs ffmpeg; writes temp media"]
    async fn fixture_roll_then_post_credits_scene() {
        let Some(ff) = find_ffmpeg_cached() else { return };
        let dir = std::env::temp_dir().join("ks_smartskip_fixture");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("roll_post.mp4");
        let lines: String = (0..60).map(|i| format!("Kurgu Yonetmeni {i}  Isim Soyisim\n")).collect();
        let txt = dir.join("credits.txt");
        std::fs::write(&txt, lines).unwrap();
        let t = txt.to_string_lossy().replace('\\', "/").replace(':', "\\:");
        let fc = format!(
            "[0:v]trim=0:30,setpts=PTS-STARTPTS[a];\
             [1:v]drawtext=fontfile='C\\:/Windows/Fonts/arial.ttf':textfile='{t}':fontcolor=white:fontsize=18:line_spacing=10:x=(w-tw)/2:y=h-t*40,trim=0:40,setpts=PTS-STARTPTS[b];\
             [2:v]trim=0:12,setpts=PTS-STARTPTS[c];[a][b][c]concat=n=3:v=1:a=0[v]"
        );
        let st = std::process::Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=s=640x360:r=24:d=30",
                "-f", "lavfi", "-i", "color=c=black:s=640x360:r=24:d=40",
                "-f", "lavfi", "-i", "mandelbrot=s=640x360:r=24",
                "-filter_complex", &fc, "-map", "[v]", "-c:v", "libx264", "-preset", "veryfast",
                "-force_key_frames", "0,3,11,30,31,47,70,71,77", "-g", "240", "-sc_threshold", "0", "-pix_fmt", "yuv420p"])
            .arg(&out)
            .status()
            .unwrap();
        assert!(st.success());
        let f = out.to_string_lossy().to_string();
        let dur = 82.0;
        // Dense pass over the tail (noref, FPS).
        let frames = decode_local(&f, 20.0, dur, false, false).await.unwrap();
        let mut prev = None;
        let facts_v: Vec<Facts> = frames.iter().map(|(t, rgb)| { let (x, p) = facts(*t, rgb, prev.as_ref()); prev = Some(p); x }).collect();
        assert!((facts_v[0].t - 20.0).abs() < 0.6, "first frame at {}", facts_v[0].t);
        let c = find_credits(&facts_v, dur, dur).expect("credits found");
        eprintln!("credits {c:?}");
        assert!((c.start - 30.0).abs() <= 3.0, "{c:?}");
        assert!(matches!(c.after, After::Scene(s) if (s - 70.0).abs() <= 3.0), "{c:?}");
        let segs = to_segments(&c, true, "x", "v", dur);
        assert!(!crate::services::smartskip::segment::nothing_after(&segs, dur), "post-credits scene must stop auto-advance");
        // Keyframe scout: real PTS, not an even spread.
        let kf = decode_local(&f, 0.0, dur, true, false).await.unwrap();
        let ts: Vec<f64> = kf.iter().map(|(t, _)| (t * 10.0).round() / 10.0).collect();
        eprintln!("keyframes {ts:?}");
        for want in [0.0, 3.0, 11.0, 30.0, 47.0, 70.0] {
            assert!(ts.iter().any(|t| (t - want).abs() < 0.2), "keyframe {want} missing in {ts:?}");
        }
    }
}
