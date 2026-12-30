//! Vision on the UI thread: turns `services::vision`'s plans into mpv state.
//!
//! Everything is applied through properties mpv changes live — `glsl-shaders`,
//! `glsl-shader-opts`, `deband`, a labelled `af` entry — so switching never
//! reloads the file: position, tracks and subtitles stay as they are.
//!
//! All blocking libmpv property reads/writes and filter commands are dispatched
//! to `crate::mpv::io` (FIFO `mpv-io` worker) so the UI/render thread never
//! stalls on `vo_libmpv`.
//!
//! Work only happens on an event: a file loading, the video size or its window
//! changing (debounced), the user choosing something, a shader failing. The one
//! periodic job, the `Smart` governor, runs every 2 s and only while `Smart` is
//! upscaling a playing video; a status refresh runs only while the panel is open.
//! With Vision off nothing is set, observed beyond the three change
//! notifications, or sampled.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Timer, TimerMode};

use crate::error::LogErr;
use crate::mpv::io;
use crate::mpv::player::MpvPlayer;
use crate::services::video::VideoService;
use crate::services::vision::{
    self as vis, AudioIn, AudioProfile, Caps, Frame, Governor, PerfSample, Plan, Profile, Tier, VisionSettings,
};
use crate::state::{AppState, MpvState};
use crate::{MainWindow, VisionState};

const AF_LABEL: &str = "@kvision";
const GOVERNOR_EVERY: Duration = Duration::from_secs(2);
const STATUS_EVERY: Duration = Duration::from_secs(1);
pub(super) const SETTLE: Duration = Duration::from_millis(300);
const COUNTERS_TTL: Duration = Duration::from_millis(150);

/// Shared mpv playback telemetry snapshot reused across Vision governor, Motion
/// governor, and the Vision status panel within `COUNTERS_TTL`.
#[derive(Clone, Copy, Default)]
pub(crate) struct Counters {
    pub epoch: u64,
    pub invalid: bool,
    pub extra: [Option<i64>; 2],
    pub dropped: Option<u64>,
    pub delayed: Option<u64>,
    pub vf_fps: f64,
    pub seeking: bool,
}

/// What is currently set on mpv by Vision — compared before every change so a
/// re-plan that lands on the same answer touches nothing.
#[derive(Default)]
struct Applied {
    shaders: String,
    opts: String,
    deband: bool,
    deband_tuned: bool,
    af: Option<String>,
    logs: bool,
}

impl Applied {
    fn is_empty(&self) -> bool {
        // A leftover audio-delay compensation still has to be undone.
        self.shaders.is_empty() && !self.deband && self.af.is_none() && vis::audio_compensation().abs() < 1e-9
    }
}

struct Ctx {
    ui: slint::Weak<MainWindow>,
    mpv: Arc<MpvState>,
    app: Arc<AppState>,
}

#[derive(Default)]
struct Rt {
    ctx: Option<Ctx>,
    applied: Applied,
    plan: Plan,
    caps: Caps,
    governor: Option<Governor>,
    /// The profile `governor` was made for.
    governor_for: String,
    /// The plan has something the governor can take out.
    governed: bool,
    interval: Interval,
    last: Option<PerfSample>,
    /// Readings to discard after a shader change (first frames compile them).
    skip: u32,
    paused_for_cache: bool,
    last_error: Option<Instant>,
    installed: HashSet<&'static str>,
    perf_timer: Option<Timer>,
    status_timer: Option<Timer>,
    settle_timer: Option<Timer>,
    verify_timer: Option<Timer>,
    /// Monotonic sequence for async `apply` requests; completions with an older
    /// seq are dropped.
    apply_seq: u64,
    apply_in_flight: bool,
    apply_dirty: bool,
    governor_in_flight: bool,
    gpu_in_flight: bool,
    /// Start timestamp for `perf: file-loaded vision`, logged when the apply completes.
    perf_file_loaded: Option<Instant>,
    /// Deferred toggle-on toast shown once `VisionState::active` reflects the new plan.
    pending_toggle_toast: bool,
}

/// Generation counter for `COUNTERS` so UI-thread file resets invalidate the
/// `mpv-io` worker thread's thread-local counter cache.
static COUNTERS_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static RT: RefCell<Rt> = RefCell::new(Rt::default());
    /// Kept outside `RT`: `cached_counters` is read on the `mpv-io` worker
    /// thread by both Vision and Motion.
    static COUNTERS: Cell<Option<(u64, Instant, Counters)>> = const { Cell::new(None) };
}

struct AudioParams {
    channels: u32,
    layout: String,
    rate: u32,
}

struct GpuInfo {
    hw: String,
    render_ms: Option<f64>,
    drops: Option<u64>,
}

/// Plain `Send` snapshot read on the `mpv-io` worker in one `io::call`.
struct ReadSnapshot {
    frame: Frame,
    audio: Option<AudioParams>,
    gpu: Option<GpuInfo>,
}

/// All mpv mutations for one apply cycle, executed in a single `io::call` job.
struct WritePlan {
    request_logs: bool,
    had_af: bool,
    af_change: Option<(bool, Option<String>)>,
    af_latency: f64,
    deband_change: Option<(bool, bool)>,
    scale: f64,
    hdr: bool,
    opts_change: Option<String>,
    shaders_change: Option<String>,
}

struct WriteResult {
    logs_requested: bool,
    af_changed: bool,
    af_applied: Option<String>,
    af_refused: bool,
    deband_tuned: bool,
    deband_applied: Option<bool>,
    opts_applied: Option<String>,
    shaders_applied: Option<String>,
}

fn settings(app: &AppState) -> VisionSettings {
    app.with(|s, _| s.vision.clone()).unwrap_or_default()
}

fn read_frame(mpv: &MpvPlayer) -> Frame {
    let i = |k: &str| mpv.get_num::<i64>(k, 0);
    let u = |k: &str| i(k).max(0) as u32;
    let (w, h) = (i("osd-dimensions/w"), i("osd-dimensions/h"));
    // Margins can be negative under `video-zoom > 0`; subtract signed before clamping.
    let (ml, mr, mt, mb) = (i("osd-dimensions/ml"), i("osd-dimensions/mr"), i("osd-dimensions/mt"), i("osd-dimensions/mb"));
    let fps = mpv.get_num::<f64>("container-fps", 0.0);
    // Under a Motion filter the VO renders the planned FRC rate, not the source's.
    // GPU Motion comes after these passes and leaves them at the source's.
    let frc = crate::bridge::motion::target_fps();
    Frame {
        src_w: u("video-params/dw"),
        src_h: u("video-params/dh"),
        out_w: (w - ml - mr).max(0) as u32,
        out_h: (h - mt - mb).max(0) as u32,
        fps: if frc > 1.0 {
            frc
        } else if fps > 0.0 {
            fps
        } else {
            mpv.get_num::<f64>("estimated-vf-fps", 0.0)
        },
        hdr: VideoService::is_hdr(mpv),
        motion: frc > 1.0,
        subsampled: ["video-params/hw-pixelformat", "video-params/pixelformat"]
            .iter()
            .any(|k| mpv.get_property_string(k).is_ok_and(|v| vis::chroma_subsampled(&v))),
    }
}

fn read_audio_params(mpv: &MpvPlayer) -> AudioParams {
    AudioParams {
        channels: mpv.get_num::<i64>("audio-params/channel-count", 0).max(0) as u32,
        layout: mpv.get_property_string("audio-params/channels").unwrap_or_default(),
        rate: mpv.get_num::<i64>("audio-params/samplerate", 0).max(0) as u32,
    }
}

fn read_gpu(mpv: &MpvPlayer) -> GpuInfo {
    let hw = mpv.get_property_string("hwdec-current").unwrap_or_default();
    let hw = if hw.is_empty() || hw == "no" { "yazılım çözme".to_owned() } else { hw };
    let render_ms = mpv.vo_passes_ms().map(|(f, _)| f);
    let drops = cached_counters(mpv).dropped;
    GpuInfo { hw, render_ms, drops }
}

/// Shared counter snapshot: avoids duplicate mpv FFI reads when Vision, Motion,
/// and the open Vision panel sample in the same window.
pub(crate) fn cached_counters(mpv: &MpvPlayer) -> Counters {
    let now = Instant::now();
    let gen = COUNTERS_GEN.load(Ordering::Acquire);
    if let Some(c) = COUNTERS
        .get()
        .filter(|(g, at, _)| *g == gen && now.duration_since(*at) < COUNTERS_TTL)
        .map(|(_, _, c)| c)
    {
        return c;
    }
    let epoch = crate::mpv::motion_trace::epoch();
    let count = |k: &str| mpv.get::<i64>(k).ok().filter(|n| *n >= 0);
    let dropped = count("frame-drop-count");
    let delayed = count("vo-delayed-frame-count");
    let c = Counters {
        epoch,
        invalid: dropped.is_none() || delayed.is_none() || crate::mpv::motion_trace::busy(),
        extra: [count("decoder-frame-drop-count"), count("mistimed-frame-count")],
        dropped: dropped.map(|n| n as u64),
        delayed: delayed.map(|n| n as u64),
        vf_fps: mpv.get::<f64>("estimated-vf-fps").unwrap_or(0.0),
        seeking: mpv.get::<bool>("seeking").unwrap_or(true),
    };
    COUNTERS.set(Some((gen, now, c)));
    c
}

// Both controllers run on the UI thread. A decision changes the epoch
// before the other callback can consume the same snapshot.
#[derive(Default)]
pub(crate) struct Interval(Option<Counters>);
impl Interval {
    pub fn interrupted(&mut self, c: Counters) -> bool {
        self.check(c, crate::mpv::motion_trace::epoch(), crate::mpv::motion_trace::busy())
    }
    /// Motion's stall judgement: a changed `mistimed-frame-count` is a one-frame
    /// display-sync slip, not a pipeline stall, so it does not interrupt the interval.
    pub fn interrupted_for_motion(&mut self, c: Counters) -> bool {
        self.check_with(c, crate::mpv::motion_trace::epoch(), crate::mpv::motion_trace::busy(), false)
    }
    fn check(&mut self, c: Counters, epoch: u64, busy: bool) -> bool {
        self.check_with(c, epoch, busy, true)
    }
    fn check_with(&mut self, c: Counters, epoch: u64, busy: bool, mistimed_counts: bool) -> bool {
        let prev = self.0.replace(c);
        busy || c.invalid || c.seeking || c.epoch != epoch || prev.is_some_and(|p|
            p.epoch != c.epoch || p.extra[0] != c.extra[0] || (mistimed_counts && p.extra[1] != c.extra[1])
                || p.invalid || p.seeking)
    }
}

#[cfg(test)]
#[test]
fn motion_interval_rejects_concurrent_work_and_stale_decisions() {
    let mut gate = Interval::default();
    let mut c = Counters::default();
    assert!(!gate.check(c, 0, false));
    assert!(gate.check(c, 0, true));
    assert!(gate.check(c, 1, false));
    c.epoch = 1;
    assert!(gate.check(c, 1, false));
    assert!(!gate.check(c, 1, false));
    c.extra[1] = Some(4);
    assert!(gate.check(c, 1, false));
    c.extra[1] = Some(0);
    assert!(gate.check(c, 1, false));
    c.invalid = true;
    assert!(gate.check(c, 1, false));
}

#[cfg(test)]
#[test]
fn motion_interval_ignores_mistimed_but_not_decoder_drops() {
    let mut gate = Interval::default();
    let mut c = Counters::default();
    assert!(!gate.check_with(c, 0, false, false));
    c.extra[1] = Some(1);
    assert!(!gate.check_with(c, 0, false, false), "one mistimed frame is not a stall");
    c.extra[1] = Some(5);
    assert!(!gate.check_with(c, 0, false, false));
    c.extra[0] = Some(3);
    assert!(gate.check_with(c, 0, false, false), "decoder drops still interrupt");
}

fn read_sample(mpv: &MpvPlayer, c: Counters) -> Option<PerfSample> {
    let (render_ms, redraw_ms) = mpv.vo_passes_ms()?;
    if !c.vf_fps.is_finite() || c.vf_fps <= 0.0 { return None; }
    Some(PerfSample {
        render_ms,
        dropped: c.dropped?,
        delayed: c.delayed?,
        motion_active: crate::bridge::motion::active(),
        // Without interpolation the VO redraws only on demand (OSD, pause);
        // a stale redraw average is not a per-vsync cost.
        redraw_ms: if mpv.get_property_string("interpolation").is_ok_and(|v| v != "no") { redraw_ms } else { 0.0 },
        display_fps: mpv.get::<f64>("display-fps").ok().filter(|hz| hz.is_finite() && *hz > 1.)?,
        source_fps: c.vf_fps,
    })
}

/// Move the filter latency into `audio-delay`, keeping the user's own delay.
fn set_compensation(mpv: &MpvPlayer, latency: f64) {
    let old = vis::audio_compensation();
    if (old - latency).abs() < 1e-9 {
        return;
    }
    // Read failure must not wipe the user's delay; a refused write must not
    // leave the bookkeeping ahead of mpv.
    let Ok(current) = mpv.get::<f64>("audio-delay") else { return };
    match mpv.set("audio-delay", vis::rebase_audio_delay(current, old, latency)) {
        Ok(()) => {
            vis::set_audio_compensation(latency);
            tracing::info!(user = current + old, latency, "vision: audio-delay compensation");
        }
        Err(e) => tracing::warn!(error = %e, "vision: audio-delay"),
    }
}

/// Execute all planned mpv writes on the `mpv-io` worker in order:
/// log level, `af` remove/add, `audio-delay` compensation, `deband*`,
/// `glsl-shader-opts`, and `glsl-shaders` last.
fn execute_writes(mpv: &MpvPlayer, wp: WritePlan) -> WriteResult {
    let mut res = WriteResult {
        logs_requested: false,
        af_changed: false,
        af_applied: None,
        af_refused: false,
        deband_tuned: false,
        deband_applied: None,
        opts_applied: None,
        shaders_applied: None,
    };

    // Error-level log lines are always wanted: libplacebo rejecting a
    // shader, and the reason a stream failed to open (`mpv::events`).
    // They are rare, so listening costs nothing while things work.
    if wp.request_logs {
        mpv.request_log_messages("error").log_err("vision: log level");
        res.logs_requested = true;
    }

    let mut af_active = wp.had_af;
    if let Some((remove_prev, add_graph)) = wp.af_change {
        res.af_changed = true;
        if remove_prev {
            mpv.command(&["af", "remove", AF_LABEL]).log_err("vision: af remove");
        }
        af_active = false;
        if let Some(g) = add_graph {
            match mpv.command(&["af", "add", &format!("{AF_LABEL}:lavfi=[{g}]")]) {
                Ok(()) => {
                    tracing::info!(graph = %g, "vision: audio filter");
                    af_active = true;
                    res.af_applied = Some(g);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "vision: audio filter refused");
                    res.af_refused = true;
                }
            }
        }
    }
    let latency = if af_active { wp.af_latency } else { 0.0 };
    set_compensation(mpv, latency);

    if let Some((deband, tune_first)) = wp.deband_change {
        if tune_first {
            // Gentler than mpv's defaults (48/32): flattens banding in
            // gradients without washing out fine texture or film grain.
            for (k, v) in [("deband-iterations", "1"), ("deband-threshold", "32"), ("deband-range", "16"), ("deband-grain", "16")] {
                mpv.set::<&str>(k, v).log_err("vision: deband option");
            }
            res.deband_tuned = true;
        }
        match mpv.set::<&str>("deband", if deband { "yes" } else { "no" }) {
            Ok(()) => {
                tracing::info!(deband, scale = wp.scale, hdr = wp.hdr, "vision: deband");
                res.deband_applied = Some(deband);
            }
            Err(e) => tracing::warn!(error = %e, "vision: deband"),
        }
    }

    // Bookkeeping follows mpv only on success: a refused write must be
    // retried on the next plan, not recorded as applied.
    if let Some(opts) = wp.opts_change {
        match mpv.set::<&str>("glsl-shader-opts", &opts) {
            Ok(()) => res.opts_applied = Some(opts),
            Err(e) => tracing::warn!(error = %e, "vision: glsl-shader-opts"),
        }
    }

    // `glsl-shaders` last: triggers shader compilation / VO reconfiguration.
    if let Some(list) = wp.shaders_change {
        match mpv.set::<&str>("glsl-shaders", &list) {
            Ok(()) => {
                tracing::info!(shaders = %list, "vision: shaders");
                res.shaders_applied = Some(list);
            }
            Err(e) => tracing::warn!(error = %e, "vision: glsl-shaders"),
        }
    }

    res
}

impl Rt {
    /// Invalidate any in-flight async `apply` or `verify_passes` completion.
    fn cancel_in_flight(&mut self) {
        self.apply_seq = self.apply_seq.wrapping_add(1);
        self.apply_in_flight = false;
        self.apply_dirty = false;
        self.perf_file_loaded = None;
        self.pending_toggle_toast = false;
        if let Some(t) = &self.settle_timer {
            t.stop();
        }
        if let Some(t) = &self.verify_timer {
            t.stop();
        }
    }

    fn finish_apply(&mut self, ui: &MainWindow, s: &VisionSettings) -> bool {
        if let Some(started) = self.perf_file_loaded.take() {
            tracing::info!(ms = started.elapsed().as_secs_f64() * 1000.0, "perf: file-loaded vision");
        }
        if std::mem::take(&mut self.pending_toggle_toast) && s.enabled {
            ui.set_toast(format!("Vision açık · {}", ui.global::<VisionState>().get_active()).into());
        }
        self.apply_in_flight = false;
        std::mem::take(&mut self.apply_dirty)
    }

    fn push_status(&self, ui: &MainWindow, s: &VisionSettings, f: &Frame, audio_note: &str, gpu: Option<&GpuInfo>) {
        let vs = ui.global::<VisionState>();
        vs.set_enabled(s.enabled);
        vs.set_profile(s.profile.as_str().into());
        vs.set_upscaler(s.upscaler.as_str().into());
        vs.set_sharpness(s.sharpness.as_str().into());
        vs.set_deband(s.deband.as_str().into());
        vs.set_denoise(s.denoise);
        vs.set_audio(s.audio.as_str().into());
        vs.set_active(if s.enabled { self.plan.label() } else { "Orijinal (kapalı)".into() }.into());
        // Balanced and Quality keep their name: their governor moves only the chroma step.
        let smart = Profile::parse(&s.profile) == Profile::Smart;
        vs.set_tier(self.governor.as_ref().filter(|_| smart).map_or("", |g| g.tier.label()).into());
        let src = if f.src_w > 0 {
            let mut t = format!("{}×{}", f.src_w, f.src_h);
            if f.hdr {
                t.push_str(" · HDR");
            }
            t
        } else {
            "—".into()
        };
        vs.set_source(src.into());
        vs.set_output(if f.out_w > 0 { format!("{}×{} · {:.2}×", f.out_w, f.out_h, f.scale()) } else { "—".into() }.into());
        let mut notes = self.plan.notes.clone();
        if s.enabled && self.caps.shaders_broken {
            notes.push("Bu GPU kullanıcı shader'larını çalıştıramadı");
        }
        notes.dedup();
        vs.set_note(if s.enabled { notes.join(" · ") } else { String::new() }.into());
        vs.set_audio_note(audio_note.into());
        if ui.get_active_panel() == "vision" {
            if let Some(gpu) = gpu {
                push_gpu_ui(ui, gpu);
            }
        }
    }

    fn sync_perf_timer(&mut self, playing: bool) {
        let run = self.governed && playing;
        match (&self.perf_timer, run) {
            (Some(t), false) => t.stop(),
            (Some(t), true) if !t.running() => {
                self.last = None;
                t.restart();
            }
            (None, true) => {
                let t = Timer::default();
                t.start(TimerMode::Repeated, GOVERNOR_EVERY, governor_tick);
                self.perf_timer = Some(t);
            }
            _ => {}
        }
    }
}

/// The GPU line of the panel: last render time, decoder, frame rate, drops.
fn push_gpu_ui(ui: &MainWindow, gpu: &GpuInfo) {
    let drops = gpu.drops.map_or_else(|| "—".to_owned(), |x| x.to_string());
    let txt = match gpu.render_ms {
        Some(ms) => format!("{ms:.2} ms/kare · {} · {} düşen", gpu.hw, drops),
        None => format!("{} · {} düşen", gpu.hw, drops),
    };
    ui.global::<VisionState>().set_gpu(txt.into());
}

fn refresh_gpu_async(ui: &MainWindow, mpv: &Arc<MpvState>) {
    if mpv.get().is_err() {
        return;
    }
    let started = RT.with_borrow_mut(|rt| {
        if rt.gpu_in_flight {
            return false;
        }
        rt.gpu_in_flight = true;
        true
    });
    if !started {
        return;
    }
    let ui_w = ui.as_weak();
    io::call(mpv, read_gpu, move |gpu| {
        RT.with_borrow_mut(|rt| rt.gpu_in_flight = false);
        if let Some(ui) = ui_w.upgrade() {
            if ui.get_active_panel() == "vision" {
                push_gpu_ui(&ui, &gpu);
            }
        }
    });
}

fn get_ctx() -> Option<(MainWindow, Arc<MpvState>, Arc<AppState>)> {
    let ctx = RT.with_borrow(|rt| rt.ctx.as_ref().map(|c| (c.ui.clone(), c.mpv.clone(), c.app.clone())))?;
    let ui = ctx.0.upgrade()?;
    Some((ui, ctx.1, ctx.2))
}

/// Re-plan and apply now (async via `mpv-io` worker, coalesced while in flight).
pub(crate) fn apply_now() {
    apply_inner(None);
}

/// File-loaded entry point: logs `perf: file-loaded vision` when this apply finishes.
pub(crate) fn apply_for_file_loaded() {
    apply_inner(Some(Instant::now()));
}

fn apply_inner(perf_start: Option<Instant>) {
    let Some((ui, mpv, app)) = get_ctx() else { return };
    // Lock-free OnceLock check: if mpv is not initialized yet, io::call would
    // skip the job and leave `apply_in_flight` stuck.
    if mpv.get().is_err() {
        return;
    }
    let s = settings(&app);
    let panel_open = ui.get_active_panel() == "vision";
    let req = RT.with_borrow_mut(|rt| {
        if perf_start.is_some() {
            rt.perf_file_loaded = perf_start;
        }
        if rt.apply_in_flight {
            rt.apply_dirty = true;
            return None;
        }
        if !s.enabled && rt.applied.is_empty() && !panel_open {
            // Vision off, nothing set on mpv, and panel closed: skip all mpv FFI reads.
            rt.governor = None;
            rt.governed = false;
            rt.plan = Plan::default();
            rt.sync_perf_timer(false);
            if ui.global::<VisionState>().get_enabled() {
                rt.push_status(&ui, &s, &Frame::default(), "", None);
            }
            let _ = rt.finish_apply(&ui, &s);
            return None;
        }
        rt.apply_seq = rt.apply_seq.wrapping_add(1);
        rt.apply_in_flight = true;
        rt.apply_dirty = false;
        let want_audio = s.enabled && AudioProfile::parse(&s.audio) != AudioProfile::Original;
        Some((rt.apply_seq, want_audio, panel_open))
    });
    let Some((seq, want_audio, want_gpu)) = req else { return };

    io::call(
        &mpv,
        move |m| ReadSnapshot {
            frame: read_frame(m),
            audio: want_audio.then(|| read_audio_params(m)),
            gpu: want_gpu.then(|| read_gpu(m)),
        },
        move |read| apply_after_read(seq, s, read),
    );
}

fn apply_after_read(seq: u64, s: VisionSettings, read: ReadSnapshot) {
    let Some((ui, mpv, _app)) = get_ctx() else { return };

    enum Step {
        Drop,
        Done(bool),
        Write {
            wp: WritePlan,
            frame: Frame,
            plan: Plan,
            governed: bool,
            audio_note: String,
            gpu: Option<GpuInfo>,
        },
    }

    let step = RT.with_borrow_mut(|rt| {
        if rt.apply_seq != seq {
            return Step::Drop;
        }
        if !s.enabled && rt.applied.is_empty() {
            rt.governor = None;
            rt.governed = false;
            rt.plan = Plan::default();
            rt.sync_perf_timer(false);
            if ui.get_active_panel() == "vision" {
                rt.push_status(&ui, &s, &read.frame, "", read.gpu.as_ref());
            } else if ui.global::<VisionState>().get_enabled() {
                rt.push_status(&ui, &s, &Frame::default(), "", None);
            }
            return Step::Done(rt.finish_apply(&ui, &s));
        }

        let f = read.frame;
        tracing::debug!(?f, "vision: apply");
        let profile = Profile::parse(&s.profile);
        let smart = s.enabled && profile == Profile::Smart && f.known();
        // Motion is not an input of the start tier (no re-seed, no
        // second shader compile): the governor measures its real load.
        let fresh = vis::governor(&s, &f, rt.caps);
        if fresh.is_none() || rt.governor.is_none() || rt.governor_for != s.profile {
            rt.governor = fresh;
            rt.governor_for.clone_from(&s.profile);
        }
        let tier = rt.governor.as_ref().map_or(Tier::Quality, |g| g.tier);
        let mut plan = vis::plan(&s, &f, rt.caps, tier);

        // Only the shaders needed by this plan are written out on demand.
        let mut list = String::new();
        if !plan.shaders.is_empty() {
            let dir = vis::shader_dir();
            match vis::ensure_plan_shaders(&dir, &plan, &mut rt.installed) {
                Ok(()) => list = vis::shader_list(&dir, &plan).unwrap_or_default(),
                Err(e) => tracing::warn!(error = %e, dir = %dir.display(), "vision: shaders not written"),
            }
            if list.is_empty() {
                plan.shaders.clear();
                plan.upscaler = None;
                plan.cas = None;
                plan.rcas = None;
                plan.notes.push("Shader dosyaları kullanılamadı: yerleşik ölçekleyici");
            }
        }
        let opts = if list.is_empty() { String::new() } else { plan.shader_opts() };

        let audio_profile = AudioProfile::parse(&s.audio);
        let mut audio_note = String::new();
        let mut audio_plan = None;
        if s.enabled && audio_profile != AudioProfile::Original {
            if let Some(ap) = &read.audio {
                match vis::audio_plan(audio_profile, &AudioIn { channels: ap.channels, layout: &ap.layout, rate: ap.rate }) {
                    Ok(p) => audio_plan = p,
                    Err(e) => audio_note = e.to_owned(),
                }
            }
        }
        let want_af = audio_plan.as_ref().map(|p| p.graph.clone());
        let af_change = if want_af != rt.applied.af { Some((rt.applied.af.is_some(), want_af)) } else { None };
        let af_latency = audio_plan.as_ref().map_or(0.0, |p| p.latency);
        let target_latency = if af_change.as_ref().map_or(rt.applied.af.is_some(), |(_, g)| g.is_some()) {
            af_latency
        } else {
            0.0
        };
        let need_comp = af_change.is_some() || (vis::audio_compensation() - target_latency).abs() >= 1e-9;

        let request_logs = !rt.applied.logs;
        let deband_change = if plan.deband != rt.applied.deband {
            Some((plan.deband, plan.deband && !rt.applied.deband_tuned))
        } else {
            None
        };
        let opts_change = if opts != rt.applied.opts { Some(opts) } else { None };
        let shaders_change = if list != rt.applied.shaders { Some(list) } else { None };

        let governed = rt.governor.is_some() && !(smart && plan.is_noop());

        let any_write =
            request_logs || af_change.is_some() || need_comp || deband_change.is_some() || opts_change.is_some() || shaders_change.is_some();

        if !any_write {
            rt.governed = governed;
            rt.plan = plan;
            rt.sync_perf_timer(ui.get_playing());
            rt.push_status(&ui, &s, &f, &audio_note, read.gpu.as_ref());
            return Step::Done(rt.finish_apply(&ui, &s));
        }

        Step::Write {
            wp: WritePlan {
                request_logs,
                had_af: rt.applied.af.is_some(),
                af_change,
                af_latency,
                deband_change,
                scale: f.scale(),
                hdr: f.hdr,
                opts_change,
                shaders_change,
            },
            frame: f,
            plan,
            governed,
            audio_note,
            gpu: read.gpu,
        }
    });

    match step {
        Step::Drop => {}
        Step::Done(rerun) => {
            if rerun {
                apply_now();
            }
        }
        Step::Write { wp, frame, plan, governed, audio_note, gpu } => {
            io::call(
                &mpv,
                move |m| execute_writes(m, wp),
                move |res| apply_after_write(seq, s, frame, plan, governed, audio_note, gpu, res),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_after_write(
    seq: u64,
    s: VisionSettings,
    frame: Frame,
    plan: Plan,
    governed: bool,
    mut audio_note: String,
    gpu: Option<GpuInfo>,
    res: WriteResult,
) {
    let Some((ui, _mpv, _app)) = get_ctx() else { return };

    let rerun = RT.with_borrow_mut(|rt| {
        // The writes reached mpv even if this apply went stale: `applied`
        // mirrors mpv, so it is recorded first (else the next file re-adds
        // the af label or rewrites unchanged shaders).
        let current = rt.apply_seq == seq;
        if res.logs_requested {
            rt.applied.logs = true;
        }
        if res.af_changed {
            rt.applied.af = res.af_applied;
        }
        if res.af_refused {
            audio_note = "Ses filtresi bu oynatıcı derlemesinde uygulanamadı".into();
        }
        if res.deband_tuned {
            rt.applied.deband_tuned = true;
        }
        if let Some(deband) = res.deband_applied {
            rt.applied.deband = deband;
        }
        let mut shader_changed = false;
        if let Some(opts) = res.opts_applied {
            rt.applied.opts = opts;
            shader_changed = true;
        }
        let list_changed = res.shaders_applied.is_some();
        if let Some(list) = res.shaders_applied {
            rt.applied.shaders = list;
            shader_changed = true;
        }
        if !current {
            return false;
        }
        if list_changed {
            // A fallback list gets its own failure report: the compute
            // error's 3 s gate must not swallow it.
            rt.last_error = None;
            rt.last = None;
            rt.skip = 2;
        }
        if shader_changed {
            if rt.applied.shaders.is_empty() {
                if let Some(t) = &rt.verify_timer {
                    t.stop();
                }
            } else {
                let t = rt.verify_timer.get_or_insert_with(Timer::default);
                t.start(TimerMode::SingleShot, Duration::from_millis(900), verify_passes);
            }
        }

        // The governor runs only when there is something to step down.
        rt.governed = governed;
        rt.plan = plan;
        rt.sync_perf_timer(ui.get_playing());
        rt.push_status(&ui, &s, &frame, &audio_note, gpu.as_ref());
        rt.finish_apply(&ui, &s)
    });

    if rerun {
        apply_now();
    }
}

fn governor_tick() {
    let req = RT.with_borrow_mut(|rt| {
        if rt.governor_in_flight || rt.governor.is_none() || !rt.governed {
            return None;
        }
        if rt.paused_for_cache {
            rt.skip = rt.skip.max(2);
            rt.last = None;
            if let Some(g) = rt.governor.as_mut() {
                g.reset_transient();
            }
            return None;
        }
        let mpv = rt.ctx.as_ref()?.mpv.clone();
        if mpv.get().is_err() {
            return None;
        }
        rt.governor_in_flight = true;
        Some((mpv, rt.apply_seq))
    });
    let Some((mpv, seq)) = req else { return };

    io::call(
        &mpv,
        |m| {
            let counters = cached_counters(m);
            let sample = (!counters.seeking).then(|| read_sample(m, counters)).flatten();
            (counters, sample)
        },
        move |(counters, sample)| {
            // Vision lowers its own tier first; Motion is asked to lighten only
            // when Vision is over budget on its lightest tier (last resort).
            // `motion::absorb_load` may re-apply Motion, which calls back into
            // this module (`on_motion_changed`), so it runs after this borrow ends.
            enum Step {
                Keep,
                Apply,
                AskMotion(PerfSample, &'static str),
            }
            let step = RT.with_borrow_mut(|rt| -> Option<Step> {
                rt.governor_in_flight = false;
                if rt.apply_seq != seq || !rt.governed {
                    return Some(Step::Keep);
                }
                if rt.paused_for_cache || rt.apply_in_flight || rt.interval.interrupted(counters) || sample.is_none() {
                    rt.skip = rt.skip.max(2);
                    rt.last = None;
                    if let Some(g) = rt.governor.as_mut() {
                        g.reset_transient();
                    }
                    return Some(Step::Keep);
                }
                let cur = sample?;
                tracing::debug!(render_ms = cur.render_ms, redraw_ms = cur.redraw_ms, dropped = cur.dropped, delayed = cur.delayed, skip = rt.skip, "vision: tick");
                if rt.skip > 0 {
                    rt.skip -= 1;
                    rt.last = Some(cur);
                    return Some(Step::Keep);
                }
                let prev = rt.last.replace(cur)?;
                let g = rt.governor.as_mut()?;
                let Some(t) = g.tick(&prev, &cur) else {
                    return (cur.motion_active && g.exhausted()).then(|| Step::AskMotion(cur, g.tier.label()));
                };
                crate::mpv::motion_trace::change("vision tier");
                crate::mpv::motion_trace::event(t.label());
                tracing::info!(tier = t.label(), render_ms = cur.render_ms, dropped = cur.dropped, "vision: load tier");
                Some(Step::Apply)
            });
            match step {
                Some(Step::Apply) => apply_now(),
                Some(Step::AskMotion(cur, label)) => {
                    let lighter = crate::bridge::motion::absorb_load();
                    tracing::warn!(tier = label, render_ms = cur.render_ms, dropped = cur.dropped, motion_lighter = lighter, "vision: lightest tier over budget, last resort: Motion");
                    // The streak starts over either way: a new ask needs two more
                    // bad readings (no per-tick asking or logging).
                    RT.with_borrow_mut(|rt| {
                        if let Some(g) = rt.governor.as_mut() {
                            g.reset_transient();
                        }
                    });
                }
                Some(Step::Keep) | None => {}
            }
        },
    );
}

fn status_tick() {
    let Some((ui, mpv, _)) = get_ctx() else { return };
    if ui.get_active_panel() == "vision" {
        refresh_gpu_async(&ui, &mpv);
        if let Ok(m) = mpv.get() {
            crate::bridge::motion::refresh_status(&ui, m);
        }
    } else {
        RT.with_borrow(|rt| rt.status_timer.as_ref().map(Timer::stop));
    }
}

/// A new file: the Smart governor starts over (the upgrade lock is per file).
/// In-flight async completions from the previous file are invalidated.
pub(crate) fn reset_for_file() {
    RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.governor = None;
        rt.last = None;
        rt.paused_for_cache = false;
    });
    COUNTERS_GEN.fetch_add(1, Ordering::Release);
}

/// The file ended: bump generation so stale async completions are dropped and
/// stop per-file governor sampling.
pub(crate) fn on_end_file() {
    RT.with_borrow_mut(|rt| {
        rt.cancel_in_flight();
        rt.governor = None;
        rt.governed = false;
        rt.last = None;
        rt.paused_for_cache = false;
        rt.sync_perf_timer(false);
    });
    COUNTERS_GEN.fetch_add(1, Ordering::Release);
}

/// Buffering started or ended: pause governor streak so network stalls never
/// falsely downgrade Vision.
pub(crate) fn on_paused_for_cache(paused: bool) {
    RT.with_borrow_mut(|rt| {
        rt.paused_for_cache = paused;
        rt.skip = rt.skip.max(2);
        rt.last = None;
        if let Some(g) = rt.governor.as_mut() {
            g.reset_transient();
        }
    });
}

/// One-shot check after a shader/opts change: verify `vo-passes` actually ran
/// every planned shader (and skipped RCAS when off). Zero pixel readback.
fn verify_passes() {
    let req = RT.with_borrow(|rt| {
        if rt.plan.shaders.is_empty() {
            return None;
        }
        let mpv = rt.ctx.as_ref()?.mpv.clone();
        if mpv.get().is_err() {
            return None;
        }
        Some((mpv, rt.plan.clone(), rt.apply_seq))
    });
    let Some((mpv, plan, seq)) = req else { return };

    io::call(
        &mpv,
        |m| m.vo_passes_descs(),
        move |descs| {
            let current = RT.with_borrow(|rt| rt.apply_seq == seq);
            if !current {
                return;
            }
            let Some(descs) = descs else { return };
            if descs.is_empty() {
                return;
            }
            let check = plan.check_passes(&descs);
            if check.missing.is_empty() && check.unexpected.is_empty() {
                tracing::info!(passes = descs.len(), label = %plan.label(), "vision: vo-passes verified");
            } else {
                tracing::warn!(missing = ?check.missing, unexpected = ?check.unexpected, label = %plan.label(), "vision: shader pass mismatch");
            }
        },
    );
}

/// Seek or stream restart: discard the next 2 warmup ticks so seek frame drops
/// never masquerade as sustained GPU overload.
pub(crate) fn on_playback_restart() {
    RT.with_borrow_mut(|rt| {
        if rt.governed {
            rt.skip = rt.skip.max(2);
            rt.last = None;
            if let Some(g) = rt.governor.as_mut() {
                g.reset_transient();
            }
        }
    });
}

/// Motion changed its filter chain: let the GPU settle for 2 ticks instead of
/// double-downgrading Vision during the transition.
pub(crate) fn on_motion_changed() {
    let replan = RT.with_borrow_mut(|rt| {
        if rt.governed {
            rt.skip = rt.skip.max(2);
            rt.last = None;
            if let Some(g) = rt.governor.as_mut() {
                g.reset_transient();
            }
        }
        // The plan reads Motion (effective fps, 1:1 auto CAS): re-plan an active
        // Vision; an unchanged plan writes nothing.
        !rt.applied.is_empty() || rt.ctx.as_ref().is_some_and(|c| settings(&c.app).enabled)
    });
    if replan {
        apply_now();
    }
}

/// Size, window or audio format changed. Settles first: a window drag sends
/// dozens of these.
pub(crate) fn on_inputs_changed() {
    let idle = RT.with_borrow(|rt| rt.applied.is_empty());
    let enabled = RT.with_borrow(|rt| rt.ctx.as_ref().is_some_and(|c| settings(&c.app).enabled));
    let motion = crate::bridge::motion::wants_inputs();
    if idle && !enabled && !motion {
        return;
    }
    RT.with_borrow_mut(|rt| {
        let t = rt.settle_timer.get_or_insert_with(Timer::default);
        t.start(TimerMode::SingleShot, SETTLE, || {
            apply_now();
            crate::bridge::motion::on_inputs_changed();
        });
    });
}

/// libplacebo disabled a shader. Downgrade what is asked of this GPU (the chroma
/// step first, then compute, then user shaders altogether) for the rest of the session.
pub(crate) fn on_shader_error(text: &str) {
    let handled = RT.with_borrow_mut(|rt| {
        if rt.applied.shaders.is_empty() || rt.last_error.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            return false;
        }
        rt.last_error = Some(Instant::now());
        if rt.plan.has_chroma() && !rt.caps.chroma_broken {
            rt.caps.chroma_broken = true;
        } else if rt.plan.uses_compute() && !rt.caps.compute_broken {
            rt.caps.compute_broken = true;
        } else {
            rt.caps.shaders_broken = true;
        }
        tracing::warn!(error = text, caps = ?rt.caps, "vision: shader failed, falling back");
        true
    });
    if handled {
        apply_now();
    }
}

pub(crate) fn on_playing(playing: bool) {
    RT.with_borrow_mut(|rt| {
        if playing {
            // A pause boundary is not GPU evidence: start the streak over.
            rt.last = None;
            if let Some(g) = rt.governor.as_mut() {
                g.reset_transient();
            }
        }
        rt.sync_perf_timer(playing);
    });
}

pub(crate) fn panel_opened(ui: &MainWindow) {
    apply_now();
    crate::bridge::motion::panel_opened();
    if let Some(mpv) = RT.with_borrow(|rt| rt.ctx.as_ref().map(|c| c.mpv.clone())) {
        refresh_gpu_async(ui, &mpv);
    }
    RT.with_borrow_mut(|rt| {
        let t = rt.status_timer.get_or_insert_with(Timer::default);
        if !t.running() {
            t.start(TimerMode::Repeated, STATUS_EVERY, status_tick);
        }
    });
}

/// Change the settings, persist them, apply.
fn update(app: &Arc<AppState>, f: impl FnOnce(&mut VisionSettings)) {
    let _ = app.with(|s, _| f(&mut s.vision));
    crate::bridge::persist::save_debounced(app);
    apply_now();
}

fn set_enabled(v: &mut VisionSettings, on: bool) {
    v.enabled = on;
    // Switching on with nothing chosen would change nothing: start from Smart.
    if on && v.profile == "original" && v.audio == "original" {
        v.profile = "smart".into();
    }
}

/// The one-key master switch (also the panel's switch).
pub(crate) fn toggle(ui: &MainWindow, app: &Arc<AppState>) {
    let _ = app.with(|s, _| {
        let on = !s.vision.enabled;
        set_enabled(&mut s.vision, on);
    });
    crate::bridge::persist::save_debounced(app);
    let s = settings(app);
    if !s.enabled {
        RT.with_borrow_mut(|rt| rt.pending_toggle_toast = false);
        apply_now();
        ui.set_toast("Orijinal görüntü ve ses".into());
    } else {
        let mpv_ready = RT.with_borrow(|rt| rt.ctx.as_ref().is_some_and(|c| c.mpv.get().is_ok()));
        if mpv_ready {
            RT.with_borrow_mut(|rt| rt.pending_toggle_toast = true);
            apply_now();
        } else {
            ui.set_toast(format!("Vision açık · {}", ui.global::<VisionState>().get_active()).into());
        }
    }
}

fn set_value(v: &mut VisionSettings, key: &str, val: &str) {
    match key {
        "profile" => {
            v.profile = val.into();
            if val == "original" {
                v.enabled = v.audio != "original" && v.enabled;
            } else {
                v.enabled = true;
            }
        }
        "audio" => {
            v.audio = val.into();
            if val != "original" {
                v.enabled = true;
            } else if v.profile == "original" {
                v.enabled = false;
            }
        }
        "upscaler" => v.upscaler = val.into(),
        "sharpness" => v.sharpness = val.into(),
        "deband" => v.deband = val.into(),
        "denoise" => v.denoise = val == "on",
        _ => {}
    }
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    RT.with_borrow_mut(|rt| rt.ctx = Some(Ctx { ui: ui.as_weak(), mpv: mpv_state.clone(), app: app_state.clone() }));
    // Seed the panel from the saved settings; nothing touches mpv until a file loads.
    let s = settings(app_state);
    let vs = ui.global::<VisionState>();
    vs.set_enabled(s.enabled);
    vs.set_profile(s.profile.as_str().into());
    vs.set_audio(s.audio.as_str().into());
    vs.on_set_enabled({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move |on| {
            let Some(ui) = ui_w.upgrade() else { return };
            if on != settings(&app).enabled {
                toggle(&ui, &app);
            }
        }
    });
    vs.on_set({
        let app = app_state.clone();
        move |k, v| update(&app, |s| set_value(s, k.as_str(), v.as_str()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_and_audio_choices_drive_the_master_switch() {
        let mut v = VisionSettings::default();
        set_value(&mut v, "profile", "balanced");
        assert!(v.enabled && v.profile == "balanced");
        set_value(&mut v, "audio", "night");
        set_value(&mut v, "profile", "original");
        assert!(v.enabled, "audio still active");
        set_value(&mut v, "audio", "original");
        assert!(!v.enabled, "nothing left to do: off");

        let mut v = VisionSettings { enabled: false, audio: "original".into(), ..VisionSettings::default() };
        set_enabled(&mut v, true);
        assert_eq!(v.profile, "smart", "switching on with nothing chosen starts Smart");
        set_enabled(&mut v, false);
        set_enabled(&mut v, true);
        assert_eq!(v.profile, "smart", "keeps the choice across toggles");
        set_value(&mut v, "denoise", "on");
        assert!(v.denoise);
    }

    #[test]
    fn reset_and_end_file_bump_seq_and_clear_in_flight() {
        let gen0 = COUNTERS_GEN.load(Ordering::Acquire);
        let seq0 = RT.with_borrow_mut(|rt| {
            rt.apply_in_flight = true;
            rt.apply_dirty = true;
            rt.perf_file_loaded = Some(Instant::now());
            rt.apply_seq
        });

        reset_for_file();
        let (seq1, in_flight1, dirty1, perf1) =
            RT.with_borrow(|rt| (rt.apply_seq, rt.apply_in_flight, rt.apply_dirty, rt.perf_file_loaded.is_some()));
        assert_eq!(seq1, seq0.wrapping_add(1));
        assert!(!in_flight1 && !dirty1 && !perf1);
        assert_eq!(COUNTERS_GEN.load(Ordering::Acquire), gen0 + 1);

        RT.with_borrow_mut(|rt| {
            rt.apply_in_flight = true;
            rt.apply_dirty = true;
            rt.governed = true;
        });
        on_end_file();
        let (seq2, in_flight2, dirty2, governed2) =
            RT.with_borrow(|rt| (rt.apply_seq, rt.apply_in_flight, rt.apply_dirty, rt.governed));
        assert_eq!(seq2, seq1.wrapping_add(1));
        assert!(!in_flight2 && !dirty2 && !governed2);
        assert_eq!(COUNTERS_GEN.load(Ordering::Acquire), gen0 + 2);
    }
}
