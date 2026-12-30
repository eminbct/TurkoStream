//! Motion: frames made between the film's own.
//!
//! Pure decisions — eligibility, the filter string, quality profiles,
//! and runtime governor stepping — so they are testable without a GPU.
//! `bridge::motion` applies them to mpv. The user only sees off or on.
//!
//! - **RIFE 4.25 Lite** is the engine. It runs in libmpv's own `rife` filter on
//!   rife.cpp (Vulkan) and doubles progressive SDR, HDR10 and the HDR10 or HLG base of
//!   Dolby Vision 7 and 8 (23.976→47.952, 25→50, 30→60), offered whenever the
//!   doubled rate fits the display. The network looks at a smaller picture;
//!   new frames are sampled from the full one. It needs a system-memory round
//!   trip.
//! - **GPU Motion** stands in where RIFE cannot run. It is libplacebo's own
//!   interpolation inside `vo=gpu-next`: no copy-back, and
//!   frames for every refresh of the display.
//! - Dolby Vision Profile 5 has no base picture either could use without
//!   losing its colours or its pace: it plays as it is.

pub mod device;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Persisted settings
// ---------------------------------------------------------------------------

/// What the user chose. Strings on disk so an unknown value from another build
/// falls back to its default instead of failing the settings file. An `engine`
/// saved by an older build is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionSettings {
    /// "off" | "x2" (legacy "auto" | "60" | "120" map to "x2" via `Mode::parse`).
    pub mode: String,
    /// "auto" | "quality" | "balanced" | "performance".
    pub quality: String,
    /// GPU Motion stands in for RIFE. Decided while running, never saved.
    #[serde(skip)]
    pub gpu: bool,
}

impl MotionSettings {
    pub const fn is_gpu(&self) -> bool {
        self.gpu
    }

    /// The choice as this machine can run it: GPU Motion without a RIFE package.
    pub fn on(mut self, caps: Option<&Caps>) -> Self {
        self.gpu = caps.is_some_and(|c| c.gpu_motion && !c.rife_available);
        self
    }
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self { mode: "off".into(), quality: "auto".into(), gpu: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    X2,
}

impl Mode {
    pub fn parse(s: &str) -> Self {
        match s {
            "x2" | "auto" | "60" | "120" => Self::X2,
            _ => Self::Off,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::X2 => "x2",
        }
    }
}

/// How much work goes into a frame: `gpu_motion_options`, or the best
/// level RIFE may pick. Ordered heaviest first: stepping down is `lighter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    Quality,
    Balanced,
    Performance,
}

impl Quality {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "quality" => Some(Self::Quality),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Quality => "Kalite",
            Self::Balanced => "Dengeli",
            Self::Performance => "Performans",
        }
    }

    pub const fn lighter(self) -> Option<Self> {
        match self {
            Self::Quality => Some(Self::Balanced),
            Self::Balanced => Some(Self::Performance),
            Self::Performance => None,
        }
    }

    /// What "auto" starts from.
    pub const AUTO: Self = Self::Balanced;
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// The playing video, as mpv reports it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Source {
    /// Demuxer frame rate (`container-fps`): the source's, not the filter output's.
    pub fps: f64,
    /// Container or track metadata only. Planner fallbacks stay out of the UI.
    pub reported_fps: f64,
    pub display_fps: f64,
    pub w: u32,
    pub h: u32,
    /// Pixels of the monitor showing the video, 0 when unknown.
    pub screen_w: u32,
    pub screen_h: u32,
    /// `hwdec-current`: "d3d11va", "d3d11va-copy", "no", "" …
    pub hwdec: String,
    /// The decoded surface format: `hw-pixelformat` for hardware frames,
    /// `pixelformat` otherwise.
    pub format: String,
    pub hdr: bool,
    pub dolby_vision: bool,
    /// Cover art or a still image.
    pub image: bool,
    /// Frame rate variable or not trustworthy (no container rate, demuxer and
    /// container disagree, or the decoded rate drifts from it): an undoubled
    /// reading then says nothing permanent about the profile.
    pub vfr: bool,
    /// Decoder codec, range and matrix, DV profile ("" when there is none or
    /// it is unknown), current frame field flag.
    pub codec: String,
    pub colorlevels: String,
    pub colormatrix: String,
    pub dv_profile: String,
    pub interlaced: bool,
}

impl Source {
    pub fn known(&self) -> bool {
        self.fps > 0.0 && self.h > 0
    }

    /// Any profile, also one with an HDR10 base picture. `dolby_vision` is
    /// Profile 5 alone.
    pub fn any_dolby_vision(&self) -> bool {
        self.dolby_vision || !self.dv_profile.is_empty() || self.colormatrix == "dolbyvision"
    }
}

/// Size Motion works at when it is smaller than the source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub w: u32,
    pub h: u32,
    /// `d3d11vpp=scale` that yields exactly `w`x`h`.
    pub scale: f32,
}

/// Pixels the screen cannot show only cost work and memory: interpolate at the
/// size that fits the monitor.
pub fn fit(src: &Source) -> Option<Fit> {
    if src.w == 0 || src.h == 0 || src.screen_w == 0 || src.screen_h == 0 || crate::services::video::ab("rife.scale") == Some("off") {
        return None;
    }
    let f = (f64::from(src.screen_w.max(1280)) / f64::from(src.w)).min(f64::from(src.screen_h.max(720)) / f64::from(src.h));
    // A few percent fewer pixels do not pay for another resampling.
    if f > 0.9 {
        return None;
    }
    let size = |scale: f32| {
        // Exactly what vf_d3d11vpp computes: truncate, then round up to even.
        let even = |v: u32| ((scale * v as f32) as u32).next_multiple_of(2);
        Fit { w: even(src.w), h: even(src.h), scale }
    };
    let w = (f64::from(src.w) * f).round() as u32 / 4 * 4;
    let near = |k: u32| size((w.saturating_sub(4 * k) as f32 + 0.25) / src.w as f32);
    // mpv rounds the crop separately; it must not reach past the picture.
    let legal = |s: &Fit| (s.scale * src.w as f32).round() as u32 <= s.w && (s.scale * src.h as f32).round() as u32 <= s.h;
    // Both sides divisible by four where the shape allows it.
    (0..12).map(near).find(|s| legal(s) && s.w % 4 == 0 && s.h % 4 == 0).or_else(|| (0..12).map(near).find(legal))
}

/// What this machine offers, probed once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caps {
    pub device_id: String,
    pub issue: Option<String>,
    pub hybrid: bool,
    pub gpu: String,
    /// PCI vendor id, 0 when unknown.
    pub vendor: u16,
    /// This libmpv has the `rife` filter and `media/rife/` is verified.
    pub rife_available: bool,
    /// The loaded libmpv has `motion-algo` (libplacebo motion interpolation).
    pub gpu_motion: bool,
}

pub const VENDOR_AMD: u16 = 0x1002;

/// How the frames reach the interpolation backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// libmpv's `vf_rife` (inference on Vulkan, frames as in `rife_shares`).
    Rife,
    /// libplacebo inside the VO: decoded textures never leave the GPU.
    Gpu,
}

pub const NO_RIFE: &str = "RIFE çalışma zamanı (media/rife) bulunamadı";
pub const NO_GPU_MOTION: &str = "Bu libmpv sürümünde GPU Motion yok (motion-algo)";
pub const DV5_NOTE: &str = "Dolby Vision Profile 5'te RIFE desteklenmiyor; akıcı hareket için Kaynaklar'dan HDR10/SDR sürüm seçebilirsiniz.";

/// The status line while GPU Motion stands in for RIFE.
pub fn spare_note(why: &str) -> String {
    format!("Akıcı · yedek motor ({why})")
}

/// Whether GPU Motion can run, and the rate it presents at: the display's.
/// Not on Dolby Vision: its shaders are not among the prepared ones, so the
/// film would stutter while they compile, and motion search on the reshaped
/// picture misses frames from time to time even afterwards.
pub fn gpu_motion_target(src: &Source, caps: &Caps) -> Result<f64, String> {
    if !caps.gpu_motion {
        return Err(NO_GPU_MOTION.into());
    }
    if src.any_dolby_vision() {
        return Err("Yedek motor Dolby Vision videoda kullanılmıyor: orijinal kare hızı".into());
    }
    if src.image {
        return Err("Hareketsiz görsel".into());
    }
    if !src.known() {
        return Err("Kaynak kare hızı henüz bilinmiyor".into());
    }
    if src.display_fps <= 1.0 {
        return Err("Ekranın yenileme hızı henüz bilinmiyor".into());
    }
    // 59.94 on 60 Hz: one refresh per frame, nothing to fill in.
    if src.fps >= src.display_fps * 0.98 {
        return Err(format!("Ekran {:.0} Hz, video {} fps: ara kareye yer yok.", src.display_fps, fps_txt(src.fps)));
    }
    Ok(src.display_fps)
}

/// mpv properties for `q`, in writing order. The fine block size may never
/// exceed the coarse one, so it goes down first.
///
/// Strength and quality radius set how much of a new frame follows the motion.
/// Too little, and it falls back to a blend that eases in and out between two
/// source frames: on a fast display that reads as speeding up and slowing down.
/// A wider radius than this measured no better.
/// `gpu.strength` and `gpu.qradius` override them when measuring.
pub fn gpu_motion_options(q: Quality) -> [(&'static str, &'static str); 11] {
    let ab = |k, v| crate::services::video::ab(k).unwrap_or(v);
    // Strength, quality radius, coarse and fine block, trace steps, coarse and
    // fine search radius, inpaint threshold, scale.
    let [strength, radius, coarse, fine, trace, far, near, inpaint, scale] = match q {
        Quality::Quality => ["0.65", "0.0625", "4", "1", "5", "6", "2", "0.45", "1"],
        Quality::Balanced => ["0.55", "0.0625", "8", "1", "3", "4", "2", "0.40", "1"],
        Quality::Performance => ["0.30", "0.0625", "16", "2", "1", "4", "1", "0.35", "0.5"],
    };
    [
        ("motion-algo", "gather"),
        ("motion-block-size-fine", "1"),
        ("motion-block-size-coarse", coarse),
        ("motion-block-size-fine", fine),
        ("motion-strength", ab("gpu.strength", strength)),
        ("motion-trace-steps", trace),
        ("motion-search-radius-coarse", far),
        ("motion-search-radius-fine", near),
        ("motion-inpaint-threshold", inpaint),
        ("motion-quality-radius", ab("gpu.qradius", radius)),
        ("motion-scale", scale),
    ]
}

/// How frames follow the display's clock: option, value under GPU Motion,
/// value without it.
///
/// - At its default, `interpolation-threshold` turns interpolation off and on
///   again while the measured rate wanders around a whole multiple.
/// - `tscale` blends where the motion is not trusted. `oversample` holds the
///   source frame there, which reads as a jump back to 24 fps.
pub fn gpu_motion_pacing() -> [(&'static str, &'static str, &'static str); 2] {
    let ab = |k, v| crate::services::video::ab(k).unwrap_or(v);
    [
        ("interpolation-threshold", ab("gpu.threshold", "-1"), "0.01"),
        ("tscale", ab("gpu.tscale", "mitchell"), ab("mpv.tscale", "oversample")),
    ]
}

/// Whether RIFE can run on this source and machine, and on which engine.
pub fn rife_backend(src: &Source, caps: &Caps, failed: bool) -> Result<Feed, String> {
    if !caps.rife_available {
        return Err(NO_RIFE.into());
    }
    if failed {
        return Err("RIFE bu GPU/çözünürlükte çalışmadı".into());
    }
    if src.image {
        return Err("Hareketsiz görsel".into());
    }
    if !src.known() {
        return Err("Kaynak kare hızı henüz bilinmiyor".into());
    }
    if src.dolby_vision {
        return Err(DV5_NOTE.into());
    }
    if src.interlaced {
        return Err("Geçmeli video için Motion kapalı.".into());
    }
    let hw_surface = matches!(src.format.as_str(), "d3d11" | "dxva2_vld" | "d3d11va_vld");
    let direct_hwdec = !src.hwdec.is_empty() && src.hwdec != "no" && !src.hwdec.ends_with("-copy");
    if hw_surface && direct_hwdec {
        return Ok(Feed::Rife);
    }
    if src.format.is_empty() || hw_surface || src.format == "vulkan" {
        return Err("Video yüzeyi henüz hazır değil".into());
    }
    let ok_fmt = matches!(
        src.format.as_str(),
        "nv12"
            | "p010"
            | "p016"
            | "yuv420p"
            | "yuvj420p"
            | "yuv420p10"
            | "yuv420p10le"
            | "yuv420p16"
            | "yuv422p"
            | "yuv422p10"
            | "yuv422p10le"
            | "yuv444p"
            | "yuv444p10"
    );
    if !ok_fmt {
        return Err(format!(
            "Renk formatı {} RIFE için desteklenmiyor (yalnız 8/10-bit 4:2:0/4:2:2/4:4:4)",
            src.format
        ));
    }
    Ok(Feed::Rife)
}

fn fps_txt(f: f64) -> String {
    let s = format!("{f:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_owned()
}

/// Does RIFE's 2× output (`23.976→47.952`, `25→50`, `29.97→59.94`, `30→60`,
/// `60→120`) fit the display's refresh rate?
pub fn doubled_fits(src: &Source) -> Result<(), String> {
    let out = src.fps * 2.0;
    // Frames the display cannot show are dropped work. 2 % slack: 59.94 on 60,
    // 119.88 on 120, display-resample absorbs the rest.
    if src.display_fps <= 0.0 || out <= src.display_fps * 1.02 {
        Ok(())
    } else {
        Err(format!("Ekranın yenileme hızı {:.0} Hz. {} fps için yetersiz.", src.display_fps, fps_txt(out)))
    }
}

/// The network's picture and last block for frames of `lines` lines (the
/// shorter side of what RIFE is given). The fourth block refines edges in
/// motion. Where the model lacks a level it takes the best one below: 1080/3
/// above 1440 lines. Only fixed levels: the `Governor` alone decides about a
/// lighter one, from the frames the filter leaves out. `rife.level` overrides
/// it when measuring.
pub fn rife_level(q: Quality, lines: u32) -> &'static str {
    crate::services::video::ab("rife.level").unwrap_or(match q {
        Quality::Quality if lines > 1080 => "1080/4",
        Quality::Quality | Quality::Balanced => "720/4",
        Quality::Performance => "480/3",
    })
}

/// Whether the decoder's D3D11 textures go to RIFE on the GPU. The filter keeps
/// its queue at 5 new frames then: its pool has 16 textures, and once none is
/// free it goes on through system memory for good, as it does on a driver that
/// cannot share. `rife.share=no` uses system memory from the start.
pub fn rife_shares() -> bool {
    crate::services::video::ab("rife.share") != Some("no")
}

/// RIFE's 2x between the film's own frames, which pass through bit-exact. Never
/// `fps`: one new frame half way between every two of the film's, whatever the
/// display. `shrink` is for frames `d3d11vpp` did not scale down already; the
/// filter shrinks in system memory only, so nothing is shared then.
/// The paths keep their backslashes, `LoadLibraryExW` wants them.
pub fn rife_vf_string(library: &str, model: &str, level: &str, shrink: Option<Fit>, share: bool) -> String {
    let quoted = |v: &str| format!("%{}%{v}", v.len());
    let share = if share && shrink.is_none() { "yes" } else { "no" };
    let size = shrink.map_or_else(String::new, |f| format!(":max-width={}:max-height={}", f.w, f.h));
    format!("rife={RIFE_CONTRACT}:share-memory={share}:level={level}:library={}:model={}{size}", quoted(library), quoted(model))
}

/// What the filter has to understand beyond the original one's options.
/// `same=0`: its still-frame test also holds a frame in slow pans, which reads
/// as a stop. The threshold for a cut (0.8) is fixed, there is no option for it.
pub const RIFE_CONTRACT: &str = "factor=2:same=0";

/// `vf-metadata` of the filter. The counts are totals since it went in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RifeStatus {
    pub state: String,
    pub error: String,
    pub level: String,
    pub made: u64,
    /// The film's frame again where a new one makes no sense: at a cut, over a
    /// gap, in a still picture. They keep the cadence whole.
    pub duplicates: u64,
    /// New frames there was no time for.
    pub left_out: u64,
    pub frame_p95_ms: f64,
    /// It computes on the CPU.
    pub processor: bool,
    /// The last frame stayed on the GPU. `false` while it opens, and for good
    /// once the filter fell back to system memory.
    pub hw_shared: bool,
}

impl RifeStatus {
    /// `None` while the filter is not there yet.
    pub fn parse(metadata: &str) -> Option<Self> {
        let v = serde_json::from_str::<serde_json::Value>(metadata).ok()?;
        // mpv's metadata holds text, also for numbers.
        let text = |k: &str| match &v[k] {
            serde_json::Value::String(s) => s.trim().to_owned(),
            serde_json::Value::Null => String::new(),
            other => other.to_string(),
        };
        let count = |k: &str| text(k).parse().unwrap_or_default();
        Some(Self {
            state: Some(text("state")).filter(|s| !s.is_empty())?,
            error: text("error"),
            level: text("level"),
            made: count("made"),
            duplicates: count("duplicates"),
            left_out: count("left-out"),
            frame_p95_ms: text("frame-p95-ms").parse().unwrap_or_default(),
            processor: text("processor") == "yes",
            hw_shared: text("hw-shared") == "yes",
        })
    }
}

/// What a tick says about the filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RifeReport {
    /// The model and the driver are not ready. Says nothing about the GPU.
    Opening,
    /// For `CopyWatch`: whether new frames came since the last tick.
    Making(Option<bool>),
    /// For good. The filter only hands on the film's frames.
    Failed(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RifeWatch {
    opening: u32,
    /// `made` and `duplicates`: a still scene is not a filter that has stopped.
    frames: Option<u64>,
}

/// Half a minute: a driver may compile everything on the first use.
const OPENING_TICKS: u32 = 15;

impl RifeWatch {
    /// `disturbed`: paused, seeking or buffering since the last tick.
    pub fn read(&mut self, s: &RifeStatus, disturbed: bool) -> RifeReport {
        if s.state == "failed" {
            return RifeReport::Failed(s.error.clone());
        }
        if s.processor {
            return RifeReport::Failed("GPU yerine işlemci seçildi".into());
        }
        if matches!(s.state.as_str(), "waiting" | "opening") {
            self.frames = None;
            self.opening += u32::from(!disturbed);
            return if self.opening <= OPENING_TICKS { RifeReport::Opening } else { RifeReport::Making(Some(false)) };
        }
        self.opening = 0;
        // Fewer than before: another filter has taken its place.
        let frames = s.made + s.duplicates;
        let last = self.frames.replace(frames).filter(|&last| last <= frames);
        RifeReport::Making(last.map(|last| frames > last))
    }
}

/// Two-second ticks of undisturbed playback without new frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyWatch(u32);

/// Longer than the seconds after a seek or a change of level.
const COPY_TICKS: u32 = 4;

impl CopyWatch {
    /// A pause, seek or buffering: the streak says nothing any more.
    pub const fn interrupted(&mut self) {
        self.0 = 0;
    }

    /// `true` once RIFE has to be given up.
    pub const fn tick(&mut self, making: Option<bool>) -> bool {
        match making {
            Some(true) => self.0 = 0,
            Some(false) => self.0 += 1,
            None => {}
        }
        self.0 >= COPY_TICKS
    }
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Plan identity key (`rife:...`, `gpu:...`). For RIFE `bridge::motion` puts
    /// `rife=...` in the `vf` chain.
    pub filter: Option<String>,
    pub feed: Option<Feed>,
    pub quality: Option<Quality>,
    /// RIFE's `rife_level`, part of `filter`'s identity.
    pub level: &'static str,
    pub source_fps: f64,
    pub target_fps: f64,
    /// Smaller working size, part of `filter`'s identity.
    pub fit: Option<Fit>,
    /// Dolby Vision over an HDR10 or HLG base, part of `filter`'s identity: RIFE
    /// gets the base alone. The metadata belongs to one film frame; mpv would
    /// put the first one's on every frame that comes back.
    pub strip_dv: bool,
    /// Shown under the status; empty when there is nothing to explain.
    pub note: String,
}

impl Plan {
    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.filter.is_some()
    }

    pub fn is_gpu(&self) -> bool {
        self.feed == Some(Feed::Gpu)
    }

    pub fn is_rife(&self) -> bool {
        self.feed == Some(Feed::Rife)
    }
}

#[cfg(test)]
pub fn filter_string(q: Quality) -> String {
    format!("rife:{}", q.id())
}

fn fit_id(fit: Option<Fit>) -> String {
    fit.map_or_else(String::new, |f| format!(":{}x{}", f.w, f.h))
}

fn plan_rife(src: &Source, caps: &Caps, failed: bool, start: Quality) -> Result<Plan, String> {
    let feed = rife_backend(src, caps, failed)?;
    doubled_fits(src)?;
    let fit = fit(src);
    let lines = fit.map_or(src.w.min(src.h), |f| f.w.min(f.h));
    let level = rife_level(start, lines);
    Ok(Plan {
        filter: Some(format!(
            "rife:4.25-lite-exits:{}:{level}:{:.5}{}{}",
            start.id(),
            src.fps,
            fit_id(fit),
            if src.any_dolby_vision() { ":base" } else { "" }
        )),
        fit,
        strip_dv: src.any_dolby_vision(),
        level,
        feed: Some(feed),
        quality: Some(start),
        source_fps: src.fps,
        target_fps: src.fps * 2.0,
        note: String::new(),
    })
}

/// `filter` is only the plan's identity here: nothing goes into the `vf` chain.
fn plan_gpu(src: &Source, caps: &Caps, start: Quality) -> Result<Plan, String> {
    Ok(Plan {
        target_fps: gpu_motion_target(src, caps)?,
        filter: Some(format!("gpu:{}", start.id())),
        feed: Some(Feed::Gpu),
        quality: Some(start),
        source_fps: src.fps,
        ..Plan::default()
    })
}

/// `start` is the quality to run (already resolved from the setting, the cache
/// and the governor); `off_by_governor` means the GPU could not keep up even at
/// the lightest setting.
#[cfg_attr(not(test), allow(dead_code))]
pub fn plan(s: &MotionSettings, src: &Source, caps: &Caps, failed: bool, start: Quality, off_by_governor: bool) -> Plan {
    plan_stopped(s, src, caps, failed, start, off_by_governor.then_some(&StopReason::GpuOverload))
}

/// Why Motion was switched off for the current file. Only `GpuOverload` may be
/// reported as "GPU yetişmedi"; a failing filter must not hide behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    GpuOverload,
    FilterError(String),
    NoFpsGain,
    Stalled,
}

impl StopReason {
    pub fn note(&self) -> String {
        match self {
            Self::GpuOverload => "GPU yetişmedi: orijinal kare hızına dönüldü".into(),
            Self::FilterError(why) if why.is_empty() => "Motion filtresi başlatılamadı/hata verdi".into(),
            Self::FilterError(why) => format!("Motion filtresi başlatılamadı/hata verdi: {why}"),
            Self::NoFpsGain | Self::Stalled => "Motion kare hızını artıramadı: orijinal kare hızına dönüldü".into(),
        }
    }
}

pub fn plan_stopped(s: &MotionSettings, src: &Source, caps: &Caps, failed: bool, start: Quality, stop: Option<&StopReason>) -> Plan {
    if Mode::parse(&s.mode) == Mode::Off {
        return Plan::default();
    }
    let off = |note: String| Plan { note, ..Plan::default() };
    if src.dolby_vision {
        return off(DV5_NOTE.into());
    }
    if let Some(stop) = stop {
        return off(stop.note());
    }
    if !s.is_gpu() {
        return plan_rife(src, caps, failed, start).unwrap_or_else(off);
    }
    let why = if caps.rife_available { "RIFE bu bilgisayarda çalışmadı" } else { "RIFE paketi eksik" };
    match plan_gpu(src, caps, start) {
        Ok(p) => Plan { note: spare_note(why), ..p },
        Err(why) => off(why),
    }
}

/// Pick source fps from demuxer properties first; only fall back to
/// `estimated-vf-fps` when the filter is not active (otherwise it reports 2x).
/// With the filter in and no demuxer rate (some HLS/raw streams), the rate
/// read before the filter went in (`prev_fps`) still holds: returning 0 made
/// `Verified` re-plan with an unknown source and remove the filter it had
/// just confirmed.
pub fn pick_source_fps(container_fps: f64, demux_fps: f64, estimated_vf_fps: f64, filter_active: bool, prev_fps: f64) -> f64 {
    if container_fps > 0.0 {
        container_fps
    } else if demux_fps > 0.0 {
        demux_fps
    } else if filter_active {
        prev_fps.max(0.0)
    } else if estimated_vf_fps > 0.0 {
        estimated_vf_fps
    } else {
        0.0
    }
}

/// Whether the source rate cannot be trusted as constant (see `Source::vfr`).
/// `estimated_vf_fps` is only compared while the filter is out (it reads 2x
/// with it in) and once it is known.
pub fn is_vfr(container_fps: f64, demux_fps: f64, estimated_vf_fps: f64, filter_active: bool) -> bool {
    let off = |a: f64, b: f64, tol: f64| (a - b).abs() / b > tol;
    if container_fps <= 1.0 {
        return true;
    }
    if demux_fps > 1.0 && off(demux_fps, container_fps, 0.02) {
        return true;
    }
    !filter_active && estimated_vf_fps > 1.0 && off(estimated_vf_fps, container_fps, 0.10)
}

/// An undoubled output is a fact about the profile, worth keeping in
/// `motion-profiles.json`, only on a constant-rate source whose output sat at
/// 1x (the filter passed frames through). Anything else (VFR, a stream with
/// no rate, a partial rise) may be the source, not the filter.
pub fn failure_is_persistent(src: &Source, out_fps: f64) -> bool {
    !src.vfr && src.fps > 1.0 && out_fps > 0.0 && (out_fps / src.fps - 1.0).abs() < 0.08
}

/// The quality to start a file with.
pub fn start_quality(s: &MotionSettings, cached: Option<Quality>) -> Quality {
    match Quality::parse(&s.quality) {
        Some(q) => q,
        None if !s.is_gpu() => cached.unwrap_or(Quality::Balanced).max(Quality::Balanced),
        None => cached.unwrap_or(Quality::AUTO),
    }
}

/// Resolve the starting quality against cached failures: in `auto`, skip a
/// quality that previously failed to double and try its lighter tier instead
/// of locking out the whole resolution bucket.
pub fn resolve_start_quality(s: &MotionSettings, cache: &ProfileCache, key: &str) -> (Quality, bool) {
    let mut q = start_quality(s, cache.quality(key));
    if Quality::parse(&s.quality).is_some() {
        return (q, cache.failed(key, q));
    }
    while cache.failed(key, q) {
        match q.lighter() {
            Some(next) => q = next,
            None => return (q, true),
        }
    }
    (q, false)
}

/// Next untried lighter quality when `current` failed to double its output.
pub fn next_quality_after_failure(current: Quality, cache: &ProfileCache, key: &str) -> Option<Quality> {
    let mut q = current.lighter()?;
    while cache.failed(key, q) {
        q = q.lighter()?;
    }
    Some(q)
}

// ---------------------------------------------------------------------------
// Runtime check and governor
// ---------------------------------------------------------------------------

/// One reading of mpv's counters while Motion runs.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sample {
    pub dropped: u64,
    pub delayed: u64,
    /// `estimated-vf-fps`: what actually leaves the filter chain. GPU Motion
    /// has no filter: the planned rate while its passes run, else the source's.
    pub out_fps: f64,
    /// Estimated render duty (including redraws) when considering recovery.
    /// Absence is not evidence of spare capacity.
    pub render_load: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to do.
    Hold,
    /// Output measured at about twice the source: the backend really works.
    Verified,
    /// Output never doubled: the backend is not doing its job here.
    Broken,
    /// Output fps stayed 0 past the bounded startup wait: disable for this file
    /// without marking the profile cache broken.
    Stalled,
    Lower(Quality),
    Raise(Quality),
    Off,
}

/// Two-second ticks. Steps only on sustained evidence (two bad readings in a
/// row). Automatic quality can try one tier back after a minute of measured
/// headroom. A failed probe caps further upgrades for this file.
#[derive(Debug, Clone)]
pub struct Governor {
    pub quality: Quality,
    source: f64,
    target: f64,
    bad: u32,
    since_change: u32,
    low_out: u32,
    zero_out: u32,
    pub verified: bool,
    good: u32,
    automatic: bool,
    ceiling: Quality,
    spare: u32,
    probing: bool,
    /// GPU Motion: all its work shows in `render_load`.
    gpu: bool,
}

/// Ticks between steps (2 s each).
pub const COOLDOWN_TICKS: u32 = 5;
/// Shared VO pacing threshold per two-second sample while FRC is active.
pub const DELAYED_PER_TICK: u64 = 8;
/// Clean ticks before a working profile is worth remembering.
pub const GOOD_TICKS_TO_CACHE: u32 = 10;
const RECOVERY_TICKS: u32 = 30;
/// Bounded wait (2 s each) for unverified `out_fps == 0` samples before giving up on this file.
pub const MAX_ZERO_OUT_TICKS: u32 = 6;

impl Governor {
    pub const fn new(q: Quality, source_fps: f64, target_fps: f64) -> Self {
        Self {
            quality: q, source: source_fps, target: target_fps, bad: 0, since_change: COOLDOWN_TICKS,
            low_out: 0, zero_out: 0, verified: false, good: 0,
            automatic: true, ceiling: q, spare: 0, probing: false, gpu: false,
        }
    }

    pub fn for_plan(q: Quality, plan: &Plan, settings: &MotionSettings) -> Self {
        Self {
            automatic: Quality::parse(&settings.quality).is_none(),
            ceiling: if plan.is_rife() { q } else { Quality::AUTO },
            gpu: plan.is_gpu(),
            ..Self::new(q, plan.source_fps, plan.target_fps)
        }
    }

    pub fn recovery_candidate(&self) -> Option<Quality> {
        if !self.automatic || !self.verified || self.quality <= self.ceiling {
            return None;
        }
        match self.quality {
            Quality::Performance => Some(Quality::Balanced),
            Quality::Balanced => Some(Quality::Quality),
            Quality::Quality => None,
        }
    }

    pub const fn automatic(&self) -> bool {
        self.automatic
    }

    pub const fn source(&self) -> f64 {
        self.source
    }

    pub const fn target(&self) -> f64 {
        self.target
    }

    /// Output fps threshold above which interpolation is considered verified.
    /// Scales cleanly with variable ratios (e.g. 24→48 => 36, 23.976→60 => 42,
    /// 23.976→120 => 72, 48→60 => 54).
    pub fn verify_threshold(&self) -> f64 {
        let src = if self.source > 0.0 { self.source } else { self.target / 2.0 };
        let mid = (self.target - src).mul_add(0.5, src);
        mid.max(src * 1.08)
    }

    /// The plan's source or output rate changed mid-file: judge `slow` and
    /// verification against the new rates, and start the streaks over.
    pub fn set_rates(&mut self, source_fps: f64, target_fps: f64) {
        self.source = source_fps;
        self.target = target_fps;
        self.reset_transient();
        self.good = 0;
    }

    pub const fn in_cooldown(&self) -> bool {
        self.since_change < COOLDOWN_TICKS
    }

    /// Discard in-flight streak counters after buffering, pause, seek, or filter-chain churn.
    pub fn reset_transient(&mut self) {
        self.bad = 0;
        self.good = 0;
        self.spare = 0;
        self.low_out = 0;
        self.zero_out = 0;
    }

    pub fn tick(&mut self, prev: &Sample, cur: &Sample) -> Verdict {
        self.since_change = self.since_change.saturating_add(1);
        if cur.dropped < prev.dropped || cur.delayed < prev.delayed {
            self.reset_transient();
            return Verdict::Hold;
        }
        let drops = cur.dropped - prev.dropped;
        let delayed = cur.delayed.saturating_sub(prev.delayed);
        if !self.verified {
            // mpv's estimate needs a few frames; three positive low readings
            // mean the filter is passing frames through without interpolating,
            // while zero-fps readings (stalled/warming up) have their own bounded wait.
            if cur.out_fps > self.verify_threshold() {
                self.verified = true;
                self.low_out = 0;
                self.zero_out = 0;
                return Verdict::Verified;
            }
            if cur.out_fps <= 0.0 {
                self.zero_out += 1;
                return if self.zero_out >= MAX_ZERO_OUT_TICKS { Verdict::Stalled } else { Verdict::Hold };
            }
            self.low_out += 1;
            return if self.low_out >= 3 { Verdict::Broken } else { Verdict::Hold };
        }
        let slow = cur.out_fps > 0.0 && cur.out_fps < self.target * 0.92;
        // Late frames alone are mpv's vsync-deviation estimate, not load: with
        // FRC on (RX 7800 XT, 1080p24→48, 240 Hz) it runs 4–13 per tick, and
        // bursts after a seek, while nothing drops and the output holds 47.95.
        // Counted alone it stepped Motion down to off for the rest of the file.
        // Overload shows as drops; many late frames or a falling output rate
        // count only alongside a dropped one. A low `estimated-vf-fps` alone is
        // what VFR content and stream hiccups read as (no GPU load at all), and
        // counted alone it switched Motion off for the whole file.
        // A GPU Motion overload misses refreshes, which count as late, not dropped.
        let saturated = self.gpu && delayed >= DELAYED_PER_TICK && cur.render_load.is_some_and(|l| l > 0.9);
        let bad = drops >= 2 || (drops >= 1 && (delayed >= DELAYED_PER_TICK || slow)) || saturated;
        self.bad = if bad { self.bad.saturating_add(1) } else { 0 };
        let stable = delayed == 0 && cur.dropped == prev.dropped && (cur.out_fps - self.target).abs() < self.target * 0.02;
        self.good = if stable { self.good.saturating_add(1) } else { 0 };
        if self.bad >= 2 && !self.in_cooldown() {
            return self.step();
        }
        if let Some(next) = self.recovery_candidate() {
            // vo-passes cannot see RIFE's compute. Leave a wide margin,
            // then judge the actual probe by drops, just as for a downgrade.
            let spare = stable && cur.render_load.is_some_and(|load| load > 0.0 && load < 0.30);
            self.spare = if spare { self.spare + 1 } else { 0 };
            if self.spare >= RECOVERY_TICKS {
                self.reset_transient();
                self.quality = next;
                self.since_change = 0;
                self.probing = true;
                return Verdict::Raise(next);
            }
        }
        Verdict::Hold
    }

    /// Lower one step now (also used when Vision asks Motion to give way).
    pub fn step(&mut self) -> Verdict {
        if !self.automatic {
            return Verdict::Hold;
        }
        if self.probing && self.since_change <= RECOVERY_TICKS {
            self.ceiling = self.quality.lighter().unwrap_or(self.quality);
        }
        self.probing = false;
        self.reset_transient();
        self.since_change = 0;
        match self.quality.lighter() {
            Some(q) => {
                self.quality = q;
                Verdict::Lower(q)
            }
            None => Verdict::Off,
        }
    }

    pub const fn worth_caching(&self) -> bool {
        self.verified && self.good == GOOD_TICKS_TO_CACHE
    }
}

/// Warmup and transient-state gate in front of `Governor::tick`. Keeps warmup
/// armed throughout buffering/pause/seek/filter-chain churn and discards stale
/// deltas so transient stalls never masquerade as GPU overload or a broken filter.
#[derive(Debug, Clone, Default)]
pub struct TickGate {
    pub skip: u32,
    pub last: Option<Sample>,
}

impl TickGate {
    pub fn reset(&mut self) {
        self.skip = 0;
        self.last = None;
    }

    pub fn mark_transient(&mut self, warmup: u32, gov: Option<&mut Governor>) {
        self.skip = self.skip.max(warmup);
        self.last = None;
        if let Some(g) = gov {
            g.reset_transient();
        }
    }

    pub fn advance(&mut self, stalled: bool, warmup: u32, cur: Sample, gov: &mut Governor) -> Option<Verdict> {
        if stalled {
            self.mark_transient(warmup, Some(gov));
            return None;
        }
        if self.skip > 0 {
            self.skip -= 1;
            self.last = Some(cur);
            return None;
        }
        let prev = self.last.replace(cur)?;
        Some(gov.tick(&prev, &cur))
    }
}

// ---------------------------------------------------------------------------
// Profile cache
// ---------------------------------------------------------------------------

/// What worked (or did not) per GPU/driver/backend/resolution/format, so a file
/// starts on a profile that fits instead of re-learning it every time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileCache {
    pub entries: BTreeMap<String, CacheEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheEntry {
    pub ok: bool,
    pub quality: String,
    pub out_fps: f64,
    /// Every quality that failed to double in this bucket. `quality` alone
    /// held one, so a second failure erased the first and `auto` retried the
    /// heavier tier on every file. Older files lack it (`serde(default)`).
    pub failed_qualities: Vec<String>,
}

pub fn cache_key(caps: &Caps, src: &Source) -> String {
    // The load follows the size Motion works at, not the file's.
    let res = match fit(src).map_or(src.h, |f| f.h) {
        0..=720 => "720",
        721..=1080 => "1080",
        1081..=1440 => "1440",
        _ => "2160",
    };
    format!(
        "{}|{:04x}|motion3|{res}|{}|{}",
        caps.gpu,
        caps.vendor,
        if src.format.contains("10") { "10bit" } else { "8bit" },
        if src.hdr { "hdr" } else { "sdr" }
    )
}

impl ProfileCache {
    fn path() -> PathBuf {
        crate::brand::data_dir().join("motion-profiles.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            if let Err(e) = std::fs::write(&p, b) {
                tracing::warn!(error = %e, "motion: profile cache not saved");
            }
        }
    }

    pub fn failed(&self, key: &str, quality: Quality) -> bool {
        // Legacy runtime errors had an empty quality and blacklisted the
        // entire bucket even if other files and profiles worked.
        self.entries.get(key).is_some_and(|e| {
            (!e.ok && e.quality == quality.id()) || e.failed_qualities.iter().any(|q| q == quality.id())
        })
    }

    /// Store a verified profile, keeping the failures already known for the bucket.
    pub fn record_ok(&mut self, key: &str, quality: Quality, out_fps: f64) -> bool {
        let mut failed = self.entries.get(key).map(|e| e.failed_qualities.clone()).unwrap_or_default();
        failed.retain(|q| q != quality.id());
        let entry = CacheEntry { ok: true, quality: quality.id().into(), out_fps, failed_qualities: failed };
        if self.entries.get(key) == Some(&entry) {
            return false;
        }
        self.entries.insert(key.to_owned(), entry);
        true
    }

    pub fn quality(&self, key: &str) -> Option<Quality> {
        self.entries.get(key).filter(|e| e.ok).and_then(|e| Quality::parse(&e.quality))
    }

    /// Record a confirmed undoubled-output failure (`out_fps > 0`). Never
    /// overwrites a proven `ok: true` bucket and ignores zero-fps stalls.
    pub fn record_failure(&mut self, key: &str, quality: Quality, out_fps: f64) -> bool {
        if out_fps <= 0.0 || self.entries.get(key).is_some_and(|e| e.ok) {
            return false;
        }
        let mut failed = self.entries.get(key).map(|e| {
            let mut v = e.failed_qualities.clone();
            // Migrate a legacy single-failure entry into the list.
            if !e.ok && !e.quality.is_empty() && !v.contains(&e.quality) {
                v.push(e.quality.clone());
            }
            v
        }).unwrap_or_default();
        if !failed.iter().any(|q| q == quality.id()) {
            failed.push(quality.id().into());
        }
        let entry = CacheEntry { ok: false, quality: quality.id().into(), out_fps, failed_qualities: failed };
        if self.entries.get(key) == Some(&entry) {
            return false;
        }
        self.entries.insert(key.to_owned(), entry);
        true
    }
}

// ---------------------------------------------------------------------------
// Platform probe
// ---------------------------------------------------------------------------

/// The display adapter. Done once off the UI thread when the player starts,
/// which is asked for the rest once it exists.
#[cfg(windows)]
pub fn probe() -> Caps {
    let d = device::detect();
    Caps {
        gpu: d.name,
        hybrid: d.hybrid,
        device_id: d.id,
        vendor: d.vendor as u16,
        issue: d.issue,
        rife_available: false,
        gpu_motion: false,
    }
}

#[cfg(not(windows))]
pub fn probe() -> Caps {
    Caps::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rife_caps() -> Caps {
        Caps {
            gpu: "AMD Radeon RX 7800 XT".into(),
            vendor: VENDOR_AMD,
            rife_available: true,
            ..Caps::default()
        }
    }

    fn src(fps: f64, h: u32) -> Source {
        Source {
            fps,
            display_fps: 240.0,
            w: h * 16 / 9,
            h,
            hwdec: "d3d11va-copy".into(),
            format: "nv12".into(),
            ..Source::default()
        }
    }

    fn on(mode: &str) -> MotionSettings {
        MotionSettings { mode: mode.into(), ..MotionSettings::default() }
    }

    fn made(feed: Feed, source_fps: f64, target_fps: f64) -> Plan {
        Plan { feed: Some(feed), source_fps, target_fps, ..Plan::default() }
    }

    fn gpu_on() -> (MotionSettings, Caps) {
        // No RIFE files: GPU Motion does not need them.
        (MotionSettings { gpu: true, ..on("x2") }, Caps { gpu_motion: true, ..Caps::default() })
    }

    #[test]
    fn gpu_motion_adds_no_filter_and_takes_hdr_but_not_dolby_vision() {
        let (s, caps) = gpu_on();
        let base = Source { hwdec: "d3d11va".into(), format: "d3d11".into(), ..src(23.976, 2160) };
        for src in [
            base.clone(),
            Source { hdr: true, format: "p010".into(), ..base.clone() },
        ] {
            let p = plan(&s, &src, &caps, false, Quality::Balanced, false);
            assert!(p.active() && p.is_gpu(), "{}", p.note);
            // Nothing for `vf`, `hwdec` or the seek mode to follow.
            assert!(p.fit.is_none() && !p.is_rife());
            assert!((p.target_fps - 240.0).abs() < 1e-9);
            assert_eq!(p.note, "Akıcı · yedek motor (RIFE paketi eksik)");
        }
        for profile in ["5", "8"] {
            let dv = Source { hdr: true, dolby_vision: profile == "5", dv_profile: profile.into(), ..base.clone() };
            let p = plan(&s, &dv, &caps, false, Quality::Balanced, false);
            assert!(!p.active() && p.note.contains("Dolby Vision"), "{p:?}");
        }
        // Having GPU Motion changes nothing for RIFE.
        let caps = Caps { gpu_motion: true, ..rife_caps() };
        assert!(plan(&on("x2"), &src(23.976, 1080), &caps, false, Quality::Balanced, false).is_rife());
    }

    #[test]
    fn a_saved_engine_of_any_age_runs_on_rife() {
        let both = Caps { gpu_motion: true, ..rife_caps() };
        for raw in [
            r#"{"mode":"60","engine":"hardware"}"#,
            r#"{"mode":"120","engine":"auto"}"#,
            r#"{"mode":"auto","engine":"open_svpflow"}"#,
            r#"{"mode":"x2","engine":"svp"}"#,
            r#"{"mode":"x2","engine":"gpu"}"#,
            r#"{"mode":"x2","engine":"rife"}"#,
            r#"{"mode":"x2","engine":""}"#,
            r#"{"mode":"x2"}"#,
            r#"{"mode":"60","nvidia_beta":true}"#,
        ] {
            let s: MotionSettings = serde_json::from_str(raw).unwrap();
            assert_eq!(Mode::parse(&s.mode), Mode::X2, "{raw}");
            for caps in [None, Some(&both), Some(&rife_caps()), Some(&Caps::default())] {
                assert!(!s.clone().on(caps).is_gpu(), "{raw}");
            }
            assert!(plan(&s, &src(23.976, 1080), &both, false, Quality::Balanced, false).is_rife(), "{raw}");
            // Only a missing package puts the spare engine in its place.
            let bare = Caps { rife_available: false, ..both.clone() };
            let s = s.on(Some(&bare));
            assert!(plan(&s, &src(23.976, 1080), &bare, false, Quality::Balanced, false).is_gpu(), "{raw}");
            assert!(!serde_json::to_string(&s).unwrap().contains("gpu"), "{raw}");
        }
        for raw in [r#"{"mode":"off","engine":"hardware"}"#, r#"{"mode":"bogus"}"#, "{}"] {
            let s: MotionSettings = serde_json::from_str(raw).unwrap();
            assert!(!plan(&s, &src(23.976, 1080), &both, false, Quality::Balanced, false).active(), "{raw}");
        }
    }

    #[test]
    fn gpu_motion_runs_whenever_the_display_is_faster() {
        let (s, caps) = gpu_on();
        for (fps, hz, ok) in [
            (23.976, 60.0, true), (24.0, 120.0, true), (23.976, 144.0, true), (23.976, 165.0, true), (23.976, 239.8, true),
            // Not even 1.5x, where 2x would not fit.
            (50.0, 60.0, true), (59.94, 60.0, false), (60.0, 60.0, false), (120.0, 60.0, false), (24.0, 0.0, false),
        ] {
            let p = plan(&s, &Source { display_fps: hz, ..src(fps, 1080) }, &caps, false, Quality::Balanced, false);
            assert_eq!(p.active(), ok, "{fps} on {hz}: {}", p.note);
            assert!(ok || !p.note.is_empty());
        }
    }

    #[test]
    fn a_libmpv_without_motion_leaves_the_original_picture() {
        let (s, _) = gpu_on();
        let p = plan(&s, &src(24.0, 1080), &rife_caps(), false, Quality::Balanced, false);
        assert!(!p.active());
        assert_eq!(p.note, NO_GPU_MOTION);
    }

    #[test]
    fn gpu_motion_options_never_put_fine_above_coarse() {
        for from in [Quality::Quality, Quality::Balanced, Quality::Performance] {
            for to in [Quality::Quality, Quality::Balanced, Quality::Performance] {
                let (mut coarse, mut fine) = (8, 1);
                for (k, v) in gpu_motion_options(from).into_iter().chain(gpu_motion_options(to)) {
                    match k {
                        "motion-block-size-coarse" => coarse = v.parse::<u32>().unwrap(),
                        "motion-block-size-fine" => fine = v.parse().unwrap(),
                        _ => {}
                    }
                    assert!(fine <= coarse && coarse % 2 == 0, "{from:?} -> {to:?}");
                }
            }
        }
    }

    #[test]
    fn gpu_motion_tiers_only_get_lighter() {
        let get = |q, name: &str| gpu_motion_options(q).into_iter().rev().find(|(k, _)| *k == name).unwrap().1;
        let num = |q, name| get(q, name).parse::<f64>().unwrap();
        for (a, b) in [(Quality::Quality, Quality::Balanced), (Quality::Balanced, Quality::Performance)] {
            for k in ["motion-strength", "motion-quality-radius", "motion-trace-steps", "motion-search-radius-coarse", "motion-search-radius-fine", "motion-inpaint-threshold", "motion-scale"] {
                assert!(num(a, k) >= num(b, k), "{k}: {a:?} -> {b:?}");
            }
            for k in ["motion-block-size-coarse", "motion-block-size-fine"] {
                assert!(num(a, k) <= num(b, k), "{k}: {a:?} -> {b:?}");
            }
        }
        // At zero no motion is trusted and every made frame is a plain blend.
        assert!(num(Quality::Performance, "motion-strength") > 0.0);
        assert_eq!(gpu_motion_pacing(), [("interpolation-threshold", "-1", "0.01"), ("tscale", "mitchell", "oversample")]);
    }

    #[test]
    fn gpu_motion_steps_down_on_a_saturated_gpu_not_on_late_frames() {
        let (s, _) = gpu_on();
        let run = |s: &MotionSettings, feed: Feed, load: f64| {
            let mut g = Governor::for_plan(Quality::Balanced, &made(feed, 24.0, 240.0), s);
            let mut cur = Sample { out_fps: 240.0, render_load: Some(load), ..Sample::default() };
            assert_eq!(g.tick(&cur, &cur), Verdict::Verified);
            (0..12).any(|_| {
                let prev = cur;
                cur.delayed += 40;
                g.tick(&prev, &cur) == Verdict::Lower(Quality::Performance)
            })
        };
        assert!(run(&s, Feed::Gpu, 1.1));
        assert!(!run(&s, Feed::Gpu, 0.2));
        assert!(!run(&on("x2"), Feed::Rife, 1.1), "RIFE keeps its own rule");
        // RIFE failed on this file and GPU Motion plays it.
        assert!(run(&on("x2"), Feed::Gpu, 1.1));
    }

    #[test]
    fn only_gpu_overload_says_gpu_did_not_keep_up() {
        for r in [StopReason::FilterError("boom".into()), StopReason::FilterError(String::new()), StopReason::NoFpsGain, StopReason::Stalled] {
            assert!(!r.note().contains("GPU yetişmedi"), "{r:?}");
        }
        assert!(StopReason::GpuOverload.note().starts_with("GPU yetişmedi"));
        assert!(StopReason::FilterError("boom".into()).note().contains("boom"));
        assert!(StopReason::NoFpsGain.note().contains("artıramadı"));
        let s = on("x2");
        let p = plan_stopped(&s, &src(24.0, 804), &rife_caps(), false, Quality::Quality, Some(&StopReason::FilterError("x".into())));
        assert!(p.filter.is_none() && !p.note.contains("GPU yetişmedi"));
    }

    #[test]
    fn default_is_off_and_sets_nothing() {
        let s = MotionSettings::default();
        assert_eq!(Mode::parse(&s.mode), Mode::Off);
        let p = plan(&s, &src(23.976, 1080), &rife_caps(), false, Quality::Balanced, false);
        assert!(!p.active() && p.note.is_empty());
    }

    #[test]
    fn output_above_the_refresh_rate_is_refused() {
        let caps = rife_caps();
        let mut s = src(30.0, 1080);
        s.display_fps = 60.0;
        assert!(doubled_fits(&s).is_ok(), "30→60 on 60 Hz");
        s.display_fps = 59.94;
        assert!(doubled_fits(&s).is_ok(), "slack for 59.94");

        let mut s60 = src(60.0, 1080);
        s60.display_fps = 60.0;
        assert!(doubled_fits(&s60).is_err());
        let p60 = plan(&on("x2"), &s60, &caps, false, Quality::Balanced, false);
        assert!(!p60.active() && !p60.note.is_empty(), "60 fps on 60 Hz must be refused with note");

        for hz in [120.0, 240.0] {
            s60.display_fps = hz;
            assert!(doubled_fits(&s60).is_ok(), "60→120 on {hz} Hz");
            let p = plan(&on("x2"), &s60, &caps, false, Quality::Balanced, false);
            assert!(p.active() && (p.target_fps - 120.0).abs() < 1e-9, "60→120 on {hz} Hz");
        }
    }

    #[test]
    fn a_missing_rife_runtime_disables_the_plan_with_a_note() {
        let caps = Caps { rife_available: false, ..rife_caps() };
        let p = plan(&on("x2"), &src(23.976, 1080), &caps, false, Quality::Quality, false);
        assert!(!p.active());
        assert!(p.note.contains("RIFE çalışma zamanı"), "note={}", p.note);
    }

    #[test]
    fn rife_auto_starts_balanced_and_takes_dolby_vision_with_a_base_picture() {
        let mut s = on("x2");
        let mut uhd = src(23.976, 2160);
        assert!(plan(&s, &src(23.976, 1080), &rife_caps(), false, Quality::Balanced, false).is_rife());
        assert_eq!(start_quality(&s, None), Quality::Balanced);
        // Only what this machine could not keep up with starts lighter.
        assert_eq!(start_quality(&s, Some(Quality::Performance)), Quality::Performance);
        assert_eq!(start_quality(&s, Some(Quality::Quality)), Quality::Balanced);
        s.quality = "quality".into();
        assert_eq!(start_quality(&s, None), Quality::Quality);
        uhd.hdr = true;
        uhd.format = "p010".into();
        let both = Caps { gpu_motion: true, ..rife_caps() };
        assert!(plan(&s, &uhd, &both, false, Quality::Performance, false).is_rife());
        s.quality = "auto".into();
        assert_eq!(start_quality(&s, None), Quality::Balanced);
        let plain = plan(&s, &uhd, &both, false, Quality::Performance, false);
        assert!(!plain.strip_dv);
        for dv in [
            Source { dv_profile: "7".into(), ..uhd.clone() },
            Source { dv_profile: "8".into(), ..uhd.clone() },
            // No record, the matrix alone.
            Source { colormatrix: "dolbyvision".into(), ..uhd.clone() },
        ] {
            let p = plan(&s, &dv, &both, false, Quality::Performance, false);
            assert!(p.is_rife() && p.strip_dv && p.filter != plain.filter, "{p:?}");
        }
        // Profile 5 has no base picture: the film as it is, whatever failed before.
        let p5 = Source { dolby_vision: true, dv_profile: "5".into(), ..uhd };
        for stop in [None, Some(&StopReason::Stalled)] {
            for s in [s.clone(), MotionSettings { gpu: true, ..s.clone() }] {
                let p = plan_stopped(&s, &p5, &both, false, Quality::Performance, stop);
                assert!(!p.active() && p.note == DV5_NOTE, "{p:?}");
            }
        }
    }

    #[test]
    fn copies_alone_end_rife_but_not_a_cold_start_or_a_seek() {
        let run = |w: &mut CopyWatch, making, ticks: u32| (0..ticks).any(|_| w.tick(making));
        let mut w = CopyWatch::default();
        assert!(!run(&mut w, None, 100), "a cold start proves nothing");
        assert!(!run(&mut w, Some(false), COPY_TICKS - 1));
        assert!(!w.tick(Some(true)));
        assert!(!run(&mut w, Some(false), COPY_TICKS - 1));
        w.interrupted();
        assert!(!run(&mut w, Some(false), COPY_TICKS - 1));
        assert!(w.tick(Some(false)));
    }

    #[test]
    fn rife_refuses_still_pictures_and_interlaced_video() {
        let caps = rife_caps();
        for bad in [Source { image: true, ..src(24.0, 1080) }, Source { interlaced: true, ..src(25.0, 1080) }, src(0.0, 1080)] {
            assert!(rife_backend(&bad, &caps, false).is_err());
        }
        assert!(rife_backend(&src(24.0, 1080), &caps, true).is_err());
        assert!(rife_backend(&src(24.0, 1080), &caps, false).is_ok());
    }

    #[test]
    fn quality_start_follows_choice_then_cache() {
        let (s, _) = gpu_on();
        assert_eq!(start_quality(&s, None), Quality::Balanced);
        assert_eq!(start_quality(&s, Some(Quality::Performance)), Quality::Performance);
        let s = MotionSettings { quality: "quality".into(), ..on("x2") };
        assert_eq!(start_quality(&s, Some(Quality::Performance)), Quality::Quality);
    }

    fn sm(dropped: u64, out: f64) -> Sample {
        Sample { dropped, delayed: 0, out_fps: out, render_load: None }
    }

    #[test]
    fn governor_verifies_real_doubling_first() {
        let mut g = Governor::new(Quality::Balanced, 23.976, 47.952);
        assert_eq!(g.tick(&sm(0, 0.0), &sm(0, 23.976)), Verdict::Hold);
        assert_eq!(g.tick(&sm(0, 23.976), &sm(0, 47.95)), Verdict::Verified);
        let mut g = Governor::new(Quality::Balanced, 23.976, 47.952);
        let s = sm(0, 23.976);
        assert_eq!(g.tick(&s, &s), Verdict::Hold);
        assert_eq!(g.tick(&s, &s), Verdict::Hold);
        assert_eq!(g.tick(&s, &s), Verdict::Broken, "never doubled");
    }

    #[test]
    fn governor_steps_down_on_sustained_trouble_then_off() {
        let mut g = Governor::new(Quality::Quality, 24.0, 48.0);
        g.tick(&sm(0, 0.0), &sm(0, 48.0));
        assert!(g.verified);
        assert_eq!(g.tick(&sm(0, 48.0), &sm(3, 48.0)), Verdict::Hold, "one bad reading is noise");
        assert_eq!(g.tick(&sm(3, 48.0), &sm(6, 48.0)), Verdict::Lower(Quality::Balanced));
        // Cooldown: trouble right after a step does not step again.
        for i in 0..COOLDOWN_TICKS - 1 {
            assert_eq!(g.tick(&sm(6 + i as u64 * 3, 48.0), &sm(9 + i as u64 * 3, 48.0)), Verdict::Hold);
        }
        assert_eq!(g.tick(&sm(30, 48.0), &sm(33, 48.0)), Verdict::Lower(Quality::Performance));
        let mut v = Verdict::Hold;
        for i in 0..COOLDOWN_TICKS + 2 {
            v = g.tick(&sm(40 + i as u64 * 3, 48.0), &sm(43 + i as u64 * 3, 48.0));
            if v != Verdict::Hold {
                break;
            }
        }
        assert_eq!(v, Verdict::Off);
    }

    #[test]
    fn governor_counts_a_slow_output_only_with_drops() {
        let mut g = Governor::new(Quality::Balanced, 24.0, 48.0);
        g.tick(&sm(0, 0.0), &sm(0, 48.0));
        for _ in 0..20 {
            assert_eq!(g.tick(&sm(0, 48.0), &sm(0, 47.9)), Verdict::Hold);
        }
        // VFR / stream hiccup: the rate falls, nothing drops → not GPU load.
        for _ in 0..20 {
            assert_eq!(g.tick(&sm(0, 40.0), &sm(0, 40.0)), Verdict::Hold);
        }
        // The same fall with a frame dropped per tick is load.
        assert_eq!(g.tick(&sm(0, 40.0), &sm(1, 40.0)), Verdict::Hold);
        assert_eq!(g.tick(&sm(1, 40.0), &sm(2, 40.0)), Verdict::Lower(Quality::Performance));
    }

    #[test]
    fn motion_delay_without_drops_cannot_authorize_a_probe() {
        let mut g = verified(Quality::Quality);
        assert_eq!(g.step(), Verdict::Lower(Quality::Balanced));
        let mut a = Sample { render_load: Some(0.15), ..sm(0, 47.952) };
        for _ in 0..RECOVERY_TICKS * 2 {
            let b = Sample { delayed: a.delayed + 4, ..a };
            assert_eq!(g.tick(&a, &b), Verdict::Hold);
            a = b;
        }
    }

    #[test]
    fn simulated_low_budget_recovers_only_on_sustained_headroom_and_locks_failed_probe() {
        let mut g = verified(Quality::Quality);
        let overload = [(0, 0, 47.952), (3, 0, 47.952), (6, 0, 47.952)];
        assert_eq!(replay(&mut g, &overload), [Verdict::Hold, Verdict::Lower(Quality::Balanced)]);
        let light = Sample { render_load: Some(0.15), ..sm(6, 47.952) };
        for load in [None, Some(0.0), Some(0.75), Some(f64::NAN)] {
            for _ in 0..RECOVERY_TICKS - 1 {
                assert_eq!(g.tick(&light, &light), Verdict::Hold);
            }
            assert_eq!(g.tick(&light, &Sample { render_load: load, ..light }), Verdict::Hold);
        }
        g.tick(&light, &light);
        g.reset_transient();
        for _ in 0..RECOVERY_TICKS - 1 {
            assert_eq!(g.tick(&light, &light), Verdict::Hold);
        }
        assert_eq!(g.tick(&light, &light), Verdict::Raise(Quality::Quality));
        for i in 0..COOLDOWN_TICKS {
            let d = 6 + u64::from(i) * 3;
            let v = g.tick(&sm(d, 47.952), &sm(d + 3, 47.952));
            assert_eq!(v, if i + 1 == COOLDOWN_TICKS { Verdict::Lower(Quality::Balanced) } else { Verdict::Hold });
        }
        assert_eq!(g.recovery_candidate(), None);
        for _ in 0..RECOVERY_TICKS * 2 {
            assert_eq!(g.tick(&light, &light), Verdict::Hold);
        }
    }

    #[test]
    fn manual_quality_resists_drops_and_vision_and_auto_respects_resolution() {
        for q in [Quality::Quality, Quality::Balanced, Quality::Performance] {
            let s = MotionSettings { quality: q.id().into(), ..on("x2") };
            let mut g = Governor::for_plan(q, &made(Feed::Rife, 24.0, 48.0), &s);
            assert_eq!(g.tick(&sm(0, 0.0), &sm(0, 48.0)), Verdict::Verified);
            assert_eq!(g.step(), Verdict::Hold);
            for i in 0..10 {
                assert_eq!(g.tick(&sm(i * 4, 48.0), &sm(i * 4 + 4, 48.0)), Verdict::Hold);
            }
            assert_eq!(g.quality, q);
            assert_eq!(g.recovery_candidate(), None);
        }
        let (auto, _) = gpu_on();
        let mut g = Governor::for_plan(Quality::Performance, &made(Feed::Gpu, 24.0, 48.0), &auto);
        let light = Sample { render_load: Some(0.1), ..sm(0, 48.0) };
        assert_eq!(g.tick(&light, &light), Verdict::Verified);
        for _ in 0..RECOVERY_TICKS {
            g.tick(&light, &light);
        }
        assert_eq!(g.quality, Quality::Balanced);
        assert_eq!(g.recovery_candidate(), None);
    }

    #[test]
    fn vfr_detection_and_persistent_failures() {
        assert!(!is_vfr(23.976, 23.976, 23.97, false));
        assert!(!is_vfr(23.976, 0.0, 47.95, true), "2x estimate with the filter in is not VFR");
        assert!(is_vfr(0.0, 0.0, 30.0, false), "no container rate (HLS)");
        assert!(is_vfr(29.97, 25.0, 0.0, false));
        assert!(is_vfr(30.0, 30.0, 24.5, false), "decoded rate drifts");

        let cfr = src(23.976, 1080);
        assert!(failure_is_persistent(&cfr, 23.97), "CFR 1x passthrough");
        assert!(!failure_is_persistent(&cfr, 35.0), "partial rise");
        assert!(!failure_is_persistent(&cfr, 0.0));
        let vfr = Source { vfr: true, ..cfr };
        assert!(!failure_is_persistent(&vfr, 23.97), "VFR never poisons the cache");
    }

    fn replay(g: &mut Governor, run: &[(u64, u64, f64)]) -> Vec<Verdict> {
        let s = |&(dropped, delayed, out_fps): &(u64, u64, f64)| Sample { dropped, delayed, out_fps, render_load: None };
        run.windows(2).map(|w| g.tick(&s(&w[0]), &s(&w[1]))).collect()
    }

    fn verified(q: Quality) -> Governor {
        let mut g = Governor::new(q, 23.976, 47.952);
        assert_eq!(g.tick(&Sample::default(), &Sample { out_fps: 47.95, ..Sample::default() }), Verdict::Verified);
        g
    }

    #[test]
    fn governor_keeps_motion_through_vo_pacing_estimates_alone() {
        let mut g = verified(Quality::Performance);
        let after_seek = [(0, 2, 47.879), (0, 9, 47.946), (0, 12, 47.952), (0, 20, 47.952), (0, 28, 47.952), (0, 36, 47.952)];
        assert!(replay(&mut g, &after_seek).iter().all(|v| *v == Verdict::Hold));
        let mut g = verified(Quality::Quality);
        let steady = [(0, 154, 47.952), (0, 162, 47.952), (0, 166, 47.952), (0, 173, 47.952), (0, 182, 47.952), (0, 191, 47.952)];
        assert!(replay(&mut g, &steady).iter().all(|v| *v == Verdict::Hold));
        let mut g = verified(Quality::Quality);
        let loaded = [(0, 0, 47.952), (1, 9, 47.952), (2, 18, 47.952)];
        assert_eq!(replay(&mut g, &loaded), [Verdict::Hold, Verdict::Lower(Quality::Balanced)]);
    }

    #[test]
    fn cache_key_separates_resolution_and_hdr() {
        let a = cache_key(&rife_caps(), &src(24.0, 1080));
        let mut hdr = src(24.0, 2160);
        hdr.format = "p010".into();
        hdr.hdr = true;
        let b = cache_key(&rife_caps(), &hdr);
        assert_ne!(a, b);
        assert!(a.contains("|motion3|1080|8bit|sdr"), "{a}");
        assert!(b.ends_with("|motion3|2160|10bit|hdr"), "{b}");
        let mut c = ProfileCache::default();
        c.entries.insert(a.clone(), CacheEntry { ok: true, quality: "performance".into(), out_fps: 47.95, ..Default::default() });
        c.entries.insert(b.clone(), CacheEntry { ok: false, ..Default::default() });
        assert_eq!(c.quality(&a), Some(Quality::Performance));
        assert!(!c.failed(&b, Quality::Balanced) && !c.failed(&a, Quality::Performance));
        c.entries.get_mut(&b).unwrap().quality = "performance".into();
        assert!(c.failed(&b, Quality::Performance) && !c.failed(&b, Quality::Balanced));
    }

    #[test]
    fn unknown_values_fall_back() {
        assert_eq!(Mode::parse("bogus"), Mode::Off);
        assert_eq!(Quality::parse("auto"), None);
        let s: MotionSettings = serde_json::from_str(r#"{"mode":"x2"}"#).unwrap();
        assert_eq!(s.quality, "auto");
    }

    #[test]
    fn transient_zero_fps_is_not_broken_after_three_ticks() {
        let mut g = Governor::new(Quality::Quality, 23.976, 47.952);
        let z = sm(0, 0.0);
        assert_eq!(g.tick(&z, &z), Verdict::Hold);
        assert_eq!(g.tick(&z, &z), Verdict::Hold);
        assert_eq!(g.tick(&z, &z), Verdict::Hold);
        assert_eq!(g.tick(&z, &sm(0, 47.95)), Verdict::Verified);

        let mut g = Governor::new(Quality::Quality, 23.976, 47.952);
        for _ in 0..MAX_ZERO_OUT_TICKS - 1 {
            assert_eq!(g.tick(&z, &z), Verdict::Hold);
        }
        assert_eq!(g.tick(&z, &z), Verdict::Stalled);

        let mut g = Governor::new(Quality::Quality, 23.976, 47.952);
        let low = sm(0, 23.976);
        assert_eq!(g.tick(&z, &low), Verdict::Hold);
        assert_eq!(g.tick(&low, &z), Verdict::Hold);
        assert_eq!(g.tick(&z, &low), Verdict::Hold);
        assert_eq!(g.tick(&low, &z), Verdict::Hold);
        assert_eq!(g.tick(&z, &low), Verdict::Broken);
    }

    #[test]
    fn failed_quality_in_cache_does_not_block_lighter_auto_plan() {
        let (s, caps) = gpu_on();
        let u = src(23.976, 2160);
        let key = cache_key(&rife_caps(), &u);
        let mut c = ProfileCache::default();
        c.entries.insert(key.clone(), CacheEntry { ok: false, quality: "quality".into(), out_fps: 23.976, ..Default::default() });
        let (q, failed) = resolve_start_quality(&s, &c, &key);
        let p = plan(&s, &u, &caps, failed, q, false);
        assert!(p.active() && p.quality == Some(Quality::Balanced), "got {p:?}");
        assert_eq!(next_quality_after_failure(Quality::Quality, &c, &key), Some(Quality::Balanced));
        assert_eq!(next_quality_after_failure(Quality::Performance, &c, &key), None);

        let manual = MotionSettings { quality: "quality".into(), ..on("x2") };
        let (q, failed) = resolve_start_quality(&manual, &c, &key);
        assert_eq!((q, failed), (Quality::Quality, true));
    }

    #[test]
    fn verified_replan_keeps_source_fps_without_demuxer_rate() {
        let first = pick_source_fps(0.0, 0.0, 23.976, false, 0.0);
        assert_eq!(first, 23.976);
        let replan = pick_source_fps(0.0, 0.0, 47.952, true, first);
        assert_eq!(replan, 23.976, "filter output must neither be read as source nor drop the known rate");
        let s = on("x2");
        let mut u = src(replan, 1080);
        u.fps = replan;
        let (q, failed) = resolve_start_quality(&s, &ProfileCache::default(), "k");
        assert!(plan(&s, &u, &rife_caps(), failed, q, false).active());
    }

    #[test]
    fn profile_cache_remembers_every_failed_quality() {
        let u = src(23.976, 2160);
        let key = cache_key(&rife_caps(), &u);
        let mut c = ProfileCache::default();
        assert!(c.record_failure(&key, Quality::Quality, 23.976));
        assert!(c.record_failure(&key, Quality::Balanced, 23.976));
        assert!(c.failed(&key, Quality::Quality), "first failure must survive the second");
        assert!(c.failed(&key, Quality::Balanced));
        let (q, failed) = resolve_start_quality(&gpu_on().0, &c, &key);
        assert_eq!((q, failed), (Quality::Performance, false));
        assert_eq!(next_quality_after_failure(Quality::Quality, &c, &key), Some(Quality::Performance));
        assert!(c.record_ok(&key, Quality::Performance, 47.95));
        assert!(c.failed(&key, Quality::Quality) && c.failed(&key, Quality::Balanced));
        assert_eq!(c.quality(&key), Some(Quality::Performance));
        let mut legacy = ProfileCache::default();
        legacy.entries.insert(key.clone(), serde_json::from_str(r#"{"ok":false,"quality":"quality","out_fps":23.9}"#).unwrap());
        assert!(legacy.record_failure(&key, Quality::Balanced, 23.9));
        assert!(legacy.failed(&key, Quality::Quality) && legacy.failed(&key, Quality::Balanced));
    }

    #[test]
    fn governor_target_follows_plan() {
        let mut g = Governor::new(Quality::Balanced, 30.0, 60.0);
        g.verified = true;
        g.set_rates(23.976, 47.952);
        assert_eq!(g.source(), 23.976);
        assert_eq!(g.target(), 47.952);
        for _ in 0..4 {
            assert_eq!(g.tick(&sm(0, 47.95), &sm(0, 47.95)), Verdict::Hold, "47.95 out of a 47.952 target is not slow");
        }
    }

    #[test]
    fn governor_variable_multiplier_verification() {
        let mut g = Governor::new(Quality::Balanced, 23.976, 60.0);
        assert!(g.verify_threshold() > 41.0 && g.verify_threshold() < 43.0);
        assert_eq!(g.tick(&sm(0, 23.976), &sm(0, 23.976)), Verdict::Hold);
        assert_eq!(g.tick(&sm(0, 23.976), &sm(0, 60.0)), Verdict::Verified);

        let mut g120 = Governor::new(Quality::Balanced, 23.976, 120.0);
        assert_eq!(g120.tick(&sm(0, 23.976), &sm(0, 48.0)), Verdict::Hold);
        assert_eq!(g120.tick(&sm(0, 48.0), &sm(0, 119.9)), Verdict::Verified);

        let mut g48 = Governor::new(Quality::Balanced, 48.0, 60.0);
        assert!(g48.verify_threshold() > 53.0);
        assert_eq!(g48.tick(&sm(0, 48.0), &sm(0, 48.0)), Verdict::Hold);
        assert_eq!(g48.tick(&sm(0, 48.0), &sm(0, 48.0)), Verdict::Hold);
        assert_eq!(g48.tick(&sm(0, 48.0), &sm(0, 48.0)), Verdict::Broken);
    }

    #[test]
    fn rife_level_follows_the_size_the_filter_is_given() {
        let s = on("x2");
        let level = |w, h, sw, sh, q| {
            let film = Source { w, h, screen_w: sw, screen_h: sh, ..src(24.0, h) };
            let p = plan(&s, &film, &rife_caps(), false, q, false);
            assert!(p.is_rife() && !p.is_gpu() && (p.target_fps - 48.0).abs() < 1e-9, "{p:?}");
            assert!(p.filter.as_ref().is_some_and(|f| f.starts_with("rife:") && f.contains(p.level)), "{p:?}");
            // `max-...` and the named ones adapt by themselves: only the governor may.
            assert!(p.level.split_once('/').is_some_and(|(a, b)| a.parse::<u32>().is_ok() && b.parse::<u32>().is_ok()), "{p:?}");
            p.level
        };
        for (w, h, sw, sh, quality) in [
            (1920, 1080, 1920, 1080, "720/4"),
            (1280, 720, 3840, 2160, "720/4"),
            // Shrunk to the screen, or wide: the shorter side counts.
            (3840, 2160, 1920, 1080, "720/4"),
            (2560, 1080, 2560, 1440, "720/4"),
            (2560, 1440, 2560, 1440, "1080/4"),
            (3840, 2160, 3840, 2160, "1080/4"),
        ] {
            assert_eq!(level(w, h, sw, sh, Quality::Quality), quality, "{w}x{h} on {sw}x{sh}");
            assert_eq!(level(w, h, sw, sh, Quality::Balanced), "720/4");
            assert_eq!(level(w, h, sw, sh, Quality::Performance), "480/3");
        }
    }

    #[test]
    fn libmpvs_own_filter_gets_the_agreed_options() {
        let (dll, model) = (r"C:\Çok iyi\media\rife\rife.dll", r"C:\Çok iyi\m:1.gguf");
        let vf = rife_vf_string(dll, model, "720/4", None, true);
        assert_eq!(vf, format!("rife=factor=2:same=0:share-memory=yes:level=720/4:library=%{}%{dll}:model=%{}%{model}", dll.len(), model.len()));
        assert!(!vf.contains("fps") && !vf.contains("max-"), "{vf}");
        assert_eq!(dll.len(), dll.chars().count() + 1, "mpv counts bytes");
        assert!(rife_vf_string(dll, model, "720/4", None, false).contains(":share-memory=no:"));
        // The filter shares nothing when it has to shrink.
        let vf = rife_vf_string(dll, model, "480/3", Some(Fit { w: 1920, h: 804, scale: 0.5 }), true);
        assert!(vf.ends_with(":max-width=1920:max-height=804") && vf.contains(":share-memory=no:"), "{vf}");
    }

    #[test]
    fn dolby_vision_keeps_its_base_and_rife_the_audio_clock() {
        let s = on("x2");
        let film = |profile: &str, p5| Source { hdr: true, dolby_vision: p5, dv_profile: profile.into(), ..src(23.976, 1080) };
        let at = |src: &Source| plan(&s, src, &rife_caps(), false, Quality::Balanced, false);
        let p5 = at(&film("5", true));
        assert!(!p5.active() && p5.note == DV5_NOTE);
        for profile in ["7", "8"] {
            let p = at(&film(profile, false));
            assert!(p.is_rife() && p.strip_dv && !p.is_gpu() && p.filter.as_ref().is_some_and(|f| f.ends_with(":base")), "{p:?}");
        }
        let plain = at(&film("", false));
        assert!(plain.is_rife() && !plain.strip_dv);
        for windowed in [true, false] {
            assert_eq!(crate::services::video::motion_clock(plain.is_rife(), windowed, Some((240.0, 240.0))), Some(crate::services::video::PresentSync::Audio));
        }
    }

    #[test]
    fn libmpvs_own_report_is_read_from_its_metadata() {
        let s = RifeStatus::parse(
            r#"{"state":"working","source-fps":"23.976","fps":"47.952","level":"720/4","device":"AMD Radeon","processor":"no","hw-shared":"yes","frame-mean-ms":"2.90","frame-p95-ms":"3.41","duplicates":"4","made":"120","passed":"121","left-out":"3"}"#,
        );
        let expected = RifeStatus { state: "working".into(), level: "720/4".into(), made: 120, duplicates: 4, left_out: 3, frame_p95_ms: 3.41, hw_shared: true, ..RifeStatus::default() };
        assert_eq!(s, Some(expected));
        let s = RifeStatus::parse(r#"{"state":"failed","error":"device lost","made":7,"left-out":null,"processor":"yes"}"#).unwrap();
        assert_eq!((s.error.as_str(), s.made, s.left_out, s.processor, s.hw_shared), ("device lost", 7, 0, true, false));
        for unread in ["", "{\"state", "{}", "[]", "null", r#"{"made":"3"}"#] {
            assert_eq!(RifeStatus::parse(unread), None, "{unread:?}");
        }
    }

    #[test]
    fn libmpvs_own_filter_may_warm_up_but_not_stop_silently() {
        let st = |state: &str, made| RifeStatus { state: state.into(), made, ..RifeStatus::default() };
        let mut w = RifeWatch::default();
        // Buffering at the start may take any time.
        for _ in 0..100 {
            assert_eq!(w.read(&st("waiting", 0), true), RifeReport::Opening);
        }
        for _ in 0..OPENING_TICKS {
            assert_eq!(w.read(&st("opening", 0), false), RifeReport::Opening);
        }
        assert_eq!(w.read(&st("opening", 0), false), RifeReport::Making(Some(false)), "not for ever");
        assert_eq!(w.read(&st("working", 5), false), RifeReport::Making(None), "nothing to compare with");
        assert_eq!(w.read(&st("working", 50), false), RifeReport::Making(Some(true)));
        assert_eq!(w.read(&st("working", 50), false), RifeReport::Making(Some(false)));
        assert_eq!(w.read(&st("working", 3), false), RifeReport::Making(None), "a new filter");

        // Silent copies: given up after eight seconds, not while seeking.
        let mut copies = CopyWatch::default();
        let mut tick = |w: &mut RifeWatch, s: &RifeStatus, seeking: bool| {
            let RifeReport::Making(m) = w.read(s, seeking) else { panic!() };
            if seeking {
                copies.interrupted();
                return false;
            }
            copies.tick(m)
        };
        for _ in 0..COPY_TICKS - 1 {
            assert!(!tick(&mut w, &st("working", 3), false));
        }
        assert!(!tick(&mut w, &st("working", 3), true));
        for _ in 0..COPY_TICKS - 1 {
            assert!(!tick(&mut w, &st("enough", 3), false));
        }
        assert!(tick(&mut w, &st("working", 3), false));

        // Titles on black: only the film's own frames again, for a minute.
        let (mut w, mut copies) = (RifeWatch::default(), CopyWatch::default());
        for n in 0..30 {
            let RifeReport::Making(m) = w.read(&RifeStatus { duplicates: n * 48, ..st("working", 7) }, false) else { panic!() };
            assert!(!copies.tick(m), "tick {n}");
        }

        let failed = RifeStatus { error: "device lost".into(), ..st("failed", 9) };
        assert_eq!(w.read(&failed, true), RifeReport::Failed("device lost".into()));
        assert!(matches!(w.read(&RifeStatus { processor: true, ..st("working", 9) }, false), RifeReport::Failed(_)));
    }

    #[test]
    fn frames_left_out_step_the_governor_down() {
        let mut g = Governor::for_plan(Quality::Balanced, &plan(&on("x2"), &src(23.976, 1080), &rife_caps(), false, Quality::Balanced, false), &on("x2"));
        // The cadence stays whole, so only the count of `left-out` shows it.
        assert_eq!(g.tick(&sm(0, 47.95), &sm(0, 47.95)), Verdict::Verified);
        let mut last = Verdict::Hold;
        for n in 0..20 {
            last = g.tick(&sm(n * 6, 47.95), &sm((n + 1) * 6, 47.95));
            if last != Verdict::Hold {
                break;
            }
        }
        assert_eq!(last, Verdict::Lower(Quality::Performance));
    }

    #[test]
    fn motion_works_at_the_size_the_screen_can_show() {
        let on_screen = |w, h, sw, sh| Source { w, h, screen_w: sw, screen_h: sh, ..src(24.0, h) };
        let size = |s: &Source| fit(s).map(|f| (f.w, f.h));
                assert_eq!(size(&on_screen(3840, 2160, 1920, 1080)), Some((1920, 1080)));
        assert_eq!(size(&on_screen(3840, 1608, 1920, 1080)), Some((1920, 804)));
        assert_eq!(size(&on_screen(3840, 2160, 2560, 1440)), Some((2560, 1440)));
        assert_eq!(size(&on_screen(3840, 2160, 3440, 1440)), Some((2560, 1440)));
        for full in [(3840, 2160, 3840, 2160), (1920, 1080, 1920, 1080), (1920, 1080, 3840, 2160), (3840, 2160, 0, 0)] {
            assert_eq!(size(&on_screen(full.0, full.1, full.2, full.3)), None, "{full:?}");
        }
        // Any size: what mpv computes is even, in bounds, and keeps the shape.
        for w in (2400..=4096).step_by(2) {
            for h in [1000, 1072, 1350, 1602, 1606, 1716, 2076, 2160] {
                let s = on_screen(w, h, 1920, 1080);
                let Some(f) = fit(&s) else { continue };
                assert!(f.w <= 1920 && f.h <= 1080 && f.w % 2 == 0 && f.h % 2 == 0, "{w}x{h} {f:?}");
                assert!((f.scale * w as f32).round() as u32 <= f.w && (f.scale * h as f32).round() as u32 <= f.h, "{w}x{h} {f:?}");
                let (a, b) = (f64::from(w) / f64::from(h), f64::from(f.w) / f64::from(f.h));
                assert!((a / b - 1.0).abs() < 0.004, "{w}x{h} {f:?}");
            }
        }
        // A new screen size is a new filter; the learned tier follows the load.
        let p = |s: &Source| plan(&on("x2"), s, &rife_caps(), false, Quality::Balanced, false);
        let (small, big) = (on_screen(3840, 2160, 1920, 1080), on_screen(3840, 2160, 3840, 2160));
        assert_ne!(p(&small).filter, p(&big).filter);
        assert_eq!(cache_key(&rife_caps(), &small), cache_key(&rife_caps(), &src(24.0, 1080)));
        assert_ne!(cache_key(&rife_caps(), &small), cache_key(&rife_caps(), &big));
    }

    #[test]
    fn transient_failures_never_poison_profile_cache() {
        let u = src(23.976, 2160);
        let key = cache_key(&rife_caps(), &u);
        let mut c = ProfileCache::default();
        assert!(!c.record_failure(&key, Quality::Quality, 0.0));
        assert!(c.entries.is_empty());

        c.entries.insert(key.clone(), CacheEntry { ok: true, quality: "balanced".into(), out_fps: 47.95, ..Default::default() });
        assert!(!c.record_failure(&key, Quality::Balanced, 23.976));
        assert_eq!(c.quality(&key), Some(Quality::Balanced));
        assert!(!c.failed(&key, Quality::Balanced));
    }

    #[test]
    fn tick_gate_preserves_warmup_and_resets_streaks_on_buffering_pause_seek_and_chain_change() {
        let mut g = Governor::new(Quality::Quality, 23.976, 47.952);
        let mut gate = TickGate::default();
        gate.mark_transient(2, Some(&mut g));
        assert_eq!(gate.advance(true, 2, sm(0, 0.0), &mut g), None);
        assert_eq!(gate.advance(true, 2, sm(0, 0.0), &mut g), None);
        assert_eq!(gate.skip, 2, "stalled ticks must not burn warmup");
        assert_eq!(gate.advance(false, 2, sm(2, 23.976), &mut g), None);
        assert_eq!(gate.advance(false, 2, sm(4, 30.0), &mut g), None);
        assert_eq!(gate.advance(false, 2, sm(4, 47.95), &mut g), Some(Verdict::Verified));

        assert_eq!(gate.advance(false, 2, sm(7, 47.95), &mut g), Some(Verdict::Hold));
        gate.mark_transient(2, Some(&mut g));
        assert_eq!(gate.advance(false, 2, sm(11, 35.0), &mut g), None);
        assert_eq!(gate.advance(false, 2, sm(13, 47.95), &mut g), None);
        assert_eq!(gate.advance(false, 2, sm(15, 47.95), &mut g), Some(Verdict::Hold));
        assert_eq!(gate.advance(false, 2, sm(15, 47.95), &mut g), Some(Verdict::Hold));
        assert_eq!(g.quality, Quality::Quality);
    }

    #[test]
    fn early_metadata_fps_fallback_and_pending_surface_format() {
        assert_eq!(pick_source_fps(23.976, 24.0, 48.0, true, 0.0), 23.976);
        assert_eq!(pick_source_fps(0.0, 23.976, 48.0, true, 0.0), 23.976);
        assert_eq!(pick_source_fps(0.0, 0.0, 23.976, false, 0.0), 23.976);
        assert_eq!(pick_source_fps(0.0, 0.0, 47.952, true, 0.0), 0.0, "never read 2x filter output as source fps");

        let mut pending = src(23.976, 2160);
        pending.format = "d3d11".into();
        assert!(rife_backend(&pending, &rife_caps(), false).unwrap_err().contains("hazır değil"));
    }

    #[test]
    fn motion_format_allowlist_supports_422_and_p016_and_rejects_411() {
        let caps = rife_caps();
        for fmt in ["yuv420p10le", "yuv422p", "yuv422p10", "yuv422p10le", "p016"] {
            let mut s = src(23.976, 1080);
            s.format = fmt.into();
            assert_eq!(rife_backend(&s, &caps, false), Ok(Feed::Rife), "fmt={fmt}");
        }
        let mut bad = src(23.976, 1080);
        bad.format = "yuv411p".into();
        let err = rife_backend(&bad, &caps, false).unwrap_err();
        assert!(err.contains("4:2:2"), "err={err}");
    }

    #[test]
    fn motion_d3d11_surface_direct_hwdec_allowed_and_missing_hwdec_pending() {
        let caps = rife_caps();
        let mut direct = src(23.976, 2160);
        direct.format = "d3d11".into();
        direct.hwdec = "d3d11va".into();
        assert_eq!(rife_backend(&direct, &caps, false), Ok(Feed::Rife));

        let mut no_hw = src(23.976, 2160);
        no_hw.format = "d3d11".into();
        no_hw.hwdec = String::new();
        assert!(rife_backend(&no_hw, &caps, false).unwrap_err().contains("hazır değil"));
    }
}
