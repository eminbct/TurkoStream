//! Vision: GPU picture enhancement and Smart Audio.
//!
//! Everything here is a pure decision — which mpv user shaders, which libplacebo
//! options, which FFmpeg audio graph — so the choices are testable without a GPU
//! or an audio device. `bridge::vision` applies the result to mpv.
//!
//! Nothing is rewritten: the picture side is mpv's own `glsl-shaders` hook API
//! running shaders taken unchanged from their upstreams (see `THIRD_PARTY.md`)
//! plus libplacebo's built-in `deband`; the audio side is FFmpeg filters that the
//! shipped libmpv was checked to contain (`dialoguenhance`, `pan`, `acompressor`,
//! `alimiter`, `aformat`).
//!
//! Measured on the reference machine (RX 7800 XT, d3d11 + gpu-next, 1080p output,
//! "fresh" render time per source frame without the hwdec map pass):
//!
//! | set                    | 480p    | 720p    |
//! |------------------------|---------|---------|
//! | none                   | 0.20 ms | 0.19 ms |
//! | FSR 1.0.2 (EASU+RCAS)  | 0.36    | 0.22    |
//! | FSR 1.1 compute, LUMA  | 0.37    | 0.24    |
//! | RAVU-Lite-AR r4 + CAS  | 0.42    | 0.52    |
//! | FSRCNNX x2 8 + deband  | 0.71    | 1.28    |
//! | nlmeans light          | 0.33    | 0.55    |
//!
//! Chroma (2026-12-30, same card, bare libmpv, 1834x1032 output, whole frame):
//!
//! | set           | 1080p   | 4K SDR  | 4K PQ   |
//! |---------------|---------|---------|---------|
//! | none          | 0.22 ms | 0.69 ms | 0.85 ms |
//! | CfL Lite      | 0.23    | 0.73    | 0.91    |
//! | CfL           | 0.42    | 1.41    | 1.59    |

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Persisted settings
// ---------------------------------------------------------------------------

/// What the user chose. Strings rather than enums on disk: an unknown value from
/// a newer or older build then falls back to its default instead of failing the
/// whole settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionSettings {
    /// Master switch. Off = no shader, no deband, no audio filter, no sampling.
    pub enabled: bool,
    pub profile: String,
    /// "auto" | "off" | an `Upscaler` id.
    #[serde(deserialize_with = "known_upscaler")]
    pub upscaler: String,
    /// "auto" | "off" | "low" | "medium" | "high".
    pub sharpness: String,
    /// "auto" | "on" | "off".
    pub deband: String,
    /// Light non-local-means denoise before scaling (off by default: it eats grain).
    pub denoise: bool,
    pub audio: String,
}

impl Default for VisionSettings {
    fn default() -> Self {
        Self {
            // On for Smart Audio only: the picture stays "original" (no shader,
            // no sampling) until the user picks a profile; dialogue is lifted
            // by default and the sharpening choice starts at "auto".
            enabled: true,
            profile: "original".into(),
            upscaler: "auto".into(),
            sharpness: "auto".into(),
            deband: "auto".into(),
            denoise: false,
            audio: "dialog_light".into(),
        }
    }
}

/// A stored upscaler no longer offered reads as "auto" (ArtCNN, removed
/// 2026-12-07: anime-only model, ~1.9x FSRCNNX cost, never chosen by Auto).
fn known_upscaler<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    Ok(if s == "auto" || s == "off" || Upscaler::parse(&s).is_some() { s } else { "auto".into() })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Original,
    Performance,
    Balanced,
    Quality,
    Smart,
}

impl Profile {
    pub const ALL: [Self; 5] = [Self::Original, Self::Performance, Self::Balanced, Self::Quality, Self::Smart];

    pub fn parse(s: &str) -> Self {
        Self::ALL.into_iter().find(|p| p.id() == s).unwrap_or(Self::Original)
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Performance => "performance",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
            Self::Smart => "smart",
        }
    }

    /// The fixed tier a profile stands for; `Smart` starts from its own guess.
    const fn tier(self) -> Option<Tier> {
        match self {
            Self::Original | Self::Smart => None,
            Self::Performance => Some(Tier::Performance),
            Self::Balanced => Some(Tier::Balanced),
            Self::Quality => Some(Tier::Quality),
        }
    }
}

/// Cost tiers, heaviest first. `Smart` moves along this list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Quality,
    Balanced,
    Performance,
    /// mpv's built-in scaler + deband only: what is left when even FSR is too much.
    Minimal,
}

impl Tier {
    pub const fn lighter(self) -> Option<Self> {
        match self {
            Self::Quality => Some(Self::Balanced),
            Self::Balanced => Some(Self::Performance),
            Self::Performance => Some(Self::Minimal),
            Self::Minimal => None,
        }
    }

    const fn heavier(self) -> Option<Self> {
        match self {
            Self::Quality => None,
            Self::Balanced => Some(Self::Quality),
            Self::Performance => Some(Self::Balanced),
            Self::Minimal => Some(Self::Performance),
        }
    }

    const fn upscaler(self) -> Option<Upscaler> {
        match self {
            Self::Quality => Some(Upscaler::Fsrcnnx),
            Self::Balanced => Some(Upscaler::Ravu),
            Self::Performance => Some(Upscaler::Fsr),
            Self::Minimal => None,
        }
    }

    /// "auto" sharpening: monotonic in tier (a lighter tier never sharpens
    /// harder) and scale-aware. A downscale is already sharper than the screen
    /// can show; Performance spends nothing at 1:1 but keeps a light RCAS when
    /// FSR enlarges (part of FSR, ~free).
    fn sharpen(self, scale: f64) -> Sharpen {
        if scale < 0.99 {
            return Sharpen::Off;
        }
        match self {
            Self::Quality | Self::Balanced => Sharpen::Low,
            Self::Performance if scale > 1.01 => Sharpen::Low,
            Self::Performance | Self::Minimal => Sharpen::Off,
        }
    }

    const fn deband(self) -> bool {
        !matches!(self, Self::Performance)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Quality => "Yüksek kalite",
            Self::Balanced => "Dengeli",
            Self::Performance => "Performans",
            Self::Minimal => "Hafif",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sharpen {
    Off,
    Low,
    Medium,
    High,
}

impl Sharpen {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None, // "auto"
        }
    }

    /// CAS `Sharpness` (0..1; 0 is still a little sharpening, so `Off` drops the pass).
    const fn cas(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Low => Some(0.25),
            Self::Medium => Some(0.5),
            Self::High => Some(0.8),
        }
    }

    /// FSR 1.1 RCAS `Sharpness` in stops (0 sharpest, 2 softest); `Off` turns
    /// the RCAS pass off (`rcasEnable=0`). The shader default was 0.2 always.
    const fn rcas(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Low => Some(1.0),
            Self::Medium => Some(0.5),
            Self::High => Some(0.2),
        }
    }
}

// ---------------------------------------------------------------------------
// Shaders
// ---------------------------------------------------------------------------

/// A shader shipped inside the binary and written out on first use.
#[derive(Debug, PartialEq, Eq)]
pub struct Shader {
    pub file: &'static str,
    src: &'static str,
    /// Uses `//!COMPUTE` — needs compute shaders (d3d11 FL 11_0, GL 4.3, Vulkan, Metal).
    pub compute: bool,
    /// Part of a `//!DESC` every run of this shader shows in mpv's `vo-passes`:
    /// proof libplacebo really executed it (not just accepted the path).
    pub pass: &'static str,
}

/// FSR 1.1 (compute, run in LUMA mode). Same file name as upstream so its
/// options take the `FSR/` prefix.
pub static FSR: Shader =
    Shader { file: "FSR.glsl", src: include_str!("../../shaders/FSR.glsl"), compute: true, pass: "Super Resolution v1.1 (EASU" };
/// FSR 1.0.2 (fragment): the fallback where compute shaders do not run.
pub static FSR_102: Shader =
    Shader { file: "FSR-1.0.2.glsl", src: include_str!("../../shaders/FSR-1.0.2.glsl"), compute: false, pass: "Super Resolution v1.0.2 (EASU)" };
/// CAS at output resolution on RGB (POSTKERNEL): see the shader's changelog.
pub static CAS: Shader = Shader {
    file: "CAS.glsl",
    src: include_str!("../../shaders/CAS.glsl"),
    compute: false,
    pass: "Contrast Adaptive Sharpening (CAS) v1.2 (RGB",
};
pub static RAVU: Shader =
    Shader { file: "ravu-lite-ar-r4.hook", src: include_str!("../../shaders/ravu-lite-ar-r4.hook"), compute: true, pass: "RAVU-Lite-AR" };
pub static FSRCNNX: Shader = Shader {
    file: "FSRCNNX_x2_8-0-4-1.glsl",
    src: include_str!("../../shaders/FSRCNNX_x2_8-0-4-1.glsl"),
    compute: false,
    pass: "feature map 1",
};
pub static NLMEANS: Shader =
    Shader { file: "nlmeans_light.glsl", src: include_str!("../../shaders/nlmeans_light.glsl"), compute: false, pass: "Non-local means" };
/// Chroma upscaling guided by the luma plane (CfL). Hooks CHROMA, so it runs
/// after the luma upscaler and brings the colour to that size, before CAS.
pub static CFL: Shader = Shader {
    file: "CfL_Prediction.glsl",
    src: include_str!("../../shaders/CfL_Prediction.glsl"),
    compute: false,
    pass: "Chroma From Luma Prediction (Smoothing Chroma)",
};
pub static CFL_LITE: Shader = Shader {
    file: "CfL_Prediction_Lite.glsl",
    src: include_str!("../../shaders/CfL_Prediction_Lite.glsl"),
    compute: false,
    pass: "Chroma From Luma Prediction (Downscaling Luma)",
};
/// The RCAS pass of FSR 1.1, present only while `rcasEnable=1`.
const FSR_RCAS_PASS: &str = "Super Resolution v1.1 (RCAS";

#[cfg(test)]
static ALL_SHADERS: [&Shader; 8] = [&FSR, &FSR_102, &CAS, &RAVU, &FSRCNNX, &NLMEANS, &CFL, &CFL_LITE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upscaler {
    Fsr,
    Ravu,
    Fsrcnnx,
}

impl Upscaler {
    pub const ALL: [Self; 3] = [Self::Fsr, Self::Ravu, Self::Fsrcnnx];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Fsr => "fsr",
            Self::Ravu => "ravu",
            Self::Fsrcnnx => "fsrcnnx",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fsr => "AMD FSR 1.1",
            Self::Ravu => "RAVU-Lite-AR",
            Self::Fsrcnnx => "FSRCNNX x2",
        }
    }

    const fn shader(self, caps: Caps) -> &'static Shader {
        match self {
            Self::Fsr if caps.compute_broken => &FSR_102,
            Self::Fsr => &FSR,
            Self::Ravu => &RAVU,
            Self::Fsrcnnx => &FSRCNNX,
        }
    }

    /// Smallest per-axis scale at which the shader is worth running. Below it
    /// FSR (any scale > 1) or mpv's scaler is used instead.
    const fn min_scale(self) -> f64 {
        match self {
            Self::Fsr => 1.0,
            // Its `//!WHEN` allows 1.415, but RAVU-Lite always renders 2x and mpv
            // shrinks the rest: SSIM-Y over no shader at 1.5x -0.0014, 1.67x
            // +0.0006, 1.8x +0.0008 (FSR 1.1: +0.0015/+0.0038/+0.0031) for +63 MB
            // VRAM at 720p. It wins only near 2x (PSNR-Y 37.58 vs FSR 37.38).
            Self::Ravu => 1.95,
            // `//!WHEN` uses strict `> 1.3` on both axes; 1.305 avoids silently
            // skipping the hook right at 1.3x.
            Self::Fsrcnnx => 1.305,
        }
    }

    /// FSR carries its own sharpening (RCAS); CAS on top would sharpen twice.
    const fn sharpens(self) -> bool {
        matches!(self, Self::Fsr)
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|u| u.id() == s)
    }
}

/// Where the shaders are written: the per-user data folder, never next to the
/// exe (which may sit in a read-only Program Files).
pub fn shader_dir() -> PathBuf {
    crate::brand::data_dir().join("shaders")
}

/// Write one shader into `dir` if missing or modified (fast length check first).
fn ensure_one_shader(dir: &Path, s: &'static Shader) -> std::io::Result<()> {
    let path = dir.join(s.file);
    let need = match std::fs::metadata(&path) {
        Ok(m) if m.len() == s.src.len() as u64 => std::fs::read(&path).ok().as_deref() != Some(s.src.as_bytes()),
        _ => true,
    };
    if need {
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, s.src)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(())
}

/// Write only the shaders actually used by `plan`, skipping any already verified
/// this session (avoids writing/reading every embedded shader on first use).
pub fn ensure_plan_shaders(dir: &Path, plan: &Plan, installed: &mut HashSet<&'static str>) -> std::io::Result<()> {
    if plan.shaders.iter().all(|s| installed.contains(s.file) && dir.join(s.file).is_file()) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    for &s in &plan.shaders {
        if installed.contains(s.file) && dir.join(s.file).is_file() {
            continue;
        }
        ensure_one_shader(dir, s)?;
        installed.insert(s.file);
    }
    Ok(())
}

/// Write every shipped shader into `dir`, rewriting any that differ — an older
/// build's copy, or a file someone edited. Only called once Vision first needs a
/// shader, so a user who never turns it on never gets the folder.
#[cfg(test)]
pub fn install_shaders(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for s in ALL_SHADERS {
        ensure_one_shader(dir, s)?;
    }
    Ok(())
}

/// mpv's path-list separator for `glsl-shaders`.
#[cfg(windows)]
const LIST_SEP: char = ';';
#[cfg(unix)]
const LIST_SEP: char = ':';

/// The `glsl-shaders` value for `plan`, or `None` if a path would break the list
/// (contains the separator itself — then no shader is better than a wrong one).
pub fn shader_list(dir: &Path, plan: &Plan) -> Option<String> {
    let mut out = String::new();
    for s in &plan.shaders {
        let p = dir.join(s.file).to_string_lossy().replace('\\', "/");
        if p.contains(LIST_SEP) {
            return None;
        }
        if !out.is_empty() {
            out.push(LIST_SEP);
        }
        out.push_str(&p);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// The picture plan
// ---------------------------------------------------------------------------

/// The current video and where it is shown.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Frame {
    /// Source size after aspect correction (`video-params/dw`, `dh`).
    pub src_w: u32,
    pub src_h: u32,
    /// Size of the rectangle the video is drawn into (`osd-dimensions` minus margins).
    pub out_w: u32,
    pub out_h: u32,
    /// Frames the VO renders per second: Motion's doubled rate while it is in.
    pub fps: f64,
    pub hdr: bool,
    /// Motion (frame generation) is in the chain.
    pub motion: bool,
    /// The colour planes are smaller than the luma plane (4:2:0, 4:2:2).
    pub subsampled: bool,
}

/// `video-params/hw-pixelformat` (or `pixelformat` without hwdec) names a format
/// with half-width colour planes.
pub fn chroma_subsampled(format: &str) -> bool {
    ["420", "422", "nv12", "nv21", "nv16", "p010", "p012", "p016", "p210", "p212", "p216"].iter().any(|f| format.contains(f))
}

impl Frame {
    /// Per-axis scale factor, the smaller of the two (letterboxing leaves one axis
    /// at its fit and the other with bars).
    pub fn scale(&self) -> f64 {
        if self.src_w == 0 || self.src_h == 0 || self.out_w == 0 || self.out_h == 0 {
            return 1.0;
        }
        (f64::from(self.out_w) / f64::from(self.src_w)).min(f64::from(self.out_h) / f64::from(self.src_h))
    }

    pub const fn known(&self) -> bool {
        self.src_w > 0 && self.src_h > 0 && self.out_w > 0 && self.out_h > 0
    }
}

/// What this GPU turned out not to run, learned from libplacebo's own errors.
/// libplacebo disables a failing hook and keeps playing; this is how the next
/// plan avoids asking for it again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Caps {
    pub compute_broken: bool,
    pub shaders_broken: bool,
    /// The newest and least important shader is the first suspect.
    pub chroma_broken: bool,
}

/// Result of `Plan::check_passes` (file names, for the log/panel).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassCheck {
    pub missing: Vec<&'static str>,
    pub unexpected: Vec<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// In hook order: denoise, upscaler, chroma, sharpening.
    pub shaders: Vec<&'static Shader>,
    pub upscaler: Option<Upscaler>,
    pub cas: Option<f32>,
    /// FSR 1.1's own RCAS strength in stops; `None` = `rcasEnable=0`.
    pub rcas: Option<f32>,
    pub deband: bool,
    /// Why something was left out or swapped, for the panel.
    pub notes: Vec<&'static str>,
}

impl Plan {
    pub fn is_noop(&self) -> bool {
        self.shaders.is_empty() && !self.deband
    }

    pub fn uses_compute(&self) -> bool {
        self.shaders.iter().any(|s| s.compute)
    }

    pub fn has_chroma(&self) -> bool {
        self.has(&CFL) || self.has(&CFL_LITE)
    }

    /// `glsl-shader-opts`: CAS strength, and FSR 1.1 in LUMA mode (chroma
    /// left to mpv's scaler, like 1.0.2's EASU; its RGB mode fails at FL 10_0
    /// and measured lower: SSIM-Y 0.97126 vs 0.97424 at 2x).
    pub fn shader_opts(&self) -> String {
        let mut o = Vec::new();
        if self.has(&FSR) {
            o.push("FSR/UpscaleMode=1".to_owned());
            match self.rcas {
                Some(v) => o.push(format!("FSR/rcasEnable=1,FSR/Sharpness={v}")),
                None => o.push("FSR/rcasEnable=0".to_owned()),
            }
        }
        if let Some(v) = self.cas {
            o.push(format!("CAS/Sharpness={v}"));
        }
        o.join(",")
    }

    fn has(&self, s: &Shader) -> bool {
        self.shaders.iter().any(|x| std::ptr::eq(*x, s))
    }

    /// Compare the plan with the pass names of the last rendered frame
    /// (`vo-passes` `fresh[*].desc`): shaders that should have run but did not
    /// (skipped `//!WHEN`, a LUMA hook on an RGB source, a file that failed to
    /// open) and passes that must not be there (RCAS while off).
    pub fn check_passes(&self, descs: &[String]) -> PassCheck {
        let seen = |p: &str| descs.iter().any(|d| d.contains(p));
        let mut c = PassCheck::default();
        for s in &self.shaders {
            if !seen(s.pass) {
                c.missing.push(s.file);
            }
        }
        if self.has(&FSR) {
            match (self.rcas.is_some(), seen(FSR_RCAS_PASS)) {
                (true, false) => c.missing.push("FSR.glsl (RCAS)"),
                (false, true) => c.unexpected.push("FSR.glsl (RCAS)"),
                _ => {}
            }
        }
        c
    }

    /// One line for the panel: what is actually running.
    pub fn label(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.shaders.iter().any(|s| std::ptr::eq(*s, &NLMEANS)) {
            parts.push("NLMeans");
        }
        if let Some(u) = self.upscaler {
            parts.push(if self.shaders.iter().any(|s| std::ptr::eq(*s, &FSR_102)) { "AMD FSR 1.0.2" } else { u.label() });
        }
        // FSR 1.0.2 (fragment fallback) has RCAS compiled in.
        if self.upscaler == Some(Upscaler::Fsr) && (self.rcas.is_some() || self.has(&FSR_102)) {
            parts.push("RCAS");
        }
        if self.has(&CFL) {
            parts.push("CfL");
        } else if self.has(&CFL_LITE) {
            parts.push("CfL Lite");
        }
        if self.cas.is_some() {
            parts.push("CAS");
        }
        if self.deband {
            parts.push("Deband");
        }
        if parts.is_empty() {
            "Orijinal".into()
        } else {
            parts.join(" + ")
        }
    }
}

/// The tier `Smart` starts from: the heaviest that comfortably fits. 4K output or
/// high-frame-rate content starts one step lighter. Motion is deliberately not
/// an input: a static step down for it cost FSRCNNX on GPUs with >90 % idle
/// (audit V-GPU-1) and re-seeded (re-compiled) shaders once Motion settled;
/// the governor measures the real load, Motion included, and steps down.
pub fn smart_start(f: &Frame) -> Tier {
    let out_px = u64::from(f.out_w) * u64::from(f.out_h);
    if out_px > 2560 * 1600 || f.fps > 61.0 {
        Tier::Balanced
    } else {
        Tier::Quality
    }
}

/// The chroma upscaler for `profile` while the load governor stands at `load`.
/// Original and Performance never pay for it. `Smart` moves its whole chain with
/// `load`; Balanced and Quality keep theirs and give up only this.
fn chroma(profile: Profile, f: &Frame, caps: Caps, load: Tier) -> Option<&'static Shader> {
    if !f.subsampled || caps.compute_broken || caps.shaders_broken || caps.chroma_broken {
        return None;
    }
    match (profile, load) {
        (Profile::Original | Profile::Performance, _) | (_, Tier::Performance | Tier::Minimal) => None,
        (Profile::Quality, Tier::Quality) => Some(&CFL),
        _ => Some(&CFL_LITE),
    }
}

/// The load governor `profile` needs, if any: `Smart` for its whole chain,
/// Balanced and Quality for the chroma step alone.
pub fn governor(s: &VisionSettings, f: &Frame, caps: Caps) -> Option<Governor> {
    if !s.enabled || !f.known() {
        return None;
    }
    let profile = Profile::parse(&s.profile);
    if profile == Profile::Smart {
        return Some(Governor::new(smart_start(f)));
    }
    let start = profile.tier()?;
    chroma(profile, f, caps, start).map(|_| Governor::for_chroma(start))
}

/// Decide the picture pipeline. `load` is the governor's tier (`Quality` without
/// one): the whole tier of `Smart`, only the chroma step of the other profiles.
pub fn plan(s: &VisionSettings, f: &Frame, caps: Caps, load: Tier) -> Plan {
    let mut p = Plan::default();
    let profile = Profile::parse(&s.profile);
    // Unknown frame (no `video-params` yet): planning now would compile
    // shaders (CAS even for HDR) only to swap them when the size arrives.
    if !s.enabled || profile == Profile::Original || !f.known() {
        return p;
    }
    let tier = profile.tier().unwrap_or(load);

    // Upscaler: only when the picture is really being enlarged.
    let wanted = match s.upscaler.as_str() {
        "off" => None,
        id => Upscaler::parse(id).or_else(|| tier.upscaler()),
    };
    let scale = f.scale();
    let mut up = None;
    if let Some(mut u) = wanted {
        if scale <= 1.01 {
            p.notes.push("Kaynak ekran boyutunda veya büyük: büyütme yok");
        } else {
            if f.hdr && u != Upscaler::Ravu {
                // Luma-only, no sharpening: leaves HDR highlights and colour alone.
                u = Upscaler::Ravu;
                p.notes.push("HDR: renkleri korumak için yalnızca RAVU");
            }
            if caps.compute_broken && u.shader(Caps::default()).compute {
                u = Upscaler::Fsr;
                p.notes.push("GPU compute shader çalıştırmadı: yedek algoritma");
            }
            // Below the shader's useful range FSR covers any scale > 1 for SDR;
            // HDR gets mpv's scaler (FSR assumes SDR range).
            if scale < u.min_scale() {
                u = Upscaler::Fsr;
            }
            if f.hdr && u == Upscaler::Fsr {
                p.notes.push("HDR: yerleşik ölçekleyici");
            } else {
                up = Some(u);
            }
        }
    }
    if caps.shaders_broken {
        if up.is_some() || s.denoise {
            p.notes.push("GPU kullanıcı shader'ı çalıştırmadı: yerleşik ölçekleyici");
        }
        up = None;
    }

    let shaders_ok = !caps.shaders_broken;
    if s.denoise && shaders_ok && !f.hdr {
        p.shaders.push(&NLMEANS);
    }
    if let Some(u) = up {
        p.shaders.push(u.shader(caps));
    }
    p.upscaler = up;
    p.shaders.extend(chroma(profile, f, caps, load));

    // The user's explicit strength is honoured everywhere (FSR's RCAS too);
    // "auto" follows the tier and the scale.
    let explicit = Sharpen::parse(&s.sharpness);
    let sharpen = explicit.unwrap_or_else(|| tier.sharpen(scale));
    // "auto" at 1:1 under Motion: CAS would run on every generated frame too
    // (2x the passes) to sharpen a picture that is not being enlarged.
    let skip_cas = explicit.is_none() && f.motion && (0.99..=1.01).contains(&scale);
    if up.is_some_and(Upscaler::sharpens) {
        p.rcas = sharpen.rcas();
    } else if shaders_ok && !f.hdr && !skip_cas {
        if let Some(v) = sharpen.cas() {
            p.shaders.push(&CAS);
            p.cas = Some(v);
        }
    }

    p.deband = match s.deband.as_str() {
        "on" => true,
        "off" => false,
        _ => tier.deband(),
    };
    p
}

// ---------------------------------------------------------------------------
// Smart Audio
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioProfile {
    Original,
    DialogLight,
    DialogStrong,
    Night,
}

impl AudioProfile {
    pub const ALL: [Self; 4] = [Self::Original, Self::DialogLight, Self::DialogStrong, Self::Night];

    pub fn parse(s: &str) -> Self {
        Self::ALL.into_iter().find(|p| p.id() == s).unwrap_or(Self::Original)
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::DialogLight => "dialog_light",
            Self::DialogStrong => "dialog_strong",
            Self::Night => "night",
        }
    }
}

/// The decoded audio as mpv reports it (`audio-params/*`).
#[derive(Debug, Clone, Copy)]
pub struct AudioIn<'a> {
    pub channels: u32,
    pub layout: &'a str,
    pub rate: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioPlan {
    /// The lavfi graph (without the `lavfi=[...]` wrapper).
    pub graph: String,
    /// Seconds by which the graph delays the sound against its timestamps — mpv
    /// does not account for it (measured: output shifted by exactly this much),
    /// so the caller advances the audio by the same amount.
    pub latency: f64,
}

/// Peak limiter closing every graph: nothing leaves above -0.45 dBFS, no
/// auto-levelling, and `latency=1` removes its own look-ahead delay.
const LIMITER: &str = "alimiter=limit=0.95:level=disabled:latency=1";
/// Keep float samples to the output; the limiter works in doubles and an output
/// that cannot take doubles would otherwise be handed 16-bit.
const FLOAT_OUT: &str = "aformat=sample_fmts=fltp";

/// Multichannel layouts with the dialogue (front-centre) channel at index 2 —
/// the FFmpeg native order for every layout carrying FL+FR+FC — and where the
/// LFE channel sits, if any. Anything else is not touched.
const CENTER_LAYOUTS: &[(&str, u32, Option<u32>)] = &[
    ("3.0", 3, None),
    ("3.1", 4, Some(3)),
    ("4.0", 4, None),
    ("4.1", 5, Some(3)),
    ("5.0", 5, None),
    ("5.0(side)", 5, None),
    ("5.1", 6, Some(3)),
    ("5.1(side)", 6, Some(3)),
    ("6.0", 6, None),
    ("6.1", 7, Some(3)),
    ("6.1(back)", 7, Some(3)),
    ("7.0", 7, None),
    ("7.1", 8, Some(3)),
    ("7.1(wide)", 8, Some(3)),
    ("7.1(wide-side)", 8, Some(3)),
];

/// `dialoguenhance` latency: its FFT window minus one hop (window/4), which is
/// what the measurement showed (1536 samples at 44.1/48 kHz, 3072 at 96 kHz).
fn dialoguenhance_latency(rate: u32) -> f64 {
    if rate == 0 {
        return 0.0;
    }
    let fft = if rate > 100_000 { 8192 } else if rate > 50_000 { 4096 } else { 2048 };
    f64::from(fft * 3 / 4) / f64::from(rate)
}

/// The audio graph for a profile, `Ok(None)` for the untouched original, or
/// `Err` with the reason it cannot be done for this audio.
pub fn audio_plan(p: AudioProfile, a: &AudioIn) -> Result<Option<AudioPlan>, &'static str> {
    let strong = match p {
        AudioProfile::Original => return Ok(None),
        AudioProfile::Night => {
            // Gentle downward compression (-24 dB threshold, 4:1, soft knee), +6 dB
            // makeup, then the limiter. Linked across channels: layout untouched.
            let graph = format!("acompressor=threshold=0.0631:ratio=4:attack=20:release=250:makeup=2:knee=4,{LIMITER},{FLOAT_OUT}");
            return Ok(Some(AudioPlan { graph, latency: 0.0 }));
        }
        AudioProfile::DialogLight => false,
        AudioProfile::DialogStrong => true,
    };
    match a.channels {
        0 => Err("Ses bilgisi henüz yok"),
        1 => Err("Mono seste diyalog ayrıştırılamaz"),
        2 => {
            // dialoguenhance turns stereo into 3.0 with the extracted voice in FC;
            // fold it straight back to stereo so the output layout is unchanged.
            // `original=0`: FL/FR already carry the plain centre.
            let (enh, voice, side, centre) = if strong { (2, 4, 0.65, 0.65) } else { (1, 2, 0.8, 0.45) };
            let graph = format!(
                "dialoguenhance=original=0:enhance={enh}:voice={voice},pan=stereo|FL={side}*FL+{centre}*FC|FR={side}*FR+{centre}*FC,{LIMITER},{FLOAT_OUT}"
            );
            Ok(Some(AudioPlan { graph, latency: dialoguenhance_latency(a.rate) }))
        }
        n => {
            let Some(&(layout, _, lfe)) = CENTER_LAYOUTS.iter().find(|(l, c, _)| *l == a.layout && *c == n) else {
                return Err("Bu çok kanallı düzende merkez kanal bulunamadı");
            };
            // Raise the centre (+3 / +6 dB); the strong mode also lowers everything
            // else by 3 dB. Same layout out as in.
            let (centre, rest) = if strong { (2.0, 0.71) } else { (1.41, 1.0) };
            let mut graph = format!("pan={layout}");
            for i in 0..n {
                let g = if i == 2 {
                    centre
                } else if Some(i) == lfe && !strong {
                    1.0
                } else {
                    rest
                };
                graph.push_str(&format!("|c{i}={g}*c{i}"));
            }
            graph.push_str(&format!(",{LIMITER},{FLOAT_OUT}"));
            Ok(Some(AudioPlan { graph, latency: 0.0 }))
        }
    }
}

/// Seconds of `dialoguenhance` latency currently taken off mpv's `audio-delay`.
/// The user's own delay is `audio-delay + compensation`; `TracksService` and the
/// audio panel go through this so the number the user sees and sets stays theirs.
static AUDIO_COMPENSATION_BITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn audio_compensation() -> f64 {
    f64::from_bits(AUDIO_COMPENSATION_BITS.load(std::sync::atomic::Ordering::Relaxed))
}

/// mpv's `audio-delay` after the compensation moves from `old` to `new`: the
/// user's part (`current + old`) is kept exactly, so turning the filter off
/// (`new = 0`) gives back the delay the user had.
pub fn rebase_audio_delay(current: f64, old: f64, new: f64) -> f64 {
    current + old - new
}

pub fn set_audio_compensation(v: f64) {
    AUDIO_COMPENSATION_BITS.store(v.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Performance budget (shared with a future frame-generation stage)
// ---------------------------------------------------------------------------

/// One reading of mpv's counters.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PerfSample {
    /// GPU time to render one new source frame (`fresh` passes), hwdec mapping excluded.
    pub render_ms: f64,
    /// GPU time per display vsync for `redraw` passes (0 when interpolation is off).
    pub redraw_ms: f64,
    pub dropped: u64,
    pub delayed: u64,
    pub motion_active: bool,
    pub display_fps: f64,
    pub source_fps: f64,
}

/// GPU duty cycle budget for a video at `source_fps` on a `display_fps` screen.
///
/// `fresh` passes run once per source (or FRC) frame (`frame_ms`), while
/// `redraw` passes (when temporal interpolation is active) run once per
/// display refresh (`vsync_ms`). Dividing `fresh` passes by `vsync_ms` instead
/// of `frame_ms` falsely throttled 24p playback on 240 Hz displays at ~2.5 ms
/// (6 % of the 41.7 ms frame interval).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerfBudget {
    pub vsync_ms: f64,
    pub frame_ms: f64,
}

impl PerfBudget {
    pub fn new(display_fps: f64, source_fps: f64) -> Self {
        let ms = |fps: f64| if fps > 1.0 { 1000.0 / fps } else { 1000.0 / 60.0 };
        Self { vsync_ms: ms(display_fps), frame_ms: ms(source_fps) }
    }

    /// Total GPU duty cycle: per-source-frame `fresh` fraction + per-vsync
    /// `redraw` fraction.
    pub fn load(&self, render_ms: f64, redraw_ms: f64) -> f64 {
        render_ms / self.frame_ms + redraw_ms / self.vsync_ms
    }
}

/// Sum of the "fresh" passes in `vo-passes`, without the hwdec map pass (that is
/// decoding cost, not Vision's). `None` if mpv gave nothing usable.
#[cfg(test)]
pub fn render_ms_from_passes(json: &str) -> Option<f64> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let fresh = v.get("fresh")?.as_array()?;
    if fresh.is_empty() {
        return None;
    }
    let ns: f64 = fresh
        .iter()
        .filter(|p| !p.get("desc").and_then(|d| d.as_str()).unwrap_or("").starts_with("map frame"))
        .filter_map(|p| p.get("avg").and_then(serde_json::Value::as_f64))
        .sum();
    Some(ns / 1e6)
}

/// Moves `Smart` between tiers on sustained evidence only: two bad readings in a
/// row to step down, a minute of clean ones to step back up, never above where
/// it started, and no second upgrade attempt once one has failed — so it does not
/// flap between two tiers.
#[derive(Debug, Clone)]
pub struct Governor {
    pub tier: Tier,
    start: Tier,
    /// The lightest tier it may reach.
    floor: Tier,
    bad: u32,
    good: u32,
    since_change: u32,
    upgraded_at: Option<u32>,
    upgrade_locked: bool,
    ticks: u32,
}

/// Readings between upgrade attempts (2 s each → one minute).
const GOOD_TICKS_TO_UPGRADE: u32 = 30;
/// A downgrade this soon after an upgrade means the upgrade did not fit.
const UPGRADE_PROBATION: u32 = 15;

impl Governor {
    pub const fn new(start: Tier) -> Self {
        Self {
            tier: start,
            start,
            floor: Tier::Minimal,
            bad: 0,
            good: 0,
            since_change: 0,
            upgraded_at: None,
            upgrade_locked: false,
            ticks: 0,
        }
    }

    /// For a profile the user picked: only the chroma step moves, so it ends at
    /// the tier without one and never counts as `exhausted` (Motion is not asked).
    const fn for_chroma(start: Tier) -> Self {
        Self { floor: Tier::Performance, ..Self::new(start) }
    }

    /// Discard in-flight overload streak after buffering, seek, or Motion filter
    /// changes so transient hiccups do not falsely downgrade Vision or lock upgrades.
    pub fn reset_transient(&mut self) {
        self.bad = 0;
    }

    /// Over budget on the lightest tier: Vision has nothing left to give, so
    /// only now may Motion be asked to lighten.
    pub const fn exhausted(&self) -> bool {
        self.bad >= 2 && self.since_change >= 2 && self.tier.lighter().is_none()
    }

    /// Feed two consecutive samples; returns the new tier when it changes.
    pub fn tick(&mut self, prev: &PerfSample, cur: &PerfSample) -> Option<Tier> {
        self.ticks += 1;
        self.since_change += 1;
        let budget = PerfBudget::new(cur.display_fps, cur.source_fps);
        if cur.dropped < prev.dropped || cur.delayed < prev.delayed {
            self.reset_transient();
            return None;
        }
        let drops = cur.dropped - prev.dropped;
        let delayed = cur.delayed.saturating_sub(prev.delayed);
        let load = budget.load(cur.render_ms, cur.redraw_ms);
        // An interval spanning a Motion toggle can include FRC presentations.
        // Use raw counter deltas in either mode so toggling cannot invent a spike.
        // When Motion FRC (kmotion) is active it shares GPU compute outside `vo-passes`, so
        // keep a tighter 50% shader duty budget alongside it.
        let frc = prev.motion_active || cur.motion_active;
        let load_limit = if frc { 0.50 } else { 0.60 };
        // With FRC in, a healthy 0-drop chain still reports 4–13 late frames
        // per tick (vsync-deviation estimate, measured on RX 7800 XT at
        // 240 Hz); Motion's own governor ignores them alone. Counting them here
        // stepped Motion and then Vision down at <5 % GPU load (4.4).
        let bad = drops > 0 || load > load_limit;
        let good = drops == 0 && delayed == 0 && load < 0.3;
        if bad {
            self.bad += 1;
            self.good = 0;
        } else {
            self.bad = 0;
            self.good = if good { self.good + 1 } else { 0 };
        }

        if self.bad >= 2 && self.since_change >= 2 {
            let next = self.tier.lighter().filter(|t| *t <= self.floor)?;
            if self.upgraded_at.is_some_and(|t| self.ticks - t <= UPGRADE_PROBATION) {
                self.upgrade_locked = true;
            }
            return Some(self.change(next));
        }
        if !self.upgrade_locked && self.good >= GOOD_TICKS_TO_UPGRADE && self.tier > self.start {
            let next = self.tier.heavier()?;
            self.upgraded_at = Some(self.ticks);
            return Some(self.change(next));
        }
        None
    }

    fn change(&mut self, t: Tier) -> Tier {
        self.tier = t;
        self.bad = 0;
        self.good = 0;
        self.since_change = 0;
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(profile: &str) -> VisionSettings {
        VisionSettings { enabled: true, profile: profile.into(), ..VisionSettings::default() }
    }

    const SD: Frame = Frame { src_w: 854, src_h: 480, out_w: 1920, out_h: 1080, fps: 24.0, hdr: false, motion: false, subsampled: true };
    const HD: Frame = Frame { src_w: 1280, src_h: 720, out_w: 1920, out_h: 1080, fps: 30.0, hdr: false, motion: false, subsampled: true };
    const FHD: Frame = Frame { src_w: 1920, src_h: 1080, out_w: 1920, out_h: 1080, fps: 60.0, hdr: false, motion: false, subsampled: true };
    const UHD_HDR: Frame = Frame { src_w: 3840, src_h: 2160, out_w: 1920, out_h: 1080, fps: 24.0, hdr: true, motion: false, subsampled: true };

    fn names(p: &Plan) -> Vec<&'static str> {
        p.shaders.iter().map(|s| s.file).collect()
    }

    #[test]
    fn default_is_original_and_does_nothing() {
        let s = VisionSettings::default();
        // On for Smart Audio (dialogue) only: the picture plan is still empty.
        assert!(s.enabled && s.profile == "original" && s.sharpness == "auto");
        assert_eq!(AudioProfile::parse(&s.audio), AudioProfile::DialogLight);
        assert!(plan(&s, &SD, Caps::default(), Tier::Quality).is_noop());
        // Enabled but profile Original: still nothing.
        assert!(plan(&on("original"), &SD, Caps::default(), Tier::Quality).is_noop());
        // Master switch off overrides any profile.
        let off = VisionSettings { enabled: false, ..on("quality") };
        assert!(plan(&off, &SD, Caps::default(), Tier::Quality).is_noop());
    }

    #[test]
    fn profiles_pick_their_upscaler_and_never_stack_sharpeners() {
        let perf = plan(&on("performance"), &SD, Caps::default(), Tier::Quality);
        assert_eq!(names(&perf), ["FSR.glsl"]);
        assert_eq!(perf.cas, None, "FSR's RCAS already sharpens");
        assert_eq!(perf.rcas, Some(1.0));
        assert_eq!(perf.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=1,FSR/Sharpness=1");
        assert_eq!(perf.label(), "AMD FSR 1.1 + RCAS");
        assert!(!perf.deband);

        let bal = plan(&on("balanced"), &SD, Caps::default(), Tier::Quality);
        assert_eq!(names(&bal), ["ravu-lite-ar-r4.hook", "CfL_Prediction_Lite.glsl", "CAS.glsl"]);
        assert_eq!(bal.shader_opts(), "CAS/Sharpness=0.25");
        assert!(bal.deband);

        let hq = plan(&on("quality"), &HD, Caps::default(), Tier::Quality);
        assert_eq!(names(&hq), ["FSRCNNX_x2_8-0-4-1.glsl", "CfL_Prediction.glsl", "CAS.glsl"]);
        assert_eq!(hq.shader_opts(), "CAS/Sharpness=0.25");
        assert_eq!(hq.label(), "FSRCNNX x2 + CfL + CAS + Deband");

        // Forcing FSR with a sharpness level still adds no CAS, and maps to RCAS stops.
        let forced = VisionSettings { upscaler: "fsr".into(), sharpness: "high".into(), ..on("quality") };
        let fp = plan(&forced, &SD, Caps::default(), Tier::Quality);
        assert_eq!(names(&fp), ["FSR.glsl", "CfL_Prediction.glsl"]);
        assert_eq!(fp.rcas, Some(0.2));
        assert_eq!(fp.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=1,FSR/Sharpness=0.2");
    }

    #[test]
    fn fsr_rcas_honours_sharpness_and_off_disables_pass() {
        let mk = |sh: &str| {
            let s = VisionSettings { upscaler: "fsr".into(), sharpness: sh.into(), ..on("performance") };
            plan(&s, &HD, Caps::default(), Tier::Quality)
        };
        let off = mk("off");
        assert_eq!(off.rcas, None);
        assert_eq!(off.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=0");
        assert_eq!(off.label(), "AMD FSR 1.1");

        let low = mk("low");
        let med = mk("medium");
        let high = mk("high");
        assert_eq!(low.rcas, Some(1.0));
        assert_eq!(med.rcas, Some(0.5));
        assert_eq!(high.rcas, Some(0.2));
        assert_eq!(low.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=1,FSR/Sharpness=1");
        assert_eq!(med.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=1,FSR/Sharpness=0.5");
        assert_eq!(high.shader_opts(), "FSR/UpscaleMode=1,FSR/rcasEnable=1,FSR/Sharpness=0.2");
        assert_eq!(high.label(), "AMD FSR 1.1 + RCAS");
    }

    #[test]
    fn sharpening_is_monotonic_and_off_on_downscale_and_unknown_frame() {
        // Unknown frame: noop (never compiles CAS before video-params arrive).
        assert!(plan(&on("quality"), &Frame::default(), Caps::default(), Tier::Quality).is_noop());

        // 4K SDR -> 1080p downscale: auto sharpening is off (no pre-downscale aliasing).
        let uhd_sdr = Frame { src_w: 3840, src_h: 2160, out_w: 1920, out_h: 1080, fps: 24.0, hdr: false, motion: false, subsampled: true };
        let down = plan(&on("quality"), &uhd_sdr, Caps::default(), Tier::Quality);
        assert_eq!(down.cas, None);
        assert_eq!(names(&down), ["CfL_Prediction.glsl"]);
        assert!(down.deband);
        // Explicit user override on downscale is still respected (CAS runs at POSTKERNEL).
        let down_manual = plan(&VisionSettings { sharpness: "low".into(), ..on("quality") }, &uhd_sdr, Caps::default(), Tier::Quality);
        assert_eq!(down_manual.cas, Some(0.25));
        assert_eq!(names(&down_manual), ["CfL_Prediction.glsl", "CAS.glsl"]);

        // Monotonicity at 1:1 (1080p -> 1080p): Balanced never sharpens harder than Quality.
        let q1 = plan(&on("quality"), &FHD, Caps::default(), Tier::Quality);
        let b1 = plan(&on("balanced"), &FHD, Caps::default(), Tier::Quality);
        let p1 = plan(&on("performance"), &FHD, Caps::default(), Tier::Quality);
        assert!(b1.cas.unwrap_or(0.0) <= q1.cas.unwrap_or(0.0));
        assert_eq!(p1.cas, None);

        // Exact 1.3x boundary falls back to FSR so FSRCNNX's strict `> 1.3` WHEN never idles.
        let border = Frame { src_w: 1280, src_h: 720, out_w: 1664, out_h: 936, fps: 24.0, hdr: false, motion: false, subsampled: true };
        assert_eq!(plan(&on("quality"), &border, Caps::default(), Tier::Quality).upscaler, Some(Upscaler::Fsr));
    }

    #[test]
    fn check_passes_detects_missing_and_unexpected_passes() {
        let p = plan(&on("quality"), &HD, Caps::default(), Tier::Quality);
        let cfl = "Chroma From Luma Prediction (Smoothing Chroma)".to_owned();
        let ok = vec![
            "feature map 1".into(),
            cfl.clone(),
            "FidelityFX Contrast Adaptive Sharpening (CAS) v1.2 (RGB, output resolution)".into(),
        ];
        assert_eq!(p.check_passes(&ok), PassCheck::default());
        assert_eq!(p.check_passes(&["feature map 1".into(), cfl]).missing, vec!["CAS.glsl"]);

        let fsr_off = plan(&VisionSettings { upscaler: "fsr".into(), sharpness: "off".into(), ..on("performance") }, &HD, Caps::default(), Tier::Quality);
        let with_rcas = vec![
            "FidelityFX Super Resolution v1.1 (EASU - LUMA)".into(),
            "FidelityFX Super Resolution v1.1 (RCAS - LUMA)".into(),
        ];
        assert_eq!(fsr_off.check_passes(&with_rcas).unexpected, vec!["FSR.glsl (RCAS)"]);
        assert_eq!(fsr_off.check_passes(&with_rcas[..1]), PassCheck::default());
    }

    #[test]
    fn no_upscaler_at_or_above_display_size() {
        for f in [FHD, UHD_HDR] {
            let p = plan(&on("quality"), &f, Caps::default(), Tier::Quality);
            assert_eq!(p.upscaler, None);
        }
        // Small window: 1080p shown in 960x540 is a downscale.
        let small = Frame { out_w: 960, out_h: 540, ..FHD };
        assert_eq!(plan(&on("balanced"), &small, Caps::default(), Tier::Quality).upscaler, None);
        // Unknown geometry (nothing loaded yet): no guessing.
        assert_eq!(plan(&on("quality"), &Frame::default(), Caps::default(), Tier::Quality).upscaler, None);
    }

    #[test]
    fn small_scale_falls_back_to_fsr_where_the_cnn_would_idle() {
        // 1600x900 -> 1920x1080 is 1.2x: below FSRCNNX's and RAVU's WHEN.
        let f = Frame { src_w: 1600, src_h: 900, ..FHD };
        assert_eq!(plan(&on("quality"), &f, Caps::default(), Tier::Quality).upscaler, Some(Upscaler::Fsr));
        assert_eq!(plan(&on("balanced"), &f, Caps::default(), Tier::Quality).upscaler, Some(Upscaler::Fsr));
        // 720p -> 1080p is 1.5x: RAVU-Lite would run but lose to FSR there.
        let bal = plan(&on("balanced"), &HD, Caps::default(), Tier::Quality);
        assert_eq!(bal.upscaler, Some(Upscaler::Fsr));
        assert_eq!(bal.cas, None);
        // HDR at 1.5x: mpv's scaler, neither RAVU-Lite nor FSR.
        assert_eq!(plan(&on("balanced"), &Frame { hdr: true, ..HD }, Caps::default(), Tier::Quality).upscaler, None);
    }

    #[test]
    fn hdr_keeps_colour_untouched() {
        let f = Frame { hdr: true, ..SD };
        let p = plan(&VisionSettings { denoise: true, ..on("quality") }, &f, Caps::default(), Tier::Quality);
        assert_eq!(p.upscaler, Some(Upscaler::Ravu));
        assert_eq!(p.cas, None);
        assert!(!p.shaders.iter().any(|s| std::ptr::eq(*s, &NLMEANS)));
        // HDR at a scale RAVU cannot do: mpv's own scaler, not FSR (which assumes SDR).
        let f = Frame { src_w: 1600, src_h: 900, hdr: true, ..FHD };
        let p = plan(&on("performance"), &f, Caps::default(), Tier::Quality);
        assert_eq!(p.upscaler, None);
        assert!(p.shaders.is_empty());
    }

    #[test]
    fn broken_compute_or_shaders_fall_back_safely() {
        let caps = Caps { compute_broken: true, ..Caps::default() };
        let p = plan(&on("balanced"), &SD, caps, Tier::Quality);
        assert_eq!(p.upscaler, Some(Upscaler::Fsr));
        assert!(!p.uses_compute());
        assert_eq!(names(&p), ["FSR-1.0.2.glsl"]);
        assert_eq!(p.shader_opts(), "", "1.0.2 has no options");
        assert_eq!(p.label(), "AMD FSR 1.0.2 + RCAS + Deband");

        let caps = Caps { compute_broken: true, shaders_broken: true, ..Caps::default() };
        let p = plan(&VisionSettings { denoise: true, ..on("quality") }, &SD, caps, Tier::Quality);
        assert!(p.shaders.is_empty());
        assert!(p.deband, "deband is built into libplacebo, not a user shader");
    }

    #[test]
    fn removed_upscaler_choice_loads_as_auto() {
        let s: VisionSettings = serde_json::from_str(r#"{"enabled":true,"profile":"quality","upscaler":"artcnn","sharpness":"high"}"#).unwrap();
        assert_eq!((s.upscaler.as_str(), s.profile.as_str(), s.sharpness.as_str(), s.enabled), ("auto", "quality", "high", true));
        for kept in ["auto", "off", "fsr", "ravu", "fsrcnnx"] {
            let s: VisionSettings = serde_json::from_str(&format!(r#"{{"upscaler":"{kept}"}}"#)).unwrap();
            assert_eq!(s.upscaler, kept);
        }
    }

    #[test]
    fn denoise_runs_first_and_not_twice() {
        let p = plan(&VisionSettings { denoise: true, ..on("quality") }, &SD, Caps::default(), Tier::Quality);
        assert_eq!(names(&p)[0], "nlmeans_light.glsl");
    }

    #[test]
    fn chroma_follows_the_profile_at_every_size() {
        let uhd = Frame { hdr: false, ..UHD_HDR };
        for f in [SD, HD, FHD, uhd, UHD_HDR] {
            let cfl = |profile: &str, caps: Caps| -> Vec<&str> {
                names(&plan(&on(profile), &f, caps, Tier::Quality)).into_iter().filter(|n| n.starts_with("CfL")).collect()
            };
            assert!(cfl("original", Caps::default()).is_empty());
            assert!(cfl("performance", Caps::default()).is_empty());
            assert_eq!(cfl("balanced", Caps::default()), ["CfL_Prediction_Lite.glsl"]);
            assert_eq!(cfl("smart", Caps::default()), ["CfL_Prediction_Lite.glsl"]);
            assert_eq!(cfl("quality", Caps::default()), ["CfL_Prediction.glsl"]);
            for caps in [
                Caps { compute_broken: true, ..Caps::default() },
                Caps { chroma_broken: true, ..Caps::default() },
                Caps { shaders_broken: true, ..Caps::default() },
            ] {
                assert!(cfl("quality", caps).is_empty() && cfl("smart", caps).is_empty() && cfl("balanced", caps).is_empty());
            }
            // Nothing to upscale in 4:4:4 and RGB: its passes would not run.
            assert!(!plan(&on("quality"), &Frame { subsampled: false, ..f }, Caps::default(), Tier::Quality).has_chroma());
        }
        // At native size: colour first, then the output-resolution sharpening.
        assert_eq!(names(&plan(&on("quality"), &FHD, Caps::default(), Tier::Quality)), ["CfL_Prediction.glsl", "CAS.glsl"]);
        // Losing it takes nothing else away.
        let caps = Caps { chroma_broken: true, ..Caps::default() };
        assert_eq!(names(&plan(&on("quality"), &HD, caps, Tier::Quality)), ["FSRCNNX_x2_8-0-4-1.glsl", "CAS.glsl"]);

        for f in ["nv12", "p010", "yuv420p", "yuv420p10", "yuv422p10"] {
            assert!(chroma_subsampled(f), "{f}");
        }
        for f in ["", "d3d11", "yuv444p", "yuv444p10", "gbrp", "rgb24", "bgra", "gray"] {
            assert!(!chroma_subsampled(f), "{f}");
        }
    }

    #[test]
    fn a_picked_profile_gives_up_only_its_chroma_step_under_load() {
        let (q, bad) = (on("quality"), sample(28.0, 0, 0));
        let mut g = governor(&q, &HD, Caps::default()).unwrap();
        let chain = |g: &Governor| names(&plan(&q, &HD, Caps::default(), g.tier));
        assert_eq!(chain(&g), ["FSRCNNX_x2_8-0-4-1.glsl", "CfL_Prediction.glsl", "CAS.glsl"]);
        g.tick(&bad, &bad);
        g.tick(&bad, &bad);
        assert_eq!(chain(&g), ["FSRCNNX_x2_8-0-4-1.glsl", "CfL_Prediction_Lite.glsl", "CAS.glsl"]);
        g.tick(&bad, &bad);
        g.tick(&bad, &bad);
        assert_eq!(chain(&g), ["FSRCNNX_x2_8-0-4-1.glsl", "CAS.glsl"]);
        for _ in 0..10 {
            assert_eq!(g.tick(&bad, &bad), None, "nothing left to give");
        }
        assert!(!g.exhausted(), "Motion is not asked on behalf of a picked profile");

        assert_eq!(governor(&on("balanced"), &HD, Caps::default()).unwrap().tier, Tier::Balanced);
        assert_eq!(governor(&on("smart"), &HD, Caps::default()).unwrap().floor, Tier::Minimal);
        // No chroma step, no sampling timer.
        for p in ["original", "performance"] {
            assert!(governor(&on(p), &HD, Caps::default()).is_none());
        }
        assert!(governor(&q, &Frame { subsampled: false, ..HD }, Caps::default()).is_none());
        assert!(governor(&q, &HD, Caps { compute_broken: true, ..Caps::default() }).is_none());
    }

    #[test]
    fn smart_follows_the_governor_tier() {
        let s = on("smart");
        assert_eq!(plan(&s, &SD, Caps::default(), Tier::Quality).upscaler, Some(Upscaler::Fsrcnnx));
        assert_eq!(plan(&s, &SD, Caps::default(), Tier::Performance).upscaler, Some(Upscaler::Fsr));
        let min = plan(&s, &SD, Caps::default(), Tier::Minimal);
        assert!(min.shaders.is_empty() && min.deband);
        assert_eq!(smart_start(&HD), Tier::Quality);
        assert_eq!(smart_start(&Frame { out_w: 3840, out_h: 2160, ..HD }), Tier::Balanced);
        assert_eq!(smart_start(&Frame { fps: 120.0, ..HD }), Tier::Balanced);
    }

    #[test]
    fn unknown_values_fall_back() {
        assert_eq!(Profile::parse("nonsense"), Profile::Original);
        assert_eq!(AudioProfile::parse(""), AudioProfile::Original);
        let s: VisionSettings = serde_json::from_str(r#"{"enabled":true,"profile":"x"}"#).unwrap();
        assert!(s.enabled && s.upscaler == "auto" && s.audio == "dialog_light");
        assert!(plan(&s, &SD, Caps::default(), Tier::Quality).is_noop());
    }

    #[test]
    fn shader_list_uses_platform_separator_and_shaders_are_embedded() {
        let p = plan(&on("balanced"), &SD, Caps::default(), Tier::Quality);
        let list = shader_list(Path::new("C:/x/shaders"), &p).unwrap();
        assert_eq!(list.matches(LIST_SEP).count(), 2);
        assert!(list.ends_with("CAS.glsl"));
        let bad = format!("C:/a{LIST_SEP}b");
        assert_eq!(shader_list(Path::new(&bad), &p), None);
        for s in ALL_SHADERS {
            assert!(s.src.contains("//!HOOK"), "{}", s.file);
            assert_eq!(s.compute, s.src.contains("//!COMPUTE"), "{}", s.file);
        }
    }

    #[test]
    fn install_writes_and_repairs() {
        let dir = std::env::temp_dir().join(format!("ks-vision-test-{}", std::process::id()));
        install_shaders(&dir).unwrap();
        std::fs::write(dir.join("CAS.glsl"), "tampered").unwrap();
        install_shaders(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("CAS.glsl")).unwrap(), CAS.src);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dialog_off_restores_user_audio_delay() {
        let lat = dialoguenhance_latency(48_000);
        // User had +0.3 s; dialog filter on, user nudges to +0.5 s, filter off.
        let on = rebase_audio_delay(0.3, 0.0, lat);
        assert!((on - (0.3 - lat)).abs() < 1e-12);
        let nudged = 0.5 - lat; // TracksService::set_audio_delay(0.5) while on
        let off = rebase_audio_delay(nudged, lat, 0.0);
        assert!((off - 0.5).abs() < 1e-12);
        // Rate change while on (48 → 44.1 kHz) keeps the user's part too.
        let lat2 = dialoguenhance_latency(44_100);
        let moved = rebase_audio_delay(on, lat, lat2);
        assert!((rebase_audio_delay(moved, lat2, 0.0) - 0.3).abs() < 1e-12);
    }

    #[test]
    fn audio_graphs_keep_layout_and_limit() {
        let st = AudioIn { channels: 2, layout: "stereo", rate: 48_000 };
        let light = audio_plan(AudioProfile::DialogLight, &st).unwrap().unwrap();
        assert!(light.graph.starts_with("dialoguenhance="));
        assert!(light.graph.contains("pan=stereo|"), "3.0 folded back to stereo");
        assert!(light.graph.contains("alimiter=limit=0.95") && light.graph.contains("latency=1"));
        assert!((light.latency - 0.032).abs() < 1e-9);
        assert!((dialoguenhance_latency(44_100) - 1536.0 / 44_100.0).abs() < 1e-12);
        assert!((dialoguenhance_latency(96_000) - 0.032).abs() < 1e-9);

        let six = AudioIn { channels: 6, layout: "5.1(side)", rate: 48_000 };
        let strong = audio_plan(AudioProfile::DialogStrong, &six).unwrap().unwrap();
        assert!(strong.graph.starts_with("pan=5.1(side)|c0=0.71*c0|c1=0.71*c1|c2=2*c2|c3=0.71*c3|c4=0.71*c4|c5=0.71*c5,"));
        assert_eq!(strong.latency, 0.0);
        let light = audio_plan(AudioProfile::DialogLight, &six).unwrap().unwrap();
        assert!(light.graph.contains("|c2=1.41*c2|c3=1*c3|"), "LFE untouched in light mode");

        assert!(audio_plan(AudioProfile::DialogLight, &AudioIn { channels: 1, layout: "mono", rate: 48_000 }).is_err());
        assert!(audio_plan(AudioProfile::DialogLight, &AudioIn { channels: 4, layout: "quad", rate: 48_000 }).is_err());
        // Night works on anything and never changes the layout.
        let night = audio_plan(AudioProfile::Night, &six).unwrap().unwrap();
        assert!(night.graph.starts_with("acompressor=") && !night.graph.contains("pan="));
        assert_eq!(audio_plan(AudioProfile::Original, &six), Ok(None));
    }

    #[test]
    fn passes_parse_and_skip_hwdec_map() {
        let j = r#"{"fresh":[{"desc":"map frame (hwdec)","avg":2400000},{"desc":"feature map 1","avg":31000},{"desc":"aggregation","avg":27000}],"redraw":[]}"#;
        assert!((render_ms_from_passes(j).unwrap() - 0.058).abs() < 1e-9);
        assert_eq!(render_ms_from_passes(r#"{"fresh":[]}"#), None);
        assert_eq!(render_ms_from_passes("garbage"), None);
    }

    fn sample(render_ms: f64, dropped: u64, delayed: u64) -> PerfSample {
        PerfSample { render_ms, redraw_ms: 0.0, dropped, delayed, motion_active: false, display_fps: 240.0, source_fps: 24.0 }
    }

    #[test]
    fn motion_skips_auto_cas_only_at_native_scale() {
        let native = Frame { src_w: 1920, src_h: 1080, out_w: 1920, out_h: 1080, fps: 47.952, hdr: false, motion: true, subsampled: true };
        let p = plan(&on("quality"), &native, Caps::default(), Tier::Quality);
        assert!(p.cas.is_none() && names(&p) == ["CfL_Prediction.glsl"], "auto CAS at 1:1 under Motion");
        let p = plan(&on("quality"), &Frame { motion: false, ..native }, Caps::default(), Tier::Quality);
        assert!(p.cas.is_some(), "without Motion the 1:1 CAS stays");
        let explicit = VisionSettings { sharpness: "medium".into(), ..on("quality") };
        assert!(plan(&explicit, &native, Caps::default(), Tier::Quality).cas.is_some(), "an explicit strength is honoured");
        let up = Frame { src_w: 1280, src_h: 720, ..native };
        assert!(plan(&on("quality"), &up, Caps::default(), Tier::Quality).upscaler.is_some());
    }

    #[test]
    fn governor_is_exhausted_only_on_the_lightest_tier() {
        let bad = sample(40.0, 0, 0);
        let mut g = Governor::new(Tier::Quality);
        for _ in 0..3 {
            g.tick(&bad, &bad);
        }
        assert!(!g.exhausted());
        let mut g = Governor::new(Tier::Minimal);
        for _ in 0..3 {
            assert_eq!(g.tick(&bad, &bad), None);
        }
        assert!(g.exhausted());
    }

    #[test]
    fn high_refresh_display_does_not_falsely_downgrade_24p() {
        let mut g = Governor::new(Tier::Quality);
        // 24p on 240 Hz: frame budget is 41.67 ms. 3.0 ms fresh (7.2% duty)
        // must stay at Quality — previously 3.0 / 4.17 = 72% falsely stepped down.
        let s = sample(3.0, 0, 0);
        for _ in 0..10 {
            assert_eq!(g.tick(&s, &s), None);
        }
        assert_eq!(g.tier, Tier::Quality);
        // Per-vsync redraw passes are still budgeted against vsync_ms (4.17 ms).
        let heavy_redraw = PerfSample { redraw_ms: 3.0, ..sample(0.5, 0, 0) };
        assert_eq!(g.tick(&s, &heavy_redraw), None);
        assert_eq!(g.tick(&heavy_redraw, &heavy_redraw), Some(Tier::Balanced));
    }

    #[test]
    fn governor_steps_down_on_sustained_trouble_only() {
        let mut g = Governor::new(Tier::Quality);
        let ok = sample(0.5, 0, 0);
        // One bad reading is noise.
        assert_eq!(g.tick(&ok, &sample(0.5, 3, 0)), None);
        assert_eq!(g.tick(&sample(0.5, 3, 0), &sample(0.5, 3, 0)), None);
        // Two in a row is a bottleneck: 41.67 ms budget at 24 fps, 28 ms is > 60%.
        assert_eq!(g.tick(&ok, &sample(28.0, 0, 0)), None);
        assert_eq!(g.tick(&ok, &sample(28.0, 0, 0)), Some(Tier::Balanced));
        // And not again immediately.
        assert_eq!(g.tick(&ok, &sample(28.0, 0, 0)), None);
    }

    /// 4.4: healthy Motion FRC (0 drops, low load; measured on the former AMF path) reports 4–13 late frames per
    /// tick (real log: 8, 4, 7, 9, 9). That alone never lowers Vision; drops
    /// do. A delayed interval cannot justify a recovery probe either.
    #[test]
    fn frc_pacing_retains_overload_and_recovery_evidence() {
        let mut g = Governor::new(Tier::Quality);
        let mut a = PerfSample { motion_active: true, ..sample(0.4, 0, 100) };
        let mut tick = |g: &mut Governor, n: u64, drops: u64, frc: bool| {
            let b = PerfSample { delayed: a.delayed + n, dropped: a.dropped + drops, motion_active: frc, ..a };
            let result = g.tick(&a, &b);
            a = b;
            result
        };
        for n in [8, 4, 7, 9, 9, 13, 13, 13] {
            assert_eq!(tick(&mut g, n, 0, true), None, "late frames alone under FRC are not load");
        }
        assert_eq!(tick(&mut g, 8, 1, true), None);
        assert_eq!(tick(&mut g, 8, 1, true), Some(Tier::Balanced));
        for _ in 1..GOOD_TICKS_TO_UPGRADE {
            assert_eq!(tick(&mut g, 9, 0, true), None);
        }
        assert_eq!(tick(&mut g, 9, 0, true), None);
        for _ in 1..GOOD_TICKS_TO_UPGRADE { assert_eq!(tick(&mut g, 0, 0, true), None); }
        assert_eq!(tick(&mut g, 0, 0, true), Some(Tier::Quality));
        // Late-only readings also cannot diagnose GPU overload after FRC stops.
        assert_eq!(tick(&mut g, 4, 0, false), None);
        assert_eq!(tick(&mut g, 3, 0, false), None);
        assert_eq!(tick(&mut g, 3, 0, false), None);
    }

    #[test]
    fn governor_does_not_flap() {
        let mut g = Governor::new(Tier::Balanced);
        let bad = sample(28.0, 0, 0);
        let good = sample(0.2, 0, 0);
        g.tick(&good, &bad);
        assert_eq!(g.tick(&good, &bad), Some(Tier::Performance));
        // A minute of clean readings earns one step back up, never above the start.
        let mut up = None;
        for _ in 0..GOOD_TICKS_TO_UPGRADE {
            up = up.or(g.tick(&good, &good));
        }
        assert_eq!(up, Some(Tier::Balanced));
        for _ in 0..100 {
            assert_eq!(g.tick(&good, &good), None, "never above the starting tier");
        }
        // Trouble again soon after the upgrade: step down and stay down.
        let mut g = Governor::new(Tier::Balanced);
        g.tick(&good, &bad);
        g.tick(&good, &bad);
        for _ in 0..GOOD_TICKS_TO_UPGRADE {
            g.tick(&good, &good);
        }
        assert_eq!(g.tier, Tier::Balanced);
        g.tick(&good, &bad);
        assert_eq!(g.tick(&good, &bad), Some(Tier::Performance));
        for _ in 0..200 {
            assert_eq!(g.tick(&good, &good), None, "upgrade locked after a failed one");
        }
    }

    #[test]
    fn smart_start_and_frc_budget_coordinate_with_motion() {
        // 1080p/1440p start at Quality regardless of Motion; only 4K output or
        // >61 fps start lighter, and the governor handles real GPU load dynamically.
        assert_eq!(smart_start(&HD), Tier::Quality);
        assert_eq!(smart_start(&Frame { out_w: 2560, out_h: 1440, ..HD }), Tier::Quality);
        assert_eq!(smart_start(&Frame { out_w: 3840, out_h: 2160, ..HD }), Tier::Balanced);
        assert_eq!(smart_start(&Frame { fps: 120.0, ..HD }), Tier::Balanced);

        // Under active Motion FRC (50% Vision duty budget), 22 ms on 24p (52.8%)
        // steps down after two consecutive ticks, whereas reset_transient clears a
        // single buffering/seek streak before it can falsely downgrade.
        let mut g = Governor::new(Tier::Quality);
        let ok = PerfSample { motion_active: true, ..sample(1.0, 0, 0) };
        let heavy = PerfSample { motion_active: true, ..sample(22.0, 0, 0) };
        assert_eq!(g.tick(&ok, &heavy), None);
        g.reset_transient();
        assert_eq!(g.tick(&ok, &heavy), None, "transient reset cleared first spike");
        assert_eq!(g.tick(&ok, &heavy), Some(Tier::Balanced));
    }

    #[test]
    fn ensure_plan_shaders_writes_only_needed_files() {
        let dir = std::env::temp_dir().join(format!("ks-vision-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = plan(&on("performance"), &SD, Caps::default(), Tier::Quality);
        let mut installed = HashSet::new();
        ensure_plan_shaders(&dir, &p, &mut installed).unwrap();
        assert!(dir.join("FSR.glsl").is_file());
        assert!(!dir.join(FSRCNNX.file).exists());
        assert_eq!(installed.len(), 1);
        // Deleted shader on disk is recreated even while cached in `installed`.
        std::fs::remove_file(dir.join("FSR.glsl")).unwrap();
        ensure_plan_shaders(&dir, &p, &mut installed).unwrap();
        assert!(dir.join("FSR.glsl").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live GPU verification (test-only): proves via `vo-passes` and real
    /// rendered `screenshot-to-file ... window` frames that:
    /// 1. FSR RCAS honours `sharpness=off|low|medium|high` (pass absent on off,
    ///    monotonically increasing pixel diff & Laplacian variance).
    /// 2. Vision Original vs FSRCNNX+CAS+Deband and FSR+RCAS measurably differ
    ///    at output resolution (`vo=gpu-next`).
    /// 3. POSTKERNEL RGB `CAS.glsl` executes and modifies RGB24 sources.
    /// 4. 4K SDR -> 1080p downscale skips CAS automatically.
    /// Run: `cargo test --offline --locked --bin TurkoStream vision_live_vo_passes_and_ab -- --ignored --nocapture`
    #[test]
    #[ignore = "needs libmpv-2.dll, ffmpeg and GPU (vo=gpu-next)"]
    fn vision_live_vo_passes_and_ab() {
        use crate::mpv::player::MpvPlayer;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let root = std::env::temp_dir().join(format!("ks-vision-live-ab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sh_dir = root.join("shaders");
        install_shaders(&sh_dir).expect("install shaders");

        let run_ff = |args: &[&str]| {
            let st = Command::new("ffmpeg").args(["-y", "-loglevel", "error"]).args(args).status().expect("ffmpeg");
            assert!(st.success(), "ffmpeg failed: {args:?}");
        };
        let src_720 = root.join("src_720p.mkv");
        let src_rgb = root.join("src_rgb_1080p.mkv");
        let src_4k = root.join("src_4k.mkv");
        run_ff(&["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=24:duration=2", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "14", src_720.to_str().unwrap()]);
        run_ff(&["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=24:duration=2", "-pix_fmt", "rgb24", "-c:v", "libx264rgb", "-crf", "10", src_rgb.to_str().unwrap()]);
        run_ff(&["-f", "lavfi", "-i", "testsrc2=size=3840x2160:rate=24:duration=1", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-crf", "18", src_4k.to_str().unwrap()]);

        let m = MpvPlayer::new(None).expect("libmpv");
        for (k, v) in [
            ("vo", "gpu-next"),
            ("gpu-api", "d3d11"),
            ("ao", "null"),
            ("hwdec", "no"),
            ("osd-level", "0"),
            ("keep-open", "yes"),
            ("pause", "yes"),
            ("border", "no"),
            ("geometry", "1920x1080+0+0"),
            ("autofit", "1920x1080"),
        ] {
            m.set::<&str>(k, v).unwrap();
        }
        let pump = |ms: u64| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_millis(ms) {
                let _ = m.wait_event(0.02);
            }
        };
        let load = |path: &Path| {
            m.set::<&str>("glsl-shaders", "").unwrap();
            m.set::<&str>("glsl-shader-opts", "").unwrap();
            m.set::<&str>("deband", "no").unwrap();
            m.command(&["loadfile", path.to_str().unwrap()]).unwrap();
            let t = Instant::now();
            while m.get_num::<i64>("video-params/dw", 0) == 0 && t.elapsed() < Duration::from_secs(10) {
                pump(50);
            }
            m.command(&["seek", "0.5", "absolute", "exact"]).unwrap();
            pump(300);
        };
        let capture = |tag: &str, p: &Plan| -> (Vec<u8>, u32, u32, Vec<String>, f64) {
            let list = shader_list(&sh_dir, p).unwrap_or_default();
            let opts = if list.is_empty() { String::new() } else { p.shader_opts() };
            m.set::<&str>("glsl-shader-opts", &opts).unwrap();
            m.set::<&str>("glsl-shaders", &list).unwrap();
            m.set::<&str>("deband", if p.deband { "yes" } else { "no" }).unwrap();
            // Step forward and back to guarantee a fresh render with the new shader chain.
            m.command(&["seek", "0.5", "absolute", "exact"]).unwrap();
            pump(350);
            let descs = m.vo_passes_descs().unwrap_or_default();
            let render_ms = m.vo_passes_ms().map_or(0.0, |(f, _)| f);
            let chk = p.check_passes(&descs);
            println!("[{tag}] label={} render_ms={render_ms:.2} passes={} missing={:?} unexpected={:?}", p.label(), descs.len(), chk.missing, chk.unexpected);
            assert!(chk.missing.is_empty() && chk.unexpected.is_empty(), "[{tag}] vo-passes mismatch: {chk:?}; descs={descs:?}");
            let out_png = root.join(format!("{tag}.png"));
            m.command(&["screenshot-to-file", out_png.to_str().unwrap(), "window"]).unwrap();
            pump(100);
            let img = image::open(&out_png).expect("read screenshot").to_rgb8();
            let (w, h) = img.dimensions();
            (img.into_raw(), w, h, descs, render_ms)
        };
        let mad = |a: &[u8], b: &[u8]| -> f64 {
            assert_eq!(a.len(), b.len());
            let sum: u64 = a.iter().zip(b.iter()).map(|(&x, &y)| u64::from(x.abs_diff(y))).sum();
            sum as f64 / a.len() as f64
        };
        let lap_var = |rgb: &[u8], w: u32, h: u32| -> f64 {
            let (wu, hu) = (w as usize, h as usize);
            let luma = |x: usize, y: usize| -> f64 {
                let i = (y * wu + x) * 3;
                0.2126 * f64::from(rgb[i]) + 0.7152 * f64::from(rgb[i + 1]) + 0.0722 * f64::from(rgb[i + 2])
            };
            let mut sum = 0.0;
            let mut sum2 = 0.0;
            let mut n = 0u64;
            for y in (1..hu - 1).step_by(2) {
                for x in (1..wu - 1).step_by(2) {
                    let v = 4.0 * luma(x, y) - luma(x - 1, y) - luma(x + 1, y) - luma(x, y - 1) - luma(x, y + 1);
                    sum += v;
                    sum2 += v * v;
                    n += 1;
                }
            }
            let mean = sum / n as f64;
            (sum2 / n as f64) - mean * mean
        };

        // 1. 720p -> 1080p: FSR RCAS off/low/medium/high + Original vs Quality (FSRCNNX+CAS+Deband)
        load(&src_720);
        let f720 = Frame { src_w: 1280, src_h: 720, out_w: 1920, out_h: 1080, fps: 24.0, hdr: false, motion: false, subsampled: true };
        let (orig720, w, h, _, ms_orig) = capture("orig_720", &Plan::default());
        let mk_fsr = |sh: &str| plan(&VisionSettings { upscaler: "fsr".into(), sharpness: sh.into(), ..on("performance") }, &f720, Caps::default(), Tier::Quality);
        let (fsr_off, _, _, _, _) = capture("fsr_off", &mk_fsr("off"));
        let (fsr_low, _, _, _, _) = capture("fsr_low", &mk_fsr("low"));
        let (fsr_med, _, _, _, _) = capture("fsr_med", &mk_fsr("medium"));
        let (fsr_high, _, _, _, _) = capture("fsr_high", &mk_fsr("high"));
        let (qual720, _, _, _, ms_qual) = capture("qual_720", &plan(&on("quality"), &f720, Caps::default(), Tier::Quality));

        let d_low = mad(&fsr_low, &fsr_off);
        let d_med = mad(&fsr_med, &fsr_off);
        let d_high = mad(&fsr_high, &fsr_off);
        let v_off = lap_var(&fsr_off, w, h);
        let v_low = lap_var(&fsr_low, w, h);
        let v_med = lap_var(&fsr_med, w, h);
        let v_high = lap_var(&fsr_high, w, h);
        let d_qual = mad(&qual720, &orig720);
        println!("FSR RCAS MAD vs off: low={d_low:.4} med={d_med:.4} high={d_high:.4}");
        println!("FSR RCAS LapVar: off={v_off:.2} low={v_low:.2} med={v_med:.2} high={v_high:.2}");
        println!("720p Original vs Quality(FSRCNNX+CAS+Deband): MAD={d_qual:.4} orig_ms={ms_orig:.2} qual_ms={ms_qual:.2} size={w}x{h}");
        assert!(d_low > 0.01 && d_med > d_low && d_high > d_med, "RCAS MAD not monotonic: {d_low} {d_med} {d_high}");
        assert!(v_low > v_off && v_med > v_low && v_high > v_med, "RCAS LapVar not monotonic: {v_off} {v_low} {v_med} {v_high}");
        assert!(d_qual > 0.05, "Quality Vision did not change rendered frame: {d_qual}");

        // 2. 1080p RGB24 -> 1080p: POSTKERNEL CAS must execute and change pixels
        load(&src_rgb);
        let frgb = Frame { src_w: 1920, src_h: 1080, out_w: 1920, out_h: 1080, fps: 24.0, hdr: false, motion: false, subsampled: false };
        let (orig_rgb, _, _, _, _) = capture("orig_rgb", &Plan::default());
        let (cas_rgb, _, _, _, _) = capture("cas_rgb", &plan(&on("quality"), &frgb, Caps::default(), Tier::Quality));
        let d_rgb = mad(&cas_rgb, &orig_rgb);
        println!("1080p RGB24 Original vs CAS(POSTKERNEL): MAD={d_rgb:.4}");
        assert!(d_rgb > 0.05, "POSTKERNEL CAS did not change RGB24 frame: {d_rgb}");

        // 3. 4K SDR -> 1080p: auto plan must not run CAS
        load(&src_4k);
        let f4k = Frame { src_w: 3840, src_h: 2160, out_w: 1920, out_h: 1080, fps: 24.0, hdr: false, motion: false, subsampled: true };
        let p4k = plan(&on("quality"), &f4k, Caps::default(), Tier::Quality);
        assert!(names(&p4k) == ["CfL_Prediction.glsl"] && p4k.cas.is_none());
        let (_, _, _, descs4k, _) = capture("down_4k", &p4k);
        capture("down_4k_lite", &plan(&on("balanced"), &f4k, Caps::default(), Tier::Quality));
        assert!(!descs4k.iter().any(|d| d.contains("Contrast Adaptive Sharpening")), "CAS ran on 4K downscale: {descs4k:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
