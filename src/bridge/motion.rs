//! Motion on the UI thread: turns `services::motion`'s Open-SVPFlow 2× plans
//! into mpv state.
//!
//! The filter goes in and out as a labelled `vf` entry (`@kmotion`), so
//! switching never reloads the file and no other filter is touched. Frames keep
//! their source timestamps, so audio, subtitles, SmartSkip and the timeline see
//! the film's own clock.
//!
//! With Motion off, playback starts no interpolation or governor. Opening the
//! Vision panel refreshes capabilities and status. While Motion runs, the
//! governor samples every 2 s and only while playing.
//!
//! All blocking libmpv property reads/writes and filter commands are dispatched
//! to `crate::mpv::io` (FIFO `mpv-io` worker) so the UI/render thread never
//! stalls on `vo_libmpv`.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use slint::{ComponentHandle, Timer, TimerMode};

use crate::mpv::io;
use crate::mpv::player::MpvPlayer;
use crate::services::motion::{
    self as mo, Caps, Governor, Mode, MotionSettings, Plan, ProfileCache, Quality, Sample, Source, SvpRate, Verdict,
};
use crate::services::video::VideoService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, MotionState};

const LABEL: &str = "@kmotion";
/// GPU downscale to the screen's size in front of `LABEL`.
const SIZE_LABEL: &str = "@kmotionup";
const TICK_EVERY: Duration = Duration::from_secs(2);
/// Open-SVPFlow's first frames wait for OpenCL/Python warmup: give it three
/// ticks before low-output readings count against it.
const SVP_WARMUP_TICKS: u32 = 3;

struct Ctx {
    ui: slint::Weak<MainWindow>,
    mpv: Arc<MpvState>,
    app: Arc<AppState>,
}

#[derive(Clone, PartialEq)]
struct Applied {
    filter: String,
    svp_script: Option<PathBuf>,
}

#[derive(Default)]
struct Rt {
    ctx: Option<Ctx>,
    caps: Option<Caps>,
    cache: Option<ProfileCache>,
    /// Filter currently set on mpv (and any generated `.vpy` script to clean up).
    applied: Option<Applied>,
    plan: Plan,
    src: Source,
    key: String,
    governor: Option<Governor>,
    /// FILE_LOADED seen for the current open. Before it, source props are partial
    /// and file-loaded would tear the Open-SVPFlow chain (and hwdec) down again.
    file_loaded: bool,
    /// Why Motion was stopped for this file (None = running).
    stop: Option<mo::StopReason>,
    rife_fallback: bool,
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
/// True while the active Motion filter is Open-SVPFlow (VapourSynth).
static OPEN_SVPFLOW_ACTIVE: AtomicBool = AtomicBool::new(false);
// Follow the installed filter, including per-file fallback, not the saved engine.
static RIFE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Planned FRC output rate while the filter is in (0 otherwise), stored as
/// `f64::to_bits` so `video::sync_interpolation` on `mpv-io` sees it before
/// `estimated-vf-fps` catches up (4.3).
static TARGET_FPS: AtomicU64 = AtomicU64::new(0);
/// Original `hwdec` value saved before switching to `auto-copy` for Open-SVPFlow,
/// accessed only on the FIFO `mpv-io` worker thread.
static SAVED_HWDEC: Mutex<Option<String>> = Mutex::new(None);
/// Consecutive ticks with `|avsync| > AVSYNC_LIMIT_S` under Open-SVPFlow.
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

fn set_active_target(active: bool, target_fps: f64, open_svpflow: bool, rife: bool) {
    RIFE_ACTIVE.store(active && rife, Ordering::Release);
    TARGET_FPS.store(if active { target_fps.to_bits() } else { 0 }, Ordering::Release);
    OPEN_SVPFLOW_ACTIVE.store(active && open_svpflow, Ordering::Release);
    ACTIVE.store(active, Ordering::Release);
}

/// Under Open-SVPFlow a persistent `|avsync|` above the limit (after a live
/// `vf add`/`vf remove`) is cleared with an exact seek to the current position,
/// which re-aligns video PTS to the audio clock.
fn svp_avsync_guard(m: &MpvPlayer, avsync: Option<f64>, adaptive_rife: bool) -> bool {
    if !OPEN_SVPFLOW_ACTIVE.load(Ordering::Acquire) {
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

/// Original `hr-seek` / `hr-seek-framedrop` saved while Open-SVPFlow is active
/// (io worker thread only). Keyframe seeks + no framedrop keep the VapourSynth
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

fn switch_seek_for_svp(mpv: &MpvPlayer) {
    save_and_set_no(mpv, "hr-seek", &SAVED_HR_SEEK);
    save_and_set_no(mpv, "hr-seek-framedrop", &SAVED_HR_SEEK_FRAMEDROP);
    crate::mpv::motion_trace::change("motion hr-seek=no hr-seek-framedrop=no");
}

fn restore_seek_after_svp(mpv: &MpvPlayer) {
    let a = restore_saved(mpv, "hr-seek", &SAVED_HR_SEEK);
    let b = restore_saved(mpv, "hr-seek-framedrop", &SAVED_HR_SEEK_FRAMEDROP);
    if a || b {
        crate::mpv::motion_trace::change("motion hr-seek restore");
    }
}

/// The GPU rejected the downscale before the copy: shrink in the script instead.
static GPU_FIT_FAILED: AtomicBool = AtomicBool::new(false);
/// `SIZE_LABEL` is in the chain.
static GPU_FIT_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether the decoder's frames are D3D11 textures, so the downscale can run
/// before the copy to system memory. Leaves a copy-back mode set by Motion.
fn gpu_frames(mpv: &MpvPlayer) -> bool {
    if GPU_FIT_FAILED.load(Ordering::Relaxed) {
        return false;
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

fn switch_hwdec_for_svp(mpv: &MpvPlayer) {
    let mut guard = SAVED_HWDEC.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_some() {
        return;
    }
    let cur = mpv.get_property_string("hwdec").unwrap_or_default();
    if !cur.is_empty()
        && cur != "no"
        && !cur.contains("copy")
        && mpv.set::<&str>("hwdec", "auto-copy").is_ok()
    {
        *guard = Some(cur);
        crate::mpv::motion_trace::change("motion hwdec auto-copy");
        tracing::info!("motion: hwdec switched to auto-copy for Open-SVPFlow");
    }
}

/// After `hwdec=auto-copy`, mpv re-inits the decoder; adding the VapourSynth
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

fn restore_hwdec_after_svp(mpv: &MpvPlayer) {
    restore_seek_after_svp(mpv);
    restore_hwdec(mpv);
}

/// `true` when a copy-back mode set by Motion was undone.
fn restore_hwdec(mpv: &MpvPlayer) -> bool {
    let saved = SAVED_HWDEC.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(orig) = saved {
        if mpv.set::<&str>("hwdec", &orig).is_ok() {
            crate::mpv::motion_trace::change("motion hwdec restore");
            tracing::info!(hwdec = %orig, "motion: hwdec restored");
            return true;
        }
    }
    false
}

fn write_svp_script(seq: u64, quality: Quality, rate: SvpRate, rife_fps: Option<f64>, shrink: Option<mo::Fit>) -> Result<PathBuf, std::io::Error> {
    let dir = crate::brand::data_dir().join("motion");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("open-svpflow-{}-{seq}.vpy", std::process::id()));
    let script = if let Some(fps) = rife_fps {
        let dll = crate::mpv::ffi::rife_path().ok_or_else(|| std::io::Error::other("RIFE modeli veya DLL doğrulanamadı"))?;
        mo::rife_script(&dll, fps, quality, shrink)
    } else { mo::svp_script(quality, rate, shrink) };
    std::fs::write(&path, script)?;
    Ok(path)
}

fn remove_svp_script(path: Option<PathBuf>) {
    if let Some(p) = path {
        let _ = std::fs::remove_file(p);
    }
}

fn probe_caps() -> Caps {
    let c = mo::probe();
    tracing::info!(
        gpu = %c.gpu,
        vendor = format!("{:04x}", c.vendor),
        open_svpflow = c.open_svpflow_available,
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
                let _ = CAPS_PROBE.set(caps);
                return Ok(player);
            }
            caps.issue = Some("AMD ekran kartı seçilemedi, standart oynatma kullanılıyor".into());
        }
        // Default D3D11 can choose the Intel GPU. Never label it as the discrete GPU.
        caps.gpu.clear();
    }
    let _ = CAPS_PROBE.set(caps);
    MpvPlayer::new(window)
}

fn profile_key(s: &MotionSettings, caps: &Caps, src: &Source) -> String {
    let key = mo::cache_key(caps, src);
    if s.engine == "rife" && !src.hdr { format!("rife-425:{key}") } else { key }
}

fn settings(app: &AppState) -> MotionSettings {
    app.with(|s, _| s.motion.clone()).unwrap_or_default()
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
        // Only Profile 5 (IPTPQc2) lacks a usable HDR10/SDR base picture;
        // Profiles 7/8 carry a standard base layer that Open-SVPFlow can process.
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
/// naming it, which would read as the filter failing. Also cleans up any
/// temporary Open-SVPFlow `.vpy` file and restores `hwdec` when needed.
fn remove_filters(mpv: &MpvPlayer, svp_script: Option<PathBuf>, restore_hwdec: bool) {
    let labels = if GPU_FIT_ACTIVE.swap(false, Ordering::Relaxed) { format!("{SIZE_LABEL},{LABEL}") } else { LABEL.to_owned() };
    let removed = mpv.command(&["vf", "remove", &labels]).is_ok();
    crate::mpv::motion_trace::change(if removed { "motion vf remove" } else { "motion vf remove failed" });
    remove_svp_script(svp_script);
    if restore_hwdec {
        restore_hwdec_after_svp(mpv);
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
        set_active_target(false, 0.0, false, false);
        self.applied.take()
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
            set_active_target(true, self.plan.target_fps, self.plan.is_open_svpflow(), self.plan.is_rife());
            match &mut self.governor {
                Some(g) if g.quality == q => {
                    if (g.target() - self.plan.target_fps).abs() > 0.5
                        || (g.source() - self.plan.source_fps).abs() > 0.5
                    {
                        tracing::info!(from = g.target(), to = self.plan.target_fps, "motion: target changed");
                        g.set_rates(self.plan.source_fps, self.plan.target_fps);
                        self.gate.mark_transient(SVP_WARMUP_TICKS, None);
                        // `apply_after_read`'s `Step::Done` syncs interpolation next.
                    }
                }
                g => {
                    tracing::debug!(quality = q.id(), had = g.is_some(), src = self.plan.source_fps, target = self.plan.target_fps, "motion: governor (re)start");
                    *g = Some(Governor::for_plan(q, self.plan.source_fps, self.plan.target_fps, s));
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
        ms.set_rife(s.engine == "rife");
        ms.set_mode(Mode::parse(&s.mode).id().into());
        ms.set_quality(s.quality.as_str().into());
        let caps_ref = self.caps.as_ref().or_else(|| CAPS_PROBE.get());
        let svp_ok = caps_ref.is_some_and(|c| c.open_svpflow_available);
        ms.set_svp_ok(svp_ok);
        ms.set_svp_status(if caps_ref.is_some() && !svp_ok {
            "Open-SVPFlow çalışma zamanı (media/vapoursynth) bulunamadı".into()
        } else {
            "".into()
        });
        ms.set_gpu(caps_ref.map(|c| c.gpu.trim()).filter(|g| !g.is_empty()).unwrap_or("—").into());
        let known = caps_ref.is_some() && self.src.known();
        let w2 = if !known {
            String::new()
        } else {
            let caps = caps_ref.cloned().unwrap_or_default();
            let svp_failed = self.cache.as_ref().is_some_and(|c| {
                let svp_key = profile_key(s, &caps, &self.src);
                mo::resolve_start_quality(s, &self.src, c, &svp_key).1
            });
            match mo::open_svpflow_backend(&self.src, &caps, svp_failed)
                .and_then(|_| mo::mode_allowed_for(Mode::X2, &self.src))
            {
                Ok(()) => String::new(),
                Err(e) => e,
            }
        };
        // Nothing playing yet: choice can be saved; it is checked against the
        // video once there is one.
        ms.set_x2_ok(!known || w2.is_empty());
        ms.set_x2_why(w2.into());

        let active = self.applied.is_some();
        ms.set_active(active);
        ms.set_source(rate_label(self.src.reported_fps).into());
        ms.set_target(if active { rate_label(self.plan.target_fps) } else { "Orijinal".into() }.into());
        ms.set_measured(rate_label(measured).into());
        let backend = match (&self.governor, active) {
            (Some(g), true) => format!("{} · {}", if self.plan.is_rife() { "RIFE Vulkan" } else { "Open-SVPFlow" }, g.quality.label()),
            _ => "—".into(),
        };
        ms.set_backend(backend.into());
        ms.set_verified(active && self.governor.as_ref().is_some_and(|g| g.verified));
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
        let off = Mode::parse(&s.mode) == Mode::Off;
        if off && rt.applied.is_none() {
            // Off and nothing set: touch nothing, probe nothing, skip FFI unless panel is open.
            rt.plan = Plan::default();
            rt.stop_timer();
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
        Write {
            remove_prev: Option<Option<PathBuf>>,
            want: Option<(String, Quality, SvpRate, Option<mo::Fit>)>,
            target_fps: f64,
        },
    }

    let step = RT.with_borrow_mut(|rt| {
        if rt.apply_seq != seq {
            return Step::Drop;
        }
        // A monitor change can reset the display clock and drop a frame
        // without replacing the filter. Don't charge that to GPU pressure.
        if rt.applied.is_some() && (rt.src.display_fps - src.display_fps).abs() > 1.0 {
            rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut());
        }
        rt.measured_fps = measured;
        rt.src = src;
        let mut s = s.clone();
        if rt.rife_fallback {
            s.engine.clear();
        }
        let caps = rt.caps().clone();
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
            None => {
                let src = rt.src.clone();
                mo::resolve_start_quality(&s, &src, rt.cache(), &key)
            }
        };
        let prev_note = std::mem::take(&mut rt.plan.note);
        rt.plan = mo::plan_stopped(&s, &rt.src, &caps, failed, start, rt.stop.as_ref());
        if rt.rife_fallback && rt.plan.filter.is_some() {
            rt.plan.note = "RIFE yetişemediği için bu videoda Open-SVPFlow kullanılıyor".into();
        }
        if !rt.file_loaded && rt.plan.svp_rate.is_some() {
            rt.plan = mo::Plan { note: "Dosya yükleniyor".into(), ..mo::Plan::default() };
        }
        if rt.applied.is_none() && rt.plan.filter.is_none() && rt.plan.note != prev_note {
            // Never on, so the transition log below stays silent: say why.
            tracing::info!(note = %rt.plan.note, src_fps = rt.src.fps, h = rt.src.h, hwdec = %rt.src.hwdec, format = %rt.src.format, dv = rt.src.dolby_vision, dv_profile = %rt.src.dv_profile, colormatrix = %rt.src.colormatrix, colorlevels = %rt.src.colorlevels, interlaced = rt.src.interlaced, codec = %rt.src.codec, vfr = rt.src.vfr, "motion: not started");
        }

        let want = rt.plan.filter.as_ref().zip(rt.plan.svp_rate).map(|(f, r)| {
            (f, rt.plan.quality.unwrap_or(Quality::Balanced), r, rt.plan.fit)
        });
        let cur = rt.applied.as_ref().map(|a| &a.filter);
        if want.as_ref().map(|(f, ..)| *f) != cur {
            Step::Write {
                remove_prev: rt.applied.as_ref().map(|a| a.svp_script.clone()),
                want: want.map(|(f, q, r, fit)| (f.clone(), q, r, fit)),
                target_fps: rt.plan.target_fps,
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
                io::exec(&mpv, crate::bridge::video::sync_interpolation);
            }
        }
        Step::Write { remove_prev, want, target_fps } => {
            let want_for_worker = want.clone();
            let rife_fps = want.as_ref().filter(|(f, ..)| f.starts_with("rife:"))
                .map(|_| RT.with_borrow(|rt| rt.plan.source_fps));
            io::call(
                &mpv,
                move |m| {
                    let want_svp = want_for_worker.is_some();
                    let fresh = remove_prev.is_none();
                    if let Some(prev_script) = remove_prev {
                        // Keep `auto-copy` hwdec if we are replacing one Open-SVPFlow config with another.
                        remove_filters(m, prev_script, !want_svp);
                    } else if !want_svp {
                        restore_hwdec_after_svp(m);
                    }
                    let (add_ok, script_path) = if let Some((_, quality, rate, fit)) = want_for_worker {
                        switch_seek_for_svp(m);
                        // Shrink on the GPU, before the frames are copied out of it.
                        let on_gpu = fit.filter(|_| gpu_frames(m));
                        if on_gpu.is_none() {
                            switch_hwdec_for_svp(m);
                            wait_copyback(m);
                        }
                        match write_svp_script(seq, quality, rate, rife_fps, fit.filter(|_| on_gpu.is_none())) {
                            Ok(path) => {
                                let vf = mo::motion_vf_string(&path.to_string_lossy(), rife_fps.is_some());
                                let size = on_gpu.map_or_else(String::new, |f| format!("{SIZE_LABEL}:d3d11vpp=scale={},", f.scale));
                                let add_ok = m.command(&["vf", "add", &format!("{size}{LABEL}:{vf}")]).is_ok();
                                GPU_FIT_ACTIVE.store(add_ok && on_gpu.is_some(), Ordering::Relaxed);
                                if !add_ok && on_gpu.is_some() {
                                    GPU_FIT_FAILED.store(true, Ordering::Relaxed);
                                }
                                // The copy-back switch restarts the decoder with an exact
                                // refresh seek. This path keeps the decoder, so the clock
                                // runs on while the script loads and frames arrive late.
                                if add_ok && on_gpu.is_some() && fresh {
                                    let _ = m.command(&["seek", "0", "relative+exact"]);
                                }
                                tracing::info!(size = ?fit.map(|f| (f.w, f.h)), gpu = on_gpu.is_some(), "motion: working size");
                                crate::mpv::motion_trace::change(if add_ok {
                                    "motion svp vf add"
                                } else {
                                    "motion svp vf add failed"
                                });
                                if add_ok {
                                    // Drift samples before the decoder/filter restart
                                    // cannot justify a seek on the new timeline.
                                    AVSYNC_BAD_TICKS.store(0, Ordering::Relaxed);
                                    AVSYNC_COOLDOWN.store(0, Ordering::Relaxed);
                                    AVSYNC_ADD_WATCH.store(AVSYNC_ADD_WATCH_TICKS, Ordering::Relaxed);
                                }
                                if !add_ok {
                                    remove_svp_script(Some(path));
                                    restore_hwdec_after_svp(m);
                                    (false, None)
                                } else {
                                    (true, Some(path))
                                }
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "motion: failed to write Open-SVPFlow script");
                                restore_hwdec_after_svp(m);
                                (false, None)
                            }
                        }
                    } else {
                        (false, None)
                    };
                    // Publish target rate before `sync_interpolation` reads it on this thread.
                    if want_for_worker.is_some() && add_ok {
                        set_active_target(true, target_fps, true, rife_fps.is_some());
                    } else {
                        set_active_target(false, 0.0, false, false);
                    }
                    crate::bridge::video::sync_interpolation(m);
                    (add_ok, script_path)
                },
                move |(add_ok, script_path)| {
                    let applied = want.map(|(filter, ..)| Applied { filter, svp_script: script_path });
                    apply_after_write(seq, applied, add_ok);
                },
            );
        }
    }
}

fn apply_after_write(seq: u64, want: Option<Applied>, add_ok: bool) {
    let Some((ui, mpv, app)) = get_ctx() else { return };
    let s = settings(&app);

    let (stale, rerun) = RT.with_borrow_mut(|rt| {
        if rt.apply_seq != seq {
            return (true, false);
        }
        let _ = rt.take_applied();
        if let Some(ref applied) = want {
            if add_ok {
                rt.applied = Some(applied.clone());
                set_active_target(true, rt.plan.target_fps, rt.plan.is_open_svpflow(), rt.plan.is_rife());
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
            } else {
                tracing::warn!(filter = %applied.filter, "motion: mpv refused the filter");
                let note = "Motion: Ara kare üretimi başlatılamadı, orijinal kare hızı";
                ui.set_toast(note.into());
                rt.plan = Plan { note: note.into(), ..Plan::default() };
            }
        } else {
            tracing::info!(note = %rt.plan.note, "motion: off");
        }
        rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut());
        crate::bridge::vision::on_motion_changed();
        (false, rt.finish_apply(&ui, &s))
    });

    if stale {
        // File ended or reset while the filter write was in flight: clean up any
        // filter that was just added so it cannot leak into the next file.
        if add_ok {
            if let Some(applied) = want {
                set_active_target(false, 0.0, false, false);
                io::exec(&mpv, move |m| remove_filters(m, applied.svp_script, true));
            }
        } else if let Some(applied) = want {
            remove_svp_script(applied.svp_script);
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
        Some((mpv, rt.apply_seq, check_recovery, adaptive_rife))
    });
    let Some((mpv, seq, check_recovery, adaptive_rife)) = request else { return };

    // Buffering, seeking or paused: the counters say nothing about the GPU.
    // Counters are shared with `bridge::vision` via a 150 ms cache.
    io::call(&mpv, move |m| {
        let (cur, counters) = read_sample(m, check_recovery);
        let avsync = m.get::<f64>("avsync").ok();
        let drift = svp_avsync_guard(m, avsync, adaptive_rife);
        (cur, counters, avsync, drift)
    }, move |(cur, counters, avsync, drift)| {
        enum After {
            Nothing,
            Reapply(Option<String>),
        }
        let after = RT.with_borrow_mut(|rt| {
            rt.tick_in_flight = false;
            if rt.apply_seq != seq {
                return After::Nothing;
            }
            rt.measured_fps = cur.out_fps;
            let interrupted = rt.interval.interrupted_for_motion(counters);
            // A positive verification check needs only the filter rate. Never
            // cache or change quality on incomplete/contaminated counters.
            let verifying = rt.governor.as_ref().is_some_and(|g| !g.verified && cur.out_fps > g.verify_threshold());
            let stalled = !rt.playing || rt.paused_for_cache || counters.seeking || (interrupted && !verifying);
            tracing::debug!(dropped = ?counters.dropped, delayed = ?counters.delayed, mistimed = ?counters.extra[1], avsync = ?avsync, out_fps = cur.out_fps, skip = rt.gate.skip, stalled, interrupted, seeking = counters.seeking, paused_for_cache = rt.paused_for_cache, "motion: tick");
            let Some(g) = rt.governor.as_mut() else { return After::Nothing };
            let v = if drift && rt.playing && !rt.paused_for_cache && !counters.seeking {
                g.step()
            } else {
                let Some(v) = rt.gate.advance(stalled, SVP_WARMUP_TICKS, cur, g) else { return After::Nothing };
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
            match v {
                Verdict::Hold => {
                    if cache_now && automatic {
                        remember(rt, q, cur.out_fps);
                    }
                    After::Nothing
                }
                Verdict::Verified => {
                    tracing::info!(out_fps = cur.out_fps, src_fps = rt.src.fps, quality = q.id(), "motion: verified");
                    After::Reapply(None)
                }
                Verdict::Stalled => {
                    tracing::warn!(out_fps = cur.out_fps, src_fps = rt.src.fps, key = %rt.key, "motion: output fps stayed zero, disabling for this file");
                    let reason = mo::StopReason::Stalled;
                    let note = reason.note();
                    rt.stop = Some(reason);
                    rt.governor = None;
                    After::Reapply(Some(note))
                }
                Verdict::Broken => {
                    let key = rt.key.clone();
                    if !mo::failure_is_persistent(&rt.src, cur.out_fps) {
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
                        let reason = mo::StopReason::NoFpsGain;
                        let note = reason.note();
                        rt.stop = Some(reason);
                        rt.governor = None;
                        After::Reapply(Some(note))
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
                Verdict::Off if adaptive_rife => {
                    rt.rife_fallback = true;
                    rt.governor = None;
                    tracing::info!("motion: RIFE overloaded, trying Open-SVPFlow");
                    After::Reapply(Some("RIFE yetişemedi, Open-SVPFlow deneniyor".into()))
                }
                Verdict::Off => {
                    tracing::info!(dropped = cur.dropped, out_fps = cur.out_fps, "motion: GPU cannot keep up, original frame rate");
                    let reason = mo::StopReason::GpuOverload;
                    let note = reason.note();
                    rt.stop = Some(reason);
                    After::Reapply(Some(note))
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

pub(crate) fn rife_active() -> bool {
    RIFE_ACTIVE.load(Ordering::Acquire)
}

/// Open-SVPFlow (VapourSynth) is the active interpolation backend.
pub(crate) fn is_open_svpflow() -> bool {
    OPEN_SVPFLOW_ACTIVE.load(Ordering::Acquire)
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
    tracing::debug!("motion: file loaded");
    let rm = RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.governor = None;
        rt.stop = None;
        rt.rife_fallback = false;
        rt.file_loaded = true;
        rt.paused_for_cache = false;
        rt.gate.reset();
        rt.measured_fps = 0.0;
        rt.src = Source::default();
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        rt.take_applied().map(|a| {
            rt.stop_timer();
            (mpv, a.svp_script)
        })
    });
    if let Some((Some(mpv), svp_script)) = rm {
        io::exec(&mpv, move |m| remove_filters(m, svp_script, true));
    }
}

/// The file ended: the filter, its planned rate and the governor go with it,
/// so nothing (interpolation, Vision's start tier) reads the old file's Motion.
pub(crate) fn on_end_file() {
    let rm = RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.file_loaded = false;
        rt.governor = None;
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        rt.take_applied().map(|a| {
            rt.stop_timer();
            (mpv, a.svp_script)
        })
    });
    if let Some((Some(mpv), svp_script)) = rm {
        io::exec(&mpv, move |m| remove_filters(m, svp_script, true));
    }
}

/// Pure helper for `expected()`: whether Motion can realistically activate
/// given the configured mode, already-probed caps, and known source info.
fn expected_for(mode: Mode, caps: Option<&Caps>, src: &Source, stopped: bool) -> bool {
    if stopped || mode == Mode::Off {
        return false;
    }
    if caps.is_some_and(|c| !c.open_svpflow_available) {
        return false;
    }
    if src.known() && src.dolby_vision {
        return false;
    }
    true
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
                        Mode::parse(&settings(&c.app).mode),
                        rt.caps.as_ref().or_else(|| CAPS_PROBE.get()),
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
        RT.with_borrow_mut(|rt| rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut()));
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
        rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut());
    });
}

/// Another subsystem (e.g. Fusion visual capture) reconfigured mpv's `vf` chain.
pub(crate) fn on_chain_changed() {
    RT.with_borrow_mut(|rt| {
        if rt.applied.is_some() {
            rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut());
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
        if rt.applied.is_none() {
            return None;
        }
        tracing::warn!(error = text, key = %rt.key, "motion: filter failed");
        rt.cancel_in_flight();
        let mpv = rt.ctx.as_ref().map(|c| c.mpv.clone());
        let applied = rt.take_applied();
        rt.governor = None;
        // Shrinking on the GPU is an optimisation; without it Motion still
        // works, so only the next failure stops it for this file.
        if GPU_FIT_ACTIVE.load(Ordering::Relaxed) && !GPU_FIT_FAILED.swap(true, Ordering::Relaxed) {
            return Some((mpv, applied, None));
        }
        // A transient input/driver error says nothing about the next file,
        // including another file in the same resolution bucket.
        let reason = mo::StopReason::FilterError(text.chars().take(160).collect());
        crate::mpv::motion_trace::event("filter error");
        let note = reason.note();
        rt.stop = Some(reason);
        Some((mpv, applied, Some(note)))
    });
    if let Some((mpv, applied, note)) = handled {
        if let (Some(mpv), Some(a)) = (mpv, applied) {
            io::exec(&mpv, move |m| remove_filters(m, a.svp_script, true));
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
            rt.gate.mark_transient(SVP_WARMUP_TICKS, rt.governor.as_mut());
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
    if mode_click && rt.applied.is_some() && !rt.apply_in_flight {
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
            if key == "engine" { ui.global::<MotionState>().set_rife(value == "rife"); }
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
        rt.rife_fallback = false;
        rt.governor = None;
        true
    });
    if apply { apply_now(); }
}

fn set_value(m: &mut MotionSettings, key: &str, val: &str) {
    match key {
        "mode" => m.mode = Mode::parse(val).id().into(),
        "engine" => m.engine = if val == "rife" { "rife".into() } else { String::new() },
        "quality" => m.quality = Quality::parse(val).map_or("auto", Quality::id).into(),
        _ => {}
    }
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    RT.with_borrow_mut(|rt| rt.ctx = Some(Ctx { ui: ui.as_weak(), mpv: mpv_state.clone(), app: app_state.clone() }));
    let s = settings(app_state);
    let ms = ui.global::<MotionState>();
    ms.set_rife(s.engine == "rife");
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
        rt.applied = Some(Applied { filter: "open_svpflow".into(), svp_script: None });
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
        set_value(&mut m, "engine", "rife");
        assert_eq!(m.engine, "rife");
        set_value(&mut m, "engine", "svp");
        assert_eq!(m.engine, "");
    }

    /// `active()` is read from inside `RT` borrows (`Rt::apply` →
    /// `video::sync_interpolation`); it must not touch `RT` (9431ca9 panic).
    #[test]
    fn active_is_readable_inside_rt_borrow() {
        RT.with_borrow_mut(|rt| {
            rt.applied = Some(Applied { filter: "open_svpflow".into(), svp_script: None });
            ACTIVE.store(true, Ordering::Release);
            assert!(active());
            assert!(rt.take_applied().is_some());
            assert!(!active());
        });
    }

    #[test]
    fn expected_for_checks_open_svpflow_and_dv() {
        let svp = Caps { vendor: 0x1002, gpu: "RX".into(), open_svpflow_available: true, ..Caps::default() };
        let no_svp = Caps { vendor: 0x1002, gpu: "RX".into(), open_svpflow_available: false, ..Caps::default() };
        let s24 = Source { fps: 23.976, w: 1920, h: 1080, ..Source::default() };
        let s60 = Source { fps: 60.0, ..s24.clone() };
        let dv = Source { dolby_vision: true, ..s24.clone() };

        assert!(expected_for(Mode::X2, Some(&svp), &s24, false));
        assert!(expected_for(Mode::X2, Some(&svp), &s60, false));
        assert!(!expected_for(Mode::Off, Some(&svp), &s24, false));
        assert!(!expected_for(Mode::X2, Some(&svp), &s24, true));
        assert!(!expected_for(Mode::X2, Some(&no_svp), &s24, false));
        assert!(!expected_for(Mode::X2, Some(&svp), &dv, false));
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
        switch_seek_for_svp(&m);
        assert_eq!(m.get_property_string("hr-seek").as_deref().ok(), Some("no"));
        assert_eq!(m.get_property_string("hr-seek-framedrop").as_deref().ok(), Some("no"));
        // A second switch must not overwrite the saved originals.
        switch_seek_for_svp(&m);
        restore_seek_after_svp(&m);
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
