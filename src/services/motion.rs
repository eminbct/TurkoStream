//! Motion: real-time motion-compensated frame generation (Open-SVPFlow 2×).
//!
//! Pure decisions — filter script generation, mode eligibility, quality
//! profiles, and runtime governor stepping — so they are testable without a
//! GPU. `bridge::motion` applies them to mpv via `vf_vapoursynth`.
//!
//! - **Default engine, pure 2×.** Open-SVPFlow runs in pure 2× mode
//!   (`rate:{num:2,den:1,abs:false}`): 23.976→47.952, 24→48, 25→50,
//!   29.97→59.94, 30→60, 60→120, offered whenever the doubled rate fits the
//!   display's refresh rate.
//! - **8/10-bit 4:2:0/4:4:4 & HDR10.** Motion search runs on 8-bit while
//!   `SVSmoothFps` renders on the original clip, preserving bit depth and HDR
//!   colour metadata.
//!
//! Optional RIFE 4.25 Lite runs via NCNN/Vulkan on progressive SDR.
//! Only intermediate frames use the bounded inference resolution.
//! VapourSynth still requires a system-memory round trip.

pub mod device;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Persisted settings
// ---------------------------------------------------------------------------

/// What the user chose. Strings on disk so an unknown value from another build
/// falls back to its default instead of failing the settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionSettings {
    /// "off" | "x2" (legacy "auto" | "60" | "120" map to "x2" via `Mode::parse`).
    pub mode: String,
    /// "auto" | "quality" | "balanced" | "performance".
    pub quality: String,
    /// "rife" opts into Vulkan. Legacy values keep Open-SVPFlow.
    pub engine: String,
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self { mode: "off".into(), quality: "auto".into(), engine: String::new() }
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

/// Open-SVPFlow search depth. Ordered heaviest first: stepping down is `lighter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    /// Full-resolution refined search up to 1080 lines, half-resolution above.
    Quality,
    /// Half-resolution vectors up to 1440 lines, the lightest search above.
    Balanced,
    /// The lightest search; above 1080p the picture is also interpolated one
    /// size smaller (`fit`).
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

    /// What "auto" starts from. Half-resolution vectors cost about a quarter
    /// of `Quality` for 0.1-0.4 dB, so every GPU starts here.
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
    /// Diagnostics only (the `motion: not started` line): decoder codec,
    /// decoder range/matrix, DV profile ("" when unknown), current frame field flag.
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
}

/// Size Motion works at when it is smaller than the source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub w: u32,
    pub h: u32,
    /// `d3d11vpp=scale` that yields exactly `w`x`h`.
    pub scale: f32,
}

/// Pixels the screen cannot show only cost copies: every frame goes to system
/// memory and twice as many come back. Interpolate at the size that fits the
/// monitor. SVPFlow's `Performance` goes one size below that above 1080p, so
/// the governor has a really lighter step left on a 4K screen.
pub fn fit(src: &Source, q: Quality, rife: bool) -> Option<Fit> {
    if src.w == 0 || src.h == 0 || crate::services::video::ab("svp.scale") == Some("off") {
        return None;
    }
    let inside = |bw: u32, bh: u32| (f64::from(bw) / f64::from(src.w)).min(f64::from(bh) / f64::from(src.h)).min(1.0);
    let mut f = if src.screen_w > 0 && src.screen_h > 0 { inside(src.screen_w.max(1280), src.screen_h.max(720)) } else { 1.0 };
    if q == Quality::Performance && !rife {
        let lines = [(2560, 1440), (1920, 1080)].map(|(w, h)| inside(w, h));
        // `inside` ignores rounding: a 1% margin keeps an exact fit in place.
        f = lines.into_iter().find(|l| *l < f * 0.99).unwrap_or(f);
    }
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
    // Half-resolution vectors need both sides divisible by four.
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
    /// Portable VapourSynth + Open-SVPFlow runtime verified under `media/vapoursynth/`.
    pub open_svpflow_available: bool,
}

pub const VENDOR_AMD: u16 = 0x1002;

/// How the frames reach the interpolation backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// VapourSynth + Open-SVPFlow (CPU/copy-back frame handoff, GPU optical flow).
    OpenSvpFlow,
}

/// Whether Open-SVPFlow (VapourSynth) can run on this source and machine.
pub fn open_svpflow_backend(src: &Source, caps: &Caps, failed: bool) -> Result<Feed, String> {
    if !caps.open_svpflow_available {
        return Err("Open-SVPFlow çalışma zamanı (media/vapoursynth) bulunamadı".into());
    }
    if failed {
        return Err("Open-SVPFlow bu GPU/çözünürlükte çalışmadı".into());
    }
    if src.image {
        return Err("Hareketsiz görsel".into());
    }
    if !src.known() {
        return Err("Kaynak kare hızı henüz bilinmiyor".into());
    }
    if src.dolby_vision {
        return Err("Dolby Vision Profile 5: ara karelerde yeniden şekillendirme doğrulanamadı, orijinal korunuyor".into());
    }
    let hw_surface = matches!(src.format.as_str(), "d3d11" | "dxva2_vld" | "d3d11va_vld");
    let direct_hwdec = !src.hwdec.is_empty() && src.hwdec != "no" && !src.hwdec.ends_with("-copy");
    if hw_surface && direct_hwdec {
        return Ok(Feed::OpenSvpFlow);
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
            "Renk formatı {} Open-SVPFlow için desteklenmiyor (yalnız 8/10-bit 4:2:0/4:2:2/4:4:4)",
            src.format
        ));
    }
    Ok(Feed::OpenSvpFlow)
}

fn fps_txt(f: f64) -> String {
    let s = format!("{f:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_owned()
}

/// Can `mode` run on this source? Pure 2× output (`23.976→47.952`, `25→50`,
/// `29.97→59.94`, `30→60`, `60→120`) must fit the display's refresh rate.
#[cfg(test)]
pub fn mode_allowed(mode: Mode, src: &Source) -> Result<(), String> {
    mode_allowed_for(mode, src)
}

/// Can `mode` run on this source? Open-SVPFlow produces a pure 2× output
/// (`23.976→47.952`, `25→50`, `29.97→59.94`, `30→60`, `60→120`).
pub fn mode_allowed_for(mode: Mode, src: &Source) -> Result<(), String> {
    let out = src.fps * 2.0;
    // Frames the display cannot show are dropped work. 2 % slack: 59.94 on 60,
    // 119.88 on 120, display-resample absorbs the rest.
    let fits = |o: f64| src.display_fps <= 0.0 || o <= src.display_fps * 1.02;
    let no_fit = |o: f64| format!("Ekranın yenileme hızı {:.0} Hz. {} fps için yetersiz.", src.display_fps, fps_txt(o));
    match mode {
        Mode::Off => Ok(()),
        Mode::X2 => {
            if fits(out) { Ok(()) } else { Err(no_fit(out)) }
        }
    }
}

/// Rational rate passed to Open-SVPFlow `SmoothFps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SvpRate {
    pub num: u32,
    pub den: u32,
    /// `true`: absolute target fps (`abs:true`); `false`: source multiplier.
    pub abs: bool,
}

impl SvpRate {
    pub fn target_fps(self, source_fps: f64) -> f64 {
        let ratio = f64::from(self.num) / f64::from(self.den.max(1));
        if self.abs { ratio } else { source_fps * ratio }
    }

    pub fn json_expr(self) -> String {
        if self.abs {
            format!("num:{},den:{},abs:true", self.num, self.den)
        } else {
            format!("num:{},den:{},abs:false", self.num, self.den)
        }
    }
}

/// Resolve Open-SVPFlow's target rate for `mode` and `src`: always the pure
/// 2× multiplier (`SvpRate { 2, 1, abs: false }`) or an error.
pub fn svp_target_rate(mode: Mode, src: &Source) -> Result<SvpRate, String> {
    mode_allowed_for(mode, src)?;
    match mode {
        Mode::Off => Err(String::new()),
        Mode::X2 => Ok(SvpRate { num: 2, den: 1, abs: false }),
    }
}

/// Keep original frames bit-exact. Bound only neural inference resolution.
pub fn rife_script(path: &str, fps: f64, q: Quality, shrink: Option<Fit>) -> String {
    let width = match q { Quality::Quality => 1920, Quality::Balanced => 1280, Quality::Performance => 960 };
    let path = serde_json::to_string(path).expect("path");
    let shrink = shrink_line(shrink);
    format!(r#"import vapoursynth as vs
from fractions import Fraction
core = vs.core
if not hasattr(core, 'rife'):
    core.std.LoadPlugin(path={path})
rate = Fraction({fps}).limit_denominator(1001)
clip = core.std.AssumeFPS(video_in, fpsnum=rate.numerator, fpsden=rate.denominator)
# mpv accumulates output durations, rounded to microseconds at input.
# Restore the exact rational for a nominal interval (about 58 ms per
# two-hour 23.976 film otherwise), but preserve actual cadence changes.
nominal_us = round(1000000 / rate)
def _dur(n, f):
    original, nominal = f
    num = original.props.get('_DurationNum') or 0
    den = original.props.get('_DurationDen') or 0
    if num <= 0 or den <= 0 or num * 1000000 == nominal_us * den:
        return nominal
    return original
clip = core.std.ModifyFrame(clip, [video_in, clip], _dur)
{shrink}src = clip
# Detect hard cuts on downscaled luma before converting the network input.
y = core.std.ShufflePlanes(clip, 0, vs.GRAY).resize.Bilinear(width=160, height=90, format=vs.GRAY8)
diff = core.std.PlaneStats(y, y[1:] + y[-1])
matrix = '709' if clip.height > 576 else '470bg'
scale = min(1, {width} / clip.width, {width} * 9 / 16 / clip.height)
# Keep the expensive floating-point colour conversions at inference size.
# Round to chroma boundaries so the intermediate YUV frame is legal.
w = round(clip.width * scale / 2) * 2
h = round(clip.height * scale / 2) * 2
small = clip.resize.Bicubic(width=w, height=h)
rgb = small.resize.Bicubic(format=vs.RGBS, matrix_in_s=matrix)
out = core.rife.RIFE(rgb, model=70, factor_num=2, factor_den=1, gpu_thread=2)
mid = core.std.SelectEvery(out, cycle=2, offsets=1)
mid = mid.resize.Bicubic(format=clip.format.id, matrix_s=matrix)
mid = mid.resize.Bicubic(width=clip.width, height=clip.height)
mid = core.std.CopyFrameProps(mid, src, props=['_DurationNum', '_DurationDen'])
safe = core.std.FrameEval(src, eval=lambda n,f: src if f.props.PlaneStatsDiff > 0.18 else mid, prop_src=diff)
out = core.std.Interleave([src, safe])
out.set_output()
"#)
}

/// Script-side fallback for `Fit` when the decoder's frames are not on the GPU.
fn shrink_line(shrink: Option<Fit>) -> String {
    shrink.map_or_else(String::new, |f| {
        format!("if clip.width > {0}: clip = clip.resize.Bicubic(width={0}, height={1})\n", f.w, f.h)
    })
}

#[allow(clippy::literal_string_with_formatting_args)]
pub fn svp_script(q: Quality, rate: SvpRate, shrink: Option<Fit>) -> String {
    // (Super, Analyse, SmoothFps tail, half-resolution vectors).
    // `peel` in the mask crashes vf_vapoursynth (0xC0000005) on 10-bit HEVC
    // 1920x804 (bisected live; every other parameter is stable).
    // The half path must keep `pel:2`: with `pel:1` it falls back to the CPU.
    const SETUP: &str = "\
_se = 'search:{coarse:{distance:-8,trymany:true,bad:{sad:2000}}}'\n\
_fine = ('{pel:2,gpu:1,fast:0}', '{block:{w:16,overlap:2},main:{' + _se + '},refine:[{thsad:250,search:{distance:-1,satd:true}}],fast:0}', ',fast:0', False)\n\
_half = ('{pel:2,gpu:1,lean:true,fast:true}', '{gpu:1,exact:false,block:{w:16,overlap:2},main:{' + _se + '},fast:true}', ',fast:true', True)\n\
_wide = ('{pel:2,gpu:1,fast:1}', '{block:{w:32,overlap:2},main:{' + _se + '},fast:1}', ',fast:1', False)\n\
_light = ('{pel:1,gpu:1,fast:2}', '{block:{w:32,overlap:1},main:{' + _se + '},fast:2}', ',fast:2', False)\n\
_h = clip.height\n\
if clip.width % 4 or _h % 4: _half = _wide if _h <= 1080 else _light\n";
    // Below 576 lines the refined search is already cheap and half is too coarse.
    let pick = match q {
        Quality::Quality => "_fine if _h <= 1080 else _half",
        Quality::Balanced => "_fine if _h <= 576 else _half if _h <= 1440 else _light",
        Quality::Performance => "_light",
    };
    let ab = crate::services::video::ab;
    let mut core_opts = String::new();
    if let Some(t) = ab("svp.threads").and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0) {
        core_opts.push_str(&format!("core.num_threads = {t}\n"));
    }
    if let Some(c) = ab("svp.cache").and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0) {
        core_opts.push_str(&format!("core.max_cache_size = {c}\n"));
    }
    let rate_expr = rate.json_expr();
    let shrink = shrink_line(shrink);
    format!(
        "from fractions import Fraction\n\
         import vapoursynth as vs\n\
         core = vs.core\n\
         {core_opts}\
         clip = video_in\n\
         src_fps = container_fps if 'container_fps' in globals() and container_fps and container_fps > 0.1 else 24000.0 / 1001.0\n\
         _common = {{24000.0 / 1001.0: (24000, 1001), 30000.0 / 1001.0: (30000, 1001), 60000.0 / 1001.0: (60000, 1001), 24.0: (24, 1), 25.0: (25, 1), 30.0: (30, 1)}}\n\
         _hit = [v for k, v in _common.items() if abs(k - src_fps) < 0.005]\n\
         frac = Fraction(*_hit[0]) if _hit else Fraction(src_fps).limit_denominator(1001)\n\
         clip = core.std.AssumeFPS(clip, fpsnum=frac.numerator, fpsden=frac.denominator)\n\
         {shrink}\
         if clip.format.color_family == vs.YUV and clip.format.subsampling_w == 1 and clip.format.subsampling_h == 0:\n\
         \x20   clip = clip.resize.Bicubic(format=vs.YUV420P10 if clip.format.bits_per_sample > 8 else vs.YUV420P8)\n\
         if clip.format.id in (vs.YUV420P8, vs.YUV444P8):\n\
         \x20   super_clip = clip\n\
         elif clip.format.color_family == vs.YUV and clip.format.subsampling_w == 0 and clip.format.subsampling_h == 0:\n\
         \x20   super_clip = clip.resize.Point(format=vs.YUV444P8)\n\
         else:\n\
         \x20   super_clip = clip.resize.Point(format=vs.YUV420P8)\n\
         {SETUP}\
         _sup, _ana, _fast, _dbl = {pick}\n\
         search = core.svp1.Halve(super_clip, _sup) if _dbl else super_clip\n\
         sup = core.svp1.Super(search, _sup)\n\
         vec = core.svp1.Analyse(sup['clip'], sup['data'], search, _ana)\n\
         if _dbl:\n\
         \x20   vec = core.svp1.DoubleVectors(vec['clip'], vec['data'])\n\
         \x20   sup = core.svp1.Super(super_clip, '{{pel:1,lean:true,gpu:1}}')\n\
         out = core.svp2.SmoothFps(clip, sup['clip'], sup['data'], vec['clip'], vec['data'], '{{gpuid:0,algo:23,rate:{{{rate_expr}}}' + _fast + ',mask:{{still:true}},scene:{{mode:0,blend:false,limits:{{blocks:50}}}}}}')\n\
         out = core.std.AssumeFPS(out, fpsnum=out.fps_num, fpsden=out.fps_den)\n\
         out.set_output()\n"
    )
}

/// 2:2 chosen over 2:3 in an isolated A/B (identical 47.952 fps, 0 drops, same
/// avsync) for the lower pipeline latency.
/// Format an mpv `vapoursynth=...` filter string with length-prefixed path
/// quoting (`%N%path`) so Windows drive letters, colons and spaces are safe.
#[cfg(test)]
pub fn svp_vf_string(script_path: &str) -> String {
    motion_vf_string(script_path, false)
}

pub fn motion_vf_string(script_path: &str, rife: bool) -> String {
    let ab = crate::services::video::ab;
    let buffered = ab("svp.buffered").and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0).unwrap_or(2);
    // Every other RIFE output is a passthrough. Request two pairs to keep
    // both Vulkan workers busy without increasing SVPFlow's queue.
    let concurrent = ab("svp.concurrent").and_then(|v| v.parse::<u32>().ok()).filter(|&n| n > 0)
        .unwrap_or(if rife { 4 } else { 2 });
    let norm = script_path.replace('\\', "/");
    format!("vapoursynth=file=%{}%{}:buffered-frames={buffered}:concurrent-frames={concurrent}", norm.len(), norm)
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Plan identity key (`open_svpflow:...`), replaced with
    /// `vapoursynth=file=...` by `bridge::motion`.
    pub filter: Option<String>,
    pub feed: Option<Feed>,
    pub quality: Option<Quality>,
    pub source_fps: f64,
    pub target_fps: f64,
    pub svp_rate: Option<SvpRate>,
    /// Smaller working size, part of `filter`'s identity.
    pub fit: Option<Fit>,
    /// Shown under the status; empty when there is nothing to explain.
    pub note: String,
}

impl Plan {
    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.filter.is_some()
    }

    pub fn is_open_svpflow(&self) -> bool {
        self.feed == Some(Feed::OpenSvpFlow)
    }

    pub fn is_rife(&self) -> bool {
        self.filter.as_deref().is_some_and(|f| f.starts_with("rife:"))
    }
}

#[cfg(test)]
pub fn filter_string(q: Quality) -> String {
    format!("open_svpflow:{}", q.id())
}

fn fit_id(fit: Option<Fit>) -> String {
    fit.map_or_else(String::new, |f| format!(":{}x{}", f.w, f.h))
}

fn plan_open_svpflow(mode: Mode, src: &Source, caps: &Caps, failed: bool, start: Quality) -> Result<Plan, String> {
    let feed = open_svpflow_backend(src, caps, failed)?;
    let rate = svp_target_rate(mode, src)?;
    let target_fps = rate.target_fps(src.fps);
    let fit = fit(src, start, false);
    Ok(Plan {
        filter: Some(format!("open_svpflow:{}:{}{}", start.id(), rate.json_expr(), fit_id(fit))),
        fit,
        feed: Some(feed),
        quality: Some(start),
        source_fps: src.fps,
        target_fps,
        svp_rate: Some(rate),
        note: String::new(),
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
    let mode = Mode::parse(&s.mode);
    if mode == Mode::Off {
        return Plan::default();
    }
    let off = |note: String| Plan { note, ..Plan::default() };
    if let Some(stop) = stop {
        return off(stop.note());
    }
    match plan_open_svpflow(mode, src, caps, failed, start) {
        Ok(mut p) if s.engine == "rife" => {
            if src.interlaced {
                return off("Geçmeli video için Motion kapalı.".into());
            }
            if src.hdr {
                p.note = "HDR renklerini korumak için Open-SVPFlow etkin.".into();
                return p;
            }
            p.fit = fit(src, start, true);
            p.filter = Some(format!("rife:4.25-lite:{}:{:.5}{}", start.id(), src.fps, fit_id(p.fit)));
            p
        }
        Ok(p) => p,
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
pub fn start_quality(s: &MotionSettings, src: &Source, cached: Option<Quality>) -> Quality {
    match Quality::parse(&s.quality) {
        Some(q) => q,
        None if s.engine == "rife" && !src.hdr && (src.h > 1080 || src.w > 1920) => Quality::Performance,
        None if s.engine == "rife" && !src.hdr => cached.unwrap_or(Quality::Balanced).max(Quality::Balanced),
        None => cached.unwrap_or(Quality::AUTO),
    }
}

/// Resolve the starting quality against cached failures: in `auto`, skip a
/// quality that previously failed to double and try its lighter tier instead
/// of locking out the whole resolution bucket.
pub fn resolve_start_quality(s: &MotionSettings, src: &Source, cache: &ProfileCache, key: &str) -> (Quality, bool) {
    let mut q = start_quality(s, src, cache.quality(key));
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
    /// `estimated-vf-fps`: what actually leaves the filter chain.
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
            automatic: true, ceiling: q, spare: 0, probing: false,
        }
    }

    pub fn for_plan(q: Quality, source_fps: f64, target_fps: f64, settings: &MotionSettings) -> Self {
        Self {
            automatic: Quality::parse(&settings.quality).is_none(),
            ceiling: if settings.engine == "rife" { q } else { Quality::AUTO },
            ..Self::new(q, source_fps, target_fps)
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
        let bad = drops >= 2 || (drops >= 1 && (delayed >= DELAYED_PER_TICK || slow));
        self.bad = if bad { self.bad.saturating_add(1) } else { 0 };
        let stable = delayed == 0 && cur.dropped == prev.dropped && (cur.out_fps - self.target).abs() < self.target * 0.02;
        self.good = if stable { self.good.saturating_add(1) } else { 0 };
        if self.bad >= 2 && !self.in_cooldown() {
            return self.step();
        }
        if let Some(next) = self.recovery_candidate() {
            // vo-passes cannot see Open-SVPFlow compute. Leave a wide margin,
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
    let res = match fit(src, Quality::AUTO, false).map_or(src.h, |f| f.h) {
        0..=720 => "720",
        721..=1080 => "1080",
        1081..=1440 => "1440",
        _ => "2160",
    };
    format!(
        "{}|{:04x}|open_svpflow2|{res}|{}|{}",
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

/// The display adapter and portable VapourSynth/Open-SVPFlow runtime. Done
/// once off the UI thread when the player starts.
#[cfg(windows)]
pub fn probe() -> Caps {
    let d = device::detect();
    let open_svpflow_available = crate::mpv::ffi::init_vapoursynth_env();
    Caps {
        gpu: d.name,
        hybrid: d.hybrid,
        device_id: d.id,
        vendor: d.vendor as u16,
        issue: d.issue,
        open_svpflow_available,
    }
}

#[cfg(not(windows))]
pub fn probe() -> Caps {
    Caps::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svp_caps() -> Caps {
        Caps {
            gpu: "AMD Radeon RX 7800 XT".into(),
            vendor: VENDOR_AMD,
            open_svpflow_available: true,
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
        MotionSettings { mode: mode.into(), quality: "auto".into(), engine: String::new() }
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
        let p = plan_stopped(&s, &src(24.0, 804), &svp_caps(), false, Quality::Quality, Some(&StopReason::FilterError("x".into())));
        assert!(p.filter.is_none() && !p.note.contains("GPU yetişmedi"));
    }

    #[test]
    fn default_is_off_and_sets_nothing() {
        let s = MotionSettings::default();
        assert_eq!(Mode::parse(&s.mode), Mode::Off);
        let p = plan(&s, &src(23.976, 1080), &svp_caps(), false, Quality::Balanced, false);
        assert!(!p.active() && p.note.is_empty());
    }

    #[test]
    fn legacy_config_modes_map_to_x2() {
        let caps = svp_caps();
        let s24 = src(23.976, 1080);
        let x2 = SvpRate { num: 2, den: 1, abs: false };

        for raw in [
            r#"{"mode":"off","engine":"hardware"}"#,
            r#"{"mode":"bogus"}"#,
            r#"{}"#,
        ] {
            let s: MotionSettings = serde_json::from_str(raw).unwrap();
            assert_eq!(Mode::parse(&s.mode), Mode::Off, "{raw}");
            let p = plan(&s, &s24, &caps, false, Quality::Balanced, false);
            assert!(!p.active(), "{raw}");
        }

        for raw in [
            r#"{"mode":"60","engine":"hardware"}"#,
            r#"{"mode":"120","engine":"auto"}"#,
            r#"{"mode":"auto","engine":"open_svpflow"}"#,
            r#"{"mode":"x2"}"#,
            r#"{"mode":"60","nvidia_beta":true}"#,
        ] {
            let s: MotionSettings = serde_json::from_str(raw).unwrap();
            assert_eq!(Mode::parse(&s.mode), Mode::X2, "{raw}");
            let p = plan(&s, &s24, &caps, false, Quality::Balanced, false);
            assert!(p.active(), "{raw}");
            assert!(p.is_open_svpflow(), "{raw}");
            assert_eq!(p.svp_rate, Some(x2), "{raw}");
            assert!((p.target_fps - s24.fps * 2.0).abs() < 1e-9, "{raw}");
        }
    }

    #[test]
    fn output_above_the_refresh_rate_is_refused() {
        let caps = svp_caps();
        let mut s = src(30.0, 1080);
        s.display_fps = 60.0;
        assert!(mode_allowed(Mode::X2, &s).is_ok(), "30→60 on 60 Hz");
        s.display_fps = 59.94;
        assert!(mode_allowed(Mode::X2, &s).is_ok(), "slack for 59.94");

        let mut s60 = src(60.0, 1080);
        s60.display_fps = 60.0;
        assert!(mode_allowed(Mode::X2, &s60).is_err());
        let p60 = plan(&on("x2"), &s60, &caps, false, Quality::Balanced, false);
        assert!(!p60.active() && !p60.note.is_empty(), "60 fps on 60 Hz must be refused with note");

        for hz in [120.0, 240.0] {
            s60.display_fps = hz;
            assert!(mode_allowed(Mode::X2, &s60).is_ok(), "60→120 on {hz} Hz");
            let p = plan(&on("x2"), &s60, &caps, false, Quality::Balanced, false);
            assert!(p.active() && (p.target_fps - 120.0).abs() < 1e-9, "60→120 on {hz} Hz");
        }
    }

    #[test]
    fn open_svpflow_unavailable_disables_plan_with_note() {
        let caps = Caps { open_svpflow_available: false, ..svp_caps() };
        let p = plan(&on("x2"), &src(23.976, 1080), &caps, false, Quality::Quality, false);
        assert!(!p.active());
        assert!(p.note.contains("Open-SVPFlow çalışma zamanı"), "note={}", p.note);
    }

    #[test]
    fn rife_auto_bounds_intermediate_frames_and_preserves_hdr() {
        assert!(motion_vf_string("rife.vpy", true).ends_with("buffered-frames=2:concurrent-frames=4"));
        let mut s = on("x2");
        s.engine = "rife".into();
        s.quality = "auto".into();
        let mut uhd = src(23.976, 2160);
        assert!(plan(&s, &src(23.976, 1080), &svp_caps(), false, Quality::Balanced, false).is_rife());
        assert_eq!(start_quality(&s, &uhd, Some(Quality::Balanced)), Quality::Performance);
        assert_eq!(start_quality(&s, &src(24.,1080), None), Quality::Balanced);
        s.quality = "quality".into();
        assert_eq!(start_quality(&s, &uhd, None), Quality::Quality);
        uhd.hdr = true;
        uhd.format = "p010".into();
        let p = plan(&s, &uhd, &svp_caps(), false, Quality::Performance, false);
        assert!(p.filter.as_deref().unwrap().starts_with("open_svpflow:"));
        assert!(p.note.contains("HDR"));
        assert!(!p.is_rife());
    }

    #[test]
    fn open_svpflow_supports_hdr10_and_rejects_dv_or_invalid_inputs() {
        let caps = svp_caps();
        let x2 = SvpRate { num: 2, den: 1, abs: false };
        let mut hdr10 = src(23.976, 1080);
        hdr10.format = "p010".into();
        hdr10.hdr = true;
        let p = plan(&on("x2"), &hdr10, &caps, false, Quality::Quality, false);
        assert!(p.active() && p.is_open_svpflow() && p.svp_rate == Some(x2));
        assert!((p.target_fps - 47.952).abs() < 1e-3);

        let dv = Source { dolby_vision: true, ..hdr10 };
        assert!(open_svpflow_backend(&dv, &caps, false).unwrap_err().contains("Dolby Vision"));

        let mut img = src(24.0, 1080);
        img.image = true;
        assert!(open_svpflow_backend(&img, &caps, false).is_err());

        assert!(open_svpflow_backend(&src(24.0, 1080), &caps, true).is_err());
    }

    #[test]
    fn quality_start_follows_choice_then_cache_then_resolution() {
        let s = on("x2");
        assert_eq!(start_quality(&s, &src(24.0, 2160), None), Quality::Balanced);
        assert_eq!(start_quality(&s, &src(24.0, 1440), None), Quality::Balanced);
        assert_eq!(start_quality(&s, &src(24.0, 1080), None), Quality::Balanced);
        assert_eq!(start_quality(&s, &src(24.0, 720), None), Quality::Balanced);
        assert_eq!(start_quality(&s, &src(24.0, 2160), Some(Quality::Performance)), Quality::Performance);
        let s = MotionSettings { mode: "x2".into(), quality: "quality".into(), engine: String::new() };
        assert_eq!(start_quality(&s, &src(24.0, 1080), Some(Quality::Performance)), Quality::Quality);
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
            let s = MotionSettings { mode: "x2".into(), quality: q.id().into(), engine: String::new() };
            let mut g = Governor::for_plan(q, 24.0, 48.0, &s);
            assert_eq!(g.tick(&sm(0, 0.0), &sm(0, 48.0)), Verdict::Verified);
            assert_eq!(g.step(), Verdict::Hold);
            for i in 0..10 {
                assert_eq!(g.tick(&sm(i * 4, 48.0), &sm(i * 4 + 4, 48.0)), Verdict::Hold);
            }
            assert_eq!(g.quality, q);
            assert_eq!(g.recovery_candidate(), None);
        }
        let mut g = Governor::for_plan(Quality::Performance, 24.0, 48.0, &on("x2"));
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
        let a = cache_key(&svp_caps(), &src(24.0, 1080));
        let mut hdr = src(24.0, 2160);
        hdr.format = "p010".into();
        hdr.hdr = true;
        let b = cache_key(&svp_caps(), &hdr);
        assert_ne!(a, b);
        assert!(a.contains("|open_svpflow2|1080|8bit|sdr"), "{a}");
        assert!(b.ends_with("|open_svpflow2|2160|10bit|hdr"), "{b}");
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
        let s = on("x2");
        let u = src(23.976, 2160);
        let key = cache_key(&svp_caps(), &u);
        let mut c = ProfileCache::default();
        c.entries.insert(key.clone(), CacheEntry { ok: false, quality: "quality".into(), out_fps: 23.976, ..Default::default() });
        let (q, failed) = resolve_start_quality(&s, &u, &c, &key);
        let p = plan(&s, &u, &svp_caps(), failed, q, false);
        assert!(p.active() && p.quality == Some(Quality::Balanced), "got {p:?}");
        assert_eq!(next_quality_after_failure(Quality::Quality, &c, &key), Some(Quality::Balanced));
        assert_eq!(next_quality_after_failure(Quality::Performance, &c, &key), None);

        let manual = MotionSettings { mode: "x2".into(), quality: "quality".into(), engine: String::new() };
        let (q, failed) = resolve_start_quality(&manual, &u, &c, &key);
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
        let (q, failed) = resolve_start_quality(&s, &u, &ProfileCache::default(), "k");
        assert!(plan(&s, &u, &svp_caps(), failed, q, false).active());
    }

    #[test]
    fn profile_cache_remembers_every_failed_quality() {
        let u = src(23.976, 2160);
        let key = cache_key(&svp_caps(), &u);
        let mut c = ProfileCache::default();
        assert!(c.record_failure(&key, Quality::Quality, 23.976));
        assert!(c.record_failure(&key, Quality::Balanced, 23.976));
        assert!(c.failed(&key, Quality::Quality), "first failure must survive the second");
        assert!(c.failed(&key, Quality::Balanced));
        let (q, failed) = resolve_start_quality(&on("x2"), &u, &c, &key);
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
    fn svp_script_tiers_follow_the_working_size() {
        let x2 = SvpRate { num: 2, den: 1, abs: false };
        let q = svp_script(Quality::Quality, x2, None);
        assert!(q.contains("rate:{num:2,den:1,abs:false}' + _fast + ',mask:{still:true},scene:{mode:0,blend:false,limits:{blocks:50}}}'"), "{q}");
        assert!(q.contains("AssumeFPS(clip, fpsnum=frac.numerator"));
        assert!(!q.contains("peel") && !q.contains("if clip.width >"));
        assert!(q.contains("_sup, _ana, _fast, _dbl = _fine if _h <= 1080 else _half\n"));
        assert!(svp_script(Quality::Balanced, x2, None).contains("= _fine if _h <= 576 else _half if _h <= 1440 else _light\n"));
        assert!(svp_script(Quality::Performance, x2, None).contains("_dbl = _light\n"));
        // `pel:1` in the half path runs on the CPU at 0.3 fps.
        assert!(q.lines().any(|l| l.starts_with("_half = ('{pel:2,gpu:1,lean:true")));
        assert!(q.contains("if clip.width % 4 or _h % 4: _half = "));
        let shrunk = svp_script(Quality::Balanced, x2, Some(Fit { w: 1920, h: 1080, scale: 0.5 }));
        assert!(shrunk.contains("if clip.width > 1920: clip = clip.resize.Bicubic(width=1920, height=1080)\n"));
        let rife = rife_script("rife.dll", 24.0, Quality::Performance, Some(Fit { w: 1920, h: 1080, scale: 0.5 }));
        assert!(rife.contains("height=1080)\nsrc = clip\n"), "{rife}");
        let vf = svp_vf_string(r"C:\Users\test\open-svpflow.vpy");
        assert!(vf.contains("buffered-frames=2:concurrent-frames=2"), "{vf}");
    }

    #[test]
    fn motion_works_at_the_size_the_screen_can_show() {
        let on_screen = |w, h, sw, sh| Source { w, h, screen_w: sw, screen_h: sh, ..src(24.0, h) };
        let size = |s: &Source, q| fit(s, q, false).map(|f| (f.w, f.h));
        let bal = Quality::Balanced;
        assert_eq!(size(&on_screen(3840, 2160, 1920, 1080), bal), Some((1920, 1080)));
        assert_eq!(size(&on_screen(3840, 1608, 1920, 1080), bal), Some((1920, 804)));
        assert_eq!(size(&on_screen(3840, 2160, 2560, 1440), bal), Some((2560, 1440)));
        assert_eq!(size(&on_screen(3840, 2160, 3440, 1440), bal), Some((2560, 1440)));
        for full in [(3840, 2160, 3840, 2160), (1920, 1080, 1920, 1080), (1920, 1080, 3840, 2160), (3840, 2160, 0, 0)] {
            assert_eq!(size(&on_screen(full.0, full.1, full.2, full.3), bal), None, "{full:?}");
        }
        // The governor's last step is really lighter on a 4K or 1440p screen.
        let perf = Quality::Performance;
        assert_eq!(size(&on_screen(3840, 2160, 3840, 2160), perf), Some((2560, 1440)));
        assert_eq!(size(&on_screen(3840, 2160, 2560, 1440), perf), Some((1920, 1080)));
        assert_eq!(size(&on_screen(3840, 2160, 1920, 1080), perf), Some((1920, 1080)));
        assert_eq!(size(&on_screen(1920, 1080, 1920, 1080), perf), None);
        assert_eq!(fit(&on_screen(3840, 2160, 3840, 2160), perf, true), None);
        // Any size: what mpv computes is even, in bounds, and keeps the shape.
        for w in (2400..=4096).step_by(2) {
            for h in [1000, 1072, 1350, 1602, 1606, 1716, 2076, 2160] {
                let s = on_screen(w, h, 1920, 1080);
                let Some(f) = fit(&s, bal, false) else { continue };
                assert!(f.w <= 1920 && f.h <= 1080 && f.w % 2 == 0 && f.h % 2 == 0, "{w}x{h} {f:?}");
                assert!((f.scale * w as f32).round() as u32 <= f.w && (f.scale * h as f32).round() as u32 <= f.h, "{w}x{h} {f:?}");
                let (a, b) = (f64::from(w) / f64::from(h), f64::from(f.w) / f64::from(f.h));
                assert!((a / b - 1.0).abs() < 0.004, "{w}x{h} {f:?}");
            }
        }
        // A new screen size is a new filter; the learned tier follows the load.
        let p = |s: &Source| plan(&on("x2"), s, &svp_caps(), false, bal, false);
        let (small, big) = (on_screen(3840, 2160, 1920, 1080), on_screen(3840, 2160, 3840, 2160));
        assert_ne!(p(&small).filter, p(&big).filter);
        assert_eq!(cache_key(&svp_caps(), &small), cache_key(&svp_caps(), &src(24.0, 1080)));
        assert_ne!(cache_key(&svp_caps(), &small), cache_key(&svp_caps(), &big));
    }

    #[test]
    fn transient_failures_never_poison_profile_cache() {
        let u = src(23.976, 2160);
        let key = cache_key(&svp_caps(), &u);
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
        assert!(open_svpflow_backend(&pending, &svp_caps(), false).unwrap_err().contains("hazır değil"));
    }

    #[test]
    fn motion_dv_profile_5_blocked_and_base_layer_profiles_allowed() {
        let caps = svp_caps();
        let make = |profile: Option<&str>, matrix: &str, levels: &str| {
            let mut s = src(23.976, 2160);
            s.format = "p010".into();
            s.hdr = true;
            s.dolby_vision = crate::bridge::fusion_visual::dv_blocked(profile, matrix, levels);
            s
        };

        let p5 = make(Some("5"), "dolbyvision", "full");
        let err = open_svpflow_backend(&p5, &caps, false).unwrap_err();
        assert!(err.contains("Dolby Vision Profile 5"), "err={err}");
        let p5_no_record = make(None, "dolbyvision", "full");
        assert!(open_svpflow_backend(&p5_no_record, &caps, false).is_err());

        for profile in ["7", "8", "8.1", "8.4"] {
            let s = make(Some(profile), "dolbyvision", "limited");
            assert_eq!(open_svpflow_backend(&s, &caps, false), Ok(Feed::OpenSvpFlow), "profile={profile}");
        }
        // UHD Blu-ray remux whose profile mpv could not read: HDR10 base layer.
        let bd = make(None, "dolbyvision", "limited");
        assert_eq!(open_svpflow_backend(&bd, &caps, false), Ok(Feed::OpenSvpFlow));
        let hdr10 = make(None, "bt.2020-ncl", "limited");
        assert_eq!(open_svpflow_backend(&hdr10, &caps, false), Ok(Feed::OpenSvpFlow));
    }

    #[test]
    fn motion_format_allowlist_supports_422_and_p016_and_rejects_411() {
        let caps = svp_caps();
        for fmt in ["yuv420p10le", "yuv422p", "yuv422p10", "yuv422p10le", "p016"] {
            let mut s = src(23.976, 1080);
            s.format = fmt.into();
            assert_eq!(open_svpflow_backend(&s, &caps, false), Ok(Feed::OpenSvpFlow), "fmt={fmt}");
        }
        let mut bad = src(23.976, 1080);
        bad.format = "yuv411p".into();
        let err = open_svpflow_backend(&bad, &caps, false).unwrap_err();
        assert!(err.contains("4:2:2"), "err={err}");
    }

    #[test]
    fn motion_d3d11_surface_direct_hwdec_allowed_and_missing_hwdec_pending() {
        let caps = svp_caps();
        let mut direct = src(23.976, 2160);
        direct.format = "d3d11".into();
        direct.hwdec = "d3d11va".into();
        assert_eq!(open_svpflow_backend(&direct, &caps, false), Ok(Feed::OpenSvpFlow));

        let mut no_hw = src(23.976, 2160);
        no_hw.format = "d3d11".into();
        no_hw.hwdec = String::new();
        assert!(open_svpflow_backend(&no_hw, &caps, false).unwrap_err().contains("hazır değil"));
    }

    #[test]
    fn motion_svp_script_converts_422_before_super_clip() {
        let script = svp_script(Quality::Quality, SvpRate { num: 2, den: 1, abs: false }, None);
        let assume_pos = script.find("core.std.AssumeFPS(clip").expect("AssumeFPS");
        let conv_pos = script
            .find("clip.format.subsampling_w == 1 and clip.format.subsampling_h == 0")
            .expect("4:2:2 check");
        let super_pos = script.find("if clip.format.id in (vs.YUV420P8, vs.YUV444P8):").expect("super_clip");
        assert!(assume_pos < conv_pos && conv_pos < super_pos);
        assert!(script.contains("vs.YUV420P10"));
        assert!(script.contains("vs.YUV420P8"));
    }
}
