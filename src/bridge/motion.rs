//! Motion on the UI thread: turns `services::motion`'s plans into mpv state.
//!
//! RIFE's filter goes in and out as a labelled `vf` entry (`@kmotion`). GPU
//! Motion, which takes over where RIFE cannot run, is a handful of mpv
//! properties. Either way switching never reloads the file and no other filter
//! is touched. Frames keep their source timestamps, so audio, subtitles,
//! SmartSkip and the timeline see the film's own clock.
//!
//! With Motion off, playback starts no interpolation or governor. Opening the
//! Vision panel refreshes capabilities and status. While Motion runs, the
//! governor samples every 2 s and only while playing.
//!
//! All blocking libmpv property reads/writes and filter commands are dispatched
//! to `crate::mpv::io` (FIFO `mpv-io` worker) so the UI/render thread never
//! stalls on `vo_libmpv`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use slint::{ComponentHandle, Timer, TimerMode};

use crate::mpv::io;
use crate::mpv::player::MpvPlayer;
use crate::services::motion::{
    self as mo, Caps, Governor, Mode, MotionSettings, Plan, ProfileCache, Quality, Sample, Source, Verdict,
};
use crate::services::video::VideoService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, MotionState, PlayerState};

const LABEL: &str = "@kmotion";
/// GPU downscale to the screen's size in front of `LABEL`.
const SIZE_LABEL: &str = "@kmotionup";
/// Leaves Dolby Vision's base picture, in front of both.
const BASE_LABEL: &str = "@kmotiondv";
/// The report of the filter under `LABEL`.
const METADATA: &str = "vf-metadata/kmotion";
const TICK_EVERY: Duration = Duration::from_secs(2);
/// RIFE's first frames wait for the model and the driver: give it three
/// ticks before low-output readings count against it.
const WARMUP_TICKS: u32 = 3;
/// Ticks after which the frame path is logged a second time.
const SHARED_AGAIN: u32 = 4;

struct Ctx {
    ui: slint::Weak<MainWindow>,
    mpv: Arc<MpvState>,
    app: Arc<AppState>,
}

#[derive(Clone, PartialEq)]
struct Applied {
    filter: String,
    installed: Option<Installed>,
}

/// One RIFE filter in mpv's chain, told apart from the next file's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Installed(u64);

impl Applied {
    /// GPU Motion: mpv properties, nothing in the `vf` chain.
    fn is_gpu(&self) -> bool {
        self.filter.starts_with("gpu:")
    }

    /// Runs on `mpv-io`, after `set_active` has said what comes next.
    fn remove(self, m: &MpvPlayer) {
        if self.is_gpu() {
            gpu_motion_off(m);
        } else {
            remove_filters(m, self.installed, true);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Rife,
    Gpu,
}

impl Backend {
    fn of(plan: &Plan) -> Self {
        if plan.is_gpu() {
            Self::Gpu
        } else {
            Self::Rife
        }
    }
}

#[derive(Default)]
struct Rt {
    ctx: Option<Ctx>,
    caps: Option<Caps>,
    cache: Option<ProfileCache>,
    /// Filter currently set on mpv.
    applied: Option<Applied>,
    plan: Plan,
    src: Source,
    key: String,
    governor: Option<Governor>,
    /// FILE_LOADED seen for the current open. Before it, source props are partial
    /// and file-loaded would tear the filter chain (and hwdec) down again.
    file_loaded: bool,
    /// Why Motion was stopped for this file (None = running).
    stop: Option<mo::StopReason>,
    /// Why GPU Motion took over from RIFE for this file.
    spare: Option<&'static str>,
    copies: mo::CopyWatch,
    watch: mo::RifeWatch,
    /// `hw-shared` as last logged for the filter now in, and the ticks since.
    shared: Option<(bool, u32)>,
    /// Warmup and transient-state gate for governor samples.
    interval: crate::bridge::vision::Interval,
    gate: mo::TickGate,
    paused_for_cache: bool,
    playing: bool,
    timer: Option<Timer>,
    pending_off: Option<Timer>,
    /// Monotonic sequence for async `apply` requests; completions with an older
    /// seq are dropped.
    apply_seq: u64,
    apply_in_flight: bool,
    apply_dirty: bool,
    tick_in_flight: bool,
    /// Last `estimated-vf-fps` read on the `mpv-io` worker so `push_status`
    /// never blocks on libmpv.
    measured_fps: f64,
}

/// Published by the player worker after renderer selection.
static CAPS_PROBE: OnceLock<Caps> = OnceLock::new();

/// Mirror of `Rt::applied.is_some()` outside `RT`: atomic so both UI (`active`
/// inside `RT` borrows) and the `mpv-io` worker (`video::sync_interpolation`)
/// read it lock-free.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// RIFE's filter is in the chain. Follows what runs, including the per-file
/// fallback, not the saved engine.
static RIFE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// GPU Motion owns `video-sync` and `interpolation`.
static GPU_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Planned FRC output rate while a filter is in (0 otherwise: GPU Motion makes
/// its frames after the VO rendered the source's), stored as
/// `f64::to_bits` so `video::sync_interpolation` on `mpv-io` sees it before
/// `estimated-vf-fps` catches up (4.3).
static TARGET_FPS: AtomicU64 = AtomicU64::new(0);
/// Original `hwdec` value saved before switching to `auto-copy` for a RIFE that
/// cannot take the decoder's textures (`needs_memory`), accessed only on the FIFO `mpv-io` worker thread.
static SAVED_HWDEC: Mutex<Option<String>> = Mutex::new(None);
/// The current file has shown a frame. Changing `hwdec` before that restarts a
/// decoder that has no position to seek back to: it drops everything up to the
/// next keyframe, seconds of a 4K file at network speed.
static SHOWN: AtomicBool = AtomicBool::new(false);
/// The RIFE filter now in mpv's chain. A removal queued for the
/// previous file must not take out the filter prepared for the next one.
static INSTALLED: Mutex<Option<Installed>> = Mutex::new(None);
/// Filter `before_decoder` put in for the file being opened, until
/// `on_file_loaded` takes it over.
static PREPARED: Mutex<Option<Prepared>> = Mutex::new(None);
static FILTER_NO: AtomicU64 = AtomicU64::new(0);

struct Prepared {
    applied: Applied,
    target_fps: f64,
}
/// Files in a row on which RIFE could not start. From the second on GPU Motion
/// is the engine until the user switches Motion again: without Vulkan every
/// open would fail the same way.
static RIFE_REFUSED: AtomicU64 = AtomicU64::new(0);
/// Consecutive ticks with `|avsync| > AVSYNC_LIMIT_S` under RIFE.
static AVSYNC_BAD_TICKS: AtomicU64 = AtomicU64::new(0);
/// Ticks left before another exact-seek resync is allowed.
static AVSYNC_COOLDOWN: AtomicU64 = AtomicU64::new(0);
/// Ticks left in which a drift above `AVSYNC_ADD_LIMIT_S` counts, armed by a live `vf add`.
static AVSYNC_ADD_WATCH: AtomicU64 = AtomicU64::new(0);
/// Persistent drift limit; also the limit right after a live `vf add`.
const AVSYNC_LIMIT_S: f64 = 0.040;
const AVSYNC_ADD_LIMIT_S: f64 = 0.025;
const AVSYNC_BAD_TICKS_MAX: u64 = 3;
const AVSYNC_COOLDOWN_TICKS: u64 = 8;
/// Grace after a user seek / playback restart: mpv already re-aligned A/V, a
/// second exact seek would only cut the audio device again (2 s ticks = 12 s).
const AVSYNC_SEEK_GRACE_TICKS: u64 = 6;
const AVSYNC_ADD_WATCH_TICKS: u64 = 5;

/// A seek or playback restart happened: drop the drift streak and hold the guard off.
pub(crate) fn note_seek() {
    AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
    AVSYNC_COOLDOWN.fetch_max(AVSYNC_SEEK_GRACE_TICKS, Ordering::Relaxed);
    AVSYNC_ADD_WATCH.store(0, Ordering::Relaxed);
}

/// Pure decision for the guard: `Some(reason)` when an exact resync should fire.
fn avsync_verdict(av: f64, bad_ticks: u64, watch: u64) -> (u64, Option<&'static str>) {
    let (limit, reason) = if watch > 0 {
        (AVSYNC_ADD_LIMIT_S, "motion avsync resync after-add")
    } else {
        (AVSYNC_LIMIT_S, "motion avsync resync drift")
    };
    if !av.is_finite() || av.abs() <= limit {
        return (0, None);
    }
    let n = bad_ticks + 1;
    if n >= AVSYNC_BAD_TICKS_MAX { (0, Some(reason)) } else { (n, None) }
}

thread_local! {
    static RT: RefCell<Rt> = RefCell::new(Rt::default());
}

/// What runs now and the rate it aims at; `None` when Motion is out.
fn set_active(running: Option<(Backend, f64)>) {
    let backend = running.map(|r| r.0);
    let filter_fps = running.filter(|r| r.0 != Backend::Gpu).map_or(0, |r| r.1.to_bits());
    RIFE_ACTIVE.store(backend == Some(Backend::Rife), Ordering::Release);
    GPU_ACTIVE.store(backend == Some(Backend::Gpu), Ordering::Release);
    TARGET_FPS.store(filter_fps, Ordering::Release);
    ACTIVE.store(backend.is_some(), Ordering::Release);
}

/// Turn GPU Motion on, or change its quality, on the playing file. The decoder,
/// the `vf` chain and the position are not touched.
fn gpu_motion_on(m: &MpvPlayer, q: Quality) -> bool {
    for (k, v) in mo::gpu_motion_options(q) {
        // Only the engine itself is required: a build without one of the
        // tuning options runs it at its own default.
        if m.set::<&str>(k, v).is_err() {
            tracing::debug!(option = k, "motion: libmpv does not have this option");
        }
    }
    for (k, v, _) in mo::gpu_motion_pacing() {
        let _ = m.set::<&str>(k, v);
    }
    let on = super::video::hold_gpu_motion(m);
    crate::mpv::motion_trace::change(if on { "gpu motion on" } else { "gpu motion refused" });
    on
}

/// The normal clock and cadence rules take over again. They need a known frame
/// rate, which a file that just ended no longer has: reset first.
fn gpu_motion_off(m: &MpvPlayer) {
    let _ = m.set::<&str>("interpolation", "no");
    for (k, _, v) in mo::gpu_motion_pacing() {
        let _ = m.set::<&str>(k, v);
    }
    crate::mpv::motion_trace::change("gpu motion off");
    super::video::sync_interpolation(m);
}

/// Under RIFE a persistent `|avsync|` above the limit (after a live
/// `vf add`/`vf remove`) is cleared with an exact seek to the current position,
/// which re-aligns video PTS to the audio clock.
fn avsync_guard(m: &MpvPlayer, avsync: Option<f64>, adaptive_rife: bool) -> bool {
    if !RIFE_ACTIVE.load(Ordering::Acquire) {
        AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
        return false;
    }
    let watch = AVSYNC_ADD_WATCH.load(Ordering::Relaxed);
    if watch > 0 {
        AVSYNC_ADD_WATCH.store(watch - 1, Ordering::Relaxed);
    }
    let cd = AVSYNC_COOLDOWN.load(Ordering::Relaxed);
    if cd > 0 {
        AVSYNC_COOLDOWN.store(cd - 1, Ordering::Relaxed);
        AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
        return false;
    }
    let idle = m.get::<bool>("seeking").unwrap_or(true)
        || m.get::<bool>("pause").unwrap_or(true)
        || m.get::<bool>("paused-for-cache").unwrap_or(true);
    let Some(a) = avsync.filter(|_| !idle) else {
        AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
        return false;
    };
    let (n, fire) = avsync_verdict(a, AVSYNC_BAD_TICKS.load(Ordering::Relaxed), watch);
    AVSYNC_BAD_TICKS.store(n, Ordering::Relaxed);
    if let Some(reason) = fire {
        // A seek flushes both Fusion's capture and the interpolation queue.
        // Shed sustained RIFE load instead of seeking every few seconds.
        if adaptive_rife {
            if a.abs() <= AVSYNC_LIMIT_S { return false; }
            tracing::info!(avsync = a, "motion: sustained RIFE drift");
            return true;
        }
        AVSYNC_COOLDOWN.store(AVSYNC_COOLDOWN_TICKS, Ordering::Relaxed);
        let ok = m.command(&["seek", "0", "relative+exact"]).is_ok();
        crate::mpv::motion_trace::change(if ok { reason } else { "motion avsync resync failed" });
        tracing::info!(avsync = a, ok, reason, "motion: avsync drift, exact resync");
    }
    false
}

/// Original `hr-seek` / `hr-seek-framedrop` saved while RIFE is active
/// (io worker thread only). Keyframe seeks + no framedrop keep the filter
/// chain's PTS continuous and the audio device uncut after a seek.
static SAVED_HR_SEEK: Mutex<Option<String>> = Mutex::new(None);
static SAVED_HR_SEEK_FRAMEDROP: Mutex<Option<String>> = Mutex::new(None);

fn save_and_set_no(mpv: &MpvPlayer, name: &str, slot: &Mutex<Option<String>>) {
    let mut g = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if g.is_some() {
        return;
    }
    let cur = mpv.get_property_string(name).unwrap_or_default();
    if cur.is_empty() {
        return;
    }
    if cur == "no" || mpv.set::<&str>(name, "no").is_ok() {
        *g = Some(cur);
    }
}

fn restore_saved(mpv: &MpvPlayer, name: &str, slot: &Mutex<Option<String>>) -> bool {
    let saved = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    saved.is_some_and(|orig| mpv.set::<&str>(name, &orig).is_ok())
}

fn switch_seek_for_filter(mpv: &MpvPlayer) {
    save_and_set_no(mpv, "hr-seek", &SAVED_HR_SEEK);
    save_and_set_no(mpv, "hr-seek-framedrop", &SAVED_HR_SEEK_FRAMEDROP);
    crate::mpv::motion_trace::change("motion hr-seek=no hr-seek-framedrop=no");
}

fn restore_seek_after_filter(mpv: &MpvPlayer) {
    let a = restore_saved(mpv, "hr-seek", &SAVED_HR_SEEK);
    let b = restore_saved(mpv, "hr-seek-framedrop", &SAVED_HR_SEEK_FRAMEDROP);
    if a || b {
        crate::mpv::motion_trace::change("motion hr-seek restore");
    }
}

/// The GPU rejected the downscale before the copy: shrink in the filter instead.
static GPU_FIT_FAILED: AtomicBool = AtomicBool::new(false);
/// `SIZE_LABEL` is in the chain.
static GPU_FIT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// `BASE_LABEL` is in the chain.
static BASE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether RIFE has to get its frames through system memory: it is told not to
/// share them, or it shrinks them itself.
const fn needs_memory(fit: Option<mo::Fit>, on_gpu: Option<mo::Fit>, shares: bool) -> bool {
    on_gpu.is_none() && (fit.is_some() || !shares)
}

/// Whether the decoder's frames are D3D11 textures, so the downscale can run
/// on the GPU. Leaves a copy-back mode set by Motion.
fn gpu_frames(mpv: &MpvPlayer) -> bool {
    if GPU_FIT_FAILED.load(Ordering::Relaxed) {
        return false;
    }
    if !SHOWN.load(Ordering::Acquire) {
        // No decoder to ask yet. `d3d11vpp` takes software frames too, so only
        // a copy-back mode chosen for this file rules it out.
        return !frames_in_memory(mpv);
    }
    if !restore_hwdec(mpv) {
        return mpv.get_property_string("hwdec-current").is_ok_and(|v| v == "d3d11va");
    }
    // The decoder restarts; its mode is unknown until the next frame.
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let cur = mpv.get_property_string("hwdec-current").unwrap_or_default();
        if !cur.is_empty() && !cur.contains("copy") {
            return cur == "d3d11va";
        }
    }
    false
}

/// What the opened file's tracks say, before any decoder has run.
fn track_source(mpv: &MpvPlayer) -> Option<Source> {
    let count = mpv.get_num::<i64>("track-list/count", 0);
    (0..count).find_map(|i| {
        let s = |k: &str| mpv.get_property_string(&format!("track-list/{i}/{k}")).unwrap_or_default();
        if s("type") != "video" || s("image") == "yes" || s("albumart") == "yes" {
            return None;
        }
        let n = |k: &str| mpv.get_num::<i64>(&format!("track-list/{i}/{k}"), 0).max(0) as u32;
        #[cfg(windows)]
        let (screen_w, screen_h) = crate::win::monitor_size().unwrap_or_default();
        #[cfg(not(windows))]
        let (screen_w, screen_h) = (0, 0);
        Some(Source {
            screen_w,
            screen_h,
            fps: mpv.get_num::<f64>(&format!("track-list/{i}/demux-fps"), 0.0),
            display_fps: super::video::refresh(mpv).map_or(0., |v| v.0),
            w: n("demux-w"),
            h: n("demux-h"),
            // The surface comes with the first frame; any usual one will do.
            format: "nv12".into(),
            hdr: matches!(s("codec").as_str(), "hevc" | "av1" | "vp9")
                && ["media-title", "filename"]
                    .iter()
                    .find_map(|k| named_hdr(&mpv.get_property_string(k).unwrap_or_default()))
                    .unwrap_or(n("demux-w") > 2000),
            dolby_vision: super::fusion_visual::dv_blocked(Some(&s("dolby-vision-profile")), "", ""),
            dv_profile: s("dolby-vision-profile"),
            codec: s("codec"),
            ..Source::default()
        })
    })
}

/// Whether a release name says HDR or SDR. Tracks do not, before a frame is
/// decoded; an unnamed 4K file is taken for HDR. A wrong guess is corrected at
/// the first frame.
fn named_hdr(name: &str) -> Option<bool> {
    // `%20` in a file name would glue its digits to the next word.
    name.replace("%20", " ").split(|c: char| !c.is_ascii_alphanumeric()).find_map(|w| match w.to_ascii_uppercase().as_str() {
        "HDR" | "HDR10" | "HDR10PLUS" | "HLG" | "DV" | "DOVI" => Some(true),
        "SDR" => Some(false),
        _ => None,
    })
}

/// Motion's plan for a file no decoder has seen. A stream that does not say
/// its rate or size yet is taken for an ordinary film.
fn early_plan(s: &MotionSettings, caps: &Caps, mut src: Source, cache: &ProfileCache) -> Plan {
    if src.fps <= 0.0 {
        src.fps = 24000.0 / 1001.0;
    }
    if src.h == 0 {
        (src.w, src.h) = (1920, 1080);
    }
    let (start, failed) = mo::resolve_start_quality(s, cache, &profile_key(s, caps, &src));
    mo::plan_stopped(s, &src, caps, failed, start, None)
}

/// The file is open and its decoder is not: the one moment `hwdec` changes for
/// free and the filter can load without holding up a picture already on screen.
/// Runs on the event thread while mpv waits for it.
pub(crate) fn before_decoder(mpv: &MpvPlayer, app: &AppState) {
    if crate::services::video::ab("rife.preopen") == Some("off") {
        return note_shown();
    }
    SHOWN.store(false, Ordering::Release);
    let s = settings(app);
    PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let last = *INSTALLED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some() {
        remove_filters(mpv, last, false);
    }
    let src = track_source(mpv).filter(|_| Mode::parse(&s.mode) != Mode::Off);
    let known = src.as_ref().is_some_and(Source::known);
    let plan = src.zip(CAPS_PROBE.get()).map(|(src, caps)| early_plan(&s, caps, src, &ProfileCache::load())).unwrap_or_default();
    let on_gpu = plan.fit.filter(|_| !GPU_FIT_FAILED.load(Ordering::Relaxed));
    // GPU Motion has no filter to load and starts at the first frame.
    if plan.is_rife() && needs_memory(plan.fit, on_gpu, mo::rife_shares()) {
        switch_hwdec_for_filter(mpv);
    } else {
        restore_hwdec_now(mpv, SAVED_HWDEC.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    }
    if !plan.is_rife() || !known {
        return;
    }
    let target_fps = plan.target_fps;
    let Some(filter) = plan.filter.clone() else { return };
    let on_gpu = on_gpu.filter(|_| !frames_in_memory(mpv));
    switch_seek_for_filter(mpv);
    match add_filter(mpv, &plan, on_gpu) {
        Some(installed) => {
            let applied = Applied { filter, installed: Some(installed) };
            *PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Prepared { applied, target_fps });
        }
        None => restore_seek_after_filter(mpv),
    }
}

/// Put RIFE in the chain, behind the GPU downscale `on_gpu` or with the plan's
/// `fit` done by the filter.
fn add_filter(m: &MpvPlayer, plan: &Plan, on_gpu: Option<mo::Fit>) -> Option<Installed> {
    let (fit, strip_dv) = (plan.fit, plan.strip_dv);
    let files = crate::mpv::ffi::rife_files()?;
    let vf = mo::rife_vf_string(&files.dll, &files.model, plan.level, fit.filter(|_| on_gpu.is_none()), mo::rife_shares());
    let mut installed = INSTALLED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let add_ok = m.command(&["vf", "add", &chain(&vf, on_gpu, strip_dv)]).is_ok();
    BASE_ACTIVE.store(add_ok && strip_dv, Ordering::Relaxed);
    GPU_FIT_ACTIVE.store(add_ok && on_gpu.is_some(), Ordering::Relaxed);
    if !add_ok && on_gpu.is_some() {
        GPU_FIT_FAILED.store(true, Ordering::Relaxed);
    }
    tracing::info!(size = ?fit.map(|f| (f.w, f.h)), gpu = on_gpu.is_some(), strip_dv, shown = SHOWN.load(Ordering::Relaxed), "motion: working size");
    crate::mpv::motion_trace::change(if add_ok { "motion rife vf add" } else { "motion rife vf add failed" });
    if !add_ok {
        return None;
    }
    *installed = Some(Installed(FILTER_NO.fetch_add(1, Ordering::Relaxed)));
    *installed
}

/// Motion's part of the `vf` chain. The metadata has to go before the downscale:
/// `d3d11vpp` would carry it on.
fn chain(vf: &str, on_gpu: Option<mo::Fit>, strip_dv: bool) -> String {
    let base = if strip_dv { format!("{BASE_LABEL}:format=dolbyvision=no,") } else { String::new() };
    let size = on_gpu.map_or_else(String::new, |f| format!("{SIZE_LABEL}:d3d11vpp=scale={},", f.scale));
    format!("{base}{size}{LABEL}:{vf}")
}

/// The current file's first frame is out.
pub(crate) fn note_shown() {
    if !SHOWN.swap(true, Ordering::AcqRel) {
        tracing::debug!("motion: first frame shown");
    }
}

/// `true` when this call restarted the decoder.
fn switch_hwdec_for_filter(mpv: &MpvPlayer) -> bool {
    let mut guard = SAVED_HWDEC.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_some() {
        return false;
    }
    let cur = mpv.get_property_string("hwdec").unwrap_or_default();
    if !cur.is_empty()
        && cur != "no"
        && !cur.contains("copy")
        && mpv.set::<&str>("hwdec", "auto-copy").is_ok()
    {
        *guard = Some(cur);
        crate::mpv::motion_trace::change("motion hwdec auto-copy");
        tracing::info!("motion: hwdec switched to auto-copy for RIFE");
        return true;
    }
    false
}

/// The decoder is set to hand over frames in system memory.
fn frames_in_memory(mpv: &MpvPlayer) -> bool {
    let set = mpv.get_property_string("hwdec").unwrap_or_default();
    set == "no" || set.contains("copy")
}

/// After `hwdec=auto-copy`, mpv re-inits the decoder; adding the RIFE
/// filter before frames come back through system memory feeds it a hw surface.
/// Wait (bounded, io worker thread) until `hwdec-current` is a copy-back mode
/// or software decode.
fn wait_copyback(mpv: &MpvPlayer) {
    for _ in 0..20 {
        let cur = mpv.get_property_string("hwdec-current").unwrap_or_default();
        if cur.is_empty() || cur == "no" || cur.contains("copy") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    tracing::debug!("motion: hwdec-current did not reach copy-back before vf add");
}

fn restore_hwdec_after_filter(mpv: &MpvPlayer) {
    restore_seek_after_filter(mpv);
    restore_hwdec(mpv);
}

/// `true` when a copy-back mode set by Motion was undone. Waits for the first
/// frame (see `SHOWN`): `before_decoder` may just have chosen it for this file.
fn restore_hwdec(mpv: &MpvPlayer) -> bool {
    let guard = SAVED_HWDEC.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    SHOWN.load(Ordering::Acquire) && restore_hwdec_now(mpv, guard)
}

fn restore_hwdec_now(mpv: &MpvPlayer, mut saved: std::sync::MutexGuard<'_, Option<String>>) -> bool {
    if let Some(orig) = saved.take() {
        if mpv.set::<&str>("hwdec", &orig).is_ok() {
            crate::mpv::motion_trace::change("motion hwdec restore");
            tracing::info!(hwdec = %orig, "motion: hwdec restored");
            return true;
        }
    }
    false
}

fn probe_caps() -> Caps {
    let c = mo::probe();
    tracing::info!(
        gpu = %c.gpu,
        vendor = format!("{:04x}", c.vendor),
        "motion: platform"
    );
    c
}

/// Runs on the player startup worker, never on the Slint thread.
pub(crate) fn new_player(window: Option<i64>, _app: &AppState) -> Result<MpvPlayer, crate::error::MpvError> {
    use crate::mpv::ffi::MpvFfi;
    let mut caps = probe_caps();
    if caps.hybrid {
        if window.is_some() && caps.vendor == mo::VENDOR_AMD && caps.issue.is_none() {
            if let Ok(player) = MpvPlayer::with_device(MpvFfi::init()?, window, Some(&caps.gpu)) {
                probe_player(&player, &mut caps);
                let _ = CAPS_PROBE.set(caps);
                return Ok(player);
            }
            caps.issue = Some("AMD ekran kartı seçilemedi, standart oynatma kullanılıyor".into());
        }
        // Default D3D11 can choose the Intel GPU. Never label it as the discrete GPU.
        caps.gpu.clear();
    }
    let player = MpvPlayer::new(window);
    if let Ok(player) = &player {
        probe_player(player, &mut caps);
    }
    let _ = CAPS_PROBE.set(caps);
    player
}

/// What only the loaded libmpv can tell.
fn probe_player(player: &MpvPlayer, caps: &mut Caps) {
    caps.gpu_motion = has_gpu_motion(player);
    // The files first: without them nothing more is asked.
    let files = crate::mpv::ffi::rife_files().is_some();
    caps.rife_available = files && has_filter(player, &format!("rife={}", mo::RIFE_CONTRACT));
    tracing::info!(files, available = caps.rife_available, "motion: RIFE engine");
}

/// Whether libmpv knows the filter and every option named. Disabled (`!`), so
/// it is only parsed: no library, model or GPU is touched.
fn has_filter(player: &MpvPlayer, filter: &str) -> bool {
    const PROBE: &str = "@kmotionprobe";
    let has = player.command(&["vf", "add", &format!("{PROBE}:!{filter}")]).is_ok();
    if has {
        let _ = player.command(&["vf", "remove", PROBE]);
    }
    has
}

fn has_gpu_motion(player: &MpvPlayer) -> bool {
    let has = player.get_property_string("motion-algo").is_ok();
    tracing::info!(has, "motion: libplacebo motion interpolation");
    has
}

fn profile_key(s: &MotionSettings, caps: &Caps, src: &Source) -> String {
    let key = mo::cache_key(caps, src);
    // Renamed with the levels behind the qualities: older verdicts were theirs.
    let engine = if s.is_gpu() { "gpu-motion" } else { "rife-native-425-block4" };
    format!("{engine}:{key}")
}

/// The saved choice, as this machine can run it.
fn settings(app: &AppState) -> MotionSettings {
    let mut s = app.with(|s, _| s.motion.clone()).unwrap_or_default().on(CAPS_PROBE.get());
    let refused = RIFE_REFUSED.load(Ordering::Relaxed) >= 2 || crate::services::video::ab("motion.engine") == Some("gpu");
    s.gpu |= refused && CAPS_PROBE.get().is_some_and(|c| c.gpu_motion);
    s
}

// Filter cadence, never a claim about frames presented on the display.
fn motion_chip_label(src_fps: f64) -> &'static str {
    match src_fps {
        23.9..=24.1 => "Akıcı · 24 → 48",
        24.9..=25.1 => "Akıcı · 25 → 50",
        29.9..=30.1 => "Akıcı · 30 → 60",
        _ => "Akıcı · 2×",
    }
}

// The governor can verify a gain before it reaches 2×. Require generated
// frames as well as a filter rate within 4% of double the source cadence.
fn confirmed_double(status: Option<&mo::RifeStatus>, source: f64, output: f64) -> bool {
    status.is_some_and(|n| n.state == "working" && n.made > 0)
        && source > 0.0 && (output / source - 2.0).abs() <= 0.08
}

fn show_motion_chip(ui: &MainWindow, label: &str) {
    let state = ui.global::<PlayerState>();
    if state.get_motion_active() { return; }
    state.set_motion_chip_text(label.into());
    state.set_motion_active(true);
    state.set_motion_chip_tick(state.get_motion_chip_tick().wrapping_add(1));
}

fn clear_motion_chip(ui: &MainWindow) {
    let state = ui.global::<PlayerState>();
    state.set_motion_active(false);
    state.set_motion_chip_text(slint::SharedString::default());
}

// Use the actual target: the fallback engine may follow the display refresh rate.
fn rate_summary(source: f64, target: f64) -> String {
    if !source.is_finite() || source <= 0.0 || !target.is_finite() || target <= 0.0 {
        return String::new();
    }
    format!("{source:.0} → {target:.0} fps")
}

fn rate_label(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 { return "—".into(); }
    let value = format!("{rate:.3}");
    format!("{} fps", value.trim_end_matches('0').trim_end_matches('.'))
}

fn read_source(mpv: &MpvPlayer, filter_active: bool, prev_fps: f64) -> Source {
    let n = |k: &str| mpv.get_num::<i64>(k, 0).max(0) as u32;
    let s = |k: &str| mpv.get_property_string(k).unwrap_or_default();
    let hwdec = s("hwdec-current");
    let hw_format = s("video-params/hw-pixelformat");
    let (container, demux, est) = (
        mpv.get_num::<f64>("container-fps", 0.0),
        mpv.get_num::<f64>("current-tracks/video/demux-fps", 0.0),
        mpv.get_num::<f64>("estimated-vf-fps", 0.0),
    );
    let fps = mo::pick_source_fps(container, demux, est, filter_active, prev_fps);
    let dv = super::fusion_visual::DvInfo::read(mpv);
    #[cfg(windows)]
    let (screen_w, screen_h) = crate::win::monitor_size().unwrap_or_default();
    #[cfg(not(windows))]
    let (screen_w, screen_h) = (0, 0);
    Source {
        screen_w,
        screen_h,
        fps,
        reported_fps: mo::pick_source_fps(container, demux, 0.0, false, 0.0),
        display_fps: super::video::refresh(mpv).map_or(0., |v| v.0),
        w: n("video-params/w"),
        h: n("video-params/h"),
        format: if hw_format.is_empty() { s("video-params/pixelformat") } else { hw_format },
        hwdec,
        hdr: VideoService::is_hdr(mpv),
        // Only Profile 5 (IPTPQc2) lacks a usable HDR10/SDR base picture.
        dolby_vision: dv.blocked(),
        image: s("current-tracks/video/image") == "yes" || s("current-tracks/video/albumart") == "yes",
        vfr: mo::is_vfr(container, demux, est, filter_active),
        codec: s("current-tracks/video/codec"),
        colorlevels: dv.colorlevels,
        colormatrix: dv.colormatrix,
        dv_profile: dv.profile.unwrap_or_default(),
        interlaced: s("video-frame-info/interlaced") == "yes",
    }
}

fn read_sample(mpv: &MpvPlayer, check_recovery: bool) -> (Sample, crate::bridge::vision::Counters) {
    let c = crate::bridge::vision::cached_counters(mpv);
    let render_load = if check_recovery && !c.seeking {
        mpv.vo_passes_ms().and_then(|(fresh, redraw)| {
            let hz = mpv.get::<f64>("display-fps").ok()?;
            let speed = mpv.get::<f64>("speed").ok()?;
            let budget = crate::services::vision::PerfBudget::new(hz, c.vf_fps * speed);
            let redraw = if mpv.get::<bool>("display-sync-active").ok()? { redraw } else { 0.0 };
            (fresh > 0.0 && hz > 1.0 && speed > 0.0).then(|| budget.load(fresh, redraw))
        })
    } else {
        None
    };
    (Sample { dropped: c.dropped.unwrap_or_default(), delayed: c.delayed.unwrap_or_default(), out_fps: c.vf_fps, render_load }, c)
}

/// Removes only what was added: removing an absent label is an error line
/// naming it, which would read as the filter failing. Also restores `hwdec`
/// when needed.
fn remove_filters(mpv: &MpvPlayer, ours: Option<Installed>, restore_hwdec: bool) {
    let mut installed = INSTALLED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if *installed != ours {
        // Replaced already, by the next file's.
        return;
    }
    *installed = None;
    let parts = [(BASE_ACTIVE.swap(false, Ordering::Relaxed), BASE_LABEL), (GPU_FIT_ACTIVE.swap(false, Ordering::Relaxed), SIZE_LABEL), (true, LABEL)];
    let labels: Vec<_> = parts.into_iter().filter(|l| l.0).map(|l| l.1).collect();
    let removed = mpv.command(&["vf", "remove", &labels.join(",")]).is_ok();
    crate::mpv::motion_trace::change(if removed { "motion vf remove" } else { "motion vf remove failed" });
    if restore_hwdec {
        restore_hwdec_after_filter(mpv);
    }
}

impl Rt {
    fn caps(&mut self) -> &Caps {
        self.caps.get_or_insert_with(|| {
            CAPS_PROBE.get().cloned().unwrap_or_default()
        })
    }

    /// Every removal of the filter goes through here so `ACTIVE` stays in step.
    fn take_applied(&mut self) -> Option<Applied> {
        set_active(None);
        self.applied.take()
    }

    /// RIFE is over for this file. GPU Motion goes on where it can, else the
    /// film's own frames. Returns what to tell the user.
    fn give_up_rife(&mut self, why: &'static str, stop: mo::StopReason) -> String {
        self.governor = None;
        let caps = self.caps().clone();
        if self.plan.is_rife() && mo::gpu_motion_target(&self.src, &caps).is_ok() {
            tracing::info!(why, "motion: GPU Motion takes over");
            self.spare = Some(why);
            return format!("Motion: {why}, yedek motor devrede");
        }
        let note = stop.note();
        self.stop = Some(stop);
        note
    }

    fn cache(&mut self) -> &mut ProfileCache {
        self.cache.get_or_insert_with(ProfileCache::load)
    }

    /// Invalidate any in-flight `apply` request when playback state resets.
    fn cancel_in_flight(&mut self) {
        self.pending_off = None;
        self.apply_seq = self.apply_seq.wrapping_add(1);
        self.apply_in_flight = false;
        self.apply_dirty = false;
    }

    fn finish_apply(&mut self, ui: &MainWindow, s: &MotionSettings) -> bool {
        if self.applied.is_some() {
            let q = self.plan.quality.unwrap_or(Quality::Balanced);
            set_active(Some((Backend::of(&self.plan), self.plan.target_fps)));
            match &mut self.governor {
                Some(g) if g.quality == q => {
                    if (g.target() - self.plan.target_fps).abs() > 0.5
                        || (g.source() - self.plan.source_fps).abs() > 0.5
                    {
                        tracing::info!(from = g.target(), to = self.plan.target_fps, "motion: target changed");
                        g.set_rates(self.plan.source_fps, self.plan.target_fps);
                        self.gate.mark_transient(WARMUP_TICKS, None);
                        // `apply_after_read`'s `Step::Done` syncs interpolation next.
                    }
                }
                g => {
                    tracing::debug!(quality = q.id(), had = g.is_some(), src = self.plan.source_fps, target = self.plan.target_fps, "motion: governor (re)start");
                    *g = Some(Governor::for_plan(q, &self.plan, s));
                }
            }
        } else {
            self.governor = None;
        }
        self.sync_timer();
        self.push_status(ui, s, self.measured_fps);
        self.apply_in_flight = false;
        std::mem::take(&mut self.apply_dirty)
    }

    fn prepare_gpu_motion(&mut self) {
        let caps = self.caps();
        if caps.gpu_motion {
            crate::mpv::motion_warm::prepare(&caps.gpu, || {
                let _ = slint::invoke_from_event_loop(apply_now);
            });
        }
    }

    fn sync_timer(&mut self) {
        let run = self.applied.is_some() && self.playing;
        match (&self.timer, run) {
            (Some(t), false) => t.stop(),
            (Some(t), true) if !t.running() => {
                self.gate.last = None;
                t.restart();
            }
            (None, true) => {
                let t = Timer::default();
                t.start(TimerMode::Repeated, TICK_EVERY, tick);
                self.timer = Some(t);
            }
            _ => {}
        }
    }

    fn stop_timer(&mut self) {
        if let Some(t) = &self.timer {
            t.stop();
        }
    }

    fn push_status(&self, ui: &MainWindow, s: &MotionSettings, measured: f64) {
        let ms = ui.global::<MotionState>();
        ms.set_mode(Mode::parse(&s.mode).id().into());
        ms.set_quality(s.quality.as_str().into());
        let found = self.caps.clone().or_else(|| CAPS_PROBE.get().cloned());
        let caps_ref = found.as_ref();
        ms.set_gpu(caps_ref.map(|c| c.gpu.trim()).filter(|g| !g.is_empty()).unwrap_or("—").into());
        let known = caps_ref.is_some() && self.src.known();
        let w2 = if !known {
            String::new()
        } else {
            let caps = caps_ref.cloned().unwrap_or_default();
            let spare = || mo::gpu_motion_target(&self.src, &caps).map(|_| ());
            let allowed = if self.src.dolby_vision {
                Err(mo::DV5_NOTE.into())
            } else if s.is_gpu() || self.spare.is_some() {
                spare()
            } else {
                let failed = self.cache.as_ref().is_some_and(|c| {
                    mo::resolve_start_quality(s, c, &profile_key(s, &caps, &self.src)).1
                });
                mo::rife_backend(&self.src, &caps, failed).or_else(|why| if failed { spare().map(|()| mo::Feed::Gpu) } else { Err(why) })
                    .and_then(|_| mo::doubled_fits(&self.src))
            };
            allowed.err().unwrap_or_default()
        };
        // Nothing playing yet: choice can be saved; it is checked against the
        // video once there is one.
        ms.set_x2_ok(!known || w2.is_empty());
        ms.set_x2_why(w2.into());
        ms.set_other_source(known && self.src.dolby_vision);

        let active = self.applied.is_some();
        ms.set_active(active);
        ms.set_rate_summary(rate_summary(self.src.reported_fps, self.plan.target_fps).into());
        ms.set_source(rate_label(self.src.reported_fps).into());
        ms.set_target(if active { rate_label(self.plan.target_fps) } else { "Orijinal".into() }.into());
        ms.set_measured(rate_label(measured).into());
        let backend = match (&self.governor, active) {
            (Some(g), true) => {
                let name = match Backend::of(&self.plan) {
                    Backend::Rife => "Akıcı",
                    Backend::Gpu => "Yedek motor",
                };
                format!("{name} · {}", g.quality.label())
            }
            _ => "—".into(),
        };
        ms.set_backend(backend.into());
        ms.set_spare(active && self.plan.is_gpu());
        let verified = active && self.governor.as_ref().is_some_and(|g| g.verified);
        ms.set_verified(verified);
        if !verified || Mode::parse(&s.mode) == Mode::Off {
            clear_motion_chip(ui);
        }
        ms.set_note(self.plan.note.as_str().into());
    }
}

fn get_ctx() -> Option<(MainWindow, Arc<MpvState>, Arc<AppState>)> {
    let ctx = RT.with_borrow(|rt| rt.ctx.as_ref().map(|c| (c.ui.clone(), c.mpv.clone(), c.app.clone())))?;
    let ui = ctx.0.upgrade()?;
    Some((ui, ctx.1, ctx.2))
}

fn with_ui(f: impl FnOnce(&MainWindow)) {
    let ui = RT.with_borrow(|rt| rt.ctx.as_ref().and_then(|c| c.ui.upgrade()));
    if let Some(ui) = ui {
        f(&ui);
    }
}

pub(crate) fn apply_now() {
    let Some((ui, mpv, app)) = get_ctx() else { return };
    // Lock-free OnceLock check: if mpv is not initialized yet, io::call would
    // skip the job and leave `apply_in_flight` stuck.
    if mpv.get().is_err() {
        return;
    }
    let s = settings(&app);
    let req = RT.with_borrow_mut(|rt| {
        if rt.pending_off.is_some() {
            return None;
        }
        if rt.apply_in_flight {
            rt.apply_dirty = true;
            return None;
        }
        if rt.applied.is_some() && !SHOWN.load(Ordering::Acquire) {
            // Prepared before the decoder: judged at the first frame, with the
            // real picture. `on_playback_restart` comes back here.
            return None;
        }
        let off = Mode::parse(&s.mode) == Mode::Off;
        if s.is_gpu() {
            // Will be needed: be done by the time Motion is switched on.
            rt.prepare_gpu_motion();
        }
        if off && rt.applied.is_none() {
            // Off and nothing set: touch nothing, probe nothing, skip FFI unless panel is open.
            rt.plan = Plan::default();
            rt.stop_timer();
            // Switched off between the open and the first frame.
            if SAVED_HWDEC.try_lock().is_ok_and(|g| g.is_some()) {
                io::exec(&mpv, |m| {
                    restore_hwdec(m);
                });
            }
            if ui.get_active_panel() == "vision" || ui.global::<MotionState>().get_mode().as_str() != "off" {
                rt.push_status(&ui, &s, rt.measured_fps);
            }
            return None;
        }
        rt.apply_seq = rt.apply_seq.wrapping_add(1);
        rt.apply_in_flight = true;
        rt.apply_dirty = false;
        Some((rt.apply_seq, rt.applied.is_some(), rt.src.fps))
    });
    let Some((seq, filter_active, prev_fps)) = req else { return };

    io::call(
        &mpv,
        move |m| {
            let src = read_source(m, filter_active, prev_fps);
            let measured = m.get_num::<f64>("estimated-vf-fps", 0.0);
            (src, measured)
        },
        move |(src, measured)| apply_after_read(seq, src, measured),
    );
}

fn apply_after_read(seq: u64, src: Source, measured: f64) {
    let Some((ui, mpv, app)) = get_ctx() else { return };
    let s = settings(&app);

    enum Step {
        Drop,
        Done(bool),
        GpuMotion { prev: Option<Applied>, quality: Quality, target_fps: f64 },
        Write {
            remove_prev: Option<Applied>,
            /// The RIFE plan to put in.
            want: Option<Plan>,
        },
    }

    let step = RT.with_borrow_mut(|rt| {
        if rt.apply_seq != seq {
            return Step::Drop;
        }
        // A monitor change can reset the display clock and drop a frame
        // without replacing the filter. Don't charge that to GPU pressure.
        if rt.applied.is_some() && (rt.src.display_fps - src.display_fps).abs() > 1.0 {
            rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut());
        }
        rt.measured_fps = measured;
        rt.src = src;
        let mut s = s.clone();
        let caps = rt.caps().clone();
        if rt.spare.is_none() && !s.is_gpu() && rt.src.known() && mo::gpu_motion_target(&rt.src, &caps).is_ok() {
            let key = profile_key(&s, &caps, &rt.src);
            if mo::resolve_start_quality(&s, rt.cache(), &key).1 {
                rt.spare = Some("RIFE bu çözünürlükte çalışmadı");
            }
        }
        s.gpu |= rt.spare.is_some();
        rt.key = profile_key(&s, &caps, &rt.src);
        let key = rt.key.clone();
        // A governor already running for this file keeps its (stepped) quality.
        let running = rt.governor.as_ref().map(|g| g.quality).filter(|_| Quality::parse(&s.quality).is_none());
        let (start, failed) = match running {
            // A step down (governor or Vision) can land on a tier this bucket
            // already failed: go past it instead of switching Motion off (4.2).
            Some(q) if rt.cache().failed(&key, q) => match mo::next_quality_after_failure(q, rt.cache(), &key) {
                Some(n) => {
                    if let Some(g) = rt.governor.as_mut() {
                        g.quality = n;
                    }
                    tracing::info!(from = q.id(), to = n.id(), "motion: skipping cached-failed quality");
                    (n, false)
                }
                None => (q, true),
            },
            Some(q) => (q, false),
            None => mo::resolve_start_quality(&s, rt.cache(), &key),
        };
        let prev_note = std::mem::take(&mut rt.plan.note);
        rt.plan = mo::plan_stopped(&s, &rt.src, &caps, failed, start, rt.stop.as_ref());
        if let Some(why) = rt.spare.filter(|_| rt.plan.filter.is_some()) {
            rt.plan.note = mo::spare_note(why);
        }
        if rt.plan.is_gpu() && !crate::mpv::motion_warm::ready(&caps.gpu) {
            // Comes back here when done.
            rt.prepare_gpu_motion();
            rt.plan = mo::Plan { note: "Yedek motor ilk kullanım için hazırlanıyor".into(), ..mo::Plan::default() };
        }
        if !rt.file_loaded && rt.plan.filter.is_some() {
            rt.plan = mo::Plan { note: "Dosya yükleniyor".into(), ..mo::Plan::default() };
        }
        if rt.applied.is_none() && rt.plan.filter.is_none() && rt.plan.note != prev_note {
            // Never on, so the transition log below stays silent: say why.
            tracing::info!(note = %rt.plan.note, src_fps = rt.src.fps, h = rt.src.h, hwdec = %rt.src.hwdec, format = %rt.src.format, dv = rt.src.dolby_vision, dv_profile = %rt.src.dv_profile, colormatrix = %rt.src.colormatrix, colorlevels = %rt.src.colorlevels, interlaced = rt.src.interlaced, codec = %rt.src.codec, vfr = rt.src.vfr, "motion: not started");
        }

        let want = Some(&rt.plan).filter(|p| p.is_rife());
        let cur = rt.applied.as_ref().map(|a| &a.filter);
        if rt.plan.is_gpu() && rt.plan.filter.as_ref() != cur {
            Step::GpuMotion {
                prev: rt.applied.clone(),
                quality: rt.plan.quality.unwrap_or(Quality::AUTO),
                target_fps: rt.plan.target_fps,
            }
        } else if !rt.plan.is_gpu() && want.and_then(|p| p.filter.as_ref()) != cur {
            Step::Write {
                remove_prev: rt.applied.clone(),
                want: want.cloned(),
            }
        } else {
            Step::Done(rt.finish_apply(&ui, &s))
        }
    });

    match step {
        Step::Drop => {}
        Step::Done(rerun) => {
            if rerun {
                // The rerun ends in its own `sync_interpolation`.
                apply_now();
            } else {
                // Nothing to write: still the single place interpolation is
                // judged while Motion is wanted (app.rs skips its own call).
                // A file opened for Motion that turned out not to get it goes
                // back to frames that stay on the GPU.
                let unused = RT.with_borrow(|rt| rt.applied.is_none() && rt.src.known());
                io::exec(&mpv, move |m| {
                    if unused {
                        restore_hwdec(m);
                    }
                    crate::bridge::video::sync_interpolation(m);
                });
            }
        }
        Step::GpuMotion { prev, quality, target_fps } => {
            let applied = Applied { filter: format!("gpu:{}", quality.id()), installed: None };
            io::call(
                &mpv,
                move |m| {
                    match prev {
                        Some(p) if !p.is_gpu() => p.remove(m),
                        Some(_) => {}
                        // The file may have been opened for a filter it did not get.
                        None => restore_hwdec_after_filter(m),
                    }
                    if gpu_motion_on(m, quality) {
                        set_active(Some((Backend::Gpu, target_fps)));
                        Written::Added
                    } else {
                        set_active(None);
                        gpu_motion_off(m);
                        Written::Refused
                    }
                },
                move |written| apply_after_write(seq, Some(applied), written),
            );
        }
        Step::Write { remove_prev, want } => {
            let want_for_worker = want.clone();
            io::call(
                &mpv,
                move |m| {
                    let wanted = want_for_worker.is_some();
                    let fresh = remove_prev.as_ref().is_none_or(Applied::is_gpu);
                    if remove_prev.as_ref().is_some_and(Applied::is_gpu) {
                        set_active(None);
                        gpu_motion_off(m);
                    } else if let Some(prev) = remove_prev {
                        // Keep `auto-copy` hwdec if we are replacing one filter with another.
                        remove_filters(m, prev.installed, !wanted);
                    } else if !wanted {
                        restore_hwdec_after_filter(m);
                    }
                    let shown = SHOWN.load(Ordering::Acquire);
                    // Shrink on the GPU, where the frames are.
                    let fit = want_for_worker.as_ref().and_then(|w| w.fit);
                    let on_gpu = fit.filter(|_| gpu_frames(m));
                    let memory = needs_memory(fit, on_gpu, mo::rife_shares());
                    if wanted && !shown && memory && !frames_in_memory(m) {
                        // The decoder would have to restart: not before the first frame.
                        set_active(None);
                        return (Written::Later, None);
                    }
                    let installed = if let Some(plan) = &want_for_worker {
                        switch_seek_for_filter(m);
                        let restarted = memory && switch_hwdec_for_filter(m);
                        if memory {
                            wait_copyback(m);
                        }
                        let installed = add_filter(m, plan, on_gpu);
                        if installed.is_some() {
                            // The copy-back switch restarts the decoder with an exact
                            // refresh seek. Otherwise the clock runs on while the model
                            // loads and frames arrive late, unless nothing plays yet.
                            if !restarted && fresh && shown {
                                let _ = m.command(&["seek", "0", "relative+exact"]);
                            }
                            // Drift samples before the decoder/filter restart
                            // cannot justify a seek on the new timeline.
                            AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
                            AVSYNC_COOLDOWN.store(0, Ordering::Relaxed);
                            AVSYNC_ADD_WATCH.store(AVSYNC_ADD_WATCH_TICKS, Ordering::Relaxed);
                        } else {
                            restore_hwdec_after_filter(m);
                        }
                        installed
                    } else {
                        None
                    };
                    // Publish target rate before `sync_interpolation` reads it on this thread.
                    set_active(want_for_worker.filter(|_| installed.is_some()).map(|p| (Backend::Rife, p.target_fps)));
                    crate::bridge::video::sync_interpolation(m);
                    (if installed.is_some() { Written::Added } else { Written::Refused }, installed)
                },
                move |(written, installed)| {
                    let applied = want.and_then(|p| p.filter).map(|filter| Applied { filter, installed });
                    apply_after_write(seq, applied, written);
                },
            );
        }
    }
}

/// What became of a filter write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Written {
    Added,
    /// Refused by mpv, or there was nothing to add.
    Refused,
    /// Left for `on_playback_restart`.
    Later,
}

fn apply_after_write(seq: u64, want: Option<Applied>, written: Written) {
    let add_ok = written == Written::Added;
    let Some((ui, mpv, app)) = get_ctx() else { return };
    let s = settings(&app);

    let (stale, rerun) = RT.with_borrow_mut(|rt| {
        if rt.apply_seq != seq {
            return (true, false);
        }
        rt.copies = mo::CopyWatch::default();
        rt.watch = mo::RifeWatch::default();
        rt.shared = None;
        if add_ok {
            // Still running: `mpv-io` must not see it as off in between and
            // hand GPU Motion's clock back.
            rt.applied = None;
        } else {
            let _ = rt.take_applied();
        }
        if let Some(ref applied) = want {
            if add_ok {
                rt.applied = Some(applied.clone());
                set_active(Some((Backend::of(&rt.plan), rt.plan.target_fps)));
                // A changed tier must prove interpolation again. Keep its cooldown and
                // recovery ceiling across the asynchronous filter write.
                if let Some(g) = rt.governor.as_mut() {
                    g.verified = false;
                }
                tracing::info!(
                    filter = %applied.filter,
                    src_fps = rt.src.fps,
                    target_fps = rt.plan.target_fps,
                    display = rt.src.display_fps,
                    "motion: on"
                );
            } else if written == Written::Later {
                tracing::debug!("motion: waits for the first frame");
                rt.plan = Plan { note: "Dosya yükleniyor".into(), ..Plan::default() };
            } else {
                tracing::warn!(filter = %applied.filter, "motion: mpv refused the filter");
                let rife = rt.plan.is_rife();
                let note = rt.give_up_rife("RIFE başlatılamadı", mo::StopReason::FilterError(String::new()));
                // The spare engine takes over.
                let goes_on = rt.stop.is_none();
                if rife {
                    RIFE_REFUSED.fetch_add(1, Ordering::Relaxed);
                }
                ui.set_toast(note.as_str().into());
                rt.plan = Plan { note, ..Plan::default() };
                // Decide again, now without what failed.
                rt.apply_dirty |= goes_on;
            }
        } else {
            tracing::info!(note = %rt.plan.note, "motion: off");
        }
        rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut());
        crate::bridge::vision::on_motion_changed();
        (false, rt.finish_apply(&ui, &s))
    });

    if stale {
        // File ended or reset while the filter write was in flight: clean up any
        // filter that was just added so it cannot leak into the next file.
        if add_ok {
            if let Some(applied) = want {
                set_active(None);
                io::exec(&mpv, move |m| applied.remove(m));
            }
        }
        return;
    }

    if rerun {
        apply_now();
    }
}

fn remember(rt: &mut Rt, q: Quality, out_fps: f64) {
    let key = rt.key.clone();
    let c = rt.cache();
    if c.record_ok(&key, q, out_fps) {
        c.save();
    }
}

fn tick() {
    let request = RT.with_borrow_mut(|rt| {
        if rt.tick_in_flight || rt.apply_in_flight || rt.pending_off.is_some() {
            return None;
        }
        let g = rt.governor.as_ref()?;
        let check_recovery = !rt.paused_for_cache && rt.gate.skip == 0
            && g.recovery_candidate().is_some_and(|q| {
                q >= Quality::AUTO && !rt.cache.as_ref().is_some_and(|c| c.failed(&rt.key, q))
            });
        let mpv = rt.ctx.as_ref()?.mpv.clone();
        if mpv.get().is_err() {
            return None;
        }
        rt.tick_in_flight = true;
        let adaptive_rife = g.automatic() && rt.plan.is_rife();
        let gpu = rt.plan.is_gpu().then_some(rt.plan.target_fps);
        let installed = rt.applied.as_ref().and_then(|a| a.installed);
        Some((mpv, rt.apply_seq, check_recovery, adaptive_rife, gpu, installed))
    });
    let Some((mpv, seq, check_recovery, adaptive_rife, gpu, installed)) = request else { return };

    // Buffering, seeking or paused: the counters say nothing about the GPU.
    // Counters are shared with `bridge::vision` via a 150 ms cache.
    io::call(&mpv, move |m| {
        let (mut cur, counters) = read_sample(m, check_recovery || gpu.is_some());
        // Off the display clock (hidden window, monitor change) mpv shows the
        // plain frames for a while; that says nothing about the GPU.
        let unclocked = gpu.is_some() && !m.get::<bool>("display-sync-active").unwrap_or(false);
        if let Some(target) = gpu.filter(|_| m.vo_motion_ms().is_some()) {
            cur.out_fps = target;
        }
        let avsync = m.get::<f64>("avsync").ok();
        let drift = avsync_guard(m, avsync, adaptive_rife);
        let rife = installed.and_then(|_| mo::RifeStatus::parse(&m.get_property_string(METADATA).ok()?));
        // It leaves out the frames it has no time for instead of delaying the
        // film's, so mpv drops none: to the governor they are the same.
        cur.dropped += rife.as_ref().map_or(0, |n| n.left_out);
        (cur, counters, avsync, drift, unclocked, rife)
    }, move |(cur, counters, avsync, drift, unclocked, rife)| {
        enum After {
            Nothing,
            Reapply(Option<String>),
        }
        let after = RT.with_borrow_mut(|rt| {
            rt.tick_in_flight = false;
            if rt.apply_seq != seq {
                return After::Nothing;
            }
            rt.measured_fps = counters.vf_fps;
            let interrupted = rt.interval.interrupted_for_motion(counters);
            // A positive verification check needs only the filter rate. Never
            // cache or change quality on incomplete/contaminated counters.
            let verifying = rt.governor.as_ref().is_some_and(|g| !g.verified && cur.out_fps > g.verify_threshold());
            let mut stalled = !rt.playing || unclocked || rt.paused_for_cache || counters.seeking || (interrupted && !verifying);
            let making = match rife.as_ref().map(|n| rt.watch.read(n, stalled)) {
                None => None,
                Some(mo::RifeReport::Making(m)) => m,
                Some(mo::RifeReport::Opening) => {
                    // Not at work yet: neither its rate nor the clock counts.
                    stalled = true;
                    None
                }
                Some(mo::RifeReport::Failed(why)) => {
                    let why: String = crate::bridge::health::redact(&why).chars().take(160).collect();
                    tracing::warn!(key = %rt.key, error = %why, "motion: RIFE reports a failure");
                    crate::mpv::motion_trace::event("rife failed");
                    return After::Reapply(Some(rt.give_up_rife("RIFE hata verdi", mo::StopReason::FilterError(why))));
                }
            };
            if let Some(n) = &rife {
                if n.state == "working" {
                    let ticks = rt.shared.filter(|s| s.0 == n.hw_shared).map_or(0, |s| s.1.saturating_add(1));
                    if rt.shared.is_some_and(|s| s.0) && !n.hw_shared {
                        tracing::warn!("motion: RIFE lost the shared textures");
                    }
                    rt.shared = Some((n.hw_shared, ticks));
                    // Again later: a pool that is too small only runs out in playback.
                    if ticks == 0 || ticks == SHARED_AGAIN {
                        tracing::info!(hw_shared = n.hw_shared, asked = mo::rife_shares(), ticks, "motion: RIFE frame path");
                    }
                }
                tracing::debug!(state = %n.state, level = %n.level, hw_shared = n.hw_shared, made = n.made, duplicates = n.duplicates, left_out = n.left_out, frame_p95_ms = n.frame_p95_ms, "motion: rife");
            }
            tracing::debug!(dropped = ?counters.dropped, delayed = ?counters.delayed, mistimed = ?counters.extra[1], avsync = ?avsync, out_fps = cur.out_fps, making = ?making, skip = rt.gate.skip, stalled, interrupted, seeking = counters.seeking, paused_for_cache = rt.paused_for_cache, "motion: tick");
            if stalled || rt.gate.skip > 0 {
                rt.copies.interrupted();
            } else if rt.copies.tick(making) {
                tracing::warn!(key = %rt.key, "motion: RIFE stopped making new frames");
                crate::mpv::motion_trace::event("rife copies only");
                let stop = mo::StopReason::FilterError("yeni kare gelmiyor".into());
                return After::Reapply(Some(rt.give_up_rife("RIFE yeni kare üretmiyor", stop)));
            }
            let Some(g) = rt.governor.as_mut() else { return After::Nothing };
            let v = if drift && rt.playing && !rt.paused_for_cache && !counters.seeking {
                g.step()
            } else {
                let Some(v) = rt.gate.advance(stalled, WARMUP_TICKS, cur, g) else { return After::Nothing };
                v
            };
            if v != Verdict::Hold {
                crate::mpv::motion_trace::change(match v {
                    Verdict::Lower(_) => "motion lower", Verdict::Raise(_) => "motion raise",
                    Verdict::Off => "motion off", Verdict::Broken => "motion broken",
                    Verdict::Stalled => "motion stalled", _ => "motion verified",
                });
                crate::mpv::motion_trace::event(g.quality.id());
            }
            let q = g.quality;
            let automatic = g.automatic();
            let cache_now = g.worth_caching();
            if g.verified && rt.file_loaded && rt.pending_off.is_none()
                && matches!(v, Verdict::Verified | Verdict::Hold)
            {
                if let Some(ui) = rt.ctx.as_ref().and_then(|c| c.ui.upgrade()) {
                    if gpu.is_some() {
                        // GPU Motion follows the display clock, with no fixed ratio.
                        show_motion_chip(&ui, "Akıcı · GPU");
                    } else if confirmed_double(rife.as_ref(), g.source(), cur.out_fps) {
                        show_motion_chip(&ui, motion_chip_label(rt.src.reported_fps));
                    }
                }
            }
            match v {
                Verdict::Hold => {
                    if cache_now && automatic {
                        remember(rt, q, cur.out_fps);
                    }
                    After::Nothing
                }
                Verdict::Verified => {
                    if rt.plan.is_rife() {
                        RIFE_REFUSED.store(0, Ordering::Relaxed);
                    }
                    tracing::info!(out_fps = cur.out_fps, src_fps = rt.src.fps, quality = q.id(), "motion: verified");
                    After::Reapply(None)
                }
                Verdict::Stalled => {
                    tracing::warn!(out_fps = cur.out_fps, src_fps = rt.src.fps, key = %rt.key, "motion: output fps stayed zero, disabling for this file");
                    After::Reapply(Some(rt.give_up_rife("RIFE kare üretmedi", mo::StopReason::Stalled)))
                }
                Verdict::Broken => {
                    let key = rt.key.clone();
                    if gpu.is_some() || !mo::failure_is_persistent(&rt.src, cur.out_fps) {
                        tracing::info!(out_fps = cur.out_fps, src_fps = rt.src.fps, vfr = rt.src.vfr, "motion: undoubled reading not cached (VFR or partial)");
                    } else if rt.cache().record_failure(&key, q, cur.out_fps) {
                        rt.cache().save();
                    }
                    if let Some(next) = mo::next_quality_after_failure(q, rt.cache(), &key).filter(|_| automatic) {
                        tracing::warn!(out_fps = cur.out_fps, src_fps = rt.src.fps, from = q.id(), to = next.id(), key = %rt.key, "motion: output did not reach target, trying lighter quality");
                        rt.governor = Some(Governor::new(next, rt.plan.source_fps, rt.plan.target_fps));
                        After::Reapply(Some(format!("Motion: {} doğrulanamadı → {}", q.label(), next.label())))
                    } else {
                        tracing::warn!(out_fps = cur.out_fps, src_fps = rt.src.fps, key = %rt.key, "motion: output never doubled, disabling for this file");
                        After::Reapply(Some(rt.give_up_rife("RIFE kare hızını artıramadı", mo::StopReason::NoFpsGain)))
                    }
                }
                Verdict::Lower(q) => {
                    tracing::info!(quality = q.id(), dropped = cur.dropped, out_fps = cur.out_fps, "motion: stepping down");
                    After::Reapply(Some(format!("Motion: GPU yoğun → {}", q.label())))
                }
                Verdict::Raise(q) => {
                    tracing::info!(quality = q.id(), load = ?cur.render_load, "motion: restoring quality");
                    After::Reapply(None)
                }
                Verdict::Off => {
                    tracing::info!(dropped = cur.dropped, out_fps = cur.out_fps, "motion: GPU cannot keep up");
                    After::Reapply(Some(rt.give_up_rife("RIFE yetişemedi", mo::StopReason::GpuOverload)))
                }
            }
        });
        if let After::Reapply(toast) = after {
            apply_now();
            if let Some(t) = toast {
                with_ui(|ui| ui.set_toast(t.into()));
            }
        }
    });
}

/// The interpolation filter is in the chain.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// GPU Motion runs: `video::sync_interpolation` keeps the clock and the
/// interpolation it needs.
pub(crate) fn gpu_active() -> bool {
    GPU_ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn rife_active() -> bool {
    RIFE_ACTIVE.load(Ordering::Acquire)
}

/// Planned FRC output rate while the filter is in; 0 when it is not.
pub(crate) fn target_fps() -> f64 {
    if ACTIVE.load(Ordering::Acquire) { f64::from_bits(TARGET_FPS.load(Ordering::Acquire)) } else { 0.0 }
}

/// Vision's Smart governor is about to lower the picture: Motion gives way
/// first while it still has a lighter profile (or has just stepped and is
/// waiting to see the effect). `true` = Vision should hold this time.
pub(crate) fn absorb_load() -> bool {
    let stepped = RT.with_borrow_mut(|rt| {
        if rt.apply_in_flight || rt.gate.skip > 0 || rt.paused_for_cache || !rt.playing {
            return None;
        }
        let g = rt.governor.as_mut()?;
        if !g.verified {
            return None;
        }
        if g.in_cooldown() {
            return Some(false);
        }
        g.quality.lighter()?;
        match g.step() {
            Verdict::Lower(q) => Some(true).inspect(|_| tracing::info!(quality = q.id(), "motion: gives way to Vision")),
            _ => None,
        }
    });
    match stepped {
        Some(true) => {
            crate::mpv::motion_trace::change("vision requested motion lower");
            apply_now();
            true
        }
        Some(false) => true,
        None => false,
    }
}

/// A file can change both the decoder and the surface format. Discard its old
/// labelled chain before deciding the new feed at playback restart.
pub(crate) fn on_file_loaded() {
    with_ui(clear_motion_chip);
    tracing::debug!("motion: file loaded");
    let rm = RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.governor = None;
        rt.stop = None;
        rt.spare = None;
        rt.copies = mo::CopyWatch::default();
        rt.watch = mo::RifeWatch::default();
        rt.shared = None;
        rt.file_loaded = true;
        rt.paused_for_cache = false;
        rt.gate.reset();
        rt.measured_fps = 0.0;
        rt.src = Source::default();
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        let old = rt.take_applied();
        if old.is_some() {
            rt.stop_timer();
        }
        let prepared = PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let adopted = prepared.is_some();
        if let Some(p) = prepared {
            tracing::info!(filter = %p.applied.filter, target_fps = p.target_fps, "motion: on, ready before the first frame");
            set_active(Some((Backend::Rife, p.target_fps)));
            rt.applied = Some(p.applied);
        }
        mpv.map(|mpv| (mpv, old, adopted))
    });
    if let Some((mpv, old, adopted)) = rm {
        if let Some(a) = old {
            io::exec(&mpv, move |m| a.remove(m));
        }
        if adopted {
            io::exec(&mpv, crate::bridge::video::sync_interpolation);
        }
    }
}

/// The file ended: the filter, its planned rate and the governor go with it,
/// so nothing (interpolation, Vision's start tier) reads the old file's Motion.
pub(crate) fn on_end_file() {
    with_ui(clear_motion_chip);
    let rm = RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.file_loaded = false;
        rt.governor = None;
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        rt.take_applied().map(|a| {
            rt.stop_timer();
            (mpv, a)
        })
    });
    if let Some((Some(mpv), a)) = rm {
        io::exec(&mpv, move |m| a.remove(m));
    }
}

/// Pure helper for `expected()`: whether Motion can realistically activate
/// given the configured mode, already-probed caps, and known source info.
fn expected_for(s: &MotionSettings, caps: Option<&Caps>, src: &Source, stopped: bool) -> bool {
    if stopped || Mode::parse(&s.mode) == Mode::Off {
        return false;
    }
    let Some(caps) = caps else { return true };
    if s.is_gpu() {
        return caps.gpu_motion && !src.any_dolby_vision();
    }
    caps.rife_available && !src.dolby_vision
}

/// Motion is on or set to turn on at playback restart. Safe inside Motion's
/// own borrow (falls back to `active`).
#[allow(dead_code)]
pub(crate) fn expected() -> bool {
    ACTIVE.load(Ordering::Acquire)
        || RT.with(|rt| {
            rt.try_borrow().is_ok_and(|rt| {
                rt.ctx.as_ref().is_some_and(|c| {
                    expected_for(
                        &settings(&c.app),
                        rt.caps.clone().or_else(|| CAPS_PROBE.get().cloned()).as_ref(),
                        &rt.src,
                        rt.stop.is_some(),
                    )
                })
            })
        })
}

/// First frame after a load or a seek: decide with real video parameters.
pub(crate) fn on_playback_restart() {
    note_seek();
    if wants_inputs() {
        RT.with_borrow_mut(|rt| rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut()));
        apply_now();
    }
}

/// Video size/transfer changed mid-file (adaptive stream, new track); called
/// once Vision's settle timer fires.
pub(crate) fn on_inputs_changed() {
    if wants_inputs() {
        apply_now();
    }
}

/// Decoder/surface/fps metadata settled after open or changed mid-file.
pub(crate) fn on_metadata_changed() {
    if wants_inputs() {
        apply_now();
    }
}

/// Buffering started or finished: keep warmup armed and discard transient streaks.
pub(crate) fn on_paused_for_cache(paused: bool) {
    RT.with_borrow_mut(|rt| {
        rt.paused_for_cache = paused;
        rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut());
    });
}

/// Another subsystem (e.g. Fusion visual capture) reconfigured mpv's `vf` chain.
pub(crate) fn on_chain_changed() {
    RT.with_borrow_mut(|rt| {
        if rt.applied.is_some() {
            rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut());
        }
    });
}

/// Whether size/transfer changes matter to Motion (it is on or set to be).
pub(crate) fn wants_inputs() -> bool {
    RT.with_borrow(|rt| rt.applied.is_some() || rt.ctx.as_ref().is_some_and(|c| Mode::parse(&settings(&c.app).mode) != Mode::Off))
}

/// mpv logged a motion filter error: the filter has disabled itself.
pub(crate) fn on_filter_error(text: &str) {
    let handled = RT.with_borrow_mut(|rt| {
        // GPU Motion has no filter that could have failed.
        if rt.applied.as_ref().is_none_or(Applied::is_gpu) {
            return None;
        }
        tracing::warn!(error = text, key = %rt.key, "motion: filter failed");
        rt.cancel_in_flight();
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        let applied = rt.take_applied();
        let verified = rt.governor.take().is_some_and(|g| g.verified);
        // Shrinking on the GPU is an optimisation; without it Motion still
        // works, so only the next failure stops it for this file.
        if GPU_FIT_ACTIVE.load(Ordering::Relaxed) && !GPU_FIT_FAILED.swap(true, Ordering::Relaxed) {
            return Some((mpv, applied, None));
        }
        // A transient input/driver error says nothing about the next file,
        // including another file in the same resolution bucket. A prepared
        // filter fails before the first frame, with nothing planned or read.
        crate::mpv::motion_trace::event("filter error");
        let stop = mo::StopReason::FilterError(text.chars().take(160).collect());
        if !verified {
            RIFE_REFUSED.fetch_add(1, Ordering::Relaxed);
        }
        let note = if rt.plan.is_rife() {
            rt.give_up_rife("RIFE hata verdi", stop)
        } else {
            rt.spare = Some("RIFE hata verdi");
            "Motion: RIFE hata verdi".into()
        };
        Some((mpv, applied, Some(note)))
    });
    if let Some((mpv, applied, note)) = handled {
        with_ui(clear_motion_chip);
        if let (Some(mpv), Some(a)) = (mpv, applied) {
            io::exec(&mpv, move |m| a.remove(m));
        }
        apply_now();
        if let Some(note) = note {
            with_ui(|ui| ui.set_toast(note.into()));
        }
    }
}

pub(crate) fn on_playing(playing: bool) {
    RT.with_borrow_mut(|rt| {
        if rt.playing != playing {
            rt.playing = playing;
            rt.gate.mark_transient(WARMUP_TICKS, rt.governor.as_mut());
        }
        rt.sync_timer();
    });
}

/// The menu opened: refresh source metadata and measured rate.
pub(crate) fn panel_opened() {
    let ctx = RT.with_borrow_mut(|rt| {
        rt.ctx.as_ref().map(|c| (c.ui.clone(), c.mpv.clone(), c.app.clone(), rt.applied.is_none()))
    });
    let Some((ui_w, mpv, app, need_src)) = ctx else { return };
    io::call(
        &mpv,
        move |m| {
            let src = need_src.then(|| read_source(m, false, 0.0));
            let measured = m.get_num::<f64>("estimated-vf-fps", 0.0);
            (src, measured)
        },
        move |(src, measured)| {
            let Some(ui) = ui_w.upgrade() else { return };
            let s = settings(&app);
            RT.with_borrow_mut(|rt| {
                rt.measured_fps = measured;
                if let Some(src) = src {
                    if rt.applied.is_none() {
                        rt.src = src;
                        let caps = rt.caps().clone();
                        rt.key = profile_key(&s, &caps, &rt.src);
                    }
                }
                rt.push_status(&ui, &s, measured);
            });
        },
    );
}

/// Called by the panel's 1 s status refresh.
pub(crate) fn refresh_status(ui: &MainWindow, _mpv: &MpvPlayer) {
    let ctx = RT.with_borrow(|rt| rt.ctx.as_ref().map(|c| (c.mpv.clone(), c.app.clone())));
    let Some((mpv, app)) = ctx else { return };
    let ui_w = ui.as_weak();
    io::call(
        &mpv,
        |m| m.get_num::<f64>("estimated-vf-fps", 0.0),
        move |measured| {
            let Some(ui) = ui_w.upgrade() else { return };
            let s = settings(&app);
            RT.with_borrow_mut(|rt| {
                rt.measured_fps = measured;
                rt.push_status(&ui, &s, measured);
            });
        },
    );
}

#[derive(Debug, PartialEq)]
enum Switch { Apply, DeferOff, Keep }

fn switch_action(rt: &Rt, mode: Mode, mode_click: bool) -> Switch {
    // GPU Motion has nothing to tear down: it follows the click at once.
    if mode_click && rt.applied.as_ref().is_some_and(|a| !a.is_gpu()) && !rt.apply_in_flight {
        if mode == Mode::Off { return Switch::DeferOff; }
        if rt.pending_off.is_some() { return Switch::Keep; }
    }
    Switch::Apply
}

fn update(app: &Arc<AppState>, key: &str, value: &str) {
    let Ok(mode) = app.with(|s, _| {
        set_value(&mut s.motion, key, value);
        Mode::parse(&s.motion.mode)
    }) else { return };
    crate::bridge::persist::save_debounced(app);
    let apply = RT.with_borrow_mut(|rt| {
        let action = switch_action(rt, mode, key == "mode");
        rt.pending_off = None;
        if let Some(ui) = rt.ctx.as_ref().and_then(|c| c.ui.upgrade()) {
            ui.global::<MotionState>().set_mode(mode.id().into());
            if mode == Mode::Off { clear_motion_chip(&ui); }
        }
        // A quick off/on should keep the live filter, decoder and learned
        // quality instead of tearing down and warming up the same chain.
        if action == Switch::Keep { return false; }
        if action == Switch::DeferOff {
            let timer = Timer::default();
            timer.start(TimerMode::SingleShot, Duration::from_millis(300), || {
                RT.with_borrow_mut(|rt| rt.pending_off = None);
                apply_now();
            });
            rt.pending_off = Some(timer);
            return false;
        }
        rt.stop = None;
        rt.spare = None;
        RIFE_REFUSED.store(0, Ordering::Relaxed);
        rt.governor = None;
        true
    });
    if apply { apply_now(); }
}

fn set_value(m: &mut MotionSettings, key: &str, val: &str) {
    match key {
        "mode" => m.mode = Mode::parse(val).id().into(),
        "quality" => m.quality = Quality::parse(val).map_or("auto", Quality::id).into(),
        _ => {}
    }
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    RT.with_borrow_mut(|rt| rt.ctx = Some(Ctx { ui: ui.as_weak(), mpv: mpv_state.clone(), app: app_state.clone() }));
    let s = settings(app_state);
    let ms = ui.global::<MotionState>();
    ms.set_mode(Mode::parse(&s.mode).id().into());
    ms.set_quality(s.quality.as_str().into());
    ms.on_set({
        let app = app_state.clone();
        move |k, v| {
            update(&app, k.as_str(), v.as_str());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_chip_requires_generated_frames_and_double_cadence() {
        let mut report = mo::RifeStatus { state: "working".into(), ..Default::default() };
        assert!(!confirmed_double(None, 24.0, 48.0));
        assert!(!confirmed_double(Some(&report), 24.0, 48.0));
        report.made = 10;
        assert!(!confirmed_double(Some(&report), 24.0, 38.0));
        assert!(confirmed_double(Some(&report), 23.976, 47.95));
    }

    #[test]
    fn motion_chip_labels_nominal_source_rates() {
        for (fps, label) in [
            (23.976, "Akıcı · 24 → 48"), (24.0, "Akıcı · 24 → 48"),
            (25.0, "Akıcı · 25 → 50"), (29.97, "Akıcı · 30 → 60"),
            (30.0, "Akıcı · 30 → 60"), (0.0, "Akıcı · 2×"),
            (f64::NAN, "Akıcı · 2×"), (50.0, "Akıcı · 2×"),
        ] {
            assert_eq!(motion_chip_label(fps), label);
        }
    }

    #[test]
    fn release_names_tell_hdr_from_sdr() {
        assert_eq!(named_hdr("Film.2026.1080p.BluRay.DV.HDR10+.x265.mkv"), Some(true));
        assert_eq!(named_hdr("Film%202026%202160p%20SDR%20HEVC"), Some(false));
        assert_eq!(named_hdr("DVD Film 1080p x265 10bit"), None);
    }

    #[test]
    fn the_filter_is_planned_before_the_decoder() {
        let s = MotionSettings { mode: "x2".into(), ..MotionSettings::default() };
        let spare = MotionSettings { gpu: true, ..s.clone() };
        let caps = Caps { rife_available: true, gpu_motion: true, ..Caps::default() };
        let film = |w, h, fps| Source { w, h, fps, display_fps: 240.0, screen_w: 1920, screen_h: 1080, format: "nv12".into(), ..Source::default() };
        let plan = |caps: &Caps, src| early_plan(&s, caps, src, &ProfileCache::default());
        assert!(plan(&caps, film(1920, 1080, 23.976)).is_rife());
        // Shrunk on the GPU first: the decoder keeps its textures.
        assert!(plan(&caps, film(3840, 2160, 23.976)).fit.is_some());
        // A playlist that names neither rate nor size.
        assert!(plan(&caps, film(0, 0, 0.0)).filter.is_some());
        assert!(plan(&Caps::default(), film(1920, 1080, 23.976)).filter.is_none());
        assert!(plan(&caps, Source { hdr: true, ..film(3840, 2160, 23.976) }).is_rife());
        // Dolby Vision over a base picture loses its metadata first. Profile 5 has none.
        let dv = plan(&caps, Source { hdr: true, dv_profile: "8".into(), ..film(3840, 2160, 23.976) });
        assert!(dv.is_rife() && dv.strip_dv && dv.fit.is_some());
        let p5 = plan(&caps, Source { hdr: true, dolby_vision: true, dv_profile: "5".into(), ..film(3840, 2160, 23.976) });
        assert!(p5.filter.is_none() && p5.note == mo::DV5_NOTE);
        // The plan made from decoded frames is the same one, so nothing is replaced.
        for (src, hw) in [(film(1920, 1080, 23.976), "d3d11va-copy"), (film(1920, 1080, 23.976), "d3d11va"), (film(3840, 2160, 23.976), "d3d11va")] {
            for s in [&s, &spare] {
                let seen = Source { hwdec: hw.into(), format: if hw == "d3d11va" { "d3d11" } else { "nv12" }.into(), codec: "h264".into(), ..src.clone() };
                let cache = ProfileCache::default();
                let q = mo::resolve_start_quality(s, &cache, &profile_key(s, &caps, &seen)).0;
                assert_eq!(early_plan(s, &caps, src.clone(), &cache).filter, mo::plan_stopped(s, &seen, &caps, false, q, None).filter);
            }
        }
    }

    #[test]
    fn only_a_rife_that_cannot_share_leaves_the_gpu() {
        let fit = Some(mo::Fit { w: 1920, h: 1080, scale: 0.5 });
        assert!(!needs_memory(None, None, true), "1080p");
        assert!(!needs_memory(fit, fit, true), "4K shrunk by d3d11vpp");
        assert!(needs_memory(fit, None, true), "4K shrunk by the filter");
        assert!(needs_memory(None, None, false), "sharing is off");
        assert!(!needs_memory(fit, fit, false), "the filter downloads the shrunk frame itself");
    }

    #[test]
    fn motion_panel_rounds_only_the_summary_and_keeps_the_actual_target() {
        assert_eq!(rate_summary(23.976, 47.952), "24 → 48 fps");
        assert_eq!(rate_summary(25.0, 50.0), "25 → 50 fps");
        assert_eq!(rate_summary(29.97, 59.94), "30 → 60 fps");
        assert_eq!(rate_summary(23.976, 59.94), "24 → 60 fps");
        assert_eq!(rate_label(47.952), "47.952 fps");
        assert!(rate_summary(0.0, 60.0).is_empty());
        assert!(rate_summary(24.0, f64::NAN).is_empty());
    }

    #[test]
    fn op1010_fps_labels() {
        assert_eq!(rate_label(23.976), "23.976 fps");
        assert_eq!(rate_label(60.0), "60 fps");
        for missing in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(rate_label(missing), "—");
        }
    }

    #[test]
    fn motion_quick_toggle_keeps_only_a_stable_live_filter() {
        let mut rt = Rt::default();
        let on = Mode::parse("x2");
        assert_eq!(switch_action(&rt, Mode::Off, true), Switch::Apply);
        rt.applied = Some(Applied { filter: "gpu:balanced".into(), installed: None });
        assert_eq!(switch_action(&rt, Mode::Off, true), Switch::Apply, "nothing to keep warm");
        rt.applied = Some(Applied { filter: "rife:4.25-lite".into(), installed: None });
        assert_eq!(switch_action(&rt, Mode::Off, true), Switch::DeferOff);
        rt.pending_off = Some(Timer::default());
        assert_eq!(switch_action(&rt, on, true), Switch::Keep);
        assert_eq!(switch_action(&rt, on, false), Switch::Apply);
        rt.apply_in_flight = true;
        assert_eq!(switch_action(&rt, on, true), Switch::Apply);
        rt.cancel_in_flight();
        assert!(rt.pending_off.is_none());
    }

    #[test]
    fn choices_are_normalised() {
        let mut m = MotionSettings::default();
        for legacy in ["auto", "60", "120", "x2"] {
            set_value(&mut m, "mode", legacy);
            assert_eq!(m.mode, "x2", "{legacy}");
        }
        set_value(&mut m, "mode", "nonsense");
        assert_eq!(m.mode, "off");
        set_value(&mut m, "quality", "performance");
        assert_eq!(m.quality, "performance");
        set_value(&mut m, "quality", "auto");
        assert_eq!(m.quality, "auto");
        // There is no engine to choose any more.
        let before = m.clone();
        set_value(&mut m, "engine", "gpu");
        assert_eq!(m, before);
    }

    #[test]
    fn the_base_picture_is_taken_before_the_downscale() {
        let fit = Some(mo::Fit { w: 1920, h: 1080, scale: 0.5 });
        assert_eq!(chain("v", None, false), "@kmotion:v");
        assert_eq!(chain("v", fit, false), "@kmotionup:d3d11vpp=scale=0.5,@kmotion:v");
        assert_eq!(chain("v", fit, true), "@kmotiondv:format=dolbyvision=no,@kmotionup:d3d11vpp=scale=0.5,@kmotion:v");
    }

    #[test]
    fn rife_hands_over_only_where_the_spare_engine_can_run() {
        let caps = Caps { rife_available: true, gpu_motion: true, ..Caps::default() };
        let film = Source { w: 1920, h: 1080, fps: 23.976, display_fps: 240.0, format: "nv12".into(), ..Source::default() };
        let rt = |caps: Caps, src: Source| {
            let plan = early_plan(&MotionSettings { mode: "x2".into(), ..MotionSettings::default() }, &caps, src.clone(), &ProfileCache::default());
            assert!(plan.is_rife());
            Rt { caps: Some(caps), src, plan, ..Rt::default() }
        };
        let mut on = rt(caps.clone(), film.clone());
        let toast = on.give_up_rife("RIFE hata verdi", mo::StopReason::NoFpsGain);
        assert!(on.spare.is_some() && on.stop.is_none() && toast.contains("yedek motor"), "{toast}");
        // Dolby Vision, or a libmpv without it: the film as it is.
        for mut on in [rt(caps.clone(), Source { dv_profile: "8".into(), ..film.clone() }), rt(Caps { gpu_motion: false, ..caps }, film)] {
            let toast = on.give_up_rife("RIFE hata verdi", mo::StopReason::NoFpsGain);
            assert!(on.spare.is_none() && on.stop == Some(mo::StopReason::NoFpsGain) && !toast.contains("yedek"), "{toast}");
        }
    }

    /// The real libmpv, without a video or a GPU: the probe tells a filter and
    /// its options apart from unknown ones, and leaves nothing behind.
    #[test]
    fn the_probe_asks_libmpv_for_the_filter() {
        let Ok(m) = MpvPlayer::headless_for_test(&[("vo", "null"), ("idle", "yes")]) else { return };
        let before = m.get_property_string("vf").unwrap_or_default();
        assert!(has_filter(&m, "format=dolbyvision=no"));
        assert!(!has_filter(&m, "format=factor=2") && !has_filter(&m, "nosuchfilter=factor=2"));
        assert_eq!(m.get_property_string("vf").unwrap_or_default(), before);
    }

    /// How libmpv hands over a filter's metadata: one JSON object of texts.
    #[test]
    fn filter_metadata_is_one_object_of_texts() {
        let Ok(m) = MpvPlayer::headless_for_test(&[("vo", "null"), ("ao", "null"), ("idle", "yes"), ("hwdec", "no")]) else { return };
        m.command(&["vf", "add", "@kmotion:lavfi=[signalstats]"]).unwrap();
        m.command(&["loadfile", "av://lavfi:testsrc=size=64x64:rate=24:duration=5"]).unwrap();
        let text = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            m.get_property_string(METADATA).ok().filter(|t| t.len() > 2)
        });
        let text = text.expect("metadata of a running filter");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(v.as_object().is_some_and(|o| !o.is_empty() && o.values().all(serde_json::Value::is_string)), "{text}");
        assert!(mo::RifeStatus::parse(&text).is_none(), "not RIFE's");
    }

    /// `active()` is read from inside `RT` borrows (`Rt::apply` →
    /// `video::sync_interpolation`); it must not touch `RT` (9431ca9 panic).
    #[test]
    fn active_is_readable_inside_rt_borrow() {
        RT.with_borrow_mut(|rt| {
            rt.applied = Some(Applied { filter: "rife:4.25-lite".into(), installed: None });
            ACTIVE.store(true, Ordering::Release);
            assert!(active());
            assert!(rt.take_applied().is_some());
            assert!(!active());
        });
    }

    #[test]
    fn expected_for_checks_the_engine_and_dolby_vision() {
        let rife = Caps { vendor: 0x1002, gpu: "RX".into(), rife_available: true, ..Caps::default() };
        let gpu = Caps { gpu_motion: true, rife_available: false, ..rife.clone() };
        let s24 = Source { fps: 23.976, w: 1920, h: 1080, ..Source::default() };
        let dv = Source { hdr: true, dolby_vision: true, ..s24.clone() };

        let off = MotionSettings::default();
        let x2 = MotionSettings { mode: "x2".into(), ..off.clone() };
        assert!(expected_for(&x2, Some(&rife), &s24, false));
        assert!(!expected_for(&off, Some(&rife), &s24, false));
        assert!(!expected_for(&x2, Some(&rife), &s24, true));
        assert!(!expected_for(&x2, Some(&gpu), &s24, false));
        assert!(!expected_for(&x2, Some(&rife), &dv, false));
        assert!(expected_for(&x2, Some(&rife), &Source { hdr: true, ..s24.clone() }, false));
        // Profile 8 has a base picture for RIFE, none for the spare engine.
        let dv8 = Source { hdr: true, dv_profile: "8".into(), ..s24.clone() };
        assert!(expected_for(&x2, Some(&rife), &dv8, false));
        let x2 = MotionSettings { gpu: true, ..x2 };
        assert!(expected_for(&x2, Some(&gpu), &s24, false));
        assert!(!expected_for(&x2, Some(&gpu), &dv, false) && !expected_for(&x2, Some(&gpu), &dv8, false));
        assert!(!expected_for(&x2, Some(&rife), &s24, false));
    }

    #[test]
    fn a_file_opened_for_gpu_motion_keeps_its_decoder() {
        let s = MotionSettings { mode: "x2".into(), gpu: true, ..MotionSettings::default() };
        let caps = Caps { gpu_motion: true, rife_available: true, ..Caps::default() };
        let film = Source { w: 1920, h: 1080, fps: 23.976, display_fps: 240.0, format: "nv12".into(), ..Source::default() };
        let p = early_plan(&s, &caps, film, &ProfileCache::default());
        // `before_decoder` changes `hwdec` and adds a filter only for RIFE.
        assert!(p.is_gpu() && !p.is_rife());
        assert!(Backend::of(&p) == Backend::Gpu);
    }

    /// The real libmpv: only the presentation properties move, and they go back.
    #[test]
    fn gpu_motion_leaves_the_decoder_and_the_filter_chain_alone() {
        let Ok(m) = MpvPlayer::headless_for_test(&[("vo", "null"), ("idle", "yes"), ("hwdec", "auto-safe"), ("hr-seek", "yes")]) else {
            return;
        };
        let s = |k: &str| m.get_property_string(k).unwrap_or_default();
        let untouched = || [s("hwdec"), s("vf"), s("hr-seek"), s("hr-seek-framedrop")];
        let before = untouched();
        let pacing = || [s("interpolation-threshold"), s("tscale"), s("interpolation-preserve")];
        let same = |got: &str, v: &str| got == v || got.parse::<f64>().is_ok_and(|n| Some(n) == v.parse().ok());
        assert!(has_gpu_motion(&m), "the pinned libmpv has it");
        for q in [Quality::Quality, Quality::Performance, Quality::Balanced] {
            assert!(gpu_motion_on(&m, q));
            assert_eq!((s("video-sync").as_str(), s("interpolation").as_str()), ("display-resample", "motion"));
            // An option written twice holds its last value.
            let last: std::collections::HashMap<_, _> = mo::gpu_motion_options(q).into_iter().collect();
            for (k, v) in last {
                assert!(same(&s(k), v), "{q:?} {k}={}", s(k));
            }
            let [threshold, tscale, preserve] = pacing();
            assert!(same(&threshold, "-1") && tscale == "mitchell" && preserve == "yes", "{:?}", pacing());
        }
        // The conflict: `sync_interpolation` runs on every resize, fullscreen
        // and rate change. On its own rules it writes "yes"/"no" and, windowed
        // 4K, "audio"; under GPU Motion it only puts the pair back.
        set_active(Some((Backend::Gpu, 240.0)));
        for (sync, interpolation) in [("audio", "no"), ("display-resample", "yes"), ("display-resample", "motion")] {
            m.set::<&str>("video-sync", sync).unwrap();
            m.set::<&str>("interpolation", interpolation).unwrap();
            crate::bridge::video::sync_interpolation(&m);
            assert_eq!((s("video-sync").as_str(), s("interpolation").as_str()), ("display-resample", "motion"));
        }
        assert!(target_fps() == 0.0, "the shown rate is not a filter rate");
        set_active(None);
        gpu_motion_off(&m);
        // Off, the old rules decide again and never pick "motion".
        crate::bridge::video::sync_interpolation(&m);
        assert_eq!(s("interpolation"), "no");
        let [threshold, tscale, preserve] = pacing();
        assert!(same(&threshold, "0.01") && tscale == "oversample" && preserve == "yes", "{:?}", pacing());
        assert_eq!(untouched(), before);
    }
}

#[cfg(test)]
mod avsync_guard_tests {
    use super::*;

    #[test]
    fn seek_grace_blocks_guard_and_clears_streak() {
        AVSYNC_BAD_TICKS.store(2, Ordering::Relaxed);
        AVSYNC_COOLDOWN.store(0, Ordering::Relaxed);
        note_seek();
        assert_eq!(AVSYNC_BAD_TICKS.load(Ordering::Relaxed), 0);
        assert!(AVSYNC_COOLDOWN.load(Ordering::Relaxed) >= 6);
        // A longer running cooldown is never shortened by a seek.
        AVSYNC_COOLDOWN.store(8, Ordering::Relaxed);
        note_seek();
        assert_eq!(AVSYNC_COOLDOWN.load(Ordering::Relaxed), 8);
        AVSYNC_COOLDOWN.store(0, Ordering::Relaxed);
    }

    #[test]
    fn hr_seek_and_framedrop_saved_and_restored() {
        let Ok(m) = MpvPlayer::headless_for_test(&[("vo", "null"), ("idle", "yes"), ("hr-seek", "yes"), ("hr-seek-framedrop", "yes")]) else {
            return;
        };
        switch_seek_for_filter(&m);
        assert_eq!(m.get_property_string("hr-seek").as_deref().ok(), Some("no"));
        assert_eq!(m.get_property_string("hr-seek-framedrop").as_deref().ok(), Some("no"));
        // A second switch must not overwrite the saved originals.
        switch_seek_for_filter(&m);
        restore_seek_after_filter(&m);
        assert_eq!(m.get_property_string("hr-seek").as_deref().ok(), Some("yes"));
        assert_eq!(m.get_property_string("hr-seek-framedrop").as_deref().ok(), Some("yes"));
    }

    #[test]
    fn verdict_needs_three_ticks_above_040_or_025_after_add() {
        assert_eq!(avsync_verdict(0.03, 0, 0), (0, None));
        assert_eq!(avsync_verdict(0.05, 0, 0), (1, None));
        assert_eq!(avsync_verdict(0.05, 2, 0), (0, Some("motion avsync resync drift")));
        assert_eq!(avsync_verdict(-0.05, 1, 0), (2, None));
        assert_eq!(avsync_verdict(0.03, 2, 3), (0, Some("motion avsync resync after-add")));
        assert_eq!(avsync_verdict(0.01, 2, 3), (0, None));
        assert_eq!(avsync_verdict(f64::NAN, 2, 3), (0, None));
    }
}
