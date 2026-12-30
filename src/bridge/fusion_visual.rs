//! Live Visual Sync (Operation 05): the mpv side of `fusion::visual`.
//!
//! - Live: the playing video's frames are fingerprinted (16×16 gray) in mpv's
//!   own chain, placed first (`vf pre`; Motion appends). A d3d11 surface is
//!   downloaded in the decoder's own format (nv12/p010, never a forced nv12)
//!   and uploaded again right after, so Motion and the VO get what they got.
//!   `vf-metadata` is read on a UI timer; frames are kept by their real PTS.
//! - Reference: the candidate's frames over a bounded range from a windowless
//!   libmpv (the thumbnailer's), `print=yes` lines from its log.
//! - Nothing exists while Fusion is not analysing a candidate with video: no
//!   filter, no timer, no worker. Only Fusion's own labels are ever removed.

use std::cell::RefCell;
use std::ffi::CStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::mpv::player::MpvPlayer;
use crate::mpv::types::{MpvEventEndFile, MpvEventLogMessage, MPV_END_FILE_REASON_ERROR, MPV_EVENT_END_FILE, MPV_EVENT_LOG_MESSAGE, MPV_EVENT_SHUTDOWN};
use crate::services::fusion::visual::{self, Capture};
use crate::services::fusion::HttpCtx;
use crate::state::MpvState;

const DOWN: &str = "@ksfpd";
const FP: &str = "@ksfp";
const UP: &str = "@ksfpup";
/// `clear-on-query=no`: a string read must not empty the ring (10 frames).
const FILTER: &str = "fingerprint=type=gray-hex-16x16:clear-on-query=no";
/// Why a capture ended on a seek (`Shared::ended`).
pub(crate) const SEEK_END: &str = "atlama";
/// A step this far from the last captured frame is a seek, not playback.
const JUMP_BACK: f64 = 1.0;
const JUMP_AHEAD: f64 = 3.0;

/// What the live capture shares with the matcher.
#[derive(Default)]
pub(crate) struct Shared {
    pub cap: Mutex<Capture>,
    /// Why the capture stopped (seek, new file, cancel…); `None` while it runs.
    pub ended: Mutex<Option<String>>,
    /// Playback position when the chain went in.
    pub p0: f64,
    /// The main player's scaler settings: the reference's downscale must be the live one's.
    pub scalers: Vec<(&'static str, String)>,
    pub polls: std::sync::atomic::AtomicU64,
    /// Frames playback itself brought (past the last one seen): the matcher's
    /// stall clock. The capture's size is not one, as a prefill already holds
    /// the PTS playback then passes through (1.2).
    pub live_frames: std::sync::atomic::AtomicU64,
    /// A main-source prefill was started for this capture (once per capture).
    pub prefill: std::sync::atomic::AtomicBool,
    pub extended: std::sync::atomic::AtomicBool,
    /// A candidate's match stayed open over a full first window: more of the
    /// main's pictures would decide it.
    pub undecided: std::sync::atomic::AtomicBool,
    /// One bounded, independently decoded window per uninterrupted capture.
    pub still_window: tokio::sync::OnceCell<Option<Vec<visual::Frame>>>,
    /// The playing video's own window inside the film (start, frames): read
    /// once per capture, shared by the candidates; a failure is not kept.
    pub interior_main: tokio::sync::OnceCell<(f64, Vec<visual::Frame>)>,
    pub interior_ahead: std::sync::atomic::AtomicBool,
}

impl Shared {
    pub(crate) fn ended(&self) -> Option<String> {
        self.ended.lock().ok().and_then(|e| e.clone())
    }

    pub(crate) fn frames_since(&self, min_pts: f64) -> Vec<visual::Frame> {
        self.cap.lock().map(|c| c.frames_since(min_pts)).unwrap_or_default()
    }
}

struct Live {
    gen: u64,
    mpv: Arc<MpvState>,
    labels: &'static [&'static str],
    shared: Arc<Shared>,
    last: f64,
    _timer: slint::Timer,
    _task: crate::mpv::motion_trace::Task,
}

thread_local! {
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

/// Only profile 5 (IPTPQc2) has no usable base picture. The profile comes from
/// the container's DV configuration record (`track-list/N/dolby-vision-profile`,
/// present in the bundled libmpv 0.42 for MKV/MP4/TS). Without a record (raw
/// HEVC, some HLS), mpv still maps an RPU stream to the `dolbyvision` matrix for
/// every single-layer profile; then the signalled range decides: profile 5 is
/// coded full range, the HDR10 base layer of 7/8 limited range. An unknown range
/// stays blocked.
pub(crate) fn dv_blocked(profile: Option<&str>, colormatrix: &str, colorlevels: &str) -> bool {
    match profile.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => p == "5" || p.starts_with("5."),
        None => colormatrix == "dolbyvision" && colorlevels != "limited",
    }
}

/// The DV facts of the decoded picture: decoder params first (`video-params`
/// is after the filter chain, which Motion/Fusion themselves change).
pub(crate) struct DvInfo {
    pub profile: Option<String>,
    pub colormatrix: String,
    pub colorlevels: String,
}

impl DvInfo {
    pub(crate) fn read(m: &MpvPlayer) -> Self {
        let p = |k: &str| {
            m.get_property_string(&format!("video-dec-params/{k}")).ok().filter(|v| !v.is_empty())
                .or_else(|| m.get_property_string(&format!("video-params/{k}")).ok())
                .unwrap_or_default()
        };
        Self {
            profile: m.get_property_string("current-tracks/video/dolby-vision-profile").ok().filter(|v| !v.trim().is_empty()),
            colormatrix: p("colormatrix"),
            colorlevels: p("colorlevels"),
        }
    }

    pub(crate) fn blocked(&self) -> bool {
        dv_blocked(self.profile.as_deref(), &self.colormatrix, &self.colorlevels)
    }
}

#[cfg(test)]
mod dv_tests {
    use super::dv_blocked;

    #[test]
    fn dolby_vision_profile_5_blocked_7_8_allowed() {
        for p in ["7", "8", "8.1", "8.4"] {
            assert!(!dv_blocked(Some(p), "dolbyvision", "full"), "{p}");
            assert!(!dv_blocked(Some(p), "dolbyvision", ""), "{p}");
        }
        assert!(dv_blocked(Some("5"), "bt.2020-ncl", "limited"));
        assert!(dv_blocked(Some(" 5 "), "dolbyvision", "limited"));
        assert!(!dv_blocked(None, "bt.709", "full"));
        assert!(!dv_blocked(None, "bt.2020-ncl", "limited"));
    }

    #[test]
    fn dolby_vision_without_profile_uses_signalled_range() {
        // P5 (IPTPQc2) is coded full range: no base picture.
        assert!(dv_blocked(None, "dolbyvision", "full"));
        // UHD Blu-ray P7 MEL / P8.1 without a config record: HDR10 base, limited.
        assert!(!dv_blocked(None, "dolbyvision", "limited"));
        // Unknown range stays on the safe side.
        assert!(dv_blocked(None, "dolbyvision", ""));
        assert!(dv_blocked(Some(""), "dolbyvision", "auto"));
    }
}

/// The labelled chain for what the decoder delivers, or why there is none.
pub(super) fn chain(m: &MpvPlayer) -> Result<(String, &'static [&'static str]), String> {
    let s = |k: &str| m.get_property_string(k).unwrap_or_default();
    // Profile 5 (IPTPQc2) is reshaped after the chain: its raw planes are not the picture.
    // Profiles 7/8 carry an HDR10-compatible base layer: the usual chain applies.
    let dv = DvInfo::read(m);
    if dv.blocked() {
        tracing::info!(profile = ?dv.profile, matrix = %dv.colormatrix, levels = %dv.colorlevels, "fusion: visual blocked (Dolby Vision profile 5)");
        return Err("Dolby Vision Profile 5: görüntü eşleştirme yapılmaz".into());
    }
    let (hw, fmt) = (s("hwdec-current"), s("video-params/hw-pixelformat"));
    match hw.as_str() {
        // Frames in memory already: only the fingerprint.
        "" | "no" => Ok((format!("{FP}:{FILTER}"), &[FP])),
        h if h.ends_with("-copy") => Ok((format!("{FP}:{FILTER}"), &[FP])),
        "d3d11va" if matches!(fmt.as_str(), "nv12" | "p010") => Ok((format!("{DOWN}:format={fmt},{FP}:{FILTER},{UP}:format=d3d11"), &[DOWN, FP, UP])),
        _ => Err(format!("çözücü {hw} / {fmt}: görüntü eşleştirme desteklenmiyor")),
    }
}

/// UI thread: put the chain in (or join the one this session already has).
pub(crate) fn start(mpv_state: &Arc<MpvState>, gen: u64) -> Result<Arc<Shared>, String> {
    if let Some(s) = LIVE.with_borrow(|l| l.as_ref().filter(|l| l.gen == gen && l.shared.ended().is_none()).map(|l| l.shared.clone())) {
        return Ok(s);
    }
    stop("yeni oturum");
    let m = mpv_state.get().map_err(|e| e.to_string())?;
    let (vf, labels) = chain(m)?;
    if m.get_property_string("vf").is_ok_and(|vf| vf.contains("@ksfp")) && !cleanup(m, &[DOWN, FP, UP]) {
        return Err("önceki görüntü filtresi kaldı".into());
    }
    let task = crate::mpv::motion_trace::task("fusion capture");
    crate::mpv::motion_trace::event(if labels.len() == 1 { "vf pre fingerprint" }
        else if vf.contains("format=p010") { "vf pre p010/d3d11" } else { "vf pre nv12/d3d11" });
    if m.command(&["vf", "pre", &vf]).is_err() {
        cleanup(m, labels);
        return Err("filtre eklenemedi".into());
    }
    crate::bridge::motion::on_chain_changed();
    let fps = m.get_num::<f64>("container-fps", 0.0);
    // The ring holds 10 frames: read before 8 have passed.
    let every = if fps > 1.0 { (8000.0 / fps).min(150.0) } else { 130.0 };
    let shared = Arc::new(Shared { p0: m.get::<f64>("time-pos").unwrap_or(0.0), scalers: scalers(m), ..Shared::default() });
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(every as u64), poll);
    tracing::info!(chain = %vf, poll_ms = every as u64, "fusion: visual capture on");
    LIVE.with_borrow_mut(|l| *l = Some(Live { _task: task, gen, mpv: mpv_state.clone(), labels, shared: shared.clone(), last: f64::NAN, _timer: timer }));
    Ok(shared)
}

fn poll() {
    let jump = LIVE.with_borrow_mut(|l| {
        let l = l.as_mut()?;
        let m = l.mpv.get().ok()?;
        l.shared.polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let fr = visual::parse_metadata(&m.get_property_string(&format!("vf-metadata/{}", &FP[1..])).ok()?);
        if fr.is_empty() {
            return None;
        }
        if l.last.is_finite() && fr.iter().any(|f| f.pts < l.last - JUMP_BACK || f.pts > l.last + JUMP_AHEAD) {
            tracing::info!(last = l.last, first = fr.first().map(|f| f.pts), end = fr.last().map(|f| f.pts), frames = fr.len(),
                pos = m.get::<f64>("time-pos").ok(), "fusion: captured pictures jumped");
            return Some(l.shared.clone());
        }
        let fresh = fr.iter().filter(|f| !l.last.is_finite() || f.pts > l.last).count() as u64;
        l.shared.live_frames.fetch_add(fresh, std::sync::atomic::Ordering::Relaxed);
        l.last = fr.iter().map(|f| f.pts).fold(l.last, f64::max);
        if let Ok(mut c) = l.shared.cap.lock() {
            c.add(fr);
            c.prune_older_than(90.0);
        }
        None
    });
    // Not from inside the timer's own callback.
    if let Some(shared) = jump {
        slint::Timer::single_shot(Duration::ZERO, move || {
            if LIVE.with_borrow(|l| l.as_ref().is_some_and(|l| Arc::ptr_eq(&l.shared, &shared))) { stop(SEEK_END); }
        });
    }
}

/// Remove only Fusion labels, even if a list command partially succeeded.
fn cleanup(m: &MpvPlayer, labels: &[&str]) -> bool {
    let removed = remove_owned(labels, |label| m.command(&["vf", "remove", label]).is_ok(),
        || m.get_property_string("vf").ok());
    crate::mpv::motion_trace::event(if removed { "fusion vf removed" } else { "fusion vf removal unconfirmed" });
    removed
}

fn remove_owned(labels: &[&str], mut remove: impl FnMut(&str) -> bool, read: impl Fn() -> Option<String>) -> bool {
    let ok = remove(&labels.join(","));
    let left = read();
    if left.as_ref().is_some_and(|vf| !vf.contains("@ksfp")) { return true; }
    for label in labels {
        if left.as_ref().map_or(!ok, |vf| vf.contains(&format!("{label}:"))) { remove(label); }
    }
    read().is_some_and(|vf| !vf.contains("@ksfp"))
}

#[test]
fn motion_fusion_cleanup_retries_only_remaining_labels() {
    let mut calls = vec![];
    let reads = std::cell::Cell::new(0);
    assert!(remove_owned(&[DOWN, FP, UP], |l| { calls.push(l.to_owned()); true }, || {
        Some(if reads.replace(1) == 0 { "@ksfpup:format=d3d11,@kmotion:frc" } else { "@kmotion:frc" }.into())
    }));
    assert_eq!(calls, ["@ksfpd,@ksfp,@ksfpup", "@ksfpup"]);
}

pub(crate) fn stop(reason: &str) {
    let Some(l) = LIVE.take() else { return };
    let mut labels_left = false;
    if let Ok(m) = l.mpv.get() {
        labels_left = !cleanup(m, l.labels);
        crate::bridge::motion::on_chain_changed();
    }
    if let Ok(mut e) = l.shared.ended.lock() {
        e.get_or_insert_with(|| reason.to_owned());
    }
    let (n, polls) = (l.shared.cap.lock().map_or(0, |c| c.len()), l.shared.polls.load(std::sync::atomic::Ordering::Relaxed));
    tracing::info!(reason, frames = n, polls, labels_left, "fusion: visual capture off");
}

// ───────────────────────────── Reference ─────────────────────────────

/// One reference read.
#[derive(Default, Clone, Debug)]
pub(crate) struct RefStats {
    pub duration: Option<f64>,
    pub video: Option<u32>,
    pub frames: usize,
    /// Candidate seconds asked for.
    pub secs: f64,
    pub ms: u64,
    /// mpv dropped log lines: frames may be missing for that reason.
    pub overflow: bool,
    /// A local film-rate mismatch needs an independent, distant offset.
    pub verify_rate: bool,
    pub second_live: bool,
    /// The lock came from an interior scene after a weak opening.
    pub interior_lock: bool,
    pub tempo: Option<f64>,
    pub original_clock: Option<visual::Outcome>,
    /// The candidate's average rate (bits/s): size over duration, or the HLS
    /// variant's; for the network estimate (mpv counts no bytes).
    pub avg_bps: Option<f64>,
}

/// Whole-file average (`file-size` over `duration`), else the stream's own
/// declared rate (HLS variant, container).
fn avg_bps(m: &MpvPlayer) -> Option<f64> {
    let num = |k: &str| m.get_property_string(k).ok().and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0);
    if let (Some(size), Some(d)) = (num("file-size"), num("duration")) {
        return Some(size * 8.0 / d);
    }
    let n = num("track-list/count").unwrap_or(0.0) as usize;
    (0..n)
        .filter(|i| m.get_property_string(&format!("track-list/{i}/type")).is_ok_and(|t| t == "video"))
        .find_map(|i| num(&format!("track-list/{i}/hls-bitrate")).or_else(|| num(&format!("track-list/{i}/demux-bitrate"))))
}

fn scalers(m: &MpvPlayer) -> Vec<(&'static str, String)> {
    ["sws-scaler", "sws-allow-zimg", "zimg-scaler", "zimg-dither"].into_iter().filter_map(|k| Some((k, m.get_property_string(k).ok()?))).collect()
}

/// mpv settings of a reference reader for `ctx`.
#[derive(Debug, PartialEq)]
pub(crate) struct ReaderSetup {
    /// mpv `user-agent`: the source's own, else the main player's default.
    pub ua: String,
    pub referrer: String,
    /// `http-header-fields` entries: never User-Agent or Referer (mpv sends
    /// those from their own options; a second copy would go out twice).
    pub headers: Vec<String>,
    /// `demuxer-lavf-o` for an HLS input whose segments ffmpeg refused by
    /// extension (same relaxation as the audio probe's `-extension_picky 0`).
    pub lavf_o: Option<&'static str>,
    /// `demuxer-lavf-format`: an opaque url (no `.m3u8`) that was checked to
    /// be a playlist; ffmpeg does not auto-detect it by content.
    pub lavf_format: Option<&'static str>,
}

/// `lax`: the audio probe already proved this source is HLS with masked
/// segment extensions (`sync::lax_hls`). Only that relaxation; local-file
/// rules (`allowed_extensions`) stay at ffmpeg's defaults.
pub(crate) fn reader_setup(ctx: &HttpCtx, lax: bool) -> ReaderSetup {
    let is = |k: &str, name: &str| k.eq_ignore_ascii_case(name);
    let ua = ctx.headers.iter().find(|(k, v)| is(k, "user-agent") && !v.trim().is_empty()).map(|(_, v)| v.trim().to_owned());
    let referrer = ctx.headers.iter().find(|(k, _)| is(k, "referer")).map(|(_, v)| v.clone()).unwrap_or_default();
    let headers = ctx.headers.iter()
        .filter(|(k, _)| !is(k, "user-agent") && !is(k, "referer"))
        .map(|(k, v)| format!("{}: {v}", crate::services::fusion::canonical(k)))
        .collect();
    let lax = lax && ctx.is_http();
    ReaderSetup {
        ua: ua.unwrap_or_else(|| crate::mpv::player::DEFAULT_USER_AGENT.to_owned()),
        referrer,
        headers,
        lavf_o: lax.then_some("extension_picky=0"),
        lavf_format: (lax && !crate::services::fusion::sync::hls_master_candidate(ctx)).then_some("hls"),
    }
}

/// One headless fingerprint player kept open across reads: the dump pieces
/// of a prefix read reuse it instead of creating a libmpv per piece.
pub(crate) struct RefReader {
    m: MpvPlayer,
    pub open_ms: u64,
}

impl RefReader {
    /// A reader with `ctx`'s headers (its own only; TLS verified).
    pub(crate) fn open(ctx: &HttpCtx, scalers: &[(&str, String)]) -> Result<Self, String> {
        let t0 = Instant::now();
        let m = MpvPlayer::new_fingerprint_reader().map_err(|e| e.to_string())?;
        // A software decoder, standard-conformant (not the thumbnailer's
        // `vd-lavc-fast`/`skiploopfilter`: those change the pixels the live
        // d3d11va decode shows), not d3d11va-copy: a copy-back decode at full
        // speed takes the GPU video engine from the playing 4K stream (its
        // engine share 32 → 8 %, play rate 0.978; software: engine untouched,
        // play rate 0.99, 396 fps on a 1080p H.264 candidate). Same features
        // bit for bit (720/720 against the d3d11va-copy probe).
        for (k, v) in [("hr-seek", "yes"), ("untimed", "yes"), ("keep-open", "no"), ("pause", "no")] {
            m.set::<&str>(k, v).map_err(|e| format!("{k}: {e}"))?;
        }
        for (k, v) in scalers {
            let _ = m.set::<&str>(k, v);
        }
        m.set::<&str>("vf", &format!("{FP}:{FILTER}:print=yes")).map_err(|e| e.to_string())?;
        m.request_log_messages("info").map_err(|e| e.to_string())?;
        let s = reader_setup(ctx, crate::services::fusion::sync::lax_hls(ctx));
        m.set::<&str>("user-agent", &s.ua).map_err(|_| "referans istemcisi ayarlanamadı")?;
        m.command(&["change-list", "http-header-fields", "clr", ""]).map_err(|_| "referans başlıkları temizlenemedi")?;
        for h in &s.headers {
            m.command(&["change-list", "http-header-fields", "append", h]).map_err(|_| "referans başlığı ayarlanamadı")?;
        }
        m.set::<&str>("referrer", &s.referrer).map_err(|_| "referans bağlamı ayarlanamadı")?;
        if let Some(o) = s.lavf_o {
            m.set::<&str>("demuxer-lavf-o", o).map_err(|_| "referans HLS ayarı yapılamadı")?;
        }
        if let Some(f) = s.lavf_format {
            m.set::<&str>("demuxer-lavf-format", f).map_err(|_| "referans HLS ayarı yapılamadı")?;
        }
        Ok(Self { m, open_ms: t0.elapsed().as_millis() as u64 })
    }

    /// `url`'s frames over `ranges` into `cap` (see `read_reference`).
    pub(crate) fn read(&self, url: &str, ranges: &[(f64, f64)], cap: &Mutex<Capture>, alive: &dyn Fn() -> bool, deadline: Instant, progress: impl Fn(&RefStats)) -> Result<RefStats, String> {
        self.read_from(Instant::now(), url, ranges, cap, alive, deadline, progress)
    }
}

/// The candidate's frames over `ranges` (candidate seconds) into `cap`: one
/// headless player, each range opened with `start`/`end` (exact seek), decoded
/// as fast as it arrives. Its own headers only; TLS verified.
pub(crate) fn read_reference(ctx: &HttpCtx, ranges: &[(f64, f64)], scalers: &[(&str, String)], cap: &Mutex<Capture>, alive: &dyn Fn() -> bool, deadline: Instant, progress: impl Fn(&RefStats)) -> Result<RefStats, String> {
    let t0 = Instant::now();
    if !alive() || Instant::now() >= deadline { return Err("referans okuma durdu".into()); }
    RefReader::open(ctx, scalers)?.read_from(t0, &ctx.url, ranges, cap, alive, deadline, progress)
}

impl RefReader {
    #[allow(clippy::too_many_arguments)]
    fn read_from(&self, t0: Instant, url: &str, ranges: &[(f64, f64)], cap: &Mutex<Capture>, alive: &dyn Fn() -> bool, deadline: Instant, progress: impl Fn(&RefStats)) -> Result<RefStats, String> {
    let m = &self.m;
    let open_ms = self.open_ms;
    let mut st = RefStats::default();
    for &(a, b) in ranges {
        if b <= a {
            continue;
        }
        if !alive() || Instant::now() >= deadline { return Err("referans okuma durdu".into()); }
        st.secs += b - a;
        // A previous read's late events (its last log lines, idle) are not this range's.
        while m.wait_event(0.0).event_id != 0 {}
        m.command(&["loadfile", url, "replace", "0", &format!("start={a:.3},end={b:.3}")]).map_err(|_| "aday görüntüsü açılamadı".to_owned())?;
        let seek = Instant::now();
        let mut first = true;
        let mut batch = Vec::new();
        // mpv hands out queued events before queued log lines: END_FILE can
        // arrive while the last frames' `print` lines are still waiting
        // (libmpv, untimed + cache: 147 of 250 frames). After it, the queue is
        // drained without waiting until it is empty.
        let mut ended = false;
        // A cut download mpv's ffmpeg has not said it resumes.
        let mut cut = false;
        loop {
            if !alive() {
                return Err("iptal".into());
            }
            if Instant::now() >= deadline {
                return Err("referans okuma süresi doldu".into());
            }
            let ev = m.wait_event(if ended { 0.0 } else { 0.25 });
            match ev.event_id {
                0 if ended => break, // MPV_EVENT_NONE: queue empty
                MPV_EVENT_LOG_MESSAGE if !ev.data.is_null() => {
                    let lm = unsafe { &*(ev.data as *const MpvEventLogMessage) };
                    if lm.prefix.is_null() || lm.text.is_null() {
                        continue;
                    }
                    let prefix = unsafe { CStr::from_ptr(lm.prefix) }.to_string_lossy();
                    let text = unsafe { CStr::from_ptr(lm.text) }.to_string_lossy();
                    if prefix == "overflow" {
                        st.overflow = true;
                        progress(&st);
                    } else if text.contains("Will reconnect at") {
                        cut = false;
                    } else if text.contains("Stream ends prematurely") {
                        cut = true;
                    } else if let Some(why) = (prefix != "vf" && prefix != "cplayer").then(|| crate::services::fusion::sync::damaged_read(&text)).flatten() {
                        // A skipped HLS segment or a cut read: the frames
                        // around the hole are no evidence (same rule as the
                        // audio reads).
                        tracing::info!(prefix = %prefix, why, "fusion: visual reference read damaged");
                        return Err(format!("referans okuması bozuk: {why}"));
                    } else if let Some(f) = visual::parse_print(&text).filter(|f| f.pts >= a - 0.001 && f.pts <= b + 0.05) {
                        // Pre-roll before `start` (hr-seek passes some of it on): not the range.
                        if first {
                            first = false;
                            tracing::info!(from = a, first_pts = f.pts, open_seek_ms = seek.elapsed().as_millis() as u64,
                                "fusion: reference first decoded frame");
                        }
                        batch.push(f);
                        if batch.len() >= 48 {
                            st.frames += cap.lock().map_or(0, |mut c| c.add(std::mem::take(&mut batch)));
                            if st.frames <= 48 {
                                st.video = m.get_property_string("current-tracks/video/ff-index").ok().and_then(|v| v.parse().ok());
                                st.duration = m.get::<f64>("duration").ok();
                                st.avg_bps = avg_bps(&m);
                            }
                            let mut partial = st.clone();
                            partial.secs -= (b - f.pts).max(0.0);
                            partial.ms = t0.elapsed().as_millis() as u64;
                            progress(&partial);
                        }
                    }
                }
                MPV_EVENT_END_FILE => {
                    let ef = (!ev.data.is_null()).then(|| unsafe { &*(ev.data as *const MpvEventEndFile) });
                    if ef.is_some_and(|e| e.reason == MPV_END_FILE_REASON_ERROR) {
                        return Err(format!("aday görüntüsü okunamadı ({})", ef.map_or(0, |e| e.error)));
                    }
                    ended = true;
                }
                MPV_EVENT_SHUTDOWN => return Err("mpv kapandı".into()),
                _ => {}
            }
        }
        if cut {
            tracing::info!("fusion: visual reference read cut short");
            return Err("referans okuması bozuk: akış erken bitti".into());
        }
        st.frames += cap.lock().map_or(0, |mut c| c.add(batch));
    }
    st.ms = t0.elapsed().as_millis() as u64;
    tracing::info!(open_ms, ms = st.ms, frames = st.frames, secs = st.secs, "fusion: reference read done");
    Ok(st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpv::types::{MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_FILE_LOADED};
    use crate::services::fusion::visual::{fixture, Frame};
    use std::path::PathBuf;

    /// The feasibility probe's media (`fx/`): `TURKOSTREAM_VS_FX`.
    fn fx() -> PathBuf {
        let p = PathBuf::from(std::env::var_os("TURKOSTREAM_VS_FX").expect("TURKOSTREAM_VS_FX"));
        assert!(p.is_dir());
        p
    }

    fn labels(m: &MpvPlayer) -> String {
        m.get_property_string("vf").unwrap_or_default()
    }

    /// The fingerprint reader asks for the lowest HLS variant and keeps the
    /// standard decode; the thumbnailer is not changed by it.
    #[test]
    fn fingerprint_reader_picks_lowest_hls_variant() {
        let o = MpvPlayer::FINGERPRINT_OPTS;
        assert!(o.contains(&("hls-bitrate", "min")));
        assert!(o.contains(&("vd-lavc-fast", "no")) && o.contains(&("vd-lavc-skiploopfilter", "default")));
    }

    /// The reference reader reads ahead (HLS segments in flight) with the
    /// browser UA; it overrides the headless base (chained after it).
    #[test]
    fn fingerprint_reader_reads_ahead_with_browser_ua() {
        let o = MpvPlayer::FINGERPRINT_OPTS;
        for kv in [("cache", "yes"), ("demuxer-max-bytes", "16MiB"), ("demuxer-readahead-secs", "20"), ("vd-lavc-threads", "4")] {
            assert!(o.contains(&kv), "{kv:?}");
        }
        assert!(o.contains(&("user-agent", crate::mpv::player::DEFAULT_USER_AGENT)));
        assert_eq!(o.iter().filter(|(k, _)| *k == "user-agent").count(), 1);
    }

    /// A source's own UA goes to mpv's `user-agent`, never also as a header
    /// line; without one the default is used. Referer the same.
    #[test]
    fn reader_setup_sends_one_user_agent() {
        let ctx = HttpCtx::from_pairs("https://cdn.example/v.m3u8", [("User-Agent".into(), "Plugin/1".into()), ("Origin".into(), "https://site".into())], Some("https://site/"));
        let s = reader_setup(&ctx, false);
        assert_eq!(s.ua, "Plugin/1");
        assert_eq!(s.referrer, "https://site/");
        assert_eq!(s.headers, ["Origin: https://site"]);
        assert!(s.lavf_o.is_none() && s.lavf_format.is_none());
        let bare = reader_setup(&HttpCtx::from_pairs("https://cdn.example/v.m3u8", std::iter::empty(), None), false);
        assert_eq!(bare.ua, crate::mpv::player::DEFAULT_USER_AGENT);
        assert!(bare.headers.is_empty() && bare.referrer.is_empty());
    }

    /// A source the audio probe found to be HLS with masked segments is read
    /// the same way here: segment extensions relaxed, the format forced only
    /// for an opaque url; never for a local file.
    #[test]
    fn reader_setup_passes_lax_hls() {
        let opaque = HttpCtx::from_pairs("https://cdn.example/play/abc?t=1", std::iter::empty(), None);
        let s = reader_setup(&opaque, true);
        assert_eq!((s.lavf_o, s.lavf_format), (Some("extension_picky=0"), Some("hls")));
        let m3u8 = HttpCtx::from_pairs("https://cdn.example/master.m3u8", std::iter::empty(), None);
        assert_eq!(reader_setup(&m3u8, true).lavf_format, None);
        assert_eq!(reader_setup(&m3u8, true).lavf_o, Some("extension_picky=0"));
        let local = HttpCtx { url: r"C:\tmp\piece.mkv".into(), headers: Default::default() };
        let l = reader_setup(&local, true);
        assert!(l.lavf_o.is_none() && l.lavf_format.is_none());
    }

    /// The same, read back from a live libmpv instance.
    #[test]
    #[ignore = "needs libmpv-2.dll"]
    fn fingerprint_reader_hls_bitrate_is_min_in_mpv() {
        let m = MpvPlayer::new_fingerprint_reader().unwrap();
        assert_eq!(m.get_property_string("hls-bitrate").unwrap(), "min");
        assert_eq!(m.get_property_string("video-sync").unwrap(), "audio");
        assert_eq!(m.get_property_string("framedrop").unwrap(), "no");
        let t = MpvPlayer::new_thumbnailer().unwrap();
        assert_ne!(t.get_property_string("hls-bitrate").unwrap(), "min");
    }

    /// mpv's handling of the labelled chain: `vf pre` goes before Motion's,
    /// one list removes exactly Fusion's labels.
    #[test]
    #[ignore = "needs libmpv-2.dll"]
    fn chain_goes_first_and_leaves_alone() {
        let m = MpvPlayer::new_thumbnailer().unwrap();
        m.command(&["vf", "add", "@kmotionup:format=d3d11"]).unwrap();
        m.command(&["vf", "add", "@kmotion:format=nv12"]).unwrap();
        m.command(&["vf", "pre", &format!("{DOWN}:format=p010,{FP}:{FILTER},{UP}:format=d3d11")]).unwrap();
        let vf = labels(&m);
        println!("with chain: {vf}");
        let at = |l: &str| vf.find(&format!("{l}:")).unwrap_or(usize::MAX);
        assert!(at(DOWN) < at(FP) && at(FP) < at(UP) && at(UP) < at("@kmotionup") && at("@kmotionup") < at("@kmotion:"), "{vf}");
        m.command(&["vf", "remove", &[DOWN, FP, UP].join(",")]).unwrap();
        let vf = labels(&m);
        println!("after remove: {vf}");
        assert!(!vf.contains("ksfp") && vf.contains("@kmotionup:") && vf.contains("@kmotion:"), "{vf}");
    }

    #[test]
    #[ignore = "needs D3D11/AMF, TURKOSTREAM_VS_FX and TURKOSTREAM_MOTION_AUDIO"]
    fn hdr_chain_keeps_motion_p010_and_smart_audio() {
        use crate::services::{motion, vision};
        let m = MpvPlayer::new(None).unwrap();
        for (k,v) in [("vo","gpu-next"), ("gpu-api","d3d11"), ("hwdec","d3d11va"), ("ao","null")] {
            m.set::<&str>(k,v).unwrap();
        }
        let pump = |secs| {
            let start = Instant::now();
            while start.elapsed().as_secs_f64() < secs { m.wait_event(0.02); }
        };
        m.command(&["loadfile",fx().join("v4k_hdr.mkv").to_str().unwrap()]).unwrap();
        pump(2.0);
        m.command(&["audio-add", &std::env::var("TURKOSTREAM_MOTION_AUDIO").unwrap(),"select"]).unwrap();
        let audio = vision::audio_plan(vision::AudioProfile::Night,&vision::AudioIn {channels:2,layout:"stereo",rate:48000}).unwrap().unwrap();
        m.command(&["af","add",&format!("@kvision:lavfi=[{}]",audio.graph)]).unwrap();
        m.command(&["vf","add",&format!("@kmotion:{}",motion::filter_string(motion::Quality::Quality))]).unwrap();
        pump(2.0);
        let get = |k: &str| m.get_property_string(k).unwrap_or_default();
        let baseline = (get("glsl-shaders"), get("af"), get("vf"));
        let dropped = m.get_num::<u64>("frame-drop-count",0);
        let (vf,labels) = chain(&m).unwrap();
        assert!(vf.contains("format=p010"));
        m.command(&["vf","pre",&vf]).unwrap();
        pump(3.0);
        assert!(get("vf-metadata/ksfp").contains(".pts"));
        assert_eq!(get("video-out-params/hw-pixelformat"),"p010");
        assert_eq!(get("video-out-params/gamma"),"pq");
        m.command(&["vf","remove",&labels.join(",")]).unwrap();
        pump(1.0);
        println!("P010/PQ · hwdec {} · out {:.3} fps · additional dropped {}",get("hwdec-current"),m.get_num::<f64>("estimated-vf-fps",0.0),m.get_num::<u64>("frame-drop-count",0).saturating_sub(dropped));
        assert_eq!(baseline, (get("glsl-shaders"),get("af"),get("vf")));
        assert!(baseline.1.contains("@kvision") && baseline.2.contains("@kmotion"));
    }

    /// Playing (software frames: the fingerprint alone): the ring read every
    /// 150 ms gives every frame once, by PTS; what a vf change does to events.
    #[test]
    #[ignore = "needs libmpv-2.dll and TURKOSTREAM_VS_FX"]
    fn live_ring_read_at_150_ms_keeps_every_frame() {
        let fx = fx();
        let m = MpvPlayer::new_thumbnailer().unwrap();
        for (k, v) in [("pause", "no"), ("keep-open", "yes"), ("hr-seek", "yes")] {
            m.set::<&str>(k, v).unwrap();
        }
        let file = fx.join("v1080.mkv").to_string_lossy().replace('\\', "/");
        m.command(&["loadfile", &file, "replace", "0", "start=10"]).unwrap();
        let wait = |want: i32, s: f64| {
            let end = Instant::now() + Duration::from_secs_f64(s);
            while Instant::now() < end {
                if m.wait_event(0.05).event_id == want {
                    return true;
                }
            }
            false
        };
        assert!(wait(MPV_EVENT_FILE_LOADED, 10.0) && wait(MPV_EVENT_PLAYBACK_RESTART, 10.0));
        let t0 = Instant::now();
        m.command(&["vf", "pre", &format!("{FP}:{FILTER}")]).unwrap();
        let cmd_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut cap = Capture::default();
        let (mut restarts, mut polls, mut last) = (0, 0, Instant::now());
        while t0.elapsed() < Duration::from_secs(6) {
            if m.wait_event(0.01).event_id == MPV_EVENT_PLAYBACK_RESTART {
                restarts += 1;
            }
            if last.elapsed() >= Duration::from_millis(150) {
                last = Instant::now();
                polls += 1;
                if let Ok(js) = m.get_property_string("vf-metadata/ksfp") {
                    cap.add(visual::parse_metadata(&js));
                }
            }
        }
        let fr = cap.frames();
        let t = visual::period(&fr.iter().map(|f| f.pts).collect::<Vec<_>>()).unwrap();
        let (a, b) = cap.span().unwrap();
        println!("vf pre {cmd_ms:.1} ms; restarts after add {restarts}; polls {polls}; frames {} over {a:.3}..{b:.3} s, period {t:.6}, lost {}", fr.len(), cap.lost(t));
        assert_eq!(cap.lost(t), 0, "a 150 ms read missed frames");
        assert!(fr.len() as f64 >= 5.0 / t, "{} frames", fr.len());
        m.command(&["vf", "remove", FP]).unwrap();
        let mut after = 0;
        let t1 = Instant::now();
        while t1.elapsed() < Duration::from_secs(1) {
            if m.wait_event(0.05).event_id == MPV_EVENT_PLAYBACK_RESTART {
                after += 1;
            }
        }
        println!("restarts after remove {after}; vf now '{}'", labels(&m));
        assert!(!labels(&m).contains("ksfp"));
    }

    /// The production reader (`FINGERPRINT_OPTS`: cache=yes, untimed, start/end)
    /// on a real libmpv over local HTTP: a progressive file, plain HLS, and
    /// HLS with `.jpg` segments behind an opaque url (`extension_picky=0` +
    /// `demuxer-lavf-format=hls`). Each range must stream its frames and end
    /// with END_FILE well before its deadline. Media made with ffmpeg.
    #[test]
    #[ignore = "needs libmpv-2.dll and ffmpeg on PATH"]
    fn reference_reader_real_libmpv_ends_cleanly() {
        use crate::services::fusion::live::Server;
        let dir = std::env::temp_dir().join(format!("ts_refreader_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hls")).unwrap();
        std::fs::create_dir_all(dir.join("lax")).unwrap();
        let ff = |a: &[&str]| {
            let st = std::process::Command::new("ffmpeg").args(["-hide_banner", "-loglevel", "error", "-y"]).args(a).status().expect("ffmpeg");
            assert!(st.success(), "{a:?}");
        };
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        ff(&["-f", "lavfi", "-i", "testsrc2=s=320x180:r=25", "-f", "lavfi", "-i", "sine=f=440:r=48000", "-t", "60",
            "-c:v", "libx264", "-preset", "ultrafast", "-g", "50", "-c:a", "aac", "-movflags", "+faststart", &p("v.mp4")]);
        ff(&["-i", &p("v.mp4"), "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_playlist_type", "vod",
            "-hls_segment_filename", &p("hls/s%03d.ts"), &p("hls/v.m3u8")]);
        ff(&["-i", &p("v.mp4"), "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_playlist_type", "vod",
            "-hls_segment_filename", &p("lax/s%03d.jpg"), &p("lax/v.m3u8")]);
        // An opaque url (no extension) serving the playlist.
        std::fs::copy(dir.join("lax/v.m3u8"), dir.join("lax/play")).unwrap();
        let srv = Server::start(dir.clone());
        let cases = [("mp4", srv.url("v.mp4"), false), ("hls", srv.url("hls/v.m3u8"), false), ("hls-jpg-opaque", srv.url("lax/play"), true)];
        for (name, url, lax) in cases {
            let ctx = HttpCtx::from_pairs(&url, std::iter::empty(), None);
            if lax {
                crate::services::fusion::sync::remember_hls_for_test(&ctx);
                let s = reader_setup(&ctx, true);
                assert_eq!((s.lavf_o, s.lavf_format), (Some("extension_picky=0"), Some("hls")));
            }
            let reader = RefReader::open(&ctx, &[]).unwrap();
            for (a, b) in [(20.0, 30.0), (40.0, 52.0)] {
                let cap = Mutex::new(Capture::default());
                let t = Instant::now();
                let st = reader.read(&url, &[(a, b)], &cap, &|| true, Instant::now() + Duration::from_secs(30), |_| {});
                let ms = t.elapsed().as_millis();
                let fr = cap.lock().unwrap().frames().len();
                println!("{name} {a}..{b}: {st:?} frames {fr} in {ms} ms (open {} ms)", reader.open_ms);
                let st = st.unwrap_or_else(|e| panic!("{name} {a}..{b}: {e}"));
                assert!(fr as f64 >= (b - a) * 25.0 * 0.95, "{name}: {fr} frames");
                assert!(ms < 10_000, "{name}: {ms} ms");
                assert!(!st.overflow);
            }
            srv.take();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The headless reader over a local HTTP server (bytes counted): the probe's
    /// features exactly, no lost frame, and the live fixture locks on its offset.
    #[test]
    #[ignore = "needs libmpv-2.dll and TURKOSTREAM_VS_FX"]
    fn reference_reader_matches_the_probe_and_locks() {
        use crate::services::fusion::live::Server;
        let srv = Server::start(fx());
        let ctx = HttpCtx::from_pairs(&srv.url("r720_hevc_q32_p72.mkv"), [("User-Agent".to_owned(), "t".to_owned())], Some("https://cand.example/"));
        let cap = Mutex::new(Capture::default());
        let st = read_reference(&ctx, &[(10.0, 55.0)], &[], &cap, &|| true, Instant::now() + Duration::from_secs(120), |_| {}).unwrap();
        let reqs = srv.take();
        let bytes: u64 = reqs.iter().map(|r| r.bytes).sum();
        let size = std::fs::metadata(fx().join("r720_hevc_q32_p72.mkv")).unwrap().len();
        // The estimate is the file's own average: 45 s of a 40 s file read up to its end.
        let avg = st.avg_bps.expect("average rate");
        assert!((avg - size as f64 * 8.0 / 40.0).abs() / avg < 0.02, "{avg}");
        let c = cap.lock().unwrap().clone();
        let fr = c.frames();
        let t = visual::period(&fr.iter().map(|f| f.pts).collect::<Vec<_>>()).unwrap();
        println!("{st:?}; {} frames {:?}, lost {}; {} requests, {bytes} of {size} bytes; referer {:?}", fr.len(), c.span(), c.lost(t), reqs.len(), reqs.first().and_then(|r| r.headers.get("referer")));
        let gaps: Vec<String> = fr.windows(2).filter(|w| w[1].pts - w[0].pts > 1.5 * t).map(|w| format!("{:.3}->{:.3}", w[0].pts, w[1].pts)).collect();
        println!("gaps: {gaps:?}");
        for r in &reqs {
            println!("  req {:?} -> {} bytes", r.headers.get("range"), r.bytes);
        }
        assert!(!st.overflow && c.lost(t) == 0);
        assert!(reqs.iter().all(|r| r.headers.get("referer").map(String::as_str) == Some("https://cand.example/") && r.headers.get("user-agent").map(String::as_str) == Some("t")));
        // The probe's own features for the same PTS (its d3d11va-copy log).
        let probe = fixture(include_bytes!("../services/fusion/fixtures/ref_r720_p72.bin"));
        let by: std::collections::HashMap<i64, [u64; 12]> = probe.iter().map(|f| ((f.pts * 1e3).round() as i64, f.f)).collect();
        let both: Vec<bool> = fr.iter().filter_map(|f| by.get(&((f.pts * 1e3).round() as i64)).map(|g| *g == f.f)).collect();
        let same = both.iter().filter(|x| **x).count();
        println!("same features as the probe: {same} / {} overlapping", both.len());
        assert!(both.len() > 600 && same * 100 >= both.len() * 99);
        let live: Vec<Frame> = fixture(include_bytes!("../services/fusion/fixtures/live_v1080.bin")).into_iter().filter(|f| (20.0..50.0).contains(&f.pts)).collect();
        let t0 = Instant::now();
        let (o, _) = visual::analyse(&live, &fr, &visual::Params::default());
        println!("{o:?} in {:?}", t0.elapsed());
        let truth = -72.0 * 1001.0 / 24000.0;
        assert!(matches!(o, visual::Outcome::Lock { offset, .. } if (offset - truth).abs() < 0.002), "{o:?}");
    }
}
