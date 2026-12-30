//! Dub alignment: matched time points between the playing video's audio and a
//! dub source, from short, spread-out windows.
//!
//! PCM comes from a short-lived ffmpeg child (below-normal priority, one
//! thread, killed on drop), each source opened with **only its own** HTTP
//! context and TLS verification on. PCM stays in memory.
//!
//! Matching hierarchy (Operation 05 §4):
//! - A. both sources carry the same language → mid (L+R) signal;
//! - B. no common language → side (L−R of a stereo downmix): centre-panned
//!   dialogue cancels, music and effects remain. Analysis only; what plays is
//!   the untouched dub mix.
//!
//! Coarse lag: Chromaprint (`smartskip::fingerprint`, reused) when its votes
//! agree, else pooled log-mel correlation; then full-resolution (10 ms) log-mel
//! onset correlation with parabolic refinement. The log-mel cross-correlation
//! follows the approach described in Synchronizer's DESIGN.md (MIT); the code
//! here is original. A window is used only when it is not silent, its peak is
//! clear of the runner-up (repeated music/credits give twin peaks) and the
//! peak itself is strong.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use media_timeline::Anchor;
use rustfft::{num_complex::Complex, FftPlanner};

mod shared;
pub(crate) use shared::{new_media, analysis_active, wait_for_analysis, ActiveAnalysis};
use super::HttpCtx;
use crate::services::smartskip::fingerprint;
use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};

pub const RATE: u32 = 8000;
const WIN: usize = 256;
const HOP: usize = 80;
const BANDS: usize = 20;
/// Seconds per feature frame.
pub const FRAME: f64 = HOP as f64 / RATE as f64;
/// Frames pooled for the coarse search (50 ms).
const POOL: usize = 5;
/// Pooled frames either side of the local mean the coarse search subtracts
/// (±1.25 s): onset flux is never negative, so on quiet or compressed tracks
/// its slow average, not the onsets, would otherwise decide the lag.
const LOCAL: usize = 25;
/// Coarse peaks looked at closely.
const REFINE: usize = 6;
/// A window must reach this 10 ms correlation (unrelated film audio stays
/// under 0.34, OP20)…
const MIN_PEAK: f32 = 0.35;
/// …and beat any other refined lag (≥ 250 ms away) by this much.
const MIN_MARGIN: f32 = 0.05;
/// Mode B: when the mid (dialogue) correlation at the found lag reaches this
/// share of the side (music/effects) peak, the "dub" carries the original's
/// dialogue — it is not a dub.
const SAME_AUDIO: f32 = 0.8;
/// Minimum absolute mid-channel correlation required before a Side window can
/// be classified as `Window::SameAudio` (avoids low-bitrate / weak-peak false
/// positives such as peak=0.31, mid=0.25).
const SAME_AUDIO_FLOOR: f32 = 0.55;
/// FFT bin range covering the 300–3400 Hz speech band at `RATE = 8000` Hz and
/// `WIN = 256` (31.25 Hz/bin): bin 10 = 312.5 Hz, bin 109 = 3406.25 Hz.
const SPEECH_BIN_LO: usize = 10;
const SPEECH_BIN_HI: usize = 109;
/// Minimum share of non-DC spectral energy (bins 1..=WIN/2, 31.25–4000 Hz)
/// that must fall in the 300–3400 Hz speech band for a candidate mid window
/// to be classified as `Window::SameAudio`.
const SPEECH_BAND_MIN_SHARE: f32 = 0.40;
/// Speed ratios (dub time per video second) tried when nothing matches at the
/// current one: PAL speed-up and its relatives. Detection only — playback
/// treats a rate ≠ 1 as unsupported (Operation 05 §5).
const RATES: [f64; 7] = [1.0, 23.976 / 25.0, 25.0 / 23.976, 24.0 / 25.0, 25.0 / 24.0, 23.976 / 24.0, 24.0 / 23.976];

pub type Feat = Vec<[f32; BANDS]>;

/// One side of the comparison: where to read and which audio stream.
#[derive(Clone, Debug)]
pub struct Source {
    pub ctx: HttpCtx,
    /// ffmpeg stream index (`-map 0:<i>`); `None` = first audio stream.
    pub stream: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A: common language.
    Mid,
    /// B: music and effects.
    Side,
}

pub struct Pcm {
    pub mid: Vec<f32>,
    pub side: Vec<f32>,
    /// Seconds from the asked start to the first real sample (an HLS seek
    /// that landed late). The samples are only real ones: no silence stands
    /// in for the gap, so it adds nothing to energy or correlation.
    pub lead: f64,
}

impl Pcm {
    pub fn get(&self, m: Mode) -> &[f32] {
        match m {
            Mode::Mid => &self.mid,
            Mode::Side => &self.side,
        }
    }
}

/// HLS sources whose segments carry disguised extensions (`.jpg`, `.png`…),
/// which ffmpeg ≥ 7.1 rejects by default: mpv plays them, so the analysis
/// must too. Use the compatibility mode for a validated playlist with disguised
/// segments or after an explicit demuxer refusal, scoped to URL and headers; the protocol whitelist keeps the
/// playlist from reaching `file:` or any other protocol. TLS stays verified.
static LAX_HLS: std::sync::LazyLock<Mutex<HashSet<u64>>> = std::sync::LazyLock::new(Default::default);
// A previous HLS refusal or validated playlist suggests checking the next
// episode's opaque URL. Never share demuxer permissions across requests.
static HLS_ORIGINS: std::sync::LazyLock<Mutex<HashSet<String>>> = std::sync::LazyLock::new(Default::default);

/// Hosts whose read stalled in this run (a probe at its own cap, a window
/// past its own length): tried after the others of their class, never ruled
/// out (`preselect`). In memory only, bounded.
static STALLED: std::sync::LazyLock<Mutex<HashSet<String>>> = std::sync::LazyLock::new(Default::default);

fn mark_stalled(src: &Source) {
    if !src.ctx.is_http() { return; }
    if let Ok(mut s) = STALLED.lock() {
        if s.len() >= 64 { s.clear(); }
        s.insert(host(src));
    }
}

/// Whether `ctx`'s host stalled a read earlier in this run.
pub fn stalled(ctx: &HttpCtx) -> bool {
    ctx.is_http() && STALLED.lock().is_ok_and(|s| s.contains(&crate::services::stream_caps::host_of(&ctx.url)))
}

fn digest(value: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

pub(crate) fn lax_hls(ctx: &HttpCtx) -> bool {
    LAX_HLS.lock().is_ok_and(|s| s.contains(&digest((&ctx.url, &ctx.headers))))
}

#[cfg(test)]
pub(crate) fn remember_hls_for_test(ctx: &HttpCtx) {
    remember_hls(ctx);
}

// Contexts whose body was a checked playlist. Only for these (and the relaxed
// ones) may HLS demuxer options be passed: ffmpeg fails any other input on them.
static HLS_SEEN: std::sync::LazyLock<Mutex<HashSet<u64>>> = std::sync::LazyLock::new(Default::default);

fn hls_certain(ctx: &HttpCtx) -> bool {
    lax_hls(ctx) || HLS_SEEN.lock().is_ok_and(|s| s.contains(&digest((&ctx.url, &ctx.headers))))
}

fn seen_hls(ctx: &HttpCtx) {
    if let Ok(mut s) = HLS_SEEN.lock() {
        if s.len() >= 256 { s.clear(); }
        s.insert(digest((&ctx.url, &ctx.headers)));
    }
}

/// A rendition of a checked master: a playlist too, read with its parent's
/// demuxer mode (a master's relaxed mode does not follow by url).
fn child_ctx(parent: &HttpCtx, url: String) -> HttpCtx {
    let child = HttpCtx { headers: headers_for(parent, &url), url };
    if super::is_private(&parent.url) { super::mark_private(&child.url); }
    if lax_hls(parent) { remember_hls(&child) } else { seen_hls(&child) }
    child
}

/// ffmpeg's HLS demuxer refusing a segment by its name.
fn extension_refused(stderr: &str) -> bool {
    ["allowed_segment_extensions", "allowed_extensions", "mismatches allowed extensions"].iter().any(|m| stderr.contains(m))
}

/// A refusal of a strict run (`args` without the relaxed mode): the mode is
/// turned on for this url and the caller runs once more. The next run's args
/// have it, so this is true once per read.
pub(crate) fn lift(src: &Source, args: &[String], stderr: &str) -> bool {
    let refused = src.ctx.is_http() && !args.iter().any(|a| a == "-extension_picky") && extension_refused(stderr);
    if refused {
        tracing::debug!(host = %host(src), "fusion: hls segment extensions lifted");
        remember_hls(&src.ctx);
    }
    refused
}

fn remember_hls(ctx: &HttpCtx) {
    if let Some(origin) = super::origin(&ctx.url) {
        if let Ok(mut origins) = HLS_ORIGINS.lock() {
            if origins.len() >= 64 { origins.clear(); }
            origins.insert(origin);
        }
    }
    if let Ok(mut s) = LAX_HLS.lock() {
        if s.len() >= 256 { s.clear(); }
        s.insert(digest((&ctx.url, &ctx.headers)));
    }
}

pub(crate) fn input_args(src: &Source, start: f64, len: Option<f64>, audio_only: bool) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    // What is known of the source is kept by its own address, not by this one.
    let ctx = super::for_child(&src.ctx);
    if src.ctx.is_http() {
        if lax_hls(&src.ctx) {
            a.extend(["-protocol_whitelist", "http,https,tls,tcp,crypto", "-extension_picky", "0"].map(String::from));
            // FFmpeg declines autodetection for opaque paths with generic MIME.
            // Only a checked playlist or an explicit HLS rejection reaches here.
            if !hls_master_candidate(&src.ctx) {
                a.extend(["-f", "hls"].map(String::from));
            }
        }
        // `tls_verify` exists only on the TLS layer: ffmpeg refuses it for plain http.
        if ctx.url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
            a.extend(["-tls_verify", "1"].map(String::from));
        }
        a.extend(["-rw_timeout", "15000000"].map(String::from));
        // A playlist is never reconnected: without a Content-Length ffmpeg takes
        // its end for a cut (measured: ~2000 requests in 12 s with
        // `-reconnect_streamed`, no segment ever read). Segments are asked for
        // again by the demuxer. An unknown body may still be a playlist, hence
        // no `-reconnect_streamed` there either.
        if hls_certain(&src.ctx) {
            a.extend(["-seg_max_retry", "4"].map(String::from));
        } else {
            a.extend(["-reconnect", "1", "-reconnect_delay_max", "2"].map(String::from));
        }
        // A value with CR/LF would add header lines of its own.
        let clean = |v: &str| !v.contains(['\r', '\n']);
        a.push("-user_agent".into());
        a.push(ctx.header("user-agent").filter(|v| clean(v)).unwrap_or(crate::mpv::player::DEFAULT_USER_AGENT).into());
        if let Some(r) = ctx.header("referer").filter(|v| clean(v)) {
            a.push("-referer".into());
            a.push(r.into());
        }
        let h: String = ctx.headers.iter()
            .filter(|(k, v)| !k.eq_ignore_ascii_case("user-agent") && !k.eq_ignore_ascii_case("referer") && clean(k) && clean(v))
            .map(|(k, v)| format!("{}: {v}\r\n", super::canonical(k)))
            .collect();
        if !h.is_empty() {
            a.push("-headers".into());
            a.push(h);
        }
    }
    if start > 0.0 {
        a.push("-ss".into());
        a.push(format!("{start:.3}"));
    }
    if let Some(l) = len {
        a.push("-t".into());
        a.push(format!("{l:.3}"));
    }
    // Input-side discard: video/subtitle packets are not decoded (they may
    // still cross the network inside a muxed stream; see the cost report).
    if audio_only { a.push("-vn".into()); }
    a.extend(["-sn", "-dn", "-i"].map(String::from));
    a.push(ctx.url);
    a
}

/// A host for messages: never the url (it may carry a token).
fn host(src: &Source) -> String {
    if src.ctx.is_http() { crate::services::stream_caps::host_of(&src.ctx.url) } else { "yerel dosya".into() }
}

/// Bytes ffmpeg read over the network (`-loglevel verbose` AVIO statistics).
/// HLS reports a segment twice (its own context and the demuxer's): an equal
/// count right after another is not added again.
fn read_bytes(src: &Source, stderr: &str) -> u64 {
    if !src.ctx.is_http() {
        return 0;
    }
    let mut last = None;
    let mut sum = 0;
    for l in stderr.lines() {
        let Some(v) = l.split("Statistics: ").nth(1).and_then(|r| r.strip_suffix(" seeks").or(Some(r))).filter(|r| r.contains(" bytes read")).and_then(|r| r.split_whitespace().next()?.parse::<u64>().ok()) else { continue };
        if last != Some(v) {
            sum += v;
        }
        last = Some(v);
    }
    sum
}

/// ffmpeg's path. The first lookup runs `ffmpeg -version` (seconds on a cold
/// start): on the blocking pool, so a deadline around the caller still holds.
pub(super) async fn ffmpeg_path() -> Result<String, String> {
    tokio::task::spawn_blocking(find_ffmpeg_cached).await.ok().flatten().ok_or_else(|| "ffmpeg yok".to_owned())
}

/// Interleaved stereo f32 → mid/side.
fn split(raw: &[u8]) -> Pcm {
    let n = raw.len() / 8;
    let (mut mid, mut side) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for fr in raw.chunks_exact(8) {
        let l = f32::from_le_bytes([fr[0], fr[1], fr[2], fr[3]]);
        let r = f32::from_le_bytes([fr[4], fr[5], fr[6], fr[7]]);
        mid.push(0.5 * (l + r));
        side.push(0.5 * (l - r));
    }
    Pcm { mid, side, lead: 0.0 }
}

/// Each input's container start (`Duration: …, start: S`), in input order.
fn input_starts(stderr: &str) -> Vec<f64> {
    stderr.lines().filter(|l| l.trim_start().starts_with("Duration: ")).filter_map(|l| l.split(", start: ").nth(1)?.split(',').next()?.trim().parse().ok()).collect()
}

/// `pts_time` of the first frame the `ashowinfo@{tag}` instance saw.
fn first_pts(stderr: &str, tag: &str) -> Option<f64> {
    let at = format!("[ashowinfo@{tag} @");
    stderr.lines().find(|l| l.contains(&at)).and_then(|l| l.split("pts_time:").nth(1)?.split_whitespace().next()?.parse().ok())
}

/// The first decoded sample is where it was asked for. With `-copyts` a
/// frame's time is `start` plus the container's own start (measured: mkv
/// 47 → 47, HLS starting at 1.4 → 48.4); an encoder's priming (AAC in TS,
/// ~21 ms) stays well inside the tolerance.
fn check_start(src: &Source, stderr: &str, tag: &str, input: usize, start: f64) -> Result<(), String> {
    let gap = start_gap(src, stderr, tag, input, start)?;
    if gap.abs() > 0.1 {
        return Err(wrong_start(src, start, gap));
    }
    Ok(())
}

/// First decoded sample's time minus `start`.
fn start_gap(src: &Source, stderr: &str, tag: &str, input: usize, start: f64) -> Result<f64, String> {
    let base = input_starts(stderr).get(input).copied().unwrap_or(0.0);
    let got = first_pts(stderr, tag).ok_or_else(|| format!("{}: ilk örneğin zamanı yok", host(src)))? - base;
    Ok(got - start)
}

fn wrong_start(src: &Source, start: f64, gap: f64) -> String {
    format!("{}: yanlış zaman aralığı (istenen {start:.2} s, gelen {:.2} s)", host(src), start + gap)
}

/// The filter that marks a window's first frame time for `check_start`.
fn tap(tag: &str) -> String {
    format!("asplit=2[o{tag}][p{tag}];[p{tag}]atrim=end_sample=1,ashowinfo@{tag},anullsink")
}

/// What ffmpeg said about input it did not deliver whole. Its HLS demuxer
/// skips a segment it cannot open and joins the next one on (measured: 30 s
/// asked across one 404 segment, 23.98 s back, exit 0): the window's audio
/// jumps by a segment, and correlating it gives a shifted anchor or none —
/// read as another cut (`OtherEdit`). A read cut by the network mid-stream
/// is no window either. Either way: no evidence, a failed read.
pub(crate) fn damaged_read(stderr: &str) -> Option<&'static str> {
    const MARKS: [(&str, &str); 7] = [
        ("Failed to reconnect", "bağlantı kesildi"),
        ("Failed to open segment", "segment atlandı"),
        ("failed too many times, skipping", "segment atlandı"),
        ("Stream ends prematurely", "akış erken bitti"),
        ("Connection timed out", "bağlantı zaman aşımı"),
        ("Error in the pull function", "bağlantı kesildi"),
        ("Connection reset", "bağlantı kesildi"),
    ];
    MARKS.iter().find(|(m, _)| stderr.contains(m)).map(|(_, why)| *why)
}

/// The HTTP status or demuxer refusal behind a failed read.
fn http_fault(stderr: &str) -> Option<&'static str> {
    if extension_refused(stderr) {
        return Some("uzantı reddi");
    }
    let has = |code: &str| stderr.contains(&format!("HTTP error {code}")) || stderr.contains(&format!("Server returned {code}"));
    [("403", "403"), ("404", "404"), ("5", "5xx")].into_iter().find(|(c, _)| has(c)).map(|(_, why)| why)
}

/// [`damaged_read`] over one run's whole log, with the server's status. Two
/// lines that are no damage (measured, every byte back): a cut download that
/// `-reconnect` resumed, and, `retried` (`-seg_max_retry`), a segment's failed
/// attempt that was not the last (the given-up one says "skipping").
fn run_damage(stderr: &str, retried: bool) -> Option<String> {
    let mut cut: Vec<&str> = Vec::new();
    let mut kept = String::new();
    for l in stderr.lines() {
        let at = l.split_once("] ").map_or("", |(c, _)| c);
        if l.contains("Stream ends prematurely") {
            cut.push(at);
        } else if l.contains("Will reconnect at") {
            cut.retain(|c| *c != at);
        } else if !(retried && l.contains("Failed to open segment")) {
            kept.push_str(l);
            kept.push('\n');
        }
    }
    let why = damaged_read(&kept).or_else(|| (!cut.is_empty()).then_some("akış erken bitti"))?;
    Some(http_fault(stderr).map_or_else(|| why.to_owned(), |f| format!("{why}: {f}")))
}

/// `len` seconds of stereo-downmixed audio from `start`, 8 kHz, as mid/side,
/// and the network bytes it took. Only real samples (no padding), at least
/// half the window (a candidate's wide window may run past its end), and the
/// first one at `start`. No deadline of its own: `Reads` bounds it (dropping
/// the future kills ffmpeg).
async fn pcm(src: &Source, start: f64, len: f64) -> Result<(Pcm, u64), String> {
    let ff = ffmpeg_path().await?;
    let map = src.track();
    let graph = format!("[{map}]{};[ow]aformat=channel_layouts=stereo,aresample={RATE},aformat=sample_fmts=flt[out]", tap("w"));
    let mut bytes = 0;
    let (out, err, retried) = loop {
        let args = input_args(src, start, Some(len), true);
        let mut c = cmd(&ff);
        // `-copyts`: without it ffmpeg's HLS input seek lands on the segment's
        // start and is not trimmed to `start` (seconds off, measured on a local
        // HLS copy of a file); with it the cut is exact for every container.
        c.kill_on_drop(true)
            .args(["-hide_banner", "-nostdin", "-loglevel", "verbose", "-copyts"])
            .args(&args)
            .args(["-filter_complex", &graph, "-map", "[out]", "-f", "f32le", "-threads", "1", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = c.output().await.map_err(|e| e.to_string())?;
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        bytes += read_bytes(src, &err);
        if !lift(src, &args, &err) {
            break (out, err, args.iter().any(|a| a == "-seg_max_retry"));
        }
    };
    if let Some(why) = run_damage(&err, retried) {
        tracing::info!(host = %host(src), why, "fusion: read damaged");
        return Err(format!("{}: okuma eksik ({why})", host(src)));
    }
    if ((out.stdout.len() / 8) as f64) < len * f64::from(RATE) * 0.5 {
        // An http input that did not open at all is a failed read too.
        let fault = http_fault(&err);
        if src.ctx.is_http() && (fault.is_some() || err.contains("Error opening input")) {
            let why = fault.map_or_else(|| "açılamadı".to_owned(), |f| format!("açılamadı: {f}"));
            tracing::info!(host = %host(src), why, "fusion: read failed");
            return Err(format!("{}: okuma eksik ({why})", host(src)));
        }
        return Err(format!("{}: ses okunamadı", host(src)));
    }
    // An HLS input seek may land on the next segment (measured: 0.3–2.4 s
    // late). The first sample's time is known: a late start of at most a
    // quarter of the window is kept as `lead` (real samples only); an early
    // one, or a longer gap, is still refused.
    let gap = start_gap(src, &err, "w", 0, start)?;
    if gap < -0.1 || (gap > 0.1 && gap > 0.25 * len) {
        return Err(wrong_start(src, start, gap));
    }
    let mut p = split(&out.stdout);
    if gap > 0.1 {
        p.lead = gap;
        tracing::debug!(host = host(src), gap, "fusion: late window start");
    }
    Ok((p, bytes))
}


/// `len` seconds from mpv's own cache: an ffconcat list of dumped pieces
/// (`smartskip::stream::dump_window`; `audio`: its stream with packets), time
/// 0 = the window's start. Only the full window is accepted.
async fn pcm_concat(list: &str, audio: usize, len: f64) -> Result<Pcm, String> {
    let ff = ffmpeg_path().await?;
    let mut c = cmd(&ff);
    c.kill_on_drop(true)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-copyts", "-f", "concat", "-safe", "0", "-i", list, "-map", &format!("0:a:{audio}")])
        .args(["-af", &format!("{},aformat=channel_layouts=stereo", fingerprint::TIMELINE), "-ar", "8000", "-t", &format!("{len:.3}"), "-f", "f32le", "-threads", "1", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let out = c.output().await.map_err(|e| e.to_string())?;
    if !out.status.success() || ((out.stdout.len() / 8) as f64) < (len - 0.05) * f64::from(RATE) {
        return Err("önbellek penceresi eksik".into());
    }
    Ok(split(&out.stdout))
}

/// Several windows of one source in one ffmpeg (a start costs ~2 s with the
/// shipped full build): one input per window, each cut to its length and
/// joined. Every window must come whole (no padding) and start where asked;
/// otherwise the batch is an error (the caller reads one by one instead).
async fn pcm_many(src: &Source, wins: &[(f64, f64)]) -> Result<(Vec<Pcm>, u64), String> {
    let ff = ffmpeg_path().await?;
    let pick = |k: usize| src.stream.map_or_else(|| format!("{k}:a:0"), |i| format!("{k}:{i}"));
    let lens: Vec<usize> = wins.iter().map(|w| (w.1 * f64::from(RATE)).round() as usize).collect();
    let mut graph = String::new();
    for (k, n) in lens.iter().enumerate() {
        let t = format!("w{k}");
        graph.push_str(&format!("[{}]{};[o{t}]aformat=channel_layouts=stereo,aresample={RATE},aformat=sample_fmts=flt,atrim=end_sample={n}[a{k}];", pick(k), tap(&t)));
    }
    for k in 0..wins.len() {
        graph.push_str(&format!("[a{k}]"));
    }
    graph.push_str(&format!("concat=n={}:v=0:a=1[out]", wins.len()));
    let mut bytes = 0;
    let (out, err, retried) = loop {
        let mut c = cmd(&ff);
        c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-loglevel", "verbose", "-copyts"]);
        let mut args = Vec::new();
        for &(start, len) in wins {
            args.extend(input_args(src, start, Some(len), true));
        }
        c.args(&args).args(["-filter_complex", &graph, "-map", "[out]", "-f", "f32le", "-threads", "1", "pipe:1"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let out = c.output().await.map_err(|e| e.to_string())?;
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        bytes += read_bytes(src, &err);
        if !lift(src, &args, &err) {
            break (out, err, args.iter().any(|a| a == "-seg_max_retry"));
        }
    };
    if let Some(why) = run_damage(&err, retried) {
        return Err(format!("{}: toplu okuma eksik ({why})", host(src)));
    }
    // `atrim` only shortens: the exact total means every window is whole.
    if out.stdout.len() != lens.iter().sum::<usize>() * 8 {
        return Err(format!("{}: toplu okuma eksik", host(src)));
    }
    for (k, w) in wins.iter().enumerate() {
        check_start(src, &err, &format!("w{k}"), k, w.0)?;
    }
    let mut at = 0;
    let pcms = lens
        .iter()
        .map(|&n| {
            let p = split(&out.stdout[at * 8..(at + n) * 8]);
            at += n;
            p
        })
        .collect();
    Ok((pcms, bytes))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioInfo {
    pub index: u32,
    pub lang: Option<String>,
    pub channels: u32,
    /// ffmpeg's codec name ("aac", "eac3"); mpv reports the same names.
    pub codec: String,
    /// The stream's `title` tag ("Türkçe Dublaj"), if any.
    pub title: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeInfo {
    /// 0: unknown (`Duration: N/A`, live-style HLS, unindexed files).
    pub duration: f64,
    pub audio: Vec<AudioInfo>,
    pub video: bool,
    /// Container bitrate when ffmpeg reports one (for the network estimate).
    pub kbps: Option<f64>,
    /// Stream indices whose packets share the single candidate video's clock.
    pub muxed: Vec<u32>,
    /// First sampled PTS for each stream whose video clock passed the gate.
    pub starts: HashMap<u32, f64>,
    /// Hash of the sampled packet checksums and timestamps, scoped to this process.
    pub sample: Option<u64>,
    /// Container/playlist start time (`Duration: ..., start: S`) when reported.
    pub start_time: Option<f64>,
    /// HLS programs (variants), with the audio stream indices each lists.
    pub programs: Vec<Program>,
}

/// Maximum allowed start-PTS difference (seconds) between a separate HLS
/// video variant and its audio rendition to confirm a shared timeline.
pub const SHARED_TIMELINE_TOL: f64 = 0.120;

/// Independently confirm that a separate video variant and audio playlist
/// share one timeline from their starting PTS values.
pub fn shared_timeline_ok(video_start: Option<f64>, audio_start: Option<f64>) -> bool {
    matches!(
        (video_start, audio_start),
        (Some(v), Some(a)) if v.is_finite() && a.is_finite() && (v - a).abs() <= SHARED_TIMELINE_TOL + 1e-9
    )
}

/// One input program: its audio stream indices and whether it has a picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Program {
    pub audio: Vec<u32>,
    pub video: bool,
}

/// Programs of FFmpeg's input dump with their audio streams and picture flag.
fn program_info(log: &str) -> Vec<Program> {
    let mut out: Vec<Program> = Vec::new();
    let mut cur = false;
    for l in log.lines().map(str::trim).take_while(|l| *l != "Stream mapping:" && !l.starts_with("Output #")) {
        if l.starts_with("Program ") {
            out.push(Program::default());
            cur = true;
        } else if l.starts_with("No Program") || l.starts_with("Input #") {
            cur = false;
        } else if let (true, Some(rest), Some(p)) = (cur, l.strip_prefix("Stream #0:"), out.last_mut()) {
            let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let Ok(n) = n.parse::<u32>() else { continue };
            if rest.contains(": Audio: ") {
                if !p.audio.contains(&n) { p.audio.push(n); }
            } else if rest.contains(": Video: ") && !rest.contains("attached pic") {
                p.video = true;
            }
        }
    }
    out
}

/// Several Turkish streams that are one dub in several HLS variants: every
/// program lists at most one of them. Gives the stream of the first program
/// that has a picture (else the first) and whether that program has video
/// (one muxed variant: shared timeline). `None`: two Turkish streams share a
/// program (e.g. commentary + dub), or they are not program-split.
pub fn dub_variants(programs: &[Program], turkish: &[u32]) -> Option<(u32, bool)> {
    if programs.len() < 2 || turkish.len() < 2 { return None }
    if turkish.iter().any(|t| !programs.iter().any(|p| p.audio.contains(t))) { return None }
    if programs.iter().any(|p| p.audio.iter().filter(|a| turkish.contains(a)).count() > 1) { return None }
    let has = |p: &&Program| p.audio.iter().any(|a| turkish.contains(a));
    let p = programs.iter().filter(has).find(|p| p.video).or_else(|| programs.iter().find(has))?;
    Some((*p.audio.iter().find(|a| turkish.contains(a))?, p.video))
}

/// `ffmpeg -i` stderr → duration, audio streams (reusing SmartSkip's parser),
/// channel counts, whether there is a picture and the bitrate.
pub fn parse_probe(stderr: &str) -> ProbeInfo {
    let base = fingerprint::parse_probe(stderr);
    let mut info = ProbeInfo { duration: base.duration, programs: program_info(stderr), ..ProbeInfo::default() };
    // The audio stream whose metadata lines follow.
    let mut last_audio: Option<usize> = None;
    let hls = stderr.lines().any(|l| l.trim_start().starts_with("Input #0, hls"));
    // Streams titled from an HLS NAME (`comment`), not a real title.
    let mut named: Vec<usize> = Vec::new();
    for line in stderr.lines() {
        let l = line.trim();
        if l == "Stream mapping:" || l.starts_with("Output #") {
            break;
        }
        if l.starts_with("Stream #") || l.starts_with("Program ") || l.starts_with("Input #") {
            last_audio = None;
        }
        if l.starts_with("Duration: ") {
            info.kbps = l.split("bitrate: ").nth(1).and_then(|r| r.split_whitespace().next()).and_then(|v| v.parse().ok());
            info.start_time = l.split(", start: ").nth(1).and_then(|r| r.split(',').next()).and_then(|v| v.trim().parse().ok());
        } else if let Some(rest) = l.strip_prefix("Stream #0:") {
            let Some((head, kind)) = rest.split_once(": ") else { continue };
            if kind.starts_with("Video:") && !kind.contains("attached pic") {
                info.video = true;
            }
            let Some(desc) = kind.strip_prefix("Audio: ") else { continue };
            let digits: String = head.chars().take_while(char::is_ascii_digit).collect();
            let Ok(index) = digits.parse::<u32>() else { continue };
            // An HLS master lists a rendition once per program: one entry per stream.
            if info.audio.iter().any(|a| a.index == index) {
                continue;
            }
            let lang = base.audio.iter().find(|a| a.index == index).and_then(|a| a.lang.clone());
            let channels = if kind.contains(" mono") {
                1
            } else if kind.contains("stereo") {
                2
            } else {
                kind.split([',', ' ']).find_map(|w| {
                    let (a, b) = w.split_once('.')?;
                    Some(a.parse::<u32>().ok()? + b.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok()?)
                }).unwrap_or(0)
            };
            let codec = desc.split([' ', ',']).next().unwrap_or("").to_owned();
            info.audio.push(AudioInfo { index, lang, channels, codec, title: String::new() });
            last_audio = Some(info.audio.len() - 1);
            continue;
        } else if let (Some(k), Some(v)) = (last_audio, l.strip_prefix("title").and_then(|r| r.trim_start().strip_prefix(':'))) {
            if info.audio[k].title.is_empty() || named.contains(&k) {
                info.audio[k].title = v.trim().to_owned();
                named.retain(|&n| n != k);
            }
            continue;
        } else if let (true, Some(k), Some(v)) = (hls, last_audio, l.strip_prefix("comment").and_then(|r| r.trim_start().strip_prefix(':'))) {
            // FFmpeg's HLS demuxer keeps a rendition's NAME as `comment`
            // ("Türkçe" without LANGUAGE); a real title still wins.
            if info.audio[k].title.is_empty() {
                info.audio[k].title = v.trim().to_owned();
                named.push(k);
            }
            continue;
        }

    }
    info
}

/// The input's programs (HLS variants): the stream indices listed under
/// each `Program N` header of FFmpeg's input dump (`No Program` ends one).
fn programs_of(log: &str) -> Vec<std::collections::HashSet<u32>> {
    let mut out: Vec<std::collections::HashSet<u32>> = Vec::new();
    let mut cur = false;
    for l in log.lines().map(str::trim).take_while(|l| *l != "Stream mapping:" && !l.starts_with("Output #")) {
        if l.starts_with("Program ") {
            out.push(Default::default());
            cur = true;
        } else if l.starts_with("No Program") || l.starts_with("Input #") {
            cur = false;
        } else if let (true, Some(rest)) = (cur, l.strip_prefix("Stream #0:")) {
            let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let (Ok(n), Some(p)) = (n.parse(), out.last_mut()) { p.insert(n); }
        }
    }
    out
}

/// The packet-copy probe maps real video first, then all audio streams. Use
/// FFmpeg's explicit input/output map, never infer a stream index from order.
fn packet_evidence(info: &mut ProbeInfo, log: &str, packets: &[u8]) {
    let Ok(text) = std::str::from_utf8(packets) else { return };
    let mut clocks = std::collections::BTreeMap::new();
    let mut spans = std::collections::BTreeMap::<u32, (f64, f64)>::new();
    for line in text.lines() {
        if let Some((id, ratio)) = line.strip_prefix("#tb ").and_then(|l| l.split_once(": ")) {
            if let (Ok(id), Some((n, d))) = (id.parse::<u32>(), ratio.split_once('/')) {
                if let (Ok(n), Ok(d)) = (n.parse::<f64>(), d.parse::<f64>()) {
                    if n > 0.0 && d > 0.0 { clocks.insert(id, n / d); }
                }
            }
        } else if !line.starts_with('#') {
            let mut cols = line.split(',').map(str::trim);
            let id = cols.next().and_then(|v| v.parse::<u32>().ok());
            let pts = cols.nth(1).and_then(|v| v.parse::<f64>().ok());
            if let (Some(id), Some(pts)) = (id, pts) {
                if let Some(tb) = clocks.get(&id) {
                    let t = pts * tb;
                    let span = spans.entry(id).or_insert((t, t));
                    *span = (span.0.min(t), span.1.max(t));
                }
            }
        }
    }
    if spans.is_empty() { return }
    info.sample = Some(digest(packets));
    // Input → output stream, from FFmpeg's own map.
    let map: Vec<(u32, u32)> = log.lines().filter_map(|line| {
        let (input, output) = line.trim().strip_prefix("Stream #0:").and_then(|l| l.split_once(" -> #0:"))?;
        Some((input.parse().ok()?, output.split_whitespace().next()?.parse().ok()?))
    }).collect();
    if !text.lines().any(|l| l == "#media_type 0: video") {
        if !info.video && info.programs.len() <= 1 {
            for (input, out) in map {
                if let Some(&(a, b)) = spans.get(&out) {
                    if b - a >= 0.5 { info.starts.insert(input, a); }
                }
            }
        }
        return;
    }
    // Adaptive HLS: one program per variant, a shared audio rendition listed
    // under each. Only the clock of output 0's video counts, and only audio
    // its own program(s) carry; other variants' pictures are not evidence.
    let programs = programs_of(log);
    let allowed: Option<std::collections::HashSet<u32>> = if programs.len() > 1 {
        let Some(&(vin, _)) = map.iter().find(|(_, o)| *o == 0) else { return };
        let set: std::collections::HashSet<u32> = programs.iter().filter(|p| p.contains(&vin)).flatten().copied().collect();
        if set.is_empty() { return }
        Some(set)
    } else {
        if text.lines().filter(|l| l.starts_with("#media_type ") && l.ends_with(": video")).count() != 1 { return }
        None
    };
    let Some(&(v0, v1)) = spans.get(&0) else { return };
    for &(input, out) in &map {
        if !info.audio.iter().any(|a| a.index == input) { continue }
        if allowed.as_ref().is_some_and(|s| !s.contains(&input)) { continue }
        if let Some(&(a0, a1)) = spans.get(&out) {
            if (a0 - v0).abs() <= 0.12 && a1.min(v1) - a0.max(v0) >= 0.5 {
                info.muxed.push(input);
                info.starts.insert(input, a0);
            }
        }
    }
}

type Key = (u64, Option<u32>, i64, i64);

/// Cap of a background probe of a found candidate (`Reads::prefetch`).
pub const PREFETCH_CAP: Duration = Duration::from_secs(8);

/// A packet read is cut at [`PROBE_SOFT`] while the host is silent, at
/// [`PROBE_HARD`] once ffmpeg has listed the input's streams.
const PROBE_SOFT: Duration = Duration::from_secs(12);
const PROBE_HARD: Duration = Duration::from_secs(25);

/// A probe's input analysis bound (input options, before `-i`): 1.5 s of
/// stream / 1 MB is enough for codec, channels, language and title, and
/// stops ffmpeg's default 5 s / 5 MB scan of a slow host (~5.5 s per probe).
const PROBE_LIMITS: [&str; 4] = ["-analyzeduration", "1500000", "-probesize", "1000000"];

/// Least uninterrupted `paused-for-cache` wait that marks the playing host
/// as unable to feed the video and a candidate too (`Reads::starved`).
#[cfg(not(test))]
pub const STARVE_MIN: Duration = Duration::from_secs(6);
#[cfg(test)]
pub const STARVE_MIN: Duration = Duration::from_millis(300);

/// How long a wait for the player's network ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Go,
    /// The deadline came first; `frozen`: the video stood still for its
    /// network on every sample of a wait of at least [`STARVE_MIN`].
    Timeout { frozen: bool },
}

/// One Fusion search's reads: PCM windows kept for reuse (the video's across
/// candidates, a candidate's across the two analysis modes), and their cost.
/// A failure is kept too (not retried in this search); a deadline is not.
#[derive(Default)]
pub struct Reads {
    /// Test override of a packet read's (soft, hard) caps.
    probe_caps: Option<(Duration, Duration)>,
    // Session-local only. A different header context may work on a shared CDN.
    denied: Mutex<HashMap<String, HashSet<u64>>>,
    shared: Option<Arc<shared::Windows>>,
    pcm: Mutex<HashMap<Key, Result<Arc<Pcm>, String>>>,
    /// Concurrent candidates share the main windows. Recheck held_for after
    /// waiting for the other reader, including batched and cache-only reads.
    main_read: tokio::sync::Mutex<()>,
    /// Set for a search (`keep_main_reads`): this value and the search's end.
    keep: Mutex<Option<(std::sync::Weak<Self>, Instant)>>,
    /// The main window still being read after its candidate's time ended.
    kept: Mutex<Option<(Key, tokio::task::AbortHandle)>>,
    /// Manifest decisions scoped to the complete request context.
    manifests: Mutex<HashMap<u64, Arc<tokio::sync::OnceCell<Option<Manifest>>>>>,
    pub spawns: AtomicU32,
    pub bytes: AtomicU64,
    pub probe_ms: AtomicU64,
    pub pcm_ms: AtomicU64,
    pub corr_ms: AtomicU64,
    /// The playing video's own buffer (set by the player side).
    cache: Mutex<Option<MainCache>>,
    pub cache_hits: AtomicU32,
    /// Finding and dumping windows in that buffer (decoding is in `pcm_ms`).
    pub cache_ms: AtomicU64,
    /// Windows read from that buffer, in order: every candidate is matched
    /// against these first (the buffer moves on; their samples stay).
    near_held: Mutex<Vec<Key>>,
    /// Keys that just missed mpv's cache in `pcm_near`: `read_one` consumes
    /// the mark to skip a redundant second cache dump and read remotely.
    near_missed: Mutex<HashSet<Key>>,
    /// Probes by context: a prefetched one is shared with the candidate's
    /// own turn (a failure is not kept; the next caller probes again).
    probes: Mutex<HashMap<u64, Arc<tokio::sync::OnceCell<ProbeInfo>>>>,
    /// First picture PTS of a separate HLS video variant, by context: read
    /// beside the audio child's probe, awaited by the candidate's turn (a
    /// failure is not kept).
    video_starts: Mutex<HashMap<u64, Arc<tokio::sync::OnceCell<f64>>>>,
    /// The player waits for the network (set by the player side): no new
    /// remote read starts meanwhile.
    waiting: Mutex<Option<Waiting>>,
    /// Times a remote read waited for the player's buffer to refill.
    pub deferred: AtomicU32,
    /// The playing video is about to stall (set by the player side): remote
    /// reads in flight are cut and restart once `waiting` clears.
    stopping: Mutex<Option<Waiting>>,
    /// Remote reads cut that way.
    pub cut: AtomicU32,
    /// Time remote reads spent held back for the player (waits before a
    /// read, reads cut and restarted): this side's share of a slow search,
    /// apart from the network's.
    pub held_ms: AtomicU64,
    /// Longest probe that did answer: what this line needs for one.
    slowest_ms: AtomicU64,
    /// The playing video's host serves only from the start (set by the
    /// player side): a ranged read of it returns the wrong stretch and takes
    /// the playing stream's bandwidth, so its windows come from the buffer
    /// only (live, 2026-12-07: "yanlış zaman aralığı").
    pub main_from_start: AtomicBool,
    /// A candidate's own probe (not a background prefetch) waited its whole
    /// time while the playing video stood still for its network
    /// (`paused-for-cache` on every sample, at least [`STARVE_MIN`]): the
    /// playing host is slower than the video, every next candidate would
    /// wait the same (live, 2026-12-07: Pixeldrain ~1.0 MB/s for 1.26 MB/s).
    /// A low buffer alone is no evidence (live, 2026-12-08: a prefetch set
    /// it while the video played with 0 dropped frames).
    pub starved: AtomicBool,
    /// The playing video's host (set by the player side): a candidate on
    /// another host shares no server with it.
    main_host: Mutex<Option<String>>,
    /// The playing video stands still for its network (`paused-for-cache`).
    paused: Mutex<Option<Waiting>>,
    /// Monotonic counter incremented whenever an audio anchor is found.
    pub anchors_found: AtomicU64,
}

/// How long a main window is read on after its candidate's time.
const MAIN_GRACE: Duration = Duration::from_secs(20);

/// Ends `Reads::keep_main_reads`: no main read outlives its search.
pub struct KeptReads(Arc<Reads>);

impl Drop for KeptReads {
    fn drop(&mut self) {
        if let Ok(mut k) = self.0.keep.lock() { k.take(); }
        if let Some((_, t)) = self.0.kept.lock().ok().and_then(|mut k| k.take()) { t.abort(); }
    }
}

/// How much slower than the measured fast line this one is: from its slowest
/// answered probe (up to 6 s is ordinary) or the time reads waited for the
/// player's own buffer (up to 4 s is an ordinary start).
fn pace(slowest_ms: u64, held_ms: u64) -> f64 {
    let probe = slowest_ms as f64 / 6000.0;
    let held = 1.0 + (held_ms as f64 - 4000.0) / 16000.0;
    probe.max(held).clamp(1.0, 2.0)
}

/// Whether the playing video waits for its network or has too little
/// buffered to share it (`playback::may_read`).
pub type Waiting = Arc<dyn Fn() -> bool + Send + Sync>;

/// Dumps `[a, b]` of the playing video from mpv's cache: a guard that owns
/// the pieces (removed on drop), their ffconcat list and its audio stream with
/// packets (`0:a:N`). Errs when the window
/// is not wholly buffered or the selected audio is not the analysed stream.
pub type Dump = Arc<dyn Fn(f64, f64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(Box<dyn Send>, String, usize), String>> + Send>> + Send + Sync>;

/// The stretches of the playing video its buffer holds, and the playback
/// position; `None` when the buffer does not hold the analysed audio.
pub type Ranges = Arc<dyn Fn() -> Option<(Vec<(f64, f64)>, f64)> + Send + Sync>;

struct MainCache {
    identity: u64,
    stream: Option<u32>,
    dump: Dump,
    ranges: Ranges,
}

/// A `len`-second window inside a buffered stretch, clear of the windows
/// `taken`, nearest to starting just ahead of the playback position `pos`.
/// Ahead of it, the buffer stays until played; behind it, the back buffer is
/// pruned as playback goes (50 MiB: about 7 s of a 4K remux), so a window
/// there costs more distance. The stretch's edges are kept clear by a second.
fn pick_near(ranges: &[(f64, f64)], pos: f64, len: f64, taken: &[f64]) -> Option<f64> {
    const EDGE: f64 = 1.0;
    let ideal = pos + EDGE;
    let cost = |x: f64| if x >= ideal { x - ideal } else { 2.0 * (ideal - x) };
    ranges
        .iter()
        .filter_map(|&(s, e)| {
            let (lo, hi) = (s + EDGE, e - EDGE - len);
            (hi >= lo).then_some((lo, hi))
        })
        .flat_map(|(lo, hi)| {
            let at = ideal.clamp(lo, hi);
            let n = ((hi - lo) / len).ceil() as i64 + 1;
            (-n..=n).map(move |k| at + k as f64 * len).chain([lo, hi]).filter(move |x| (lo..=hi).contains(x))
        })
        .filter(|x| taken.iter().all(|t| (x - t).abs() >= len))
        .min_by(|a, b| cost(*a).total_cmp(&cost(*b)))
}

/// A snapshot of `Reads`' counters, for per-candidate deltas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub spawns: u32,
    pub bytes: u64,
    pub probe_ms: u64,
    pub pcm_ms: u64,
    pub corr_ms: u64,
    pub cache_ms: u64,
    pub held_ms: u64,
}



/// A source's identity in this search: the whole url (a query may name
/// another rendition), held in memory only; never logged.
fn identity(ctx: &HttpCtx) -> u64 {
    digest((ctx.media_name(), &ctx.headers))
}

fn ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

/// A held window that contains `want` (the other mode's wider search range):
/// its samples, sliced. Not when the held one ended early (end of file).
fn covering(m: &HashMap<Key, Result<Arc<Pcm>, String>>, want: &Key) -> Option<Result<Arc<Pcm>, String>> {
    m.iter().find_map(|(k, v)| {
        let p = v.as_ref().ok()?;
        if k.0 != want.0 || k.1 != want.1 || k.2 > want.2 || k.2 + k.3 < want.2 + want.3 {
            return None;
        }
        slice(p, k, want).map(Ok)
    })
}

fn slice_bounds(p: &Pcm, k: &Key, want: &Key) -> Option<(usize, usize, f64)> {
    // Measured from the held window's first real sample.
    let from = (want.2 - k.2) as f64 / 1000.0 - p.lead;
    let lead = (-from).max(0.0);
    let a = (from.max(0.0) * f64::from(RATE)).round() as usize;
    let b = a + ((want.3 as f64 / 1000.0 - lead) * f64::from(RATE)).round().max(0.0) as usize;
    (lead <= 0.25 * want.3 as f64 / 1000.0 && b > a && b <= p.mid.len() && b <= p.side.len())
        .then_some((a, b, lead))
}

fn slice(p: &Pcm, k: &Key, want: &Key) -> Option<Arc<Pcm>> {
    let (a, b, lead) = slice_bounds(p, k, want)?;
    Some(Arc::new(Pcm { mid: p.mid[a..b].to_vec(), side: p.side[a..b].to_vec(), lead }))
}

/// Resolved Turkish audio rendition and its lowest-bitrate video variant from
/// an HLS master playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LightHls {
    pub audio: String,
    pub video: Option<String>,
}

/// Registrable domain of a host, approximated without a suffix list: the
/// last two labels, three under a two-letter country code's generic second
/// level (`example.com.tr`, `example.co.uk`). An IP address is itself.
fn site_of(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') { return host; }
    let labels: Vec<&str> = host.split('.').collect();
    const SECOND: [&str; 12] = ["com", "net", "org", "co", "gov", "edu", "gen", "web", "biz", "info", "tv", "bel"];
    let n = if labels.len() >= 3 && labels[labels.len() - 1].len() == 2 && SECOND.contains(&labels[labels.len() - 2]) { 3 } else { 2 };
    labels[labels.len().saturating_sub(n)..].join(".")
}

/// A rendition/variant url the light path may follow from the master at
/// `base`: the same origin, or an https host of the same site (a CDN
/// subdomain). Credentials are kept to the master's origin (`headers_for`).
fn same_site(u: &reqwest::Url, base: &reqwest::Url) -> bool {
    if u.origin() == base.origin() { return true; }
    u.scheme() == "https" && matches!((u.host_str(), base.host_str()), (Some(a), Some(b)) if site_of(a) == site_of(b))
}

/// A rendition NAME reduced to what tells one dub from another: lower-case
/// words without codec, channel, bitrate or quality words.
pub(crate) fn dub_name(name: &str) -> String {
    // Language and dub words too: every NAME here already names Turkish.
    const NOISE: [&str; 28] = ["aac", "ac3", "eac3", "stereo", "mono", "surround", "hq", "lq", "high", "low", "kbps", "ch", "dd", "ddp", "audio", "ses",
        "türkçe", "turkce", "turkish", "tr", "tur", "türk", "turk", "dublaj", "dublajlı", "dublajli", "dub", "dubbed"];
    let t = name.replace('İ', "i").to_lowercase();
    // "128", "64k": a bitrate, not a name.
    let number = |w: &str| { let d = w.trim_end_matches('k'); !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()) };
    t.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty() && !NOISE.contains(w) && !number(w))
        .collect::<Vec<_>>().join(" ")
}

fn attrs(line: &str) -> Vec<(String, String)> {
    let rest = line.split_once(':').map_or("", |(_, r)| r);
    let (mut out, mut cur, mut q) = (Vec::new(), String::new(), false);
    for c in rest.chars().chain(std::iter::once(',')) {
        match c {
            '"' => q = !q,
            ',' if !q => {
                if let Some((k, v)) = cur.split_once('=') {
                    out.push((k.trim().to_ascii_uppercase(), v.trim().to_owned()));
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    out
}

// Only exclude when *every* variant explicitly references a group with
// exclusively foreign language tags. Unknown/muxed streams still need a probe.
fn foreign_audio_only(body: &str) -> bool {
    let mut groups = HashSet::new();
    let mut foreign = HashSet::new();
    let mut possible = HashSet::new();
    for line in body.lines().map(str::trim) {
        let variant = line.starts_with("#EXT-X-STREAM-INF:");
        if !variant && !line.starts_with("#EXT-X-MEDIA:") { continue; }
        let a = attrs(line);
        let get = |k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        if variant {
            let Some(id) = get("AUDIO") else { return false };
            groups.insert(id.to_owned());
        } else if get("TYPE") == Some("AUDIO") {
            let Some(id) = get("GROUP-ID") else { return false };
            let lang = super::Lang::of(get("LANGUAGE").unwrap_or(""), "");
            if matches!(lang, super::Lang::Tagged(_)) && !lang.turkish() {
                foreign.insert(id.to_owned());
            } else {
                possible.insert(id.to_owned());
            }
        }
    }
    !groups.is_empty() && groups.is_subset(&foreign) && groups.is_disjoint(&possible)
}

/// A single Turkish external rendition linked by an actual variant, together
/// with the lowest-bandwidth video variant in that audio group. Never infer
/// audio equivalence from video bandwidth or a default flag.
///
/// Turkish: `LANGUAGE` is a Turkish tag, or (no other language tag) the
/// `NAME` itself names Turkish audio ("Türkçe", "TR Dublaj"). Commentary and
/// description renditions never count. Several Turkish renditions are taken
/// only when they are one dub in several groups/bitrates (same NAME after
/// codec/channel words): the DEFAULT one, else the one most variants use.
pub(crate) fn pick_light_hls_pair(body: &str, base: &str) -> Option<LightHls> {
    if !body.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") {
        return None;
    }
    let base = reqwest::Url::parse(base).ok()?;
    let resolve = |u: &str| -> Option<String> {
        let mut u = base.join(u.trim()).ok()?;
        u.set_fragment(None);
        (same_site(&u, &base) && matches!(u.scheme(), "http" | "https") && !(base.scheme() == "https" && u.scheme() == "http")
            && u.username().is_empty() && u.password().is_none() && u != base).then(|| u.to_string())
    };
    // `KEY=value` / `KEY="value"` attributes (commas inside quotes kept).
    let get = |a: &[(String, String)], k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let mut audio = Vec::new();
    let mut groups = HashSet::new();
    let mut variants: Vec<(String, u64, Option<String>)> = Vec::new();
    let mut lines = body.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line.starts_with("#EXT-X-MEDIA:") {
            let a = attrs(line);
            if get(&a, "TYPE").as_deref() == Some("AUDIO") { audio.push(a); }
        } else if line.starts_with("#EXT-X-STREAM-INF:") {
            let uri = lines.by_ref().find(|n| !n.is_empty())?;
            if uri.starts_with('#') { return None; }
            let a = attrs(line);
            if let Some(group) = get(&a, "AUDIO") {
                let bw = get(&a, "BANDWIDTH").and_then(|v| v.parse::<u64>().ok()).unwrap_or(u64::MAX);
                groups.insert(group.clone());
                variants.push((group, bw, resolve(uri)));
            }
        }
    }
    // (uri, group, dub name, DEFAULT=YES)
    let mut tr: Vec<(String, String, String, bool)> = Vec::new();
    let mut other = HashSet::new();
    for a in audio {
        let group = get(&a, "GROUP-ID")?;
        if group.is_empty() || !groups.contains(&group) { continue; }
        let mut keys = HashSet::new();
        if !a.iter().all(|(key, _)| keys.insert(key)) { return None; }
        let name = get(&a, "NAME").unwrap_or_default();
        let tag = get(&a, "LANGUAGE").unwrap_or_default();
        let tagged = super::turkish_tag(&tag);
        // A Turkish tag whose NAME names something else: the full probe decides.
        if tagged && !super::Lang::Tagged("tr".into()).names_untagged(&name) { return None; }
        let untagged = matches!(super::Lang::of(&tag, ""), super::Lang::Unknown);
        if !(tagged || (untagged && super::Lang::of("", &name).named_turkish())) {
            if let Some(uri) = get(&a, "URI").and_then(|u| resolve(&u)) { other.insert(uri); }
            continue;
        }
        // Commentary / audio description: never the dub.
        if super::is_commentary(&name) || get(&a, "CHARACTERISTICS").is_some_and(|c| c.contains("public.accessibility")) {
            if let Some(uri) = get(&a, "URI").and_then(|u| resolve(&u)) { other.insert(uri); }
            continue;
        }
        let default = get(&a, "DEFAULT");
        if default.as_deref().is_some_and(|v| !matches!(v, "YES" | "NO")) { return None; }
        if let Some(ch) = get(&a, "CHANNELS") {
            if ch.split('/').next()?.parse::<u32>().ok()? == 0 { return None; }
        }
        // A muxed Turkish track (no URI): the full probe decides.
        let uri = resolve(&get(&a, "URI").filter(|u| !u.is_empty())?)?;
        tr.push((uri, group, dub_name(&name), default.as_deref() == Some("YES")));
    }
    // Two different Turkish dubs (another studio, another mix name): the
    // full probe decides. One dub in several groups/bitrates: one of them.
    // Two Turkish renditions in one group are two alternatives, not variants.
    let first = tr.first()?;
    if tr.iter().any(|t| t.2 != first.2 || tr.iter().filter(|u| u.1 == t.1).count() > 1) { return None; }
    let uses = |g: &str| variants.iter().filter(|(vg, _, u)| vg == g && u.is_some()).count();
    let (audio_uri, group) = tr.iter().enumerate()
        .filter(|(_, t)| !other.contains(&t.0))
        .max_by_key(|(i, t)| (t.3, uses(&t.1), std::cmp::Reverse(*i)))
        .map(|(_, t)| (t.0.clone(), t.1.clone()))?;
    if tr.iter().any(|t| other.contains(&t.0)) { return None; }
    let video_uri = variants
        .into_iter()
        .filter(|(g, _, u)| g == &group && u.as_deref() != Some(audio_uri.as_str()))
        .filter_map(|(_, bw, u)| Some((bw, u?)))
        .min_by_key(|(bw, _)| *bw)
        .map(|(_, u)| u);
    Some(LightHls { audio: audio_uri, video: video_uri })
}

#[cfg(test)]
fn pick_light_hls(body: &str, base: &str) -> Option<String> {
    pick_light_hls_pair(body, base).map(|p| p.audio)
}

#[derive(Clone)]
struct Manifest {
    foreign_only: bool,
    audio: Option<String>,
    video: Option<String>,
    version: Option<(u64,u64)>,
    masked: bool,
    nested: bool,
}

// No credential-bearing playlist body is retained. A .m3u8 suffix by itself
// is not evidence. Reject unsafe references even when a playlist is mislabelled.
fn inspect_playlist(body: &[u8], base: &str) -> Option<Manifest> {
    let text = std::str::from_utf8(body).ok()?.trim_start_matches('\u{feff}').trim();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next()? != "#EXTM3U" { return None; }
    let url = reqwest::Url::parse(base).ok()?;
    let mut media = false;
    let mut variant = false;
    let mut pending = false;
    let mut masked = false;
    let mut closed = false;
    for line in lines {
        if line.starts_with("#EXTINF:") || line.starts_with("#EXT-X-STREAM-INF:") {
            if pending { return None; }
            pending = true;
            media |= line.starts_with("#EXTINF:");
            variant |= line.starts_with("#EXT-X-STREAM-INF:");
        } else if line == "#EXT-X-ENDLIST" {
            closed = true;
        } else if !line.starts_with('#') {
            if !pending { return None; }
            pending = false;
            let part = url.join(line).ok()?;
            if !matches!(part.scheme(),"http"|"https") || (url.scheme()=="https" && part.scheme()!="https")
                || !part.username().is_empty() || part.password().is_some() {return None;}
            if media {
                let ext=part.path().rsplit('/').next()?.rsplit_once('.').map_or("",|(_,e)|e);
                masked |= !matches!(ext.to_ascii_lowercase().as_str(),
                    "ts"|"mpegts"|"aac"|"m4s"|"m4a"|"mp4"|"m4v"|"mp3"|"ac3"|"eac3"|"cmfv"|"cmfa"|"fmp4");
            }
        }
    }
    if pending || media == variant { return None; }
    let light = pick_light_hls_pair(text, base);
    Some(Manifest {
        foreign_only: variant && foreign_audio_only(text),
        audio: light.as_ref().map(|l| l.audio.clone()),
        video: light.and_then(|l| l.video),
        version:(media && closed).then(||(0,digest(body))),
        masked,
        nested: variant,
    })
}

/// Redirect hops a manifest fetch follows (by hand, see `fetch_manifest`).
const MANIFEST_HOPS: usize = 3;

/// The next hop of a manifest redirect: http(s) only, never https → http,
/// no userinfo.
fn manifest_hop(at: &reqwest::Url, location: &str) -> Option<reqwest::Url> {
    let n = at.join(location.trim()).ok()?;
    (matches!(n.scheme(), "http" | "https") && !(at.scheme() == "https" && n.scheme() == "http")
        && n.username().is_empty() && n.password().is_none()).then_some(n)
}

/// `ctx`'s headers for a request to `url`: all of them on `ctx`'s own
/// origin; elsewhere (a redirect, a CDN rendition) none that carries
/// credentials (cookie, authorization, token…). Referer/User-Agent stay.
pub(crate) fn headers_for(ctx: &HttpCtx, url: &str) -> std::collections::BTreeMap<String, String> {
    let same = super::origin(url).is_some_and(|o| super::origin(&ctx.url) == Some(o));
    ctx.headers.iter().filter(|(k, _)| same || !super::sensitive(k)).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// One bounded GET (<= 256 KB, 3 s a hop, TLS verified), shared by the
/// audio rendition decision, the version stamp and FFmpeg input selection.
/// At most `MANIFEST_HOPS` redirects, followed by hand: credentials never
/// go to another origin. The main player's UA unless the source has one.
async fn fetch_manifest(reads: &Reads, ctx: &HttpCtx) -> Option<Manifest> {
    let client = crate::util::http::no_redirect();
    let mut at = reqwest::Url::parse(&ctx.url).ok()?;
    let mut hops = 0;
    let mut resp = loop {
        let mut rq = client.get(at.clone()).timeout(reads.paced(Duration::from_secs(3)));
        for (k, v) in headers_for(ctx, at.as_str()) {
            rq = rq.header(super::canonical(&k), v);
        }
        if !ctx.headers.keys().any(|k| k.eq_ignore_ascii_case("user-agent")) {
            rq = rq.header(reqwest::header::USER_AGENT, crate::mpv::player::DEFAULT_USER_AGENT);
        }
        let r = rq.send().await.ok()?;
        if !r.status().is_redirection() {
            break r;
        }
        hops += 1;
        if hops > MANIFEST_HOPS { return None; }
        at = manifest_hop(&at, r.headers().get(reqwest::header::LOCATION)?.to_str().ok()?)?;
    };
    if resp.status() == reqwest::StatusCode::FORBIDDEN {
        reads.forbid(ctx);
    }
    if !resp.status().is_success() {
        return None;
    }
    let base = resp.url().to_string();
    let mut body: Vec<u8> = Vec::new();
    while let Some(c) = resp.chunk().await.ok()? {
        if body.len() + c.len() > 256 * 1024 { return None; }
        body.extend_from_slice(&c);
        if body.len() < 16 { continue; }
        // Not a playlist (a media file): stop at the first chunk.
        if !String::from_utf8_lossy(&body[..body.len().min(16)]).trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") {
            return None;
        }
    }
    inspect_playlist(&body, &base)
}

/// An http url whose path names no media container: it may be a masked
/// playlist (`/play/abc`, `.../index.png`). `fetch_manifest` decides by the
/// body's first bytes (`#EXTM3U`), a media file stops at its first chunk.
fn opaque_path(url: &str) -> bool {
    const MEDIA: [&str; 22] = ["mp4", "m4v", "mkv", "webm", "mov", "avi", "ts", "m2ts", "mts", "flv", "wmv", "mpg", "mpeg",
        "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "mpd", "m3u8"];
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let last = u.path().rsplit('/').next().unwrap_or("");
    !last.rsplit_once('.').is_some_and(|(_, e)| MEDIA.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn hls_master_candidate(ctx: &HttpCtx) -> bool {
    ctx.is_http() && reqwest::Url::parse(&ctx.url).is_ok_and(|u| u.path().to_ascii_lowercase().ends_with(".m3u8"))
}

impl Reads {
    pub(crate) fn playing() -> Self {
        Self { shared: Some(shared::current()), ..Self::default() }
    }

    fn publish(&self, key: Key, p: &Arc<Pcm>) {
        if let Some(shared) = &self.shared { shared.put(key, p.clone()); }
    }

    fn forbid(&self, ctx: &HttpCtx) {
        if !ctx.is_http() { return; }
        let host = crate::services::stream_caps::host_of(&ctx.url);
        if let Ok(mut denied) = self.denied.lock() {
            denied.entry(host).or_default().insert(digest(&ctx.headers));
        }
    }

    pub(crate) fn forbidden(&self, ctx: &HttpCtx) -> bool {
        if !ctx.is_http() { return false; }
        let host = crate::services::stream_caps::host_of(&ctx.url);
        self.denied.lock().is_ok_and(|d| d.get(&host)
            .is_some_and(|keys| keys.len() >= 2 || keys.contains(&digest(&ctx.headers))))
    }

    fn check_manifest(ctx: &HttpCtx) -> bool {
        hls_master_candidate(ctx) || (ctx.is_http() && (opaque_path(&ctx.url) || super::origin(&ctx.url)
            .is_some_and(|o| HLS_ORIGINS.lock().is_ok_and(|s| s.contains(&o)))))
    }

    async fn manifest(&self, ctx: &HttpCtx, deadline: Instant) -> Option<Manifest> {
        if !Self::check_manifest(ctx) || self.forbidden(ctx) { return None; }
        let cell = self.manifests.lock().ok()?.entry(digest((&ctx.url,&ctx.headers))).or_default().clone();
        let info = tokio::time::timeout_at(deadline.into(), cell.get_or_init(|| fetch_manifest(self, ctx))).await.ok()?.clone()?;
        // Segment suffixes are hidden behind variant playlists. Use the same
        // network-only demuxer mode for a confirmed master, never a bare URL.
        // A playlist behind an opaque url (no `.m3u8`) is not auto-detected
        // by ffmpeg either: checked here by its own `#EXTM3U` body.
        if info.masked || info.nested || !hls_master_candidate(ctx) { remember_hls(ctx); }
        seen_hls(ctx);
        Some(info)
    }

    pub(crate) async fn version(&self, ctx: &HttpCtx, deadline: Instant) -> Option<(u64,u64)> {
        if let Some(info) = self.manifest(ctx, deadline).await { return info.version; }
        if self.forbidden(ctx) { return None; }
        crate::services::stream_caps::fusion_version(ctx).await
    }

    /// Resolve BEFORE selecting a stream. Probe, PCM and audio-add then use
    /// the same child, its own ff-index and its own time base throughout.
    /// Also returns the master's lowest-bandwidth video variant when present
    /// so visual matching can run without losing the master video context.
    /// That variant's first PTS, needed right after the audio probe, is read
    /// beside it instead of after it.
    pub async fn light_src_with_video(self: &Arc<Self>, ctx: &HttpCtx, deadline: Instant) -> Option<(HttpCtx, Option<HttpCtx>)> {
        self.light(ctx, deadline, |video| {
            let me = self.clone();
            tokio::spawn(async move { me.video_start_pts(&video, deadline).await; });
        }).await
    }

    async fn light(&self, ctx: &HttpCtx, deadline: Instant, early: impl FnOnce(HttpCtx)) -> Option<(HttpCtx, Option<HttpCtx>)> {
        if !Self::check_manifest(ctx) || !self.flowing(deadline).await { return None; }
        let manifest = self.manifest(ctx, deadline).await?;
        let url = manifest.audio?;
        let video = manifest.video.map(|u| child_ctx(ctx, u));
        if let Some(v) = &video { early(v.clone()); }
        // A rendition on a CDN host gets no credential header of the page's origin.
        let child = child_ctx(ctx, url);
        let p = self.probe(&Source { ctx: child.clone(), stream: None }, deadline).await.ok()?;
        if p.video || p.audio.len() != 1 { return None; }
        let track = &p.audio[0];
        let lang = super::Lang::of(track.lang.as_deref().unwrap_or(""), "");
        if matches!(lang, super::Lang::Tagged(_)) && !lang.turkish() { return None; }
        super::Lang::Tagged("tr".into()).names_untagged(&track.title).then_some((child, video))
    }

    pub async fn light_src(&self, ctx: &HttpCtx, deadline: Instant) -> Option<HttpCtx> {
        self.light(ctx, deadline, |_| ()).await.map(|(audio, _)| audio)
    }

    /// First video packet PTS (or container start time) of a separate HLS
    /// video variant, used to independently verify timeline alignment with a
    /// separate audio rendition (`shared_timeline_ok`).
    pub async fn video_start_pts(&self, ctx: &HttpCtx, deadline: Instant) -> Option<f64> {
        let cell = self.video_starts.lock().ok()?.entry(digest((&ctx.url, &ctx.headers))).or_default().clone();
        tokio::time::timeout_at(deadline.into(), cell.get_or_try_init(|| async {
            self.read_video_start(ctx, deadline).await.ok_or(())
        })).await.ok()?.ok().copied()
    }

    async fn read_video_start(&self, ctx: &HttpCtx, deadline: Instant) -> Option<f64> {
        let src = Source { ctx: ctx.clone(), stream: None };
        if src.ctx.is_http() && self.wait_flow(&src, deadline).await != Flow::Go {
            return None;
        }
        let mut end = deadline.min(Instant::now() + self.paced(Duration::from_secs(6)));
        if self.forbidden(ctx) { return None; }
        let _ = self.manifest(ctx, end).await;
        if self.forbidden(ctx) || Instant::now() >= end { return None; }
        let ff = tokio::time::timeout_at(end.into(), ffmpeg_path()).await.ok()?.ok()?;
        let (err, packets) = loop {
            let mut c = cmd(&ff);
            let args = input_args(&src, 0.0, Some(0.85), false);
            c.kill_on_drop(true)
                .args(["-hide_banner", "-nostdin", "-loglevel", "verbose", "-copyts"])
                .args(PROBE_LIMITS)
                .args(&args)
                .args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "pipe:1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            self.spawns.fetch_add(1, Ordering::Relaxed);
            let t = Instant::now();
            let soft = end.min(t + self.paced(Duration::from_secs(5)));
            let out = run_probe(c, soft, end).await.ok()?.ok()?;
            self.probe_ms.fetch_add(ms(t), Ordering::Relaxed);
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            self.bytes.fetch_add(read_bytes(&src, &err), Ordering::Relaxed);
            if !out.status.success() && probe_error_detail(&err).contains("403") {
                self.forbid(ctx);
                return None;
            }
            if lift(&src, &args, &err) {
                // Its own window for the relaxed read.
                end = deadline.min(Instant::now() + self.paced(Duration::from_secs(6)));
                continue;
            }
            break (err, out.status.success().then_some(out.stdout));
        };
        if let Some(bytes) = packets {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let mut tb: Option<f64> = None;
                let mut first: Option<f64> = None;
                for line in text.lines() {
                    if let Some(ratio) = line.strip_prefix("#tb 0: ") {
                        if let Some((n, d)) = ratio.split_once('/') {
                            if let (Ok(n), Ok(d)) = (n.parse::<f64>(), d.parse::<f64>()) {
                                if n > 0.0 && d > 0.0 { tb = Some(n / d); }
                            }
                        }
                    } else if !line.starts_with('#') {
                        let mut cols = line.split(',').map(str::trim);
                        if cols.next() == Some("0") {
                            if let (Some(pts), Some(tb)) = (cols.nth(1).and_then(|v| v.parse::<f64>().ok()), tb) {
                                let t = pts * tb;
                                first = Some(first.map_or(t, |f| f.min(t)));
                            }
                        }
                    }
                }
                if first.is_some() {
                    return first;
                }
            }
        }
        input_starts(&err).first().copied()
    }

    pub fn cost(&self) -> Cost {
        Cost {
            spawns: self.spawns.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            probe_ms: self.probe_ms.load(Ordering::Relaxed),
            pcm_ms: self.pcm_ms.load(Ordering::Relaxed),
            corr_ms: self.corr_ms.load(Ordering::Relaxed),
            cache_ms: self.cache_ms.load(Ordering::Relaxed),
            held_ms: self.held_ms.load(Ordering::Relaxed),
        }
    }

    /// Windows held (one ffmpeg read holds one or, batched, several).
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.pcm.lock().map_or(0, |m| m.len())
    }

    /// Windows of `main` may come from the player's buffer through `dump`.
    pub fn use_cache(&self, main: &Source, dump: Dump, ranges: Ranges) {
        if let Ok(mut c) = self.cache.lock() {
            *c = Some(MainCache { identity: identity(&main.ctx), stream: main.stream, dump, ranges });
        }
    }

    /// New remote reads wait while the player waits for its network.
    pub fn defer_while(&self, waiting: Waiting) {
        if let Ok(mut w) = self.waiting.lock() {
            *w = Some(waiting);
        }
    }

    /// Remote reads in flight stop while `stopping` holds.
    pub fn stop_while(&self, stopping: Waiting) {
        if let Ok(mut w) = self.stopping.lock() {
            *w = Some(stopping);
        }
    }

    /// The playing video stands still for its network while `paused` holds
    /// (`paused-for-cache`), and its host is `main`'s.
    pub fn paused_while(&self, main: &HttpCtx, paused: Waiting) {
        if let Ok(mut h) = self.main_host.lock() {
            *h = main.is_http().then(|| crate::services::stream_caps::host_of(&main.url));
        }
        if let Ok(mut p) = self.paused.lock() {
            *p = Some(paused);
        }
    }

    /// A remote candidate on another host than the playing video's, with the
    /// player's stall known: it waits only while the video stands still.
    fn other_host(&self, src: &Source) -> Option<Waiting> {
        if !src.ctx.is_http() {
            return None;
        }
        let main = self.main_host.lock().ok()?.clone()?;
        (main != host(src)).then(|| self.paused.lock().ok()?.clone()).flatten()
    }

    /// `d` with the room this line has shown it needs (1–2 times): the fixed
    /// limits were measured on a fast one, where they stay as they are.
    pub fn paced(&self, d: Duration) -> Duration {
        d.mul_f64(pace(self.slowest_ms.load(Ordering::Relaxed), self.held_ms.load(Ordering::Relaxed)))
    }

    /// Until `src` may start a read: the player's budget for its own host
    /// ([`flowing`](Self::flowing)), only the video standing still for
    /// another host. 250 ms steps; counted once per wait.
    async fn wait_flow(&self, src: &Source, deadline: Instant) -> Flow {
        let paused = self.paused.lock().ok().and_then(|p| p.clone());
        let gate = match self.other_host(src) {
            Some(p) => Some(p),
            None => self.waiting.lock().ok().and_then(|w| w.clone()),
        };
        let Some(gate) = gate else { return Flow::Go };
        let t = Instant::now();
        let (mut counted, mut frozen) = (false, true);
        while gate() {
            frozen &= paused.as_ref().is_some_and(|p| p());
            let now = Instant::now();
            if now >= deadline {
                return Flow::Timeout { frozen: frozen && now - t >= STARVE_MIN };
            }
            if !counted {
                counted = true;
                self.deferred.fetch_add(1, Ordering::Relaxed);
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(250))).await;
        }
        if counted {
            self.held_ms.fetch_add(ms(t), Ordering::Relaxed);
            tracing::debug!(ms = ms(t), "fusion: remote reads waited for the player's buffer");
        }
        Flow::Go
    }

    /// One remote read under the shared budget: it starts once the player has
    /// room (`flowing`), is cut (its ffmpeg killed on drop) when the playing
    /// video is about to stall, and starts again with the time left. `None`:
    /// the deadline came first; with it, when the last attempt started (a
    /// stall is judged on that one alone, not on time spent cut).
    async fn remote<T, F, Fut>(&self, src: &Source, deadline: Instant, read: F) -> (Option<T>, Instant)
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        // A local file shares no network with the player.
        if !src.ctx.is_http() {
            let t = Instant::now();
            return (tokio::time::timeout_at(deadline.into(), read()).await.ok(), t);
        }
        // Another host is cut only while the video stands still.
        let other = self.other_host(src);
        loop {
            if self.wait_flow(src, deadline).await != Flow::Go {
                return (None, Instant::now());
            }
            let t = Instant::now();
            let stop = other.clone().or_else(|| self.stopping.lock().ok().and_then(|s| s.clone()));
            let watch = async {
                let Some(stop) = stop else { return std::future::pending().await };
                while !stop() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            };
            tokio::select! {
                r = tokio::time::timeout_at(deadline.into(), read()) => return (r.ok(), t),
                () = watch => {
                    self.cut.fetch_add(1, Ordering::Relaxed);
                    self.held_ms.fetch_add(ms(t), Ordering::Relaxed);
                    tracing::debug!(ms = ms(t), "fusion: remote read cut for the player");
                }
            }
        }
    }

    /// Until the player no longer stalls (`stop_while`), or `deadline`.
    pub async fn unstalled(&self, deadline: Instant) -> bool {
        let Some(stop) = self.stopping.lock().ok().and_then(|s| s.clone()) else { return true };
        while stop() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(250))).await;
        }
        true
    }

    /// Until the player is not waiting for its network, or `deadline`: no
    /// read starts that would compete with it. A timed wait (250 ms steps),
    /// counted once per wait. `false`: the deadline came first.
    pub async fn flowing(&self, deadline: Instant) -> bool {
        let Some(waiting) = self.waiting.lock().ok().and_then(|w| w.clone()) else { return true };
        let t = Instant::now();
        let mut counted = false;
        while waiting() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            if !counted {
                counted = true;
                self.deferred.fetch_add(1, Ordering::Relaxed);
            }
            tokio::time::sleep((deadline - now).min(Duration::from_millis(250))).await;
        }
        if counted {
            self.held_ms.fetch_add(ms(t), Ordering::Relaxed);
            tracing::debug!(ms = ms(t), "fusion: remote reads waited for the player's buffer");
        }
        true
    }

    /// A window of the playing video `src` that its buffer holds now (see
    /// `pick_near`). `None`: no buffer, another source, nothing that fits.
    pub fn near_window(&self, src: &Source, len: f64, taken: &[f64]) -> Option<f64> {
        if !src.ctx.is_http() {
            return None;
        }
        let id = identity(&src.ctx);
        let ranges = self.cache.lock().ok()?.as_ref().filter(|c| c.identity == id && c.stream == src.stream).map(|c| c.ranges.clone());
        let free = |x: &f64| taken.iter().all(|t| (x - t).abs() >= len);
        if let Some(x) = self.near_held.lock().ok()?.iter()
            .filter(|k| k.0 == id && k.1 == src.stream && k.3 == (len * 1000.).round() as i64)
            .map(|k| k.2 as f64 / 1000.).find(free) {
            tracing::debug!(at = x, "fusion: buffered window (held)");
            return Some(x);
        }
        let t = Instant::now();
        let buffer = ranges.and_then(|snapshot| snapshot());
        let r = buffer.as_ref().and_then(|(rs, pos)| pick_near(rs, *pos, len, taken)).or_else(|| {
            // The selected track can now be external, or mpv may already
            // have evicted the original window after a seek. Still provisional.
            let rs = self.shared.as_ref()?.ranges(id, src.stream);
            let pos = buffer.as_ref().map(|b| b.1).or_else(|| rs.first().map(|r| r.0))?;
            pick_near(&rs, pos, len, taken)
        });
        self.cache_ms.fetch_add(ms(t), Ordering::Relaxed);
        tracing::debug!(at = ?r, "fusion: buffered window");
        r
    }

    fn mark_near_miss(&self, key: Key) {
        if let Ok(mut m) = self.near_missed.lock() {
            m.insert(key);
        }
    }

    fn take_near_miss(&self, key: &Key) -> bool {
        self.near_missed.lock().is_ok_and(|mut m| m.remove(key))
    }

    /// A window `near_window` gave: from the buffer only. Gone from it since,
    /// it is not read remotely (the network is what was slow).
    pub async fn pcm_near(&self, src: &Source, start: f64, len: f64, deadline: Instant) -> Result<Arc<Pcm>, String> {
        let key: Key = (identity(&src.ctx), src.stream, (start * 1000.0).round() as i64, (len * 1000.0).round() as i64);
        if let Some(r) = self.held_for(&key) {
            return r;
        }
        let _flight = if let Some(shared) = &self.shared {
            let guard = shared.reserve(vec![key], deadline).await?;
            if let Some(r) = self.held_for(&key) { return r; }
            Some(guard)
        } else { None };
        let Some(raw) = self.from_cache(src, start, len, deadline).await else {
            self.mark_near_miss(key);
            return Err("pencere önbellekten okunamadı".into());
        };
        let p = Arc::new(raw);
        if let Ok(mut m) = self.pcm.lock() {
            m.insert(key, Ok(p.clone()));
        }
        self.publish(key, &p);
        if let Ok(mut h) = self.near_held.lock() {
            h.push(key);
        }
        Ok(p)
    }

    /// A small window of the playing video that mpv already holds, read from
    /// its buffer instead of the network. `None`: not there, read remotely.
    async fn from_cache(&self, src: &Source, start: f64, len: f64, deadline: Instant) -> Option<Pcm> {
        if !src.ctx.is_http() || len > 45.0 {
            return None;
        }
        let dump = self.cache.lock().ok()?.as_ref().filter(|c| c.identity == identity(&src.ctx) && c.stream == src.stream).map(|c| c.dump.clone())?;
        let t = Instant::now();
        let mut dump_ms = 0;
        let r = tokio::time::timeout_at(deadline.into(), async {
            let (_guard, list, audio) = dump(start, start + len).await?;
            dump_ms = ms(t);
            self.spawns.fetch_add(1, Ordering::Relaxed);
            pcm_concat(&list, audio, len).await
        })
        .await;
        let dump_ms = if dump_ms == 0 { ms(t) } else { dump_ms };
        self.cache_ms.fetch_add(dump_ms, Ordering::Relaxed);
        self.pcm_ms.fetch_add(ms(t) - dump_ms.min(ms(t)), Ordering::Relaxed);
        match r {
            Ok(Ok(p)) => {
                self.cache_hits.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(main_origin = "cache", at = start, dump_ms, decode_ms = ms(t) - dump_ms.min(ms(t)), "fusion: main window");
                Some(p)
            }
            Ok(Err(e)) => {
                tracing::debug!(at = start, error = %e, "fusion: buffer not used");
                // mpv cannot dump this audio (see `SHORT_PIECE`): no more
                // dumps this session, the windows are read remotely.
                if e.starts_with(crate::services::smartskip::stream::SHORT_PIECE) {
                    if let Ok(mut c) = self.cache.lock() {
                        *c = None;
                    }
                    tracing::info!("fusion: buffer cannot hold this audio, reading remotely");
                }
                None
            }
            Err(_) => None,
        }
    }

    /// A candidate is done: its windows go (the video's stay).
    pub fn forget(&self, ctx: &HttpCtx) {
        let u = identity(ctx);
        if let Ok(mut m) = self.pcm.lock() {
            m.retain(|k, _| k.0 != u);
        }
    }

    /// A window of `src` this search already failed to read (kept as failed:
    /// a stall or an error, never a deadline).
    pub fn failed(&self, src: &Source, start: f64, len: f64) -> Option<String> {
        let key: Key = (identity(&src.ctx), src.stream, (start * 1000.0).round() as i64, (len * 1000.0).round() as i64);
        self.pcm.lock().ok()?.get(&key)?.as_ref().err()?;
        self.held_for(&key)?.err()
    }

    // Batch planning only needs presence. Avoid allocating and discarding
    // both channels for each contained window. Exact local errors count too.
    fn has_window(&self, key: &Key) -> bool {
        self.pcm.lock().is_ok_and(|m| m.contains_key(key) || m.iter().any(|(k, v)| {
            shared::contains(k, key) && v.as_ref().is_ok_and(|p| slice_bounds(p, k, key).is_some())
        })) || self.shared.as_ref().is_some_and(|s| s.has(key))
    }

    fn held_for(&self, key: &Key) -> Option<Result<Arc<Pcm>, String>> {
        let local = self.pcm.lock().ok().and_then(|m| {
            let exact = m.get(key).cloned();
            if matches!(exact, Some(Ok(_))) { exact } else { covering(&m, key).or(exact) }
        });
        if matches!(local, Some(Ok(_))) { return local; }
        self.shared.as_ref().and_then(|s| s.get(key)).map(Ok).or(local)
    }

    /// From now until the returned guard drops, a remote main window outlives
    /// the candidate that asked for it (`pcm_main`), at most until `end`.
    #[must_use]
    pub fn keep_main_reads(self: &Arc<Self>, end: Instant) -> KeptReads {
        if let Ok(mut k) = self.keep.lock() { *k = Some((Arc::downgrade(self), end)); }
        KeptReads(self.clone())
    }

    /// The main video's windows for one candidate. A window of a high-bitrate
    /// remote file can need longer than one candidate has: its read goes on
    /// for [`MAIN_GRACE`] and the next candidate, which asks for the same
    /// window, joins it instead of starting over. One such read at a time.
    async fn pcm_main(&self, src: &Source, wins: &[(f64, f64)], deadline: Instant) -> Result<Arc<Pcm>, String> {
        let keep = self.keep.lock().ok().and_then(|k| k.clone()).and_then(|(me, end)| Some((me.upgrade()?, end)));
        let (Some((me, end)), Some(&(start, len)), true) = (keep, wins.first(), src.ctx.is_http() && self.shared.is_some()) else {
            return self.pcm_batch(src, wins, deadline).await;
        };
        let key: Key = (identity(&src.ctx), src.stream, (start * 1000.0).round() as i64, (len * 1000.0).round() as i64);
        if let Some(r) = self.held_for(&key) { return r; }
        let until = end.min(deadline + MAIN_GRACE).max(deadline);
        let task = {
            let mut kept = self.kept.lock().map_err(|e| e.to_string())?;
            let running = kept.as_ref().is_some_and(|(k, t)| *k == key && !t.is_finished());
            if running {
                None
            } else {
                if let Some((_, old)) = kept.take() { old.abort(); }
                let (src, wins) = (src.clone(), wins.to_vec());
                let task = tokio::spawn(async move { me.pcm_batch(&src, &wins, until).await });
                *kept = Some((key, task.abort_handle()));
                Some(task)
            }
        };
        let late = || format!("{}: süre doldu", host(src));
        match task {
            Some(t) => tokio::time::timeout_at(deadline.into(), t).await.map_err(|_| late())?.map_err(|_| late())?,
            // Joins the running read; one that ended without it is read anew.
            None => self.pcm_batch(src, wins, deadline).await,
        }
    }

    /// `wins[0]`, read together with those of `wins[1..]` not held yet
    /// (kept for the next windows). A failed batch falls back to one read.
    pub async fn pcm_batch(&self, src: &Source, wins: &[(f64, f64)], deadline: Instant) -> Result<Arc<Pcm>, String> {
        let id = identity(&src.ctx);
        let key = |w: &(f64, f64)| -> Key { (id, src.stream, (w.0 * 1000.0).round() as i64, (w.1 * 1000.0).round() as i64) };
        let Some(&first) = wins.first() else { return Err("pencere yok".into()) };
        if let Some(r) = self.held_for(&key(&first)) {
            return r;
        }
        let _flight = if let Some(shared) = &self.shared {
            let guard = shared.reserve(wins.iter().map(key).collect(), deadline).await?;
            if let Some(r) = self.held_for(&key(&first)) { return r; }
            Some(guard)
        } else { None };
        let todo: Vec<(f64, f64)> = std::iter::once(first).chain(wins[1..].iter().copied().filter(|w| !self.has_window(&key(w)))).collect();
        if todo.len() > 1 {
            let t = Instant::now();
            let (r, _) = self.remote(src, deadline, || {
                self.spawns.fetch_add(1, Ordering::Relaxed);
                pcm_many(src, &todo)
            }).await;
            self.pcm_ms.fetch_add(ms(t), Ordering::Relaxed);
            match r {
                None => return Err(format!("{}: süre doldu", host(src))),
                Some(Ok((pcms, b))) => {
                    self.bytes.fetch_add(b, Ordering::Relaxed);
                    let mut m = self.pcm.lock().map_err(|e| e.to_string())?;
                    let mut out = None;
                    for (w, p) in todo.iter().zip(pcms) {
                        let p = Arc::new(p);
                        out.get_or_insert_with(|| p.clone());
                        self.publish(key(w), &p);
                        m.insert(key(w), Ok(p));
                    }
                    if let Some(p) = out {
                        return Ok(p);
                    }
                }
                Some(Err(e)) => tracing::debug!(error = %e, "fusion: batch read, one by one"),
            }
        }
        self.read_one(src, first.0, first.1, deadline).await
    }

    pub async fn pcm(&self, src: &Source, start: f64, len: f64, deadline: Instant) -> Result<Arc<Pcm>, String> {
        self.pcm_batch(src, &[(start, len)], deadline).await
    }

    async fn read_one(&self, src: &Source, start: f64, len: f64, deadline: Instant) -> Result<Arc<Pcm>, String> {
        let key: Key = (identity(&src.ctx), src.stream, (start * 1000.0).round() as i64, (len * 1000.0).round() as i64);
        if let Some(r) = self.held_for(&key) {
            return r;
        }
        if !self.take_near_miss(&key) {
            if let Some(p) = self.from_cache(src, start, len, deadline).await {
                let p = Arc::new(p);
                if let Ok(mut m) = self.pcm.lock() {
                    m.insert(key, Ok(p.clone()));
                }
                self.publish(key, &p);
                return Ok(p);
            }
        }
        let t = Instant::now();
        let (r, last) = self.remote(src, deadline, || {
            self.spawns.fetch_add(1, Ordering::Relaxed);
            pcm(src, start, len)
        }).await;
        self.pcm_ms.fetch_add(ms(t), Ordering::Relaxed);
        tracing::debug!(main_origin = "remote", host = %host(src), at = start, ms = ms(t), done = matches!(r, Some(Ok(_))), "fusion: window read");
        let r = match r {
            None => {
                let e = format!("{}: süre doldu", host(src));
                // Given its own length and 10 s at least, it stalled: kept as
                // failed (the next candidate does not wait on it again). A read
                // cut short by the caller's deadline, or waiting for the
                // player, is not: a transient wait is no evidence.
                if ms(last) as f64 >= 1000.0 * len.max(10.0) {
                    mark_stalled(src);
                    if let Ok(mut m) = self.pcm.lock() {
                        m.insert(key, Err(e.clone()));
                    }
                }
                return Err(e);
            }
            Some(Ok((p, b))) => {
                self.bytes.fetch_add(b, Ordering::Relaxed);
                Ok(Arc::new(p))
            }
            Some(Err(e)) => Err(e),
        };
        if let Ok(mut m) = self.pcm.lock() {
            m.insert(key, r.clone());
        }
        if let Ok(p) = &r { self.publish(key, p); }
        r
    }

    /// Streams of `src`. An unknown duration is not a failure; no audio
    /// stream is. Bounded by `deadline`, 12 s for a host that has not even
    /// answered with its streams (healthy probes measured 5.8–8.7 s; RecTV
    /// silent 22–25 s), 25 s once ffmpeg has opened the input: a slow but
    /// healthy source is not dropped. A host past its cap is marked stalled.
    /// A candidate's probe, shared with a [`prefetch`](Self::prefetch) of
    /// the same context that is running or done.
    pub async fn probe(&self, src: &Source, deadline: Instant) -> Result<ProbeInfo, String> {
        self.probe_as(src, deadline, false).await
    }

    /// Imported only after rechecking this episode's context and byte sample.
    pub(crate) fn seed_probe(&self, ctx: &HttpCtx, info: ProbeInfo) {
        if let Ok(mut probes) = self.probes.lock() {
            let cell = probes.entry(digest((&ctx.url, &ctx.headers))).or_default();
            let _ = cell.set(info);
        }
    }

    /// `background`: a prefetch, which never judges the playing host.
    async fn probe_as(&self, src: &Source, deadline: Instant, background: bool) -> Result<ProbeInfo, String> {
        let key = digest((&src.ctx.url, &src.ctx.headers));
        let cell = {
            let Ok(mut m) = self.probes.lock() else { return self.probe_now(src, deadline, background).await };
            if m.len() > 64 { m.clear(); }
            m.entry(key).or_default().clone()
        };
        tokio::time::timeout_at(deadline.into(), cell.get_or_try_init(|| self.probe_now(src, deadline, background)))
            .await.map_err(|_| format!("{}: probe süresi doldu", host(src)))?.cloned()
    }

    /// Probe `src` in the background now, capped at [`PREFETCH_CAP`]: the
    /// first found candidates are probed side by side while discovery and
    /// the current candidate go on; their own turn then reuses the result.
    pub fn prefetch(self: &Arc<Self>, src: Source, deadline: Instant) -> tokio::task::AbortHandle {
        let me = self.clone();
        tokio::spawn(async move {
            // The wait for the player's buffer is not the source's time.
            if src.ctx.is_http() && me.wait_flow(&src, deadline).await != Flow::Go { return; }
            let end = deadline.min(Instant::now() + me.paced(PREFETCH_CAP));
            // Never probe a master speculatively when the foreground path
            // would select a Turkish audio child instead.
            if me.forbidden(&src.ctx) { return; }
            if Self::check_manifest(&src.ctx) {
                if me.wait_flow(&src, end).await != Flow::Go { return; }
                let Some(manifest) = me.manifest(&src.ctx, end).await else { return };
                if let Some(url) = manifest.audio {
                    // Same probe cell as light_src. Foreground still validates
                    // language, track count and isolation before using the child.
                    let child = child_ctx(&src.ctx, url);
                    let video = manifest.video.map(|u| child_ctx(&src.ctx, u));
                    let audio = Source { ctx: child, stream: None };
                    let _ = tokio::join!(
                        me.probe_as(&audio, end, true),
                        async { if let Some(v) = &video { me.video_start_pts(v, end).await; } },
                    );
                    return;
                }
            }
            let r = me.probe_as(&src, end, true).await;
            tracing::debug!(host = %host(&src), ok = r.is_ok(), "fusion: prefetched probe");
        }).abort_handle()
    }

    async fn probe_now(&self, src: &Source, deadline: Instant, background: bool) -> Result<ProbeInfo, String> {
        if self.forbidden(&src.ctx) { return Err(format!("{}: erişim reddedildi (403)", host(src))); }
        // A probe is a short read: it waits for room, it is not cut. Only a
        // candidate's own probe that waited through a real, uninterrupted
        // stall judges the playing host (never a prefetch, never a low
        // buffer alone).
        if src.ctx.is_http() {
            // Waiting for the player costs the caller's time only, never the
            // source's own window below (a slow line lost every candidate so).
            if let Flow::Timeout { frozen } = self.wait_flow(src, deadline).await {
                if frozen && !background {
                    self.starved.store(true, Ordering::Relaxed);
                }
                return Err(format!("{}: ana kaynak yavaş, oynatma tamponu dolmadı", host(src)));
            }
        }
        let end = deadline.min(Instant::now() + self.paced(PROBE_SOFT));
        let manifest = self.manifest(&src.ctx, end).await;
        if self.forbidden(&src.ctx) { return Err(format!("{}: erişim reddedildi (403)", host(src))); }
        if manifest.as_ref().is_some_and(|m| m.foreign_only) {
            return Err("HLS grubunda Türkçe ses yok".into());
        }
        let ff = tokio::time::timeout_at(end.into(), ffmpeg_path()).await;
        let ff = ff.map_err(|_| format!("{}: probe süresi doldu", host(src)))??;
        if let Some(m) = &manifest {
            tracing::info!(nested = m.nested, masked = m.masked, vod = m.version.is_some(), "fusion: HLS input");
        }
        // Adaptive HLS: one picture and one audio stream only, not every
        // variant's. Other containers read all audio (same bytes).
        let hls_in = src.ctx.url.to_ascii_lowercase().contains(".m3u8") || manifest.is_some() || lax_hls(&src.ctx);
        let audio_map = if hls_in { "0:a:0?" } else { "0:a?" };
        let maps = ["0:v:0?".to_owned(), audio_map.to_owned()];
        // The manifest's time is not the packet read's: it gets its own windows.
        let (err, packets) = self.packet_read(&ff, src, &maps, deadline, manifest.is_some()).await?;
        let mut p = parse_probe(&err);
        if let Some(bytes) = packets { packet_evidence(&mut p, &err, &bytes); }
        // Multi-audio HLS whose Turkish rendition is not `0:a:0`: its packets
        // were not read, so no clock evidence. One more short read of that
        // rendition with the video of its own program (same rules).
        if hls_in && p.video {
            if let Some((v, a)) = unread_turkish(&p, &err) {
                let maps = [format!("0:{v}"), format!("0:{a}")];
                match self.packet_read(&ff, src, &maps, deadline, manifest.is_some()).await {
                    Ok((err2, Some(bytes2))) => {
                        let sample = p.sample;
                        packet_evidence(&mut p, &err2, &bytes2);
                        p.sample = sample.or(p.sample);
                        tracing::info!(host = %host(src), stream = a, muxed = p.muxed.contains(&a), "fusion: Turkish rendition clock read");
                    }
                    other => tracing::info!(host = %host(src), stream = a, ok = other.is_ok(), "fusion: Turkish rendition clock read failed"),
                }
            }
        }
        if p.audio.is_empty() {
            tracing::debug!(host = %host(src), "fusion: probe found no audio");
            let any = err.lines().any(|l| l.trim_start().starts_with("Stream #"));
            return Err(if any { format!("{}: ses akışı yok", host(src)) } else { format!("{}: {}", host(src), probe_error_detail(&err)) });
        }
        if p.duration <= 0.0 {
            tracing::debug!(host = %host(src), audio = p.audio.len(), "fusion: duration unknown");
        }
        Ok(p)
    }

    /// One packet read's own windows from `now`: cut at the first while ffmpeg
    /// has not listed the streams (a silent host), else at the second; never
    /// past the caller's deadline.
    fn probe_windows(&self, deadline: Instant, now: Instant) -> (Instant, Instant) {
        let (soft, hard) = self.probe_caps.unwrap_or_else(|| (self.paced(PROBE_SOFT), self.paced(PROBE_HARD)));
        (deadline.min(now + soft), deadline.min(now + hard))
    }

    /// One 0.85 s packet-copy read of `src` with `maps`: ffmpeg's stderr and
    /// its framecrc lines. An HLS input whose segments ffmpeg refused by
    /// extension is read once more, relaxed. Every attempt has its own windows
    /// (`probe_windows`).
    async fn packet_read(&self, ff: &str, src: &Source, maps: &[String], deadline: Instant, playlist: bool) -> Result<(String, Option<Vec<u8>>), String> {
        let preselected = lax_hls(&src.ctx);
        let mut lifted = false;
        loop {
            let mut c = cmd(ff);
            // packet_evidence requires at least 500 ms of *overlap* after
            // timestamp skew and frame quantisation. A 400 ms sample cannot prove it.
            let args = input_args(src, 0.0, Some(0.85), false);
            c.kill_on_drop(true).args(["-hide_banner", "-nostdin", "-loglevel", "verbose", "-copyts"])
                .args(PROBE_LIMITS)
                .args(&args);
            for m in maps {
                c.args(["-map", m.as_str()]);
            }
            c.args(["-c", "copy", "-f", "framecrc", "pipe:1"])
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            self.spawns.fetch_add(1, Ordering::Relaxed);
            let t = Instant::now();
            let (soft, hard) = self.probe_windows(deadline, t);
            let out = run_probe(c, soft, hard).await;
            self.probe_ms.fetch_add(ms(t), Ordering::Relaxed);
            if matches!(&out, Ok(Ok(o)) if o.status.success()) { self.slowest_ms.fetch_max(ms(t), Ordering::Relaxed); }
            tracing::info!(host = %host(src), ms = ms(t), lifted, preselected, playlist, done = out.is_ok(), "fusion: probe");
            let out = out.map_err(|_| {
                // At its own cap, not the caller's deadline: the host stalled.
                if Instant::now() < deadline { mark_stalled(src); }
                format!("{}: probe süresi doldu", host(src))
            })?.map_err(|e| e.to_string())?;
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            self.bytes.fetch_add(read_bytes(src, &err), Ordering::Relaxed);
            // Once per url, and only for what ffmpeg itself refused.
            if !out.status.success() && probe_error_detail(&err).contains("403") {
                self.forbid(&src.ctx);
                return Err(format!("{}: erişim reddedildi (403)", host(src)));
            }
            if lift(src, &args, &err) {
                lifted = true;
                continue;
            }
            return Ok((err, out.status.success().then_some(out.stdout)));
        }
    }
}

/// A Turkish audio stream (tag, or the rendition's own NAME) the first
/// packet read did not map, with the video of a program that lists it:
/// `(video, audio)` input indices. Commentary/description last.
fn unread_turkish(p: &ProbeInfo, log: &str) -> Option<(u32, u32)> {
    let mapped: HashSet<u32> = log.lines().filter_map(|l| {
        let (input, _) = l.trim().strip_prefix("Stream #0:")?.split_once(" -> #0:")?;
        input.parse().ok()
    }).collect();
    let mut tr: Vec<&AudioInfo> = p.audio.iter().filter(|a| {
        !mapped.contains(&a.index)
            && (a.lang.as_deref().is_some_and(super::turkish_tag) || super::Lang::of("", &a.title).named_turkish())
    }).collect();
    tr.sort_by_key(|a| super::is_commentary(&a.title));
    let a = tr.first()?.index;
    let v = program_videos(log).into_iter().find(|(_, members)| members.contains(&a)).map(|(v, _)| v)
        // One program (no variants): the only picture shares the container.
        .or_else(|| (p.programs.len() <= 1).then(|| first_video(log)).flatten())?;
    Some((v, a))
}

/// Each program's first real video stream with every stream index it lists.
fn program_videos(log: &str) -> Vec<(u32, HashSet<u32>)> {
    let mut out: Vec<(Option<u32>, HashSet<u32>)> = Vec::new();
    let mut cur = false;
    for l in log.lines().map(str::trim).take_while(|l| *l != "Stream mapping:" && !l.starts_with("Output #")) {
        if l.starts_with("Program ") {
            out.push(Default::default());
            cur = true;
        } else if l.starts_with("No Program") || l.starts_with("Input #") {
            cur = false;
        } else if let (true, Some(rest), Some(p)) = (cur, l.strip_prefix("Stream #0:"), out.last_mut()) {
            let n: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let Ok(n) = n.parse::<u32>() else { continue };
            p.1.insert(n);
            if p.0.is_none() && rest.contains(": Video: ") && !rest.contains("attached pic") { p.0 = Some(n); }
        }
    }
    out.into_iter().filter_map(|(v, m)| Some((v?, m))).collect()
}

fn first_video(log: &str) -> Option<u32> {
    log.lines().map(str::trim).take_while(|l| *l != "Stream mapping:" && !l.starts_with("Output #")).find_map(|l| {
        let rest = l.strip_prefix("Stream #0:")?;
        (rest.contains(": Video: ") && !rest.contains("attached pic")).then(|| rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()).flatten()
    })
}

/// Short Turkish reason for a failed probe from ffmpeg's stderr (host-safe).
fn probe_error_detail(stderr: &str) -> &'static str {
    let low = stderr.to_ascii_lowercase();
    if low.contains("403 forbidden") || low.contains("returned 403") {
        "erişim reddedildi (403)"
    } else if low.contains("401 unauthorized") || low.contains("returned 401") {
        "yetkisiz erişim (401)"
    } else if low.contains("404 not found") || low.contains("returned 404") {
        "kaynak bulunamadı (404)"
    } else if low.contains("429 too many") || low.contains("returned 429") {
        "istek sınırı aşıldı (429)"
    } else if low.contains("server returned 5") || low.contains("502 bad gateway") || low.contains("503 service") {
        "sunucu hatası (5xx)"
    } else if low.contains("timed out") || low.contains("timeout") {
        "bağlantı zaman aşımı"
    } else {
        "kaynak açılamadı"
    }
}

/// `c` to its end: cut at `soft` unless ffmpeg has listed the input's
/// streams by then (the host answered), else at `hard`. Killed on drop.
async fn run_probe(mut c: tokio::process::Command, soft: Instant, hard: Instant) -> Result<std::io::Result<std::process::Output>, ()> {
    use tokio::io::AsyncReadExt;
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Ok(Err(e)),
    };
    let (Some(mut so), Some(mut se)) = (child.stdout.take(), child.stderr.take()) else {
        return Ok(Err(std::io::Error::other("probe pipes")));
    };
    let opened = AtomicBool::new(false);
    let started = Instant::now();
    let err = async {
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n) = se.read(&mut chunk).await {
            if n == 0 { break; }
            let from = buf.len().saturating_sub(8);
            buf.extend_from_slice(&chunk[..n]);
            if !opened.load(Ordering::Relaxed) && buf[from..].windows(8).any(|w| w == b"Stream #") {
                opened.store(true, Ordering::Relaxed);
                tracing::info!(streams_ms = ms(started), "fusion: probe stream headers");
            }
        }
        buf
    };
    let out = async {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b).await;
        b
    };
    let run = async {
        let (stderr, stdout, status) = tokio::join!(err, out, child.wait());
        status.map(|status| std::process::Output { status, stdout, stderr })
    };
    tokio::pin!(run);
    match tokio::time::timeout_at(soft.into(), &mut run).await {
        Ok(o) => Ok(o),
        Err(_) if opened.load(Ordering::Relaxed) && hard > soft => tokio::time::timeout_at(hard.into(), &mut run).await.map_err(|_| ()),
        Err(_) => Err(()),
    }
}

// ───────────────────────────── Features ─────────────────────────────

fn mel(f: f64) -> f64 {
    2595.0 * (1.0 + f / 700.0).log10()
}

fn filterbank() -> Vec<Vec<(usize, f32)>> {
    let bins = WIN / 2 + 1;
    let hz = |b: usize| b as f64 * f64::from(RATE) / WIN as f64;
    let (lo, hi) = (mel(120.0), mel(3800.0));
    let edge = |i: usize| {
        let m = lo + (hi - lo) * i as f64 / (BANDS + 1) as f64;
        700.0 * (10f64.powf(m / 2595.0) - 1.0)
    };
    (0..BANDS)
        .map(|b| {
            let (l, c, r) = (edge(b), edge(b + 1), edge(b + 2));
            let mut w: Vec<(usize, f32)> = (0..bins)
                .filter_map(|k| {
                    let f = hz(k);
                    let v = if f > l && f <= c { (f - l) / (c - l) } else if f > c && f < r { (r - f) / (r - c) } else { 0.0 };
                    (v > 0.0).then_some((k, v as f32))
                })
                .collect();
            if w.is_empty() {
                w.push((((c * WIN as f64) / f64::from(RATE)).round() as usize, 1.0));
            }
            w
        })
        .collect()
}

/// Log-mel onset features, one row per 10 ms: the band-wise rise of log
/// energy (half-wave rectified), robust to level and EQ differences between
/// two mixes of the same soundtrack.
pub(crate) fn prepared_features(media: &str, track: &str, at: f64, mode: Mode, x: &[f32]) -> Feat {
    use crate::services::smartskip::store::analysis;
    let kind = if mode == Mode::Mid { "mel-mid" } else { "mel-side" };
    let key = analysis::key(media, track, at, kind, &[x]);
    analysis::cached(key, x.len().saturating_sub(WIN) / HOP, || features(x))
}

impl Source {
    pub(crate) fn track(&self) -> String {
        self.stream.map_or_else(|| "0:a:0".into(), |i| format!("0:{i}"))
    }

    fn prepared(&self, at: f64, mode: Mode, x: &[f32]) -> Feat {
        prepared_features(self.ctx.media_name(), &self.track(), at, mode, x)
    }
}

static FFT: std::sync::LazyLock<std::sync::Arc<dyn rustfft::Fft<f32>>> =
    std::sync::LazyLock::new(|| FftPlanner::<f32>::new().plan_fft_forward(WIN));
static HANN: std::sync::LazyLock<Vec<f32>> = std::sync::LazyLock::new(|| {
    (0..WIN)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / WIN as f32).cos())
        .collect()
});
static FILTERBANK: std::sync::LazyLock<Vec<Vec<(usize, f32)>>> =
    std::sync::LazyLock::new(filterbank);

pub fn features(x: &[f32]) -> Feat {
    if x.len() < WIN + HOP {
        return Vec::new();
    }
    let fft = &*FFT;
    let hann = &*HANN;
    let fb = &*FILTERBANK;
    let n = (x.len() - WIN) / HOP + 1;
    let mut buf = vec![Complex::new(0.0f32, 0.0); WIN];
    let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
    let mut logmel: Vec<[f32; BANDS]> = Vec::with_capacity(n);
    for f in 0..n {
        let s = &x[f * HOP..f * HOP + WIN];
        for (b, (v, w)) in buf.iter_mut().zip(s.iter().zip(hann)) {
            *b = Complex::new(v * w, 0.0);
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        let mut row = [0f32; BANDS];
        for (r, filt) in row.iter_mut().zip(fb) {
            let e: f32 = filt.iter().map(|&(k, w)| w * buf[k].norm_sqr()).sum();
            *r = (e + 1e-9).ln();
        }
        logmel.push(row);
    }
    logmel
        .windows(2)
        .map(|w| {
            let mut r = [0f32; BANDS];
            for b in 0..BANDS {
                r[b] = (w[1][b] - w[0][b]).max(0.0);
            }
            r
        })
        .collect()
}

/// RMS level in dBFS.
pub fn level_db(x: &[f32]) -> f64 {
    if x.is_empty() {
        return -120.0;
    }
    let ms = x.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>() / x.len() as f64;
    10.0 * (ms + 1e-12).log10()
}

/// Share of non-DC spectral energy (31.25–4000 Hz, FFT bins `1..=WIN/2`) in
/// the 300–3400 Hz speech band (`SPEECH_BIN_LO..=SPEECH_BIN_HI`, i.e.
/// 312.5–3406.25 Hz at `RATE = 8000` Hz, `WIN = 256`).
fn speech_band_share(pcm: &[f32]) -> f32 {
    if pcm.len() < WIN {
        return 0.0;
    }
    let fft = &*FFT;
    let hann = &*HANN;
    let mut buf = vec![Complex::new(0.0f32, 0.0); WIN];
    let mut scratch = vec![Complex::new(0.0f32, 0.0); fft.get_inplace_scratch_len()];
    let mut speech = 0.0f64;
    let mut total = 0.0f64;
    for chunk in pcm.chunks_exact(WIN) {
        for (b, (&v, &w)) in buf.iter_mut().zip(chunk.iter().zip(hann)) {
            *b = Complex::new(v * w, 0.0);
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        for (k, c) in buf.iter().enumerate().take(WIN / 2 + 1).skip(1) {
            let e = f64::from(c.norm_sqr());
            total += e;
            if (SPEECH_BIN_LO..=SPEECH_BIN_HI).contains(&k) {
                speech += e;
            }
        }
    }
    if total <= 1e-12 {
        0.0
    } else {
        (speech / total) as f32
    }
}

fn has_speech_band_energy(pcm: &[f32]) -> bool {
    speech_band_share(pcm) >= SPEECH_BAND_MIN_SHARE
}

/// Classify a matched window: `Window::SameAudio` only in `Mode::Side` when
/// mid correlation is high relative to side peak, clears `SAME_AUDIO_FLOOR`,
/// and the candidate's mid signal carries speech-band (300–3400 Hz) energy.
fn classify_window(mode: Mode, anchor: Anchor, h: Hit, rate: f64, mid: f32, cand_mid_pcm: &[f32]) -> Window {
    if mode == Mode::Side
        && mid >= SAME_AUDIO * h.peak
        && mid >= SAME_AUDIO_FLOOR
        && has_speech_band_energy(cand_mid_pcm)
    {
        Window::SameAudio { anchor }
    } else {
        Window::Matched { anchor, peak: h.peak, margin: h.margin, rate, mid }
    }
}

fn pool(f: &[[f32; BANDS]], k: usize) -> Feat {
    f.chunks_exact(k)
        .map(|c| {
            let mut r = [0f32; BANDS];
            for row in c {
                for b in 0..BANDS {
                    r[b] += row[b];
                }
            }
            r
        })
        .collect()
}

/// Every band around its local mean, at unit variance.
fn whiten(f: &[[f32; BANDS]]) -> Feat {
    let n = f.len();
    let mut out = vec![[0f32; BANDS]; n];
    let mut cum = vec![0f64; n + 1];
    for b in 0..BANDS {
        for i in 0..n {
            cum[i + 1] = cum[i] + f64::from(f[i][b]);
        }
        let mut var = 0f64;
        for i in 0..n {
            let (lo, hi) = (i.saturating_sub(LOCAL), (i + LOCAL + 1).min(n));
            let v = f64::from(f[i][b]) - (cum[hi] - cum[lo]) / (hi - lo) as f64;
            out[i][b] = v as f32;
            var += v * v;
        }
        let sd = ((var / n.max(1) as f64).sqrt() as f32).max(1e-4);
        out.iter_mut().for_each(|r| r[b] /= sd);
    }
    out
}

fn dot(a: &[f32; BANDS], b: &[f32; BANDS]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Normalised correlation of `r` against `t` at every lag where `r` lies
/// wholly inside `t` (`lag` = index of `r[0]` in `t`).
fn scores(r: &[[f32; BANDS]], t: &[[f32; BANDS]], lags: std::ops::Range<usize>) -> Vec<f32> {
    let nr: f32 = r.iter().map(|x| dot(x, x)).sum::<f32>().sqrt();
    let mut cum = Vec::with_capacity(t.len() + 1);
    cum.push(0f64);
    for x in t {
        cum.push(cum.last().unwrap() + f64::from(dot(x, x)));
    }
    lags.map(|lag| {
        let nt = ((cum[lag + r.len()] - cum[lag]).max(0.0) as f32).sqrt();
        if nr <= 1e-9 || nt <= 1e-9 {
            return 0.0;
        }
        r.iter().zip(&t[lag..lag + r.len()]).map(|(a, b)| dot(a, b)).sum::<f32>() / (nr * nt)
    })
    .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    /// Seconds from the start of `t` to where `r` starts.
    pub lag: f64,
    pub peak: f32,
    /// Peak minus the best other refined lag ≥ 250 ms away.
    pub margin: f32,
}

/// Where `r` sits inside `t`. `hint` (seconds) narrows the coarse search to
/// ±1 s around it. The coarse search only proposes lags, the 10 ms features
/// pick one. `None` when the peak is weak or not unique.
pub fn locate(r: &[[f32; BANDS]], t: &[[f32; BANDS]], hint: Option<f64>) -> Option<Hit> {
    if r.len() < 4 * POOL || t.len() < r.len() {
        return None;
    }
    let (rp, tp) = (whiten(&pool(r, POOL)), whiten(&pool(t, POOL)));
    if tp.len() < rp.len() {
        return None;
    }
    let all = 0..tp.len() - rp.len() + 1;
    let range = match hint {
        Some(h) => {
            let c = (h / (FRAME * POOL as f64)).round().max(0.0) as usize;
            let span = (1.0 / (FRAME * POOL as f64)) as usize;
            c.saturating_sub(span).max(all.start)..(c + span + 1).min(all.end)
        }
        None => all,
    };
    if range.is_empty() {
        return None;
    }
    let mut coarse = scores(&rp, &tp, range.clone());
    let mut best: Option<(std::ops::Range<usize>, Vec<f32>, usize, f32)> = None;
    let mut second = 0f32;
    for _ in 0..REFINE {
        let Some((bi, _)) = coarse.iter().enumerate().filter(|(_, v)| v.is_finite()).max_by(|a, b| a.1.total_cmp(b.1)) else { break };
        let end = coarse.len().min(bi + 6);
        coarse[bi.saturating_sub(5)..end].fill(f32::NEG_INFINITY);
        let centre = (range.start + bi) * POOL;
        let at = centre.saturating_sub(2 * POOL)..(centre + 2 * POOL + 1).min(t.len() - r.len() + 1);
        let fine = scores(r, t, at.clone());
        let Some((fi, &fv)) = fine.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) else { continue };
        match &best {
            Some(b) if b.3 >= fv => second = second.max(fv),
            _ => {
                second = second.max(best.as_ref().map_or(0.0, |b| b.3));
                best = Some((at, fine, fi, fv));
            }
        }
    }
    let (fine_range, fine, fi, fv) = best?;
    let margin = fv - second;
    let mut lag = (fine_range.start + fi) as f64;
    if fi > 0 && fi + 1 < fine.len() {
        let (a, b, c) = (f64::from(fine[fi - 1]), f64::from(fv), f64::from(fine[fi + 1]));
        let d = a - 2.0 * b + c;
        if d < 0.0 {
            lag += (0.5 * (a - c) / d).clamp(-0.5, 0.5);
        }
    }
    (fv >= MIN_PEAK && margin >= MIN_MARGIN).then_some(Hit { lag: lag * FRAME, peak: fv, margin })
}

/// Chromaprint's lag (seconds) when its votes point one way, as a hint.
pub fn chromaprint_hint(r: &[f32], t: &[f32]) -> Option<f64> {
    let fp = |x: &[f32]| -> Option<Vec<u32>> {
        let cfg = rusty_chromaprint::Configuration::preset_test2();
        let mut f = rusty_chromaprint::Fingerprinter::new(&cfg);
        f.start(RATE, 1).ok()?;
        let pcm: Vec<i16> = x.iter().map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
        f.consume(&pcm);
        f.finish();
        Some(f.fingerprint().to_vec())
    };
    let (a, b) = (fp(r)?, fp(t)?);
    let shift = *fingerprint::candidate_shifts(&a, &b).first()?;
    (shift >= 0).then(|| f64::from(shift) * fingerprint::ITEM)
}

/// One window's outcome, for the report and the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum Window {
    /// `mid`: dialogue correlation at the lag (mode B; mode A: the peak).
    Matched { anchor: Anchor, peak: f32, margin: f32, rate: f64, mid: f32 },
    Silent,
    NoMatch,
    /// Mode B: the dub's whole mix sounds like the original's here. Either
    /// the same dialogue or no dialogue at all (music, effects): the timing
    /// still counts, the language question stays open.
    SameAudio { anchor: Anchor },
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Analysis {
    pub mode: Mode,
    pub windows: Vec<(f64, Window)>,
    pub plan: super::Plan,
    /// Media seconds read from the candidate and from the main source.
    pub read_cand: f64,
    pub read_main: f64,
    pub elapsed: Duration,
    /// Windows (video seconds) taken from the player's buffer around the
    /// playback position.
    pub near: Vec<f64>,
}

impl Analysis {
    /// Timing evidence: every window whose music and effects lined up.
    pub fn anchors(&self) -> Vec<Anchor> {
        self.windows
            .iter()
            .filter_map(|(_, w)| match w {
                Window::Matched { anchor, .. } | Window::SameAudio { anchor } => Some(*anchor),
                _ => None,
            })
            .collect()
    }
    /// Windows where the whole mix matched the original's.
    pub fn same(&self) -> usize {
        self.windows.iter().filter(|(_, w)| matches!(w, Window::SameAudio { .. })).count()
    }
    /// Windows where the timing matched and the dialogue did not (mode B).
    pub fn differs(&self) -> usize {
        self.windows.iter().filter(|(_, w)| matches!(w, Window::Matched { .. })).count()
    }
    /// The original's own audio: several identical windows and not one with
    /// different dialogue. Shared music beside a differing dialogue is not.
    pub fn same_audio(&self) -> bool {
        self.same() >= 2 && self.differs() == 0
    }
    /// Consistent with `Analysis::verdict()`: if `self.near` is empty it equals
    /// `same_audio()`; else only windows whose key is not in `self.near` count
    /// (far SameAudio >= 2 and far Matched == 0).
    pub fn far_same_audio(&self) -> bool {
        if self.near.is_empty() {
            return self.same_audio();
        }
        let far_same = self.windows.iter().filter(|(v, w)| !self.near.contains(v) && matches!(w, Window::SameAudio { .. })).count();
        let far_matched = self.windows.iter().filter(|(v, w)| !self.near.contains(v) && matches!(w, Window::Matched { .. })).count();
        far_same >= 2 && far_matched == 0
    }
    /// `Mode::Side` `Matched` windows with `mid >= SAME_AUDIO * peak` (ambiguous
    /// between shared music/effects and identical dialogue). Always 0 in `Mode::Mid`.
    pub fn ambiguous(&self) -> usize {
        if self.mode != Mode::Side {
            return 0;
        }
        self.windows
            .iter()
            .filter(|(_, w)| matches!(w, Window::Matched { peak, mid, .. } if *mid >= SAME_AUDIO * *peak))
            .count()
    }
    /// `Mode::Side` `Matched` windows with clearly differing dialogue
    /// (`mid < SAME_AUDIO * peak`). Always 0 in `Mode::Mid`.
    pub fn clear_differs(&self) -> usize {
        if self.mode != Mode::Side {
            return 0;
        }
        self.windows
            .iter()
            .filter(|(_, w)| matches!(w, Window::Matched { peak, mid, .. } if *mid < SAME_AUDIO * *peak))
            .count()
    }

    /// The verdict, and whether it is provisional: matched near the playback
    /// position only. Those windows prove the offset there, not over the
    /// runtime (no drift or cut check), so a verified result must also hold
    /// on the other windows alone; otherwise the user decides.
    pub fn verdict(&self, duration: f64) -> (super::Verdict, bool) {
        use super::Verdict;
        let of = |far: bool| {
            let ws: Vec<&Window> = self.windows.iter().filter(|(v, _)| !far || !self.near.contains(v)).map(|(_, w)| w).collect();
            let mut anchors: Vec<Anchor> = ws.iter().filter_map(|w| if let Window::Matched { anchor, .. } | Window::SameAudio { anchor } = w { Some(*anchor) } else { None }).collect();
            anchors.sort_by(|a, b| a.source.total_cmp(&b.source));
            let same = ws.iter().filter(|w| matches!(w, Window::SameAudio { .. })).count();
            let differs = ws.iter().filter(|w| matches!(w, Window::Matched { .. })).count();
            let counted = ws.iter().filter(|w| !matches!(w, Window::Silent | Window::Failed(_))).count();
            let plan = if far { super::plan(&anchors, duration * 0.3) } else { self.plan.clone() };
            Verdict::of(&plan, (same, differs), anchors.len(), counted, duration)
        };
        let all = of(false);
        let compared = |far: bool| self.windows.iter().any(|(v, w)| (!far || !self.near.contains(v)) && !matches!(w, Window::Silent | Window::Failed(_)));
        // Another cut, the original's own dialogue or no match are claims about
        // the whole timeline: windows around the playback position (an intro,
        // a quiet stretch) alone do not make them. Nothing compared at all is
        // no claim either.
        if matches!(all, Verdict::OtherEdit | Verdict::SameAudio | Verdict::NotFound) {
            let (v, far) = if self.near.is_empty() { (all, false) } else { (of(true), true) };
            return (if v == Verdict::NotFound && !compared(far) { Verdict::Inconclusive } else { v }, false);
        }
        let near_anchor = self.windows.iter().any(|(v, w)| self.near.contains(v) && matches!(w, Window::Matched { .. } | Window::SameAudio { .. }));
        if !near_anchor {
            return (all, false);
        }
        match all {
            Verdict::Verified { offset, matched, .. } if !of(true).verified() => (Verdict::Weak { offset, matched }, true),
            Verdict::Verified { .. } => (all, false),
            Verdict::Weak { .. } => (all, true),
            _ => (all, false),
        }
    }
}

/// Limits for one analysis (Operation 05: four 8–12 s windows first).
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub window: f64,
    pub first: usize,
    pub max_windows: usize,
    /// Search radius around the expected position for the first window, s.
    pub radius: f64,
    /// Media seconds the candidate may be read for.
    pub max_read: f64,
    /// Cap for this analysis; the caller's deadline usually ends it sooner.
    pub timeout: Duration,
}

impl Default for Budget {
    fn default() -> Self {
        Self { window: 10.0, first: 4, max_windows: 7, radius: 30.0, max_read: 420.0, timeout: Duration::from_secs(90) }
    }
}

/// `x` played `q` times as long (linear interpolation): the reference as it
/// would sound at the dub's speed.
fn stretch(x: &[f32], q: f64) -> Vec<f32> {
    if (q - 1.0).abs() < 1e-9 {
        return x.to_vec();
    }
    let n = (x.len() as f64 * q) as usize;
    (0..n)
        .map(|k| {
            let p = k as f64 / q;
            let i = p as usize;
            let f = (p - i as f64) as f32;
            match (x.get(i), x.get(i + 1)) {
                (Some(a), Some(b)) => a + (b - a) * f,
                (Some(a), None) => *a,
                _ => 0.0,
            }
        })
        .collect()
}

/// Expected dub time for video time `v` from the anchors so far (`rate`:
/// the speed ratio found by the first match).
fn predict(anchors: &[Anchor], v: f64, rate: f64) -> (f64, f64) {
    match anchors {
        [] => (v, f64::NAN),
        [a] => (a.target + rate * (v - a.source), (v - a.source).abs()),
        _ => {
            let (a, b) = (anchors[0], anchors[anchors.len() - 1]);
            let rate = if b.source > a.source { (b.target - a.target) / (b.source - a.source) } else { 1.0 };
            let near = anchors.iter().min_by(|x, y| (x.source - v).abs().total_cmp(&(y.source - v).abs())).copied().unwrap_or(a);
            (near.target + rate * (v - near.source), (v - near.source).abs())
        }
    }
}

/// Windows from the player's buffer per analysis: the three a plan needs.
/// Spread windows still read once every buffered (near) window missed.
const FAR_AFTER_NEAR: usize = 2;
const NEAR: usize = 3;

/// A read that failed to get the media itself (cut, refused, segments
/// skipped), not a deadline, silence or a window that did not match.
fn transport_failure(e: &str) -> bool {
    e.contains("okuma eksik") || e.contains("erişim reddedildi")
}

/// When an analysis ends. `near`: the buffered windows (around the playback
/// position) start and read only until then; `end`: the spread windows after
/// them have their own time up to here. One `Instant` is both (no separate
/// time for the spread windows).
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    pub near: Instant,
    pub end: Instant,
}

impl From<Instant> for Deadline {
    fn from(t: Instant) -> Self {
        Self { near: t, end: t }
    }
}

/// Match `cand` against `main` at windows spread over `duration` (video
/// seconds), then fit. Gives up after two windows without any match; stops
/// once three windows heard the original's own mix; adds midpoints (bounded)
/// when the first windows do not give a plan. Reads go through `reads` (the
/// other mode and the next candidate reuse them) and end at `deadline`
/// (buffered windows at `deadline.near`, see `Deadline`): dropping a read
/// kills its ffmpeg.
pub async fn analyse(main: &Source, cand: &Source, duration: f64, mode: Mode, b: Budget, reads: &Reads, deadline: impl Into<Deadline>) -> Analysis {
    let t0 = Instant::now();
    let d: Deadline = deadline.into();
    let end = d.end.min(t0 + b.timeout);
    let near_end = d.near.min(end);
    let mut out = Analysis { mode, windows: Vec::new(), plan: super::Plan::Insufficient, read_cand: 0.0, read_main: 0.0, elapsed: Duration::ZERO, near: Vec::new() };
    let mut todo = super::windows(duration, b.first, b.window);
    let max_gap = duration * 0.3;
    let mut anchors: Vec<Anchor> = Vec::new();
    let mut rate = 1.0f64;
    // First, windows the player already holds around the playback position
    // (a remote video's far windows may not arrive in time at all); the spread
    // ones then check drift and cuts. Asked anew each time: the buffer moves.
    let mut misses = 0;
    let mut far_after_near = 0usize;
    // Consecutive windows whose candidate read failed in transport.
    let mut broken = 0;
    let exit;
    loop {
        if Instant::now() >= end || out.windows.len() >= b.max_windows {
            exit = if out.windows.len() >= b.max_windows { "max_windows" } else { "deadline" };
            break;
        }
        // The player stalls or is about to: its buffer is not readable. The
        // next window is picked once it plays again (the buffer then holds
        // the newest stretch). Remote reads wait on the shared budget in
        // `pcm`/`pcm_batch`; a buffered window does not wait for it.
        if !reads.unstalled(end).await {
            exit = "stalled";
            break;
        }
        let taken: Vec<f64> = out.windows.iter().map(|(v, _)| *v).collect();
        let near = (misses < 2 && out.near.len() < NEAR && Instant::now() < near_end).then(|| reads.near_window(main, b.window, &taken)).flatten();
        let v = match near {
            Some(x) => x,
            None if todo.is_empty() => {
                exit = "todo_empty";
                break;
            }
            // A video served only from the start has no spread windows.
            None if main.ctx.is_http() && reads.main_from_start.load(Ordering::Relaxed) => {
                exit = "main_from_start";
                break;
            }
            // Nothing lined up in the buffered windows (dub dialogue there
            // differs): a couple of spread windows, where music and effects
            // are likelier, before giving the candidate up. Remote reads still
            // wait on the shared budget; `max_read` still bounds them.
            None if anchors.is_empty() && !out.near.is_empty() && far_after_near >= FAR_AFTER_NEAR => {
                exit = "far_done";
                break;
            }
            None => {
                if anchors.is_empty() && !out.near.is_empty() {
                    far_after_near += 1;
                }
                todo.remove(0)
            }
        };
        // Where to look in the candidate for video time `x`. Unknown offset:
        // the full radius. Known: room for a 5 % (one anchor) or 0.5 % (a
        // fitted rate) speed difference over the distance.
        let range = |x: f64| {
            let (expect, dist) = predict(&anchors, x, rate);
            let radius = if dist.is_nan() { b.radius } else if anchors.len() < 2 { (3.0 + 0.05 * dist).min(b.radius) } else { (2.0 + 0.005 * dist).min(b.radius) };
            let t_start = (expect - radius).max(0.0);
            (t_start, b.window * rate.max(1.0) + (expect - t_start) + radius)
        };
        let (t_start, t_len) = range(v);
        if out.read_cand + t_len > b.max_read {
            exit = "max_read";
            break;
        }
        // One window at a time from a remote video (a batch of a high-bitrate
        // stream may not finish at all) and from either side until a first
        // pair matched; local files and, once an anchor says where to look,
        // the candidate's windows together.
        // Buffered windows read until `near_end`, spread windows until `end`.
        // A spread window gets all that is left: on a slow host a share of it
        // cut every read short and none gave evidence (live, 2026-12-07).
        let read_end = if near.is_some() { near_end } else { end };
        let mains: Vec<(f64, f64)> = if main.ctx.is_http() { vec![(v, b.window)] } else { std::iter::once(v).chain(todo.iter().copied()).map(|x| (x, b.window)).collect() };
        let cands: Vec<(f64, f64)> = if anchors.is_empty() { vec![(t_start, t_len)] } else { std::iter::once(v).chain(todo.iter().copied()).map(range).collect() };
        // Both sides run to their end: one failing does not drop the other's
        // samples (held in `reads` for the next window or candidate).
        async fn timed(side: &'static str, at: f64, f: impl std::future::Future<Output = Result<Arc<Pcm>, String>>) -> Result<Arc<Pcm>, String> {
            let t = Instant::now();
            let r = f.await;
            tracing::debug!(side, at, ms = ms(t), error = r.as_ref().err().map(String::as_str), "fusion: pcm");
            r.map_err(|e| format!("{side}: {e}"))
        }
        let main_read = async {
            let _guard = tokio::time::timeout_at(read_end.into(), reads.main_read.lock()).await
                .map_err(|_| "ana pencere süresi doldu".to_owned())?;
            if near.is_some() {
                reads.pcm_near(main, v, b.window, read_end).await
            } else {
                reads.pcm_main(main, &mains, read_end).await
            }
        };
        // The video's window is known to have failed, or comes from a buffer
        // not yet proven readable (local and fast, but some audio cannot be
        // dumped: `SHORT_PIECE`): the candidate's window is read only once
        // there is a window to match it with. Otherwise both together.
        let failed = reads.failed(main, v, b.window);
        // Local or already buffered evidence is cheap. Do not fetch a
        // potentially 70 s candidate range for silence in the reference.
        let (rm, rc) = if failed.is_some() || !main.ctx.is_http() || near.is_some() {
            let rm = match failed {
                Some(e) => Err(format!("ana: {e}")),
                None => timed("ana", v, main_read).await,
            };
            let rc = match &rm {
                Ok(r) if level_db(r.get(mode)) < -50.0 => Ok(None),
                Ok(_) => timed("aday", t_start, reads.pcm_batch(cand, &cands, read_end)).await.map(Some),
                Err(_) => Err("aday: ana pencere yok".to_owned()),
            };
            (rm, rc)
        } else {
            let (r, c) = tokio::join!(timed("ana", v, main_read), timed("aday", t_start, reads.pcm_batch(cand, &cands, read_end)));
            (r, c.map(Some))
        };
        if near.is_some() {
            if rm.is_err() {
                // Gone from the buffer meanwhile: another, or (twice) none.
                misses += 1;
                continue;
            }
            out.near.push(v);
        }
        match &rc {
            Err(e) if transport_failure(e) => broken += 1,
            Ok(Some(_)) => broken = 0,
            _ => {}
        }
        let w = match (rm, rc) {
            // One side finished. Preserve which read failed for the report
            // while keeping the successful PCM available for the next try.
            // Failed windows never count as a comparison or poison the cache.
            (Err(e), Ok(Some(_))) | (Ok(_), Err(e)) if Instant::now() >= end => {
                out.windows.push((v, Window::Failed(e)));
                exit = "read_deadline";
                break;
            }
            // Neither side completed: a deadline alone isn't a host failure.
            (Err(_), _) | (_, Err(_)) if Instant::now() >= end => {
                // Keep a proven stall in the report. A budget/deadline alone
                // still gives no window and cannot penalise the next attempt.
                if let Some(e) = reads.failed(main, v, b.window) {
                    out.windows.push((v, Window::Failed(format!("ana: {e}"))));
                }
                exit = "read_deadline";
                break;
            }
            // The buffered windows' time ran out (a slow host): no evidence,
            // the spread windows still get theirs.
            (Err(e), _) | (_, Err(e)) if Instant::now() >= read_end => {
                tracing::info!(at = v, near = near.is_some(), error = %e, "fusion: window read cut at near deadline");
                Window::Failed(e)
            }
            (Err(e), _) | (_, Err(e)) => Window::Failed(e),
            (Ok(_), Ok(None)) => {
                out.read_main += b.window;
                Window::Silent
            }
            (Ok(r), Ok(Some(t))) => {
                out.read_main += b.window;
                out.read_cand += t_len;
                let rs = r.get(mode);
                if level_db(rs) < -50.0 || level_db(t.get(mode)) < -50.0 {
                    Window::Silent
                } else {
                    // Current speed first; the others only until something matched.
                    let tries: Vec<f64> = if anchors.is_empty() { std::iter::once(rate).chain(RATES.into_iter().filter(|q| *q != rate)).collect() } else { vec![rate] };
                    let tc = Instant::now();
                    let mut late = false;
                    let found = tokio::task::block_in_place(|| {
                        let ft = cand.prepared(t_start + t.lead, mode, t.get(mode));
                        tries.iter().find_map(|&q| {
                            if Instant::now() >= end {
                                late = true;
                                return None;
                            }
                            let rq = stretch(rs, q);
                            let fr = if q == 1.0 { main.prepared(v + r.lead, mode, &rq) } else { features(&rq) };
                            let hint = (mode == Mode::Mid).then(|| chromaprint_hint(&rq, t.get(mode))).flatten();
                            let h = locate(&fr, &ft, hint).or_else(|| hint.and_then(|_| locate(&fr, &ft, None)))?;
                            let at = (h.lag / FRAME).round() as usize;
                            let mid = if mode == Mode::Side {
                                let mr = if q == 1.0 { main.prepared(v + r.lead, Mode::Mid, &r.mid) } else { features(&stretch(&r.mid, q)) };
                                let mt = cand.prepared(t_start + t.lead, Mode::Mid, &t.mid);
                                if at + mr.len() <= mt.len() { scores(&mr, &mt, at..at + 1)[0] } else { 0.0 }
                            } else {
                                h.peak
                            };
                            Some((q, h, mid, at))
                        })
                    });
                    reads.corr_ms.fetch_add(ms(tc), Ordering::Relaxed);
                    tracing::debug!(at = v, near = near.is_some(), dsp_ms = ms(tc), "fusion: correlation");
                    match found {
                        None if late => Window::Failed("süre doldu".into()),
                        None => Window::NoMatch,
                        Some((q, h, mid, at)) => {
                            rate = q;
                            let half = b.window / 2.0;
                            let anchor = Anchor { source: v + r.lead + half, target: t_start + t.lead + h.lag + half * q };
                            anchors.push(anchor);
                            reads.anchors_found.fetch_add(1, Ordering::Relaxed);
                            anchors.sort_by(|a, b| a.source.total_cmp(&b.source));
                            let s0 = (at * HOP).min(t.mid.len());
                            let s1 = (s0 + (r.mid.len() as f64 * q).round() as usize).min(t.mid.len());
                            classify_window(mode, anchor, h, q, mid, &t.mid[s0..s1])
                        }
                    }
                }
            }
        };
        out.windows.push((v, w));
        // A candidate that cannot be read twice running is not read further:
        // the spread windows would spend the other candidates' time on it.
        if broken >= 2 {
            exit = "cand_broken";
            break;
        }
        // Early exits: nothing lined up in the first two windows (the
        // buffered ones: all of them), or the original's own mix three times
        // away from the playback position with no differing dialogue.
        let more_near = near.is_some() && out.near.len() < NEAR && misses < 2;
        // Buffered windows all missed: the spread ones still get their turn.
        let more_far = !out.near.is_empty() && far_after_near < FAR_AFTER_NEAR && !todo.is_empty();
        let far_same = out.windows.iter().filter(|(v, w)| !out.near.contains(v) && matches!(w, Window::SameAudio { .. })).count();
        if (out.windows.len() >= 2 && anchors.is_empty() && !more_near && !more_far) || (far_same >= 3 && out.differs() == 0) {
            exit = if far_same >= 3 { "far_same" } else { "no_anchor" };
            break;
        }
        if todo.is_empty() {
            out.plan = super::plan(&anchors, max_gap);
            let more = matches!(out.plan, super::Plan::Insufficient) && out.windows.len() < b.max_windows && !out.far_same_audio();
            if more {
                // Midpoints between windows that did not give an anchor and their neighbours.
                let mut done: Vec<f64> = out.windows.iter().map(|(v, _)| *v).collect();
                done.sort_by(f64::total_cmp);
                let spacing = done.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
                todo = done.windows(2).filter(|w| w[1] - w[0] >= spacing * 0.99).map(|w| (w[0] + w[1]) / 2.0).collect();
            }
        }
    }
    tracing::info!(exit, todo = todo.len(), far_after_near, near = out.near.len(), windows = out.windows.len(), read_cand = out.read_cand, near_s = near_end.saturating_duration_since(t0).as_secs_f64(), far_s = end.saturating_duration_since(near_end).as_secs_f64(), elapsed_s = t0.elapsed().as_secs_f64(), "fusion: analyse loop end");
    out.plan = super::plan(&anchors, max_gap);
    out.elapsed = t0.elapsed();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op12_hls_negative_requires_all_renditions() {
        let body = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",LANGUAGE="en",NAME="English, stereo"
#EXT-X-STREAM-INF:AUDIO="a",BANDWIDTH=1200000
v.m3u8"#;
        assert!(foreign_audio_only(body));
        for tag in ["tur", "und", ""] {
            assert!(!foreign_audio_only(&format!("{body}\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=a,LANGUAGE={tag}")));
        }
        assert!(!foreign_audio_only(&format!("{body}\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nv2.m3u8")));
    }

    #[test]
    fn op12_denials_are_scoped_to_scan_and_context() {
        let reads = Reads::default();
        let a = HttpCtx::from_pairs("https://a.example/v1", [], None);
        let b = HttpCtx::from_pairs("https://a.example/v2", [], Some("https://b.example/"));
        reads.forbid(&a);
        assert!(reads.forbidden(&HttpCtx::from_pairs("https://a.example/v3", [], None)));
        assert!(!reads.forbidden(&b));
        reads.forbid(&b);
        assert!(reads.forbidden(&HttpCtx::from_pairs("https://a.example/v4", [], Some("https://c.example/"))));
        assert!(!reads.forbidden(&HttpCtx::from_pairs("https://other.example/v1", [], None)));
        assert!(!Reads::default().forbidden(&a));
    }

    #[test]
    fn b21_manifest_uses_only_consistent_network_playlists() {
        let url = "https://media.example/episode.m3u8";
        let body = b"#EXTM3U\n#EXTINF:6,\npart.jpg\n#EXT-X-ENDLIST\n";
        let info = inspect_playlist(body,url).unwrap();
        assert!(info.masked);
        assert_eq!(info.version, Some((0, digest(body.to_vec()))));
        assert!(!inspect_playlist(b"#EXTM3U\n#EXTINF:6,\npart.ts\n", url).unwrap().masked);
        for bad in ["file:///x", "http://media.example/x", "data:text/plain,x", ""] {
            assert!(inspect_playlist(format!("#EXTM3U\n#EXTINF:6,\n{bad}").as_bytes(),url).is_none());
        }
        let mut ctx=HttpCtx::from_pairs(url,[],None);
        remember_hls(&ctx);
        let opaque = HttpCtx::from_pairs("https://media.example/next.mp4",[],None);
        assert!(Reads::check_manifest(&opaque), "a known HLS origin");
        assert!(!lax_hls(&opaque));
        assert!(!Reads::check_manifest(&HttpCtx::from_pairs("https://other.example/next.mp4",[],None)));
        // An opaque path (no media extension) is checked by its body first.
        assert!(Reads::check_manifest(&HttpCtx::from_pairs("https://other.example/next",[],None)));
        assert!(Reads::check_manifest(&HttpCtx::from_pairs("https://other.example/seg/index.png?t=1",[],None)));
        assert!(!Reads::check_manifest(&HttpCtx::from_pairs(r"C:\v\next",[],None)));
        ctx.headers.insert("accept".into(),"video/*".into());
        assert!(!lax_hls(&ctx));
    }

    #[test]
    fn pick_light_hls_requires_linked_unambiguous_turkish_audio() {
        let audio = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"tr\",URI=\"tr/a.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"a\"\nv.m3u8\n";
        assert_eq!(pick_light_hls(audio, "https://h.example/x/master.m3u8").as_deref(), Some("https://h.example/x/tr/a.m3u8"));
        for bad in [audio.replace("en.m3u8", "tr/a.m3u8"), audio.replace("tr\"", "en\""), audio.replace("AUDIO=\"a\"", "AUDIO=\"orphan\""),
            audio.replace("tr/a.m3u8", "https://elsewhere.example/a.m3u8"), audio.replace(",URI=\"tr/a.m3u8\"", ""),
            audio.replace("LANGUAGE=\"en\"", "LANGUAGE=\"tur\""), audio.replace("LANGUAGE=\"tr\"", "LANGUAGE=\"tr\",NAME=\"English\"")] {
            assert_eq!(pick_light_hls(&bad, "https://h.example/master.m3u8"), None);
        }
        let plain = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5000000\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"a,b\"\nlo.m3u8\n";
        assert_eq!(pick_light_hls(plain, "https://h.example/x/master.m3u8").as_deref(), None);
        assert_eq!(pick_light_hls("not a playlist", "https://h.example/").as_deref(), None);
    }

    /// DiziBal-style masters: a Turkish dub named only by NAME, a CDN
    /// subdomain, one dub in several bitrate groups, a commentary track.
    #[test]
    fn pick_light_hls_turkish_by_name_cdn_and_variants() {
        let base = "https://www.site.example/x/master.m3u8";
        let by_name = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Original\",DEFAULT=YES,URI=\"or.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Türkçe\",URI=\"tr.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=900000,AUDIO=\"a\"\nv.m3u8\n";
        assert_eq!(pick_light_hls(by_name, base).as_deref(), Some("https://www.site.example/x/tr.m3u8"));
        assert_eq!(pick_light_hls(&by_name.replace("NAME=\"Türkçe\"", "NAME=\"TR Dublaj\""), base).as_deref(), Some("https://www.site.example/x/tr.m3u8"));
        // A NAME is no evidence against another LANGUAGE tag, nor when it says subtitles.
        assert_eq!(pick_light_hls(&by_name.replace("NAME=\"Türkçe\"", "NAME=\"Türkçe\",LANGUAGE=\"en\""), base), None);
        assert_eq!(pick_light_hls(&by_name.replace("NAME=\"Türkçe\"", "NAME=\"Türkçe Altyazılı\""), base), None);
        // Commentary never counts; the dub beside it still does.
        let comm = by_name.replace("NAME=\"Original\"", "NAME=\"Türkçe Yorum\",LANGUAGE=\"tr\"");
        assert_eq!(pick_light_hls(&comm, base).as_deref(), Some("https://www.site.example/x/tr.m3u8"));
        // A CDN subdomain over https: followed. Another site or plain http: not.
        let cdn = by_name.replace("URI=\"tr.m3u8\"", "URI=\"https://cdn3.site.example/a/tr.m3u8\"");
        assert_eq!(pick_light_hls(&cdn, base).as_deref(), Some("https://cdn3.site.example/a/tr.m3u8"));
        assert_eq!(pick_light_hls(&by_name.replace("URI=\"tr.m3u8\"", "URI=\"https://evil.example/tr.m3u8\""), base), None);
        assert_eq!(pick_light_hls(&by_name.replace("URI=\"tr.m3u8\"", "URI=\"http://cdn3.site.example/tr.m3u8\""), base), None);
        assert_eq!(site_of("cdn.dizi.com.tr"), "dizi.com.tr");
        assert_eq!(site_of("a.b.example.org"), "example.org");
        // One dub in two bitrate groups: the DEFAULT one; two different dubs: full probe.
        let groups = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"lo\",LANGUAGE=\"tr\",NAME=\"Türkçe 64k\",URI=\"tr64.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"hi\",LANGUAGE=\"tr\",NAME=\"Türkçe AAC 128\",DEFAULT=YES,URI=\"tr128.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=600000,AUDIO=\"lo\"\nv360.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,AUDIO=\"hi\"\nv1080.m3u8\n";
        let pair = pick_light_hls_pair(groups, base).expect("one dub");
        assert_eq!(pair.audio, "https://www.site.example/x/tr128.m3u8");
        assert_eq!(pair.video.as_deref(), Some("https://www.site.example/x/v1080.m3u8"), "the chosen group's video");
        assert_eq!(pick_light_hls(&groups.replace(",DEFAULT=YES", ""), base).as_deref(), Some("https://www.site.example/x/tr64.m3u8"));
        assert_eq!(pick_light_hls(&groups.replace("Türkçe AAC 128", "Türkçe Netflix"), base), None);
        // Two Turkish renditions in one group are alternatives, not variants.
        assert_eq!(pick_light_hls(&groups.replace("GROUP-ID=\"hi\"", "GROUP-ID=\"lo\""), base), None);
    }

    /// Redirects: http(s) only, never down to http, no userinfo; credential
    /// headers stay on the first origin, Referer/UA travel.
    #[test]
    fn manifest_redirects_are_bounded_and_keep_credentials_home() {
        let at = reqwest::Url::parse("https://a.example/p/m.m3u8").unwrap();
        assert_eq!(manifest_hop(&at, "/q/m.m3u8").unwrap().as_str(), "https://a.example/q/m.m3u8");
        assert_eq!(manifest_hop(&at, "https://cdn.other/m.m3u8").unwrap().as_str(), "https://cdn.other/m.m3u8");
        assert!(manifest_hop(&at, "http://a.example/m.m3u8").is_none());
        assert!(manifest_hop(&at, "https://u:p@a.example/m.m3u8").is_none());
        assert!(manifest_hop(&at, "file:///etc/passwd").is_none());
        assert_eq!(MANIFEST_HOPS, 3);
        let ctx = HttpCtx::from_pairs("https://a.example/p/m.m3u8", [("Cookie".into(), "s=1".into()), ("Authorization".into(), "Bearer x".into()), ("User-Agent".into(), "P/1".into())], Some("https://a.example/"));
        let home = headers_for(&ctx, "https://a.example/other");
        assert!(home.contains_key("cookie") && home.contains_key("authorization"));
        let away = headers_for(&ctx, "https://cdn.a-example.net/x");
        assert!(!away.contains_key("cookie") && !away.contains_key("authorization"));
        assert!(away.contains_key("referer") && away.contains_key("user-agent"));
    }

    #[test]
    fn opaque_paths_are_checked_for_a_playlist_body() {
        assert!(opaque_path("https://h.example/play/abc?t=1"));
        assert!(opaque_path("https://h.example/hls/index.png"));
        assert!(!opaque_path("https://h.example/v/movie.mp4?t=1"));
        assert!(!opaque_path("https://h.example/v/master.M3U8"));
        assert!(!opaque_path("not a url"));
    }

    /// Each packet read (first, relaxed retry, second rendition) gets 12 s of
    /// silence and 25 s in all from its own start, never past the deadline.
    #[test]
    fn a_packet_read_gets_its_own_windows() {
        let now = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(Reads::default().probe_windows(now + s(60), now), (now + s(12), now + s(25)));
        assert_eq!(Reads::default().probe_windows(now + s(20), now), (now + s(12), now + s(20)));
        assert_eq!(Reads::default().probe_windows(now + s(5), now), (now + s(5), now + s(5)));
    }

    /// A probe that listed its streams runs on to the hard cap; a silent one
    /// is cut at the soft cap, and a silent host is marked stalled. The first
    /// half is a stand-in process: ffmpeg lists a slow PCM input's streams
    /// only once it holds about as much as the packet read itself takes.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_probe_outlasts_the_soft_cap_only_once_the_host_answered() {
        let run = |script: &str| {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/d", "/c", script]).kill_on_drop(true).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            let now = Instant::now();
            run_probe(c, now + Duration::from_millis(1500), now + Duration::from_secs(10))
        };
        let t = Instant::now();
        let out = run("echo Stream #0:0 1>&2 & ping -n 4 127.0.0.1 >nul").await.expect("streams listed");
        assert!(out.unwrap().status.success() && t.elapsed() >= Duration::from_secs(2), "{:?}", t.elapsed());
        let t = Instant::now();
        assert!(run("ping -n 6 127.0.0.1 >nul").await.is_err());
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

        let Ok(ff) = ffmpeg_path().await else { return };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a.wav", listener.local_addr().unwrap());
        // Accepted and held open, never answered.
        std::thread::spawn(move || listener.incoming().flatten().collect::<Vec<_>>());
        let reads = Reads { probe_caps: Some((Duration::from_millis(1500), Duration::from_secs(8))), ..Reads::default() };
        let silent = Source { ctx: HttpCtx::from_pairs(&url, [], None), stream: None };
        let t = Instant::now();
        let got = reads.packet_read(&ff, &silent, &["0:a?".to_owned()], t + Duration::from_secs(30), false).await;
        assert!(got.is_err_and(|e| e.ends_with("probe süresi doldu")));
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        assert!(stalled(&silent.ctx));
    }

    /// An HLS rendition's NAME (FFmpeg: `comment`) titles an untitled stream;
    /// a real title wins; other containers' comments are not titles.
    #[test]
    fn hls_rendition_name_is_the_stream_title() {
        let hls = "Input #0, hls, from 'm.m3u8':\n  Duration: 00:40:00.00, start: 0.000000, bitrate: 0 kb/s\n  Stream #0:0: Video: h264\n  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp\n    Metadata:\n      comment         : Original\n  Stream #0:2: Audio: aac (LC), 48000 Hz, stereo, fltp\n    Metadata:\n      comment         : Türkçe\n      title           : Türkçe Dublaj\n";
        let t: Vec<String> = parse_probe(hls).audio.iter().map(|a| a.title.clone()).collect();
        assert_eq!(t, ["Original", "Türkçe Dublaj"]);
        let mkv = hls.replace("Input #0, hls", "Input #0, matroska,webm");
        assert_eq!(parse_probe(&mkv).audio[0].title, "");
    }

    /// Multi-audio HLS: the first read mapped `0:a:0` only. The Turkish
    /// rendition (`0:a:1`, input 2) gets its own read with its program's
    /// video, and that read's clocks prove the shared timeline.
    #[test]
    fn unmapped_turkish_rendition_gets_its_own_clock_read() {
        let dump = "Input #0, hls, from 'm.m3u8':\n  Duration: 00:40:00.00, start: 0.000000, bitrate: 0 kb/s\n  Program 0\n  Stream #0:0: Video: h264\n  Stream #0:1(en): Audio: aac, stereo\n  Stream #0:2(tr): Audio: aac, stereo\n";
        let first = format!("{dump}Stream mapping:\n  Stream #0:0 -> #0:0 (copy)\n  Stream #0:1 -> #0:1 (copy)\n");
        let mut p = parse_probe(&first);
        let s1 = "#tb 0: 1/90000\n#media_type 0: video\n#tb 1: 1/48000\n#media_type 1: audio\n0,0,0,42\n0,72000,72000,42\n1,0,0,1024\n1,38400,38400,1024";
        packet_evidence(&mut p, &first, s1.as_bytes());
        assert_eq!(p.muxed, [1], "only the mapped (English) stream");
        assert_eq!(unread_turkish(&p, &first), Some((0, 2)));
        let second = format!("{dump}Stream mapping:\n  Stream #0:0 -> #0:0 (copy)\n  Stream #0:2 -> #0:1 (copy)\n");
        let sample = p.sample;
        packet_evidence(&mut p, &second, s1.as_bytes());
        p.sample = sample.or(p.sample);
        assert!(p.muxed.contains(&2), "{:?}", p.muxed);
        assert_eq!(p.sample, sample);
        // Already mapped (it was `0:a:0`), or no Turkish stream: no second read.
        assert_eq!(unread_turkish(&p, &second), None);
        let no_tr = first.replace("(tr)", "(de)");
        assert_eq!(unread_turkish(&parse_probe(&no_tr), &no_tr), None);
        // A Turkish NAME without a tag counts too.
        let named = first.replace("Stream #0:2(tr): Audio: aac, stereo\n", "Stream #0:2: Audio: aac, stereo\n    Metadata:\n      comment         : Türkçe Dublaj\n");
        assert_eq!(unread_turkish(&parse_probe(&named), &named), Some((0, 2)));
    }

    #[test]
    fn hls_light_preserves_lowest_bandwidth_video_and_verifies_timeline() {
        let master = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"tr\",URI=\"tr/a.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"a\"
v1080.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=600000,AUDIO=\"a\"
v360.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2400000,AUDIO=\"a\"
v720.m3u8
";
        let pair = pick_light_hls_pair(master, "https://h.example/x/master.m3u8").expect("pair");
        assert_eq!(pair.audio, "https://h.example/x/tr/a.m3u8");
        assert_eq!(pair.video.as_deref(), Some("https://h.example/x/v360.m3u8"));
        // Timeline confirmation boundary: <= 120 ms accepted, > 120 ms or missing rejected.
        assert!(shared_timeline_ok(Some(1.400), Some(1.400)));
        assert!(shared_timeline_ok(Some(1.400), Some(1.520)));
        assert!(!shared_timeline_ok(Some(1.400), Some(1.521)));
        assert!(!shared_timeline_ok(Some(1.400), None));
        assert!(!shared_timeline_ok(None, Some(1.400)));
        assert!(!shared_timeline_ok(Some(f64::NAN), Some(1.400)));
    }

    /// A skipped HLS segment leaves a shorter but "successful" ffmpeg read
    /// whose samples jump in time: it must not pass as a window (OtherEdit).
    #[test]
    fn damaged_read_flags_skipped_segments_not_normal_logs() {
        assert_eq!(damaged_read("[hls @ 0x1] Failed to open segment 8 of playlist 0"), Some("segment atlandı"));
        assert_eq!(damaged_read("[hls @ 0x1] Segment 12 of playlist 0 failed too many times, skipping"), Some("segment atlandı"));
        assert_eq!(damaged_read("[tls @ 0x1] Error in the pull function."), Some("bağlantı kesildi"));
        assert_eq!(damaged_read("[hls @ 0x1] Opening 'https://h/seg9.ts' for reading
size=N/A time=00:00:30.00"), None);
        assert_eq!(damaged_read(""), None);
    }

    /// The whole run's log: a recovered attempt is no damage, a given-up one
    /// is, with the server's status.
    #[test]
    fn run_damage_keeps_recovered_reads_and_names_the_status() {
        let retry = "[http @ 0x2] HTTP error 403 Forbidden\n[in#0/hls @ 0x1] Failed to open segment 2 of playlist 0\n";
        assert_eq!(run_damage(retry, true), None);
        assert_eq!(run_damage(retry, false).as_deref(), Some("segment atlandı: 403"));
        let gone = format!("{retry}[in#0/hls @ 0x1] Segment 2 of playlist 0 failed too many times, skipping\n");
        assert_eq!(run_damage(&gone, true).as_deref(), Some("segment atlandı: 403"));
        let cut = "[http @ 0x3] Stream ends prematurely at 9588, should be 19176\n";
        assert_eq!(run_damage(cut, false).as_deref(), Some("akış erken bitti"));
        let resumed = format!("{cut}[http @ 0x3] Will reconnect at 9588 in 0 second(s), error=I/O error.\n");
        assert_eq!(run_damage(&resumed, false), None);
        assert!(run_damage(&format!("{resumed}[http @ 0x3] Failed to reconnect at 9588.\n"), false).is_some());
        assert!(run_damage(&format!("{cut}[http @ 0x4] Will reconnect at 1 in 0 second(s)\n"), false).is_some(), "another connection");
        for refusal in ["URL x is not in allowed_segment_extensions", "URL x is not in allowed_extensions", "detected format mpegts extension png mismatches allowed extensions in url x"] {
            assert!(extension_refused(refusal), "{refusal}");
        }
        assert_eq!(http_fault("Server returned 5XX Server Error reply"), Some("5xx"));
    }

    #[test]
    fn deadline_from_instant_is_one_time() {
        let end = Instant::now() + Duration::from_secs(30);
        let d: Deadline = end.into();
        assert_eq!((d.near, d.end), (end, end));
    }

    #[cfg(windows)]
    #[test]
    fn probe_cut_at_soft_cap_unless_input_opened() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let cmd = |script: &str| {
                let mut c = tokio::process::Command::new("cmd");
                c.kill_on_drop(true).args(["/C", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
                c
            };
            // Silent host: cut at the soft cap.
            let t = Instant::now();
            let r = run_probe(cmd("ping -n 6 127.0.0.1 >nul"), t + Duration::from_millis(400), t + Duration::from_secs(20)).await;
            assert!(r.is_err() && t.elapsed() < Duration::from_secs(3));
            // Streams listed, data slow: runs past the soft cap to completion.
            let t = Instant::now();
            let r = run_probe(cmd("echo Stream #0:0: Audio 1>&2 & ping -n 3 127.0.0.1 >nul & echo done"), t + Duration::from_millis(400), t + Duration::from_secs(20)).await;
            let o = r.expect("extended").expect("ran");
            assert!(o.status.success() && String::from_utf8_lossy(&o.stdout).contains("done"));
            assert!(t.elapsed() > Duration::from_secs(1));
        });
    }

    #[test]
    fn op106_original_pcm_survives_eviction_without_track_leakage() {
        let r = Reads { shared: Some(Arc::default()), ..Reads::default() };
        let mut src = Source { ctx: HttpCtx::from_pairs("https://example.invalid/v", std::iter::empty(), None), stream: Some(2) };
        let key = (identity(&src.ctx), src.stream, 90000, 45000);
        r.publish(key, &Arc::new(Pcm { mid: vec![0.;360000], side: vec![0.;360000], lead: 0.1 }));
        assert_eq!(r.near_window(&src, 10., &[]), Some(91.1));
        src.stream = Some(3);
        assert_eq!(r.near_window(&src, 10., &[]), None);
    }

    #[test]
    fn op106_shared_success_supersedes_a_local_failure() {
        let r = Reads { shared: Some(Arc::default()), ..Reads::default() };
        let k = (1, Some(2), 0, 1000);
        r.pcm.lock().unwrap().insert(k, Err("timeout".into()));
        let p = Arc::new(Pcm { mid: vec![0.;8000], side: vec![0.;8000], lead: 0. });
        r.publish(k, &p);
        assert!(r.held_for(&k).unwrap().is_ok());
    }

    /// A buffer mpv cannot dump the audio of (TrueHD: a short piece) is
    /// given up after the first try; the other windows go remote.
    #[test]
    fn a_short_dump_piece_gives_up_the_buffer() {
        let main = Source { ctx: HttpCtx::from_pairs("http://127.0.0.1:9/main.mkv", std::iter::empty(), None), stream: Some(1) };
        let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = tries.clone();
        let dump: Dump = Arc::new(move |a: f64, b: f64| {
            t.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move { Err(format!("{}: {a:.1}-{b:.1} (0.2 sn)", crate::services::smartskip::stream::SHORT_PIECE)) })
        });
        let r = Reads::default();
        r.use_cache(&main, dump, Arc::new(|| Some((vec![(100.0, 160.0)], 150.0))));
        let at = r.near_window(&main, 10.0, &[]).expect("buffered");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert!(rt.block_on(r.pcm_near(&main, at, 10.0, Instant::now() + Duration::from_secs(5))).is_err());
        assert_eq!(tries.load(Ordering::Relaxed), 1);
        assert_eq!(r.near_window(&main, 10.0, &[at]), None);
    }

    /// A buffered window of the video that cannot be read starts no read of
    /// the candidate: only the two remote windows after it ask the budget
    /// (held here, so nothing is spawned).
    #[test]
    fn an_unreadable_buffer_window_reads_no_candidate() {
        let src = |n: &str| Source { ctx: HttpCtx::from_pairs(&format!("http://127.0.0.1:9/{n}"), std::iter::empty(), None), stream: Some(1) };
        let (main, cand) = (src("main.mkv"), src("cand.mkv"));
        let dump: Dump = Arc::new(|a: f64, b: f64| Box::pin(async move { Err(format!("{}: {a:.1}-{b:.1} (0.2 sn)", crate::services::smartskip::stream::SHORT_PIECE)) }));
        let r = Reads::default();
        r.use_cache(&main, dump, Arc::new(|| Some((vec![(100.0, 160.0)], 150.0))));
        r.defer_while(Arc::new(|| true));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let a = rt.block_on(analyse(&main, &cand, 2400.0, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_millis(300)));
        assert!(a.windows.is_empty() && a.near.is_empty());
        assert_eq!((r.cost().spawns, r.deferred.load(Ordering::Relaxed)), (0, 2));
    }

    /// Two candidate reads failing in transport end the analysis; a healthy
    /// read between them or a deadline does not. Every window here is held
    /// (no ffmpeg): the buffered three, with no spread ones after them.
    #[test]
    fn analyse_exits_early_after_consecutive_candidate_transport_failures() {
        const CUT: &str = "h: okuma eksik (segment atlandı: 403)";
        let src = |n: &str| Source { ctx: HttpCtx::from_pairs(&format!("http://127.0.0.1:9/{n}"), std::iter::empty(), None), stream: Some(0) };
        let (main, cand) = (src("main.mkv"), src("cand.mkv"));
        let pcm = |secs: f64, seed: u64| {
            let n = (secs * f64::from(RATE)) as usize;
            Arc::new(Pcm { mid: noise(n, seed, 0.2), side: noise(n, seed + 1, 0.2), lead: 0. })
        };
        let key = |s: &Source, start: f64, len: f64| -> Key { (identity(&s.ctx), s.stream, (start * 1000.0).round() as i64, (len * 1000.0).round() as i64) };
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        // How many windows were tried, the candidate's reads being `outcomes`.
        let run = |outcomes: [Option<&str>; 3]| {
            let (r, b) = (Reads::default(), Budget::default());
            let dump: Dump = Arc::new(|_, _| Box::pin(async { Err("unused".to_owned()) }));
            r.use_cache(&main, dump, Arc::new(|| Some((vec![(100.0, 160.0)], 150.0))));
            r.main_from_start.store(true, Ordering::Relaxed);
            let mut taken = Vec::new();
            for (i, outcome) in outcomes.into_iter().enumerate() {
                let v = r.near_window(&main, b.window, &taken).expect("buffered");
                taken.push(v);
                let t_start = (v - b.radius).max(0.0);
                let t_len = b.window + (v - t_start) + b.radius;
                let mut held = r.pcm.lock().unwrap();
                held.insert(key(&main, v, b.window), Ok(pcm(b.window, 10 + i as u64 * 2)));
                held.insert(key(&cand, t_start, t_len), outcome.map_or_else(|| Ok(pcm(t_len, 100)), |e| Err(e.to_owned())));
            }
            let a = rt.block_on(analyse(&main, &cand, 2400.0, Mode::Side, b, &r, Instant::now() + Duration::from_secs(30)));
            assert_eq!(r.cost().spawns, 0);
            a.windows.len()
        };
        assert_eq!(run([Some(CUT), Some(CUT), Some(CUT)]), 2);
        assert_eq!(run([Some(CUT), None, Some(CUT)]), 3);
        assert_eq!(run([Some("h: süre doldu"), Some("h: süre doldu"), Some("h: süre doldu")]), 3);
    }

    /// A video whose host serves only from the start: nothing outside its
    /// buffer is read remotely (no ffmpeg at all with an empty buffer).
    #[test]
    fn main_served_from_start_reads_no_spread_windows() {
        let src = |n: &str| Source { ctx: HttpCtx::from_pairs(&format!("http://127.0.0.1:9/{n}"), std::iter::empty(), None), stream: Some(0) };
        let (main, cand) = (src("main.mkv"), src("cand.mkv"));
        let r = Reads::default();
        r.main_from_start.store(true, Ordering::Relaxed);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let a = rt.block_on(analyse(&main, &cand, 2400.0, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_secs(5)));
        assert!(a.windows.is_empty() && a.near.is_empty());
        assert_eq!(r.cost().spawns, 0);
    }

    /// While the player waits for its network no remote read starts: the
    /// wait ends with the refill (counted once) or the caller's deadline, and
    /// a deadline that came first is not kept as a failed window.
    #[test]
    fn remote_reads_wait_for_the_player_buffer() {
        use std::sync::atomic::AtomicBool;
        let src = |n: &str| Source { ctx: HttpCtx::from_pairs(&format!("http://127.0.0.1:9/{n}"), std::iter::empty(), None), stream: Some(0) };
        let (main, cand) = (src("main.mkv"), src("cand.mkv"));
        let r = Reads::default();
        let waiting = Arc::new(AtomicBool::new(true));
        let w = waiting.clone();
        r.defer_while(Arc::new(move || w.load(Ordering::Relaxed)));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let soon = || Instant::now() + Duration::from_millis(300);
        assert!(rt.block_on(r.pcm(&cand, 10.0, 8.0, soon())).is_err());
        assert!(rt.block_on(r.pcm_batch(&cand, &[(10.0, 8.0), (40.0, 8.0)], soon())).is_err());
        let a = rt.block_on(analyse(&main, &cand, 2400.0, Mode::Side, Budget::default(), &r, soon()));
        assert!(a.windows.is_empty());
        // Both sides of the analysis' first window waited (counted each).
        assert_eq!((r.cost().spawns, r.held(), r.deferred.load(Ordering::Relaxed)), (0, 0, 4));
        // Refilled 400 ms later: the reads go on with the time left.
        let w = waiting.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            w.store(false, Ordering::Relaxed);
        });
        let t = Instant::now();
        assert!(rt.block_on(r.flowing(Instant::now() + Duration::from_secs(5))));
        assert!((Duration::from_millis(350)..Duration::from_secs(2)).contains(&t.elapsed()), "{:?}", t.elapsed());
        assert!(rt.block_on(r.flowing(Instant::now())));
        assert_eq!(r.deferred.load(Ordering::Relaxed), 5);
    }

    /// A slow main window outlives the candidate that asked for it: the next
    /// one joins the read, another window replaces it, the search's end stops
    /// it. The player's wait holds the read here (no ffmpeg runs).
    #[tokio::test]
    async fn a_main_window_outlives_its_candidate_but_not_the_search() {
        let main = Source { ctx: HttpCtx::from_pairs("http://127.0.0.1:9/kept-main.mkv", std::iter::empty(), None), stream: Some(1) };
        let r = Arc::new(Reads { shared: Some(Arc::default()), ..Reads::default() });
        r.defer_while(Arc::new(|| true));
        let soon = || Instant::now() + Duration::from_millis(100);
        let running = || r.kept.lock().unwrap().as_ref().map(|(k, t)| (k.2, t.is_finished()));
        // Outside a search nothing is left behind.
        assert!(r.pcm_main(&main, &[(10.0, 8.0)], soon()).await.is_err());
        assert_eq!(running(), None);
        let search = r.keep_main_reads(Instant::now() + Duration::from_secs(60));
        assert!(r.pcm_main(&main, &[(10.0, 8.0)], soon()).await.is_err_and(|e| e.ends_with("süre doldu")));
        assert_eq!(running(), Some((10_000, false)), "still being read");
        assert!(r.failed(&main, 10.0, 8.0).is_none(), "the candidate's time is no failure of the window");
        // The next candidate waits for the same read and gets its samples.
        let key: Key = (identity(&main.ctx), Some(1), 10_000, 8_000);
        let samples = Arc::new(Pcm { mid: vec![0.1; 64_000], side: vec![0.1; 64_000], lead: 0. });
        let (joined, ()) = tokio::join!(r.pcm_main(&main, &[(10.0, 8.0)], Instant::now() + Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(running(), Some((10_000, false)));
            r.shared.as_ref().unwrap().put(key, samples.clone());
            r.kept.lock().unwrap().as_ref().unwrap().1.abort();
        });
        assert!(Arc::ptr_eq(&joined.unwrap(), &samples));
        assert!(r.pcm_main(&main, &[(40.0, 8.0)], soon()).await.is_err());
        let task = r.kept.lock().unwrap().as_ref().unwrap().1.clone();
        assert!(r.pcm_main(&main, &[(80.0, 8.0)], soon()).await.is_err());
        assert!(task.is_finished(), "one kept read at a time");
        let task = r.kept.lock().unwrap().as_ref().unwrap().1.clone();
        drop(search);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(task.is_finished() && running().is_none(), "nothing outlives the search");
    }

    /// The fixed limits hold on an ordinary line and grow, at most twofold,
    /// with what this one needed.
    #[test]
    fn limits_follow_the_line() {
        for (slowest, held) in [(0, 0), (6000, 0), (0, 4000), (900, 3500)] {
            assert_eq!(pace(slowest, held), 1.0, "{slowest} {held}");
        }
        assert!((pace(9000, 0) - 1.5).abs() < 1e-9);
        assert!((pace(0, 12_000) - 1.5).abs() < 1e-9);
        assert_eq!(pace(60_000, 0), 2.0);
        assert_eq!(pace(0, 600_000), 2.0);
        let r = Reads::default();
        assert_eq!(r.paced(PROBE_SOFT), PROBE_SOFT);
        r.slowest_ms.store(9000, Ordering::Relaxed);
        assert_eq!(r.paced(PROBE_SOFT), PROBE_SOFT.mul_f64(1.5));
    }

    /// A background prefetch never marks the playing host starved, even
    /// through a real stall; a candidate's own probe does only when the video
    /// stood still (`paused-for-cache`) for its whole wait, not on a low
    /// buffer alone.
    #[test]
    fn prefetch_never_sets_starved() {
        let src = |n: &str| Source { ctx: HttpCtx::from_pairs(&format!("http://127.0.0.1:9/{n}"), std::iter::empty(), None), stream: None };
        let (main, cand) = (src("main.mkv"), src("cand.mkv"));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let wait = || Instant::now() + STARVE_MIN + Duration::from_millis(200);
        // Frozen video, prefetch: refused, nothing judged.
        let r = Arc::new(Reads::default());
        r.defer_while(Arc::new(|| true));
        r.paused_while(&main.ctx, Arc::new(|| true));
        assert!(rt.block_on(r.probe_as(&cand, wait(), true)).is_err());
        assert!(!r.starved.load(Ordering::Relaxed));
        // `prefetch` itself, spawned and capped.
        rt.block_on(async {
            r.prefetch(cand.clone(), wait());
            tokio::time::sleep(STARVE_MIN + Duration::from_millis(400)).await;
        });
        assert!(!r.starved.load(Ordering::Relaxed));
        // Low buffer, video playing: the own probe waits but judges nothing.
        let r = Reads::default();
        r.defer_while(Arc::new(|| true));
        r.paused_while(&main.ctx, Arc::new(|| false));
        assert!(rt.block_on(r.probe(&cand, wait())).is_err());
        assert!(!r.starved.load(Ordering::Relaxed));
        // Frozen video, the candidate's own probe: starved.
        let r = Reads::default();
        r.defer_while(Arc::new(|| true));
        r.paused_while(&main.ctx, Arc::new(|| true));
        assert!(rt.block_on(r.probe(&cand, wait())).is_err());
        assert!(r.starved.load(Ordering::Relaxed));
    }

    /// A candidate on another host than the playing video waits only while
    /// the video stands still, not for the budget's low-buffer gate.
    #[test]
    fn other_host_waits_only_for_a_real_stall() {
        use std::sync::atomic::AtomicBool;
        let main = Source { ctx: HttpCtx::from_pairs("http://127.0.0.1:9/main.mkv", std::iter::empty(), None), stream: None };
        let other = Source { ctx: HttpCtx::from_pairs("http://localhost:9/dub.mkv", std::iter::empty(), None), stream: None };
        let r = Reads::default();
        r.defer_while(Arc::new(|| true));
        let paused = Arc::new(AtomicBool::new(false));
        let p = paused.clone();
        r.paused_while(&main.ctx, Arc::new(move || p.load(Ordering::Relaxed)));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let soon = || Instant::now() + Duration::from_millis(200);
        assert_eq!(rt.block_on(r.wait_flow(&other, soon())), Flow::Go);
        assert!(matches!(rt.block_on(r.wait_flow(&main, soon())), Flow::Timeout { frozen: false }), "same host keeps the budget");
        paused.store(true, Ordering::Relaxed);
        assert!(matches!(rt.block_on(r.wait_flow(&other, soon())), Flow::Timeout { .. }));
    }

    /// The probe bounds its input analysis (1.5 s / 1 MB) before `-i`.
    #[test]
    fn probe_limits_are_bounded() {
        assert_eq!(PROBE_LIMITS, ["-analyzeduration", "1500000", "-probesize", "1000000"]);
    }

    /// A remote read in flight is cut while the player is about to stall and
    /// starts again once it has room; the stall is judged on the last try.
    #[test]
    fn a_read_in_flight_is_cut_for_the_player_and_resumes() {
        use std::sync::atomic::AtomicBool;
        let src = Source { ctx: HttpCtx::from_pairs("http://127.0.0.1:9/cand.mkv", std::iter::empty(), None), stream: Some(0) };
        let r = Reads::default();
        let stall = Arc::new(AtomicBool::new(false));
        let (a, b) = (stall.clone(), stall.clone());
        r.stop_while(Arc::new(move || a.load(Ordering::Relaxed)));
        r.defer_while(Arc::new(move || b.load(Ordering::Relaxed)));
        let s = stall.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(500));
            s.store(false, Ordering::Relaxed);
        });
        let starts = AtomicU32::new(0);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let t = Instant::now();
        let (out, last) = rt.block_on(r.remote(&src, Instant::now() + Duration::from_secs(5), || {
            starts.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(600))
        }));
        assert!(out.is_some());
        assert_eq!((starts.load(Ordering::Relaxed), r.cut.load(Ordering::Relaxed), r.deferred.load(Ordering::Relaxed)), (2, 1, 1));
        assert!(last.duration_since(t) >= Duration::from_millis(600), "the last try started after the refill");
        // A local source shares no network: never cut, never deferred.
        let local = Source { ctx: HttpCtx::from_pairs("C:/v.mkv", std::iter::empty(), None), stream: Some(0) };
        stall.store(true, Ordering::Relaxed);
        let (out, _) = rt.block_on(r.remote(&local, Instant::now() + Duration::from_secs(5), || tokio::time::sleep(Duration::from_millis(300))));
        assert!(out.is_some());
        assert_eq!(r.cut.load(Ordering::Relaxed), 1);
    }

    /// A deterministic "soundtrack": notes with random pitch, onset and decay.
    pub(crate) fn music(seconds: f64, seed: u64) -> Vec<f32> {
        let n = (seconds * f64::from(RATE)) as usize;
        let mut x = vec![0f32; n];
        let mut s = seed;
        let mut rnd = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % 1_000_000) as f32 / 1_000_000.0
        };
        let mut t = 0usize;
        while t < n {
            let f = 110.0 * 2f32.powf(rnd() * 4.0);
            let len = (0.08 + rnd() * 0.3) * RATE as f32;
            let amp = 0.1 + rnd() * 0.2;
            for i in 0..len as usize {
                if t + i >= n {
                    break;
                }
                let env = (-(i as f32) / (len * 0.3)).exp();
                x[t + i] += amp * env * (std::f32::consts::TAU * f * i as f32 / RATE as f32).sin();
            }
            t += (0.05 * RATE as f32 + rnd() * 0.25 * RATE as f32) as usize;
        }
        x
    }

    fn noise(n: usize, seed: u64, amp: f32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((s >> 33) as f32 / (1u64 << 31) as f32 - 0.5) * 2.0 * amp
            })
            .collect()
    }

    #[test]
    #[ignore = "relative DSP timing, not a playback benchmark"]
    fn fusion_common_mix_ab() {
        // Linear cross-correlation with PHAT weighting. A peak alone is
        // deliberately never interpreted as a confidence score.
        fn gcc(r: &[f32], t: &[f32]) -> f64 {
            let n = (r.len() + t.len()).next_power_of_two();
            let mut planner = FftPlanner::new();
            let fft = planner.plan_fft_forward(n);
            let spectrum = |s: &[f32]| {
                let mut z = vec![Complex::new(0., 0.); n];
                for (v, &x) in z.iter_mut().zip(s) { v.re = x; }
                fft.process(&mut z);
                z
            };
            let mut a = spectrum(r);
            let b = spectrum(t);
            for (v, w) in a.iter_mut().zip(b) {
                let cross = v.conj() * w;
                *v = cross / cross.norm().max(1e-8);
            }
            planner.plan_fft_inverse(n).process(&mut a);
            let i = (0..=t.len()-r.len()).max_by(|&i, &j| a[i].re.total_cmp(&a[j].re)).unwrap();
            i as f64 / f64::from(RATE)
        }
        for seed in 1..=5 {
            let t = music(24.0, seed);
            let start = 41467 + seed as usize * 413;
            let r = &t[start..start + 10 * RATE as usize];
            let clock = Instant::now();
            let h = locate(&features(r), &features(&t), None).unwrap();
            let mel_ms = ms(clock);
            let clock = Instant::now();
            let g = gcc(r, &t);
            let truth = start as f64 / f64::from(RATE);
            println!("mel_ms={mel_ms} gcc_ms={} mel_err_ms={:.3} gcc_err_ms={:.3}", ms(clock), 1000.*(h.lag-truth).abs(), 1000.*(g-truth).abs());
            assert!((g-truth).abs() < 0.001 && (h.lag-truth).abs() < 0.012);
        }
    }

    #[test]
    fn locate_finds_a_window_to_within_a_few_ms() {
        let m = music(60.0, 7);
        let start = 23.437; // not on the 10 ms grid
        let a = (start * f64::from(RATE)) as usize;
        let mut r: Vec<f32> = m[a..a + 10 * RATE as usize].to_vec();
        // A different mix: other level, added "dialogue" noise.
        for (v, n) in r.iter_mut().zip(noise(10 * RATE as usize, 3, 0.03)) {
            *v = *v * 0.7 + n;
        }
        let h = locate(&features(&r), &features(&m), None).expect("match");
        assert!((h.lag - start).abs() < 0.012, "lag {} vs {start}", h.lag);
        // ~15 dB SNR broadband noise: clearly above the acceptance floor.
        assert!(h.peak > MIN_PEAK + 0.05 && h.margin > MIN_MARGIN + 0.05, "{h:?}");
    }

    /// OP20: on a quiet, heavily compressed track the flux floor carried the
    /// whole coarse score and the right lag won by less than MIN_MARGIN.
    #[test]
    fn a_loud_flux_floor_does_not_hide_the_match() {
        let m = music(60.0, 7);
        let a = (23.437 * f64::from(RATE)) as usize;
        // Slowly swelling noise, different on each side.
        let floor = |n: usize, seed: u64| -> Vec<f32> {
            noise(n, seed, 0.02).into_iter().enumerate().map(|(i, v)| v * (1.0 + (i as f32 / RATE as f32 * 0.7).sin())).collect()
        };
        let r: Vec<f32> = m[a..a + 10 * RATE as usize].iter().zip(floor(10 * RATE as usize, 3)).map(|(v, n)| v + n).collect();
        let t: Vec<f32> = m.iter().zip(floor(m.len(), 9)).map(|(v, n)| v + n).collect();
        let h = locate(&features(&r), &features(&t), None).expect("match");
        assert!((h.lag - 23.437).abs() < 0.02, "{h:?}");
        let other = music(60.0, 31);
        let t: Vec<f32> = other.iter().zip(floor(other.len(), 9)).map(|(v, n)| v + n).collect();
        assert_eq!(locate(&features(&r), &features(&t), None), None);
    }

    #[test]
    fn unrelated_or_silent_audio_gives_no_match() {
        let r = music(10.0, 11);
        let t = music(60.0, 12);
        assert_eq!(locate(&features(&r), &features(&t), None), None);
        let silence = vec![0f32; 10 * RATE as usize];
        assert_eq!(locate(&features(&silence), &features(&t), None), None);
        assert!(level_db(&silence) < -100.0);
    }

    #[test]
    fn repeated_music_is_ambiguous_and_rejected() {
        let loop10 = music(10.0, 21);
        let t: Vec<f32> = loop10.iter().chain(&loop10).chain(&loop10).copied().collect();
        assert_eq!(locate(&features(&loop10), &features(&t), None), None, "twin peaks must not pick one");
    }

    #[test]
    fn hint_restricts_the_search() {
        let m = music(60.0, 5);
        let a = 30 * RATE as usize;
        let r = &m[a..a + 10 * RATE as usize];
        let h = locate(&features(r), &features(&m), Some(30.2)).expect("match");
        assert!((h.lag - 30.0).abs() < 0.012);
        assert_eq!(locate(&features(r), &features(&m), Some(5.0)), None, "true lag outside the hinted range");
    }

    #[test]
    fn chromaprint_hint_agrees_on_identical_audio() {
        let m = music(40.0, 9);
        let a = 12 * RATE as usize;
        let h = chromaprint_hint(&m[a..a + 10 * RATE as usize], &m);
        if let Some(h) = h {
            assert!((h - 12.0).abs() < 0.3, "{h}");
        }
    }

    #[test]
    fn probe_reads_channels_video_and_bitrate() {
        let err = "  Duration: 00:42:10.50, start: 0.000000, bitrate: 5123 kb/s\n\
                   Stream #0:0(und): Video: h264 (High), yuv420p, 1920x1080\n\
                   Stream #0:1(tur): Audio: eac3, 48000 Hz, 5.1(side), fltp, 640 kb/s\n\
                   Stream #0:2(eng): Audio: aac (LC), 48000 Hz, stereo, fltp\n\
                   Stream #0:3: Video: mjpeg, yuvj420p, 600x900 (attached pic)\n";
        let p = parse_probe(err);
        assert!((p.duration - 2530.5).abs() < 1e-6);
        assert_eq!(p.kbps, Some(5123.0));
        assert!(p.video);
        assert_eq!(p.audio, vec![AudioInfo { index: 1, lang: Some("tur".into()), channels: 6, codec: "eac3".into(), ..Default::default() }, AudioInfo { index: 2, lang: Some("eng".into()), channels: 2, codec: "aac".into(), ..Default::default() }]);
        let audio_only = parse_probe("  Duration: 00:01:00.00, start: 0.0, bitrate: 128 kb/s\n Stream #0:0: Audio: aac, 48000 Hz, mono, fltp\n Stream #0:1: Video: png (attached pic)\n");
        assert!(!audio_only.video);
        assert_eq!(audio_only.audio[0].channels, 1);
    }

    #[test]
    fn buffered_windows_sit_inside_the_buffer_near_the_position() {
        // Buffered 100–158 s, playing at 140: just ahead, then further ahead
        // before behind, clear of the edges and of each other.
        let r = [(100.0, 158.0)];
        assert_eq!(pick_near(&r, 140.0, 10.0, &[]), Some(141.0));
        assert_eq!(pick_near(&r, 140.0, 10.0, &[141.0]), Some(131.0), "147 is past the edge: behind");
        assert_eq!(pick_near(&[(100.0, 170.0)], 140.0, 10.0, &[141.0]), Some(151.0), "ahead first");
        assert_eq!(pick_near(&r, 140.0, 10.0, &[141.0, 131.0]), Some(121.0));
        assert_eq!(pick_near(&[(130.0, 152.0)], 140.0, 10.0, &[141.0, 131.0]), None, "no room left");
        // Nothing buffered, or too little: none (the spread windows are read).
        assert_eq!(pick_near(&[], 140.0, 10.0, &[]), None);
        assert_eq!(pick_near(&[(130.0, 141.0)], 140.0, 10.0, &[]), None);
        // Just started: only what is ahead.
        assert_eq!(pick_near(&[(0.0, 30.0)], 2.0, 10.0, &[]), Some(3.0));
    }

    #[test]
    fn windows_near_the_playback_position_alone_are_provisional() {
        use super::super::Verdict;
        let d = 3000.0;
        let m = |v: f64| (v, Window::Matched { anchor: Anchor { source: v + 5.0, target: v + 7.5 }, peak: 0.5, margin: 2.0, rate: 1.0, mid: 0.1 });
        let mk = |at: &[f64], near: &[f64]| {
            let windows: Vec<(f64, Window)> = near.iter().chain(at).map(|&v| m(v)).collect();
            let mut anchors: Vec<Anchor> = windows.iter().filter_map(|(_, w)| if let Window::Matched { anchor, .. } = w { Some(*anchor) } else { None }).collect();
            anchors.sort_by(|a, b| a.source.total_cmp(&b.source));
            Analysis { mode: Mode::Side, windows, plan: super::super::plan(&anchors, d * 0.3), read_cand: 0.0, read_main: 0.0, elapsed: Duration::ZERO, near: near.to_vec() }
        };
        let near = [600.0, 590.0, 580.0];
        // Only near the position: one offset there, the user decides.
        assert!(matches!(mk(&[], &near).verdict(d), (Verdict::Weak { offset, matched: 3 }, true) if (offset - 2.5).abs() < 1e-9));
        // The spread windows verify on their own: unchanged.
        assert!(matches!(mk(&[240.0, 1000.0, 1800.0], &near).verdict(d), (Verdict::Verified { .. }, false)));
        // Verified only with the near ones counted: provisional.
        let a = mk(&[1000.0, 1800.0], &near);
        assert!(Verdict::of(&a.plan, (0, 5), 5, 5, d).verified(), "the whole would pass");
        assert!(matches!(a.verdict(d), (Verdict::Weak { matched: 5, .. }, true)));
        // No near windows: exactly the existing verdict.
        let a = mk(&[240.0, 1000.0, 1800.0], &[]);
        assert_eq!(a.verdict(d), (Verdict::of(&a.plan, (0, 3), 3, 3, d), false));
        // A near window matched, another near one did not, nothing far: not another cut.
        let a = Analysis { windows: vec![m(114.0), (131.0, Window::NoMatch), (684.0, Window::Failed("ana: süre doldu".into()))], near: vec![114.0, 131.0], ..mk(&[], &[]) };
        assert_eq!(Verdict::of(&a.plan, (0, 1), 1, 2, d), Verdict::Inconclusive);
        assert_eq!(a.verdict(d), (Verdict::Inconclusive, false));
        // Far away too: one unmatched window beside a matched one is no
        // offset that disagrees (that is `Plan::Conflicting`), so no claim.
        let a = Analysis { near: vec![], ..a };
        assert_eq!(a.verdict(d), (Verdict::Inconclusive, false));
    }

    #[test]
    fn turkish_streams_one_per_program_are_one_dub() {
        let log = "Input #0, hls, from 'x':\n  Program 0\n    Stream #0:0: Video: h264, 1080p\n    Stream #0:1(tur): Audio: aac, stereo\n  Program 1\n    Stream #0:2: Video: h264, 720p\n    Stream #0:3(tur): Audio: aac, stereo\n";
        let p = parse_probe(log);
        assert_eq!(p.programs.len(), 2);
        assert_eq!(dub_variants(&p.programs, &[1, 3]), Some((1, true)));
        let same = "Input #0, matroska, from 'x':\n  Program 0\n    Stream #0:0: Video: h264\n    Stream #0:1(tur): Audio: aac\n    Stream #0:2(tur): Audio: aac\n  Program 1\n    Stream #0:3(tur): Audio: aac\n";
        assert_eq!(dub_variants(&parse_probe(same).programs, &[1, 2, 3]), None);
        assert_eq!(dub_variants(&parse_probe(same).programs, &[1, 2]), None);
    }

    #[test]
    fn a_window_is_accepted_only_where_it_was_asked_for() {
        let src = Source { ctx: HttpCtx::from_pairs("https://cdn.example/v.m3u8?t=1", std::iter::empty(), None), stream: None };
        // Two inputs (a batch): an HLS one starting at 1.4, an mkv at 0.
        let err = "Input #0, hls, from '<url>':\n  Duration: 00:02:32.53, start: 1.400000, bitrate: 0 kb/s\n\
                   Input #1, matroska,webm, from '<url>':\n  Duration: N/A, start: 0.000000, bitrate: N/A\n\
                   [ashowinfo@w0 @ 0000024d9d11e340] n:0 pts:2323200 pts_time:48.4 fmt:flt channels:2\n\
                   [ashowinfo@w1 @ 0000024d9d11da40] n:0 pts:1120000 pts_time:140 fmt:flt channels:2\n";
        assert_eq!(input_starts(err), vec![1.4, 0.0]);
        assert_eq!(first_pts(err, "w1"), Some(140.0));
        assert!(check_start(&src, err, "w0", 0, 47.0).is_ok(), "48.4 − the stream's own 1.4");
        assert!(check_start(&src, err, "w1", 1, 140.0).is_ok());
        // A seek that landed elsewhere (a segment start, a keyframe) is refused.
        let e = check_start(&src, err, "w0", 0, 41.0).unwrap_err();
        assert!(e.contains("yanlış zaman aralığı") && e.contains("cdn.example") && !e.contains("t=1"), "{e}");
        assert!(check_start(&src, err, "w1", 1, 139.5).is_err());
        assert!((start_gap(&src, err, "w1", 1, 139.5).unwrap() - 0.5).abs() < 1e-6, "late by the measured gap");
        assert!(check_start(&src, "  Duration: N/A, start: 0.000000\n", "w0", 0, 0.0).is_err(), "no first frame: not accepted");
    }

    #[test]
    fn stream_titles_follow_their_stream() {
        let p = parse_probe(
            "  Duration: 00:20:00.00, start: 0.000000, bitrate: 900 kb/s\n  Stream #0:0: Video: h264\n    Metadata:\n      title           : Video\n\
             \x20 Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp\n    Metadata:\n      title           : Orijinal\n\
             \x20 Stream #0:2: Audio: aac (LC), 48000 Hz, stereo, fltp\n    Metadata:\n      title           : Türkçe Dublaj\n      handler_name    : x\n\
             \x20 Stream #0:3: Audio: aac (LC), 48000 Hz, stereo, fltp\n",
        );
        let t: Vec<&str> = p.audio.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(t, ["Orijinal", "Türkçe Dublaj", ""]);
    }

    #[test]
    fn mux_clock_requires_packets_of_the_selected_stream() {
        let log = "Stream #0:0: Video: h264\nStream #0:2(tur): Audio: aac, stereo\nStream mapping:\nStream #0:0 -> #0:0 (copy)\nStream #0:2 -> #0:1 (copy)";
        let sample = "#tb 0: 1/1000\n#media_type 0: video\n#tb 1: 1/48000\n0,0,0,42\n0,800,800,42\n1,0,0,1024\n1,38400,38400,1024";
        let probe = |log: &str, text: &str| { let mut p = parse_probe(log); packet_evidence(&mut p, log, text.as_bytes()); p };
        assert_eq!(probe(log,sample).muxed, [2]);
        assert!(probe(log,&sample.replace("1,0,0,", "1,0,12000,")).muxed.is_empty());
        assert!(probe(&log.replace("Stream #0:2(tur)", "Program 2\nStream #0:2(tur)").replace("Stream #0:0: Video", "Program 1\nStream #0:0: Video"),sample).muxed.is_empty());
        assert!(probe(log,&sample.replace("#media_type 0: video","")).muxed.is_empty());
    }

    /// Adaptive HLS: two variants (programs) share one audio rendition. The
    /// first variant's video clock decides; the second variant's picture and
    /// an audio stream outside the chosen program are no evidence.
    #[test]
    fn multi_program_hls_uses_the_selected_programs_clock() {
        let log = "Input #0, hls, from 'm.m3u8':\n  Program 0\n    Metadata:\n      variant_bitrate : 2000000\n  Stream #0:0: Video: h264\n  Stream #0:2(tur): Audio: aac, stereo\n  Program 1\n    Metadata:\n      variant_bitrate : 800000\n  Stream #0:1: Video: h264\n  Stream #0:2(tur): Audio: aac, stereo\n  Program 2\n  Stream #0:3(eng): Audio: aac, stereo\nStream mapping:\nStream #0:0 -> #0:0 (copy)\nStream #0:1 -> #0:1 (copy)\nStream #0:2 -> #0:2 (copy)\nStream #0:3 -> #0:3 (copy)";
        let sample = "#tb 0: 1/90000\n#media_type 0: video\n#tb 1: 1/90000\n#media_type 1: video\n#tb 2: 1/48000\n#media_type 2: audio\n#tb 3: 1/48000\n#media_type 3: audio\n0,0,0,42\n0,72000,72000,42\n1,0,0,42\n2,0,0,1024\n2,38400,38400,1024\n3,0,0,1024\n3,38400,38400,1024";
        let mut p = parse_probe(log);
        packet_evidence(&mut p, log, sample.as_bytes());
        assert_eq!(p.muxed, [2], "shared rendition of the selected variant only");
        assert_eq!(programs_of(log).len(), 3);
        // The same audio on another clock is still refused.
        let mut q = parse_probe(log);
        packet_evidence(&mut q, log, sample.replace("2,0,0,", "2,0,24000,").as_bytes());
        assert!(q.muxed.is_empty());
    }

    #[test]
    fn network_bytes_count_each_hls_segment_once() {
        let http = Source { ctx: HttpCtx::from_pairs("https://a.example/m.m3u8", [], None), stream: None };
        let file = Source { ctx: HttpCtx::from_pairs("C:/x.mkv", [], None), stream: None };
        let err = "[AVIOContext @ 0x1] Statistics: 1000 bytes read, 0 seeks
                   [hls @ 0x2] Opening 'seg1' for reading
                   [AVIOContext @ 0x3] Statistics: 5000 bytes read, 0 seeks
                   [AVIOContext @ 0x4] Statistics: 5000 bytes read, 0 seeks
                   [AVIOContext @ 0x5] Statistics: 7000 bytes read, 1 seeks
";
        assert_eq!(read_bytes(&http, err), 13000);
        assert_eq!(read_bytes(&file, err), 0);
    }

    #[test]
    fn headers_go_to_ffmpeg_only_for_http_and_never_for_files() {
        let http = Source { ctx: HttpCtx::from_pairs("https://a.example/x.m4a", [("Referer".to_owned(), "https://r/".to_owned())], None), stream: None };
        let a = input_args(&http, 12.0, Some(10.0), true);
        assert!(a.windows(2).any(|w| w[0] == "-tls_verify" && w[1] == "1"));
        assert!(a.windows(2).any(|w| w[0] == "-user_agent" && w[1] == crate::mpv::player::DEFAULT_USER_AGENT));
        assert!(a.windows(2).any(|w| w[0] == "-referer" && w[1] == "https://r/") && !a.iter().any(|s| s == "-headers"));
        for (k, v) in [("-reconnect", "1"), ("-reconnect_delay_max", "2")] {
            assert!(a.windows(2).any(|w| w[0] == k && w[1] == v), "{k}");
        }
        assert!(!a.iter().any(|s| s == "-reconnect_streamed"), "loops on a playlist without a length");
        assert!(!a.iter().any(|s| s == "-seg_max_retry"), "not known to be HLS");
        // Its own User-Agent goes the same way, once; CR/LF never goes.
        let with_ua = Source { ctx: HttpCtx::from_pairs("https://a.example/x.m4a", [("User-Agent".to_owned(), "CustomUA/1.0".to_owned())], None), stream: None };
        let ua_args = input_args(&with_ua, 0.0, None, true);
        assert_eq!(ua_args.iter().filter(|s| s.contains("CustomUA/1.0")).count(), 1);
        assert!(ua_args.windows(2).any(|w| w[0] == "-user_agent" && w[1] == "CustomUA/1.0"));
        let split = Source { ctx: HttpCtx::from_pairs("https://a.example/x.m4a", [("X-A".to_owned(), "1\r\nCookie: s".to_owned()), ("X-B".to_owned(), "2".to_owned())], None), stream: None };
        assert!(input_args(&split, 0.0, None, true).windows(2).any(|w| w[0] == "-headers" && w[1] == "X-B: 2\r\n"));
        assert_eq!(a.last().unwrap(), "https://a.example/x.m4a");
        assert!(!a.iter().any(|s| s == "-extension_picky"));
        remember_hls(&http.ctx);
        let lax = input_args(&http, 0.0, None, true);
        assert!(lax.windows(2).any(|w| w[0] == "-protocol_whitelist" && w[1] == "http,https,tls,tcp,crypto"));
        assert!(lax.windows(2).any(|w| w[0] == "-extension_picky" && w[1] == "0"));
        assert!(lax.windows(2).any(|w| w[0] == "-seg_max_retry" && w[1] == "4"));
        assert!(!lax.iter().any(|s| s.starts_with("-reconnect")), "a playlist is not reconnected");
        // A checked playlist, and the renditions of one, keep their mode.
        let master = HttpCtx::from_pairs("https://b.example/m.m3u8", [], None);
        seen_hls(&master);
        let child = child_ctx(&master, "https://b.example/a.m3u8".into());
        assert!(hls_certain(&child) && !lax_hls(&child));
        assert!(lax_hls(&child_ctx(&http.ctx, "https://a.example/child.m3u8".into())));
        let plain = Source { ctx: HttpCtx::from_pairs("http://127.0.0.1:9/x.m4a", [], None), stream: None };
        assert!(!input_args(&plain, 0.0, None, true).iter().any(|s| s == "-tls_verify"));
        let file = Source { ctx: HttpCtx::from_pairs("C:\\d.mka", [], None), stream: Some(2) };
        assert!(!input_args(&file, 0.0, None, true).iter().any(|s| s == "-headers" || s == "-ss"));
    }

    /// A playlist sent without a length is read once or a few times, not in a
    /// loop, whether it is known to be HLS or not.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn playlist_without_length_is_not_reread_forever() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let mut req = [0u8; 4096];
                let n = c.read(&mut req).unwrap_or(0);
                let _ = if String::from_utf8_lossy(&req[..n]).lines().next().is_some_and(|l| l.contains(".m3u8")) {
                    seen.fetch_add(1, Ordering::SeqCst);
                    c.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nConnection: close\r\n\r\n#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\na.ts\n#EXT-X-ENDLIST\n")
                } else {
                    c.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                };
            }
        });
        let ff = find_ffmpeg_cached().expect("ffmpeg");
        for (name, known) in [("new", false), ("known", true)] {
            let ctx = HttpCtx::from_pairs(&format!("http://127.0.0.1:{port}/{name}.m3u8"), [], None);
            if known { seen_hls(&ctx); }
            hits.store(0, Ordering::SeqCst);
            let mut c = std::process::Command::new(&ff);
            c.args(["-v", "error", "-nostdin"]).args(input_args(&Source { ctx, stream: None }, 0.0, Some(0.85), true)).args(["-f", "null", "-"]);
            let mut ch = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let t = std::time::Instant::now();
            let ended = loop {
                if ch.try_wait().unwrap().is_some() { break true; }
                if t.elapsed().as_secs() >= 8 { let _ = ch.kill(); break false; }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            let n = hits.load(Ordering::SeqCst);
            assert!(ended && (1..=10).contains(&n), "{name}: ended={ended}, {n} playlist requests");
        }
    }

    /// Time origin of a buffered window: mpv's `dump-cache` pieces as
    /// `pcm_concat` reads them against a direct read of the same file, on a
    /// generated video (pink noise with a slow envelope; long GOP, B-frames).
    /// `TURKOSTREAM_ORIGIN_HLS=1`: the same file as local HLS segments.
    #[test]
    #[ignore = "needs libmpv and ffmpeg"]
    fn buffer_window_time_origin() {
        use crate::mpv::player::MpvPlayer;
        use crate::services::smartskip::stream;
        let dir = std::env::temp_dir().join(format!("ks-origin-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mkv = dir.join("src.mkv");
        let ac = std::env::var("TURKOSTREAM_ORIGIN_AC").unwrap_or_else(|_| "ac3".into());
        let st = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=24000/1001", "-f", "lavfi", "-i"])
            .arg("anoisesrc=color=pink:seed=7:sample_rate=48000,volume='0.05+0.95*abs(sin(t*1.7)*sin(t*0.29+1))':eval=frame,aformat=channel_layouts=stereo")
            .args(["-t", "150", "-c:v", "libx264", "-preset", "ultrafast", "-g", "240", "-bf", "3", "-c:a", &ac, "-b:a", "384k"])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(st.success());
        let play = if std::env::var("TURKOSTREAM_ORIGIN_HLS").is_ok() {
            let m3u8 = dir.join("i.m3u8");
            let st = std::process::Command::new("ffmpeg").args(["-v", "error", "-y", "-i"]).arg(&mkv).args(["-c", "copy", "-f", "hls", "-hls_time", "6", "-hls_playlist_type", "vod"]).arg(&m3u8).status().unwrap();
            assert!(st.success());
            m3u8
        } else {
            mkv.clone()
        };
        let m = MpvPlayer::new(None).expect("mpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.set::<&str>("cache", "yes").unwrap();
        m.command(&["loadfile", &play.to_string_lossy()]).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let truth = Source { ctx: HttpCtx::from_pairs(&mkv.to_string_lossy(), [], None), stream: None };
        let mut worst = 0.0f64;
        for (a, len) in [(17.3, 10.0), (41.9, 10.0), (63.05, 10.0), (101.7, 10.0)] {
            let t0 = Instant::now();
            loop {
                let _ = m.wait_event(0.2);
                if m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(stream::parse_cache_state).is_some_and(|c| c.covers(a, a + len)) {
                    break;
                }
                assert!(t0.elapsed() < Duration::from_secs(60), "not cached");
            }
            let pd = std::env::temp_dir().join(format!("ks-origin-{}-{a}", std::process::id()));
            let _ = std::fs::create_dir_all(&pd);
            let (list, audio) = stream::dump_window(&m, &pd, a, a + len, &|| true).expect("dump");
            println!("{}", std::fs::read_to_string(&list).unwrap());
            let got = rt.block_on(pcm_concat(&list.to_string_lossy(), audio, len)).expect("concat");
            let (want, _) = rt.block_on(pcm(&truth, a - 3.0, len + 6.0)).expect("direct");
            // Envelope (5 ms RMS) cross-correlation, sample-exact around the best step.
            let env = |x: &[f32]| x.chunks(40).map(|c| (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32).sqrt()).collect::<Vec<f32>>();
            let (g, w) = (env(&got.mid), env(&want.mid));
            let corr = |k: usize| {
                let (x, y) = (&g[..], &w[k..k + g.len()]);
                let (mx, my) = (x.iter().sum::<f32>() / x.len() as f32, y.iter().sum::<f32>() / y.len() as f32);
                let (mut n, mut dx, mut dy) = (0.0f32, 0.0f32, 0.0f32);
                for (a, b) in x.iter().zip(y) {
                    n += (a - mx) * (b - my);
                    dx += (a - mx) * (a - mx);
                    dy += (b - my) * (b - my);
                }
                n / (dx * dy).sqrt().max(1e-9)
            };
            let (k, peak) = (0..=w.len() - g.len()).map(|k| (k, corr(k))).max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
            let lag = k as f64 * 40.0 / f64::from(RATE);
            let err = lag - 3.0;
            worst = worst.max(err.abs());
            println!("window {a}: lag {lag:.3} (error {err:+.3}) corr {peak:.3}");
            if std::env::var("TURKOSTREAM_ORIGIN_KEEP").is_err() {
                let _ = std::fs::remove_dir_all(&pd);
            }
        }
        if std::env::var("TURKOSTREAM_ORIGIN_KEEP").is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(worst < 0.05, "buffer window off by {worst:.3} s");
    }

    #[test]
    fn probe_error_detail_classifies_http_and_timeout_failures() {
        assert_eq!(probe_error_detail("[https @ 0x1] HTTP error 403 Forbidden"), "erişim reddedildi (403)");
        assert_eq!(probe_error_detail("Server returned 401 Unauthorized"), "yetkisiz erişim (401)");
        assert_eq!(probe_error_detail("HTTP error 404 Not Found"), "kaynak bulunamadı (404)");
        assert_eq!(probe_error_detail("Connection timed out"), "bağlantı zaman aşımı");
        assert_eq!(probe_error_detail("Invalid data found when processing input"), "kaynak açılamadı");
    }

    #[test]
    fn near_miss_skips_cache_once_per_key() {
        let r = Reads::default();
        let k1: Key = (1, Some(0), 10_000, 10_000);
        let k2: Key = (1, Some(0), 20_000, 10_000);
        assert!(!r.take_near_miss(&k1));
        r.mark_near_miss(k1);
        assert!(!r.take_near_miss(&k2));
        assert!(r.take_near_miss(&k1));
        assert!(!r.take_near_miss(&k1));
    }

    fn sine(freq_hz: f32, secs: f32) -> Vec<f32> {
        let n = (secs * RATE as f32) as usize;
        (0..n).map(|i| (std::f32::consts::TAU * freq_hz * i as f32 / RATE as f32).sin() * 0.5).collect()
    }

    #[test]
    fn speech_band_share_separates_speech_from_bass_high_and_silence() {
        let speech = sine(1000.0, 1.0);
        let bass = sine(100.0, 1.0);
        let high = sine(3750.0, 1.0);
        let silence = vec![0.0f32; RATE as usize];
        assert!(speech_band_share(&speech) > 0.9 && has_speech_band_energy(&speech));
        assert!(speech_band_share(&bass) < 0.05 && !has_speech_band_energy(&bass));
        assert!(speech_band_share(&high) < 0.05 && !has_speech_band_energy(&high));
        assert_eq!(speech_band_share(&silence), 0.0);
        assert!(!has_speech_band_energy(&silence));
    }

    #[test]
    fn classify_window_rejects_low_bitrate_and_music_only_for_same_audio() {
        let anchor = Anchor { source: 300.0, target: 301.0 };
        let speech = sine(1000.0, 1.0);
        let bass_music = sine(100.0, 1.0);
        // Low-bitrate case: side peak 0.31 / mid 0.25 (mid >= 0.8 * peak, but < SAME_AUDIO_FLOOR 0.55).
        let low_br = classify_window(Mode::Side, anchor, Hit { lag: 1.0, peak: 0.31, margin: 0.12 }, 1.0, 0.25, &speech);
        assert!(matches!(low_br, Window::Matched { peak, mid, .. } if (peak - 0.31).abs() < 1e-6 && (mid - 0.25).abs() < 1e-6));
        // Single Side music-only window (no speech-band energy), even with strong mid >= 0.55.
        let music_only = classify_window(Mode::Side, anchor, Hit { lag: 1.0, peak: 0.80, margin: 0.30 }, 1.0, 0.72, &bass_music);
        assert!(matches!(music_only, Window::Matched { .. }), "music without speech band must not be SameAudio");
        // True SameAudio: Mode::Side, mid >= 0.8 * peak, mid >= 0.55, speech-band energy present.
        let same = classify_window(Mode::Side, anchor, Hit { lag: 1.0, peak: 0.80, margin: 0.30 }, 1.0, 0.72, &speech);
        assert_eq!(same, Window::SameAudio { anchor });
        // Mode::Mid never produces SameAudio.
        let mid_mode = classify_window(Mode::Mid, anchor, Hit { lag: 1.0, peak: 0.80, margin: 0.30 }, 1.0, 0.80, &speech);
        assert!(matches!(mid_mode, Window::Matched { .. }));
    }

    #[test]
    fn far_same_audio_ignores_near_windows() {
        let a = |t: f64| Anchor { source: t, target: t + 1.0 };
        let same_w = |t: f64| (t, Window::SameAudio { anchor: a(t) });
        let diff_w = |t: f64| (t, Window::Matched { anchor: a(t), peak: 0.6, margin: 0.2, rate: 1.0, mid: 0.1 });
        let mk = |windows: Vec<(f64, Window)>, near: Vec<f64>| Analysis {
            mode: Mode::Side,
            windows,
            plan: super::super::Plan::Insufficient,
            read_cand: 0.0,
            read_main: 0.0,
            elapsed: Duration::ZERO,
            near,
        };
        // Two near-only SameAudio windows: same_audio() is true, far_same_audio() is false.
        let near_only = mk(vec![same_w(100.0), same_w(110.0)], vec![100.0, 110.0]);
        assert!(near_only.same_audio());
        assert!(!near_only.far_same_audio());
        // One near + one far SameAudio: only 1 far -> false.
        let one_far = mk(vec![same_w(100.0), same_w(900.0)], vec![100.0]);
        assert!(one_far.same_audio());
        assert!(!one_far.far_same_audio());
        // Two far SameAudio + one near Matched: far Matched == 0 -> true.
        let two_far = mk(vec![diff_w(100.0), same_w(900.0), same_w(1500.0)], vec![100.0]);
        assert!(two_far.far_same_audio());
        // Two far SameAudio + one far Matched -> false.
        let far_contradicted = mk(vec![same_w(900.0), same_w(1500.0), diff_w(2000.0)], vec![100.0]);
        assert!(!far_contradicted.far_same_audio());
        // Empty near: equals same_audio().
        let no_near = mk(vec![same_w(900.0), same_w(1500.0)], vec![]);
        assert_eq!(no_near.far_same_audio(), no_near.same_audio());
        assert!(no_near.far_same_audio());
    }

    #[test]
    fn ambiguous_and_clear_differs_count_only_in_side_mode() {
        let a = |t: f64| Anchor { source: t, target: t + 1.0 };
        let windows = vec![
            (300.0, Window::Matched { anchor: a(300.0), peak: 0.31, margin: 0.1, rate: 1.0, mid: 0.25 }), // ambiguous (0.25 >= 0.8*0.31)
            (900.0, Window::Matched { anchor: a(900.0), peak: 0.60, margin: 0.2, rate: 1.0, mid: 0.20 }), // clear differs
            (1500.0, Window::Matched { anchor: a(1500.0), peak: 0.70, margin: 0.2, rate: 1.0, mid: 0.30 }), // clear differs
        ];
        let side = Analysis {
            mode: Mode::Side,
            windows: windows.clone(),
            plan: super::super::Plan::Insufficient,
            read_cand: 0.0,
            read_main: 0.0,
            elapsed: Duration::ZERO,
            near: vec![],
        };
        assert_eq!(side.ambiguous(), 1);
        assert_eq!(side.clear_differs(), 2);
        let mid = Analysis { mode: Mode::Mid, ..side };
        assert_eq!(mid.ambiguous(), 0);
        assert_eq!(mid.clear_differs(), 0);
    }
}
