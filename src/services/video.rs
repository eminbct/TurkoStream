use crate::error::MpvError;
use crate::mpv::player::MpvPlayer;

pub struct VideoService;

/// Measurement-only switch for frame-pacing A/B runs (`docs/MOTION_PACING_AUDIT.md` §6):
/// `TURKOSTREAM_MOTION_AB="interp=yes;cloak=off;fallback=yes;future=no;mpv.swapchain-depth=3"`.
/// Unset in normal use; read once.
pub fn ab(key: &str) -> Option<&'static str> {
    static AB: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    AB.get_or_init(|| {
        let v = crate::brand::env("TURKOSTREAM_MOTION_AB", &["KASMAYANSTREAM_MOTION_AB"]).and_then(|v| v.into_string().ok()).unwrap_or_default();
        let kv: Vec<(String, String)> = v
            .split(';')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        if !kv.is_empty() {
            tracing::info!(count = kv.len(), "motion A/B override (measurement only)");
        }
        kv
    })
    .iter()
    .find(|(k, _)| k == key)
    .map(|(_, v)| v.as_str())
}

/// Every `mpv.<option>=<value>` pair of the A/B switch.
pub fn ab_mpv_options() -> Vec<(&'static str, &'static str)> {
    ["swapchain-depth", "video-sync", "d3d11-flip", "tscale", "d3d11-sync-interval"]
        .into_iter()
        .filter_map(|k| ab(&format!("mpv.{k}")).map(|v| (k, v)))
        .collect()
}

/// Display profiles: id, label, [brightness, contrast, saturation, gamma] in
/// mpv's -100..100 units. Deliberately mild — a profile is a taste, not a fix.
/// "original" is neutral and "custom" takes the user's saved values.
pub const PROFILES: &[(&str, &str, [i32; 4])] = &[
    ("original", "Orijinal", [0, 0, 0, 0]),
    ("cinematic", "Sinematik", [0, 6, -8, -4]),
    ("vivid", "Canlı", [2, 5, 20, 0]),
    ("dark", "Karanlık sahneler", [6, 0, 2, 14]),
    ("night", "Gece", [-8, -6, -10, 4]),
    ("custom", "Özel", [0, 0, 0, 0]),
];

/// Profiles that stay available over HDR video.
pub fn profile_ok_in_hdr(id: &str) -> bool {
    matches!(id, "original" | "custom")
}

/// Colour values a profile stands for; `custom` is what the user last set.
pub fn profile_values(id: &str, custom: [i32; 4]) -> [i32; 4] {
    if id == "custom" {
        return custom;
    }
    PROFILES.iter().find(|p| p.0 == id).map_or([0; 4], |p| p.2)
}

/// Present pacing mode on Windows (`video-sync`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentSync {
    DisplayResample,
    Audio,
}

/// Effective compositor / scanout refresh rate for `present_sync` comparison.
///
/// On multi-monitor Windows setups `DwmGetCompositionTimingInfo(NULL)` can
/// report a secondary monitor's rate (e.g. 164.8 Hz) even when the fullscreen
/// window is on a 240 Hz primary display. In fullscreen, prefer the host
/// monitor's own refresh rate when available; in windowed mode keep `dwm_hz`.
pub fn compositor_hz(fullscreen: bool, monitor_hz: Option<f64>, dwm_hz: f64) -> f64 {
    if fullscreen {
        if let Some(hz) = monitor_hz.filter(|hz| hz.is_finite() && *hz > 1.0) {
            return hz;
        }
    }
    dwm_hz
}

/// Choose mpv's `video-sync` mode on Windows.
///
/// Windowed D3D11 flip swapchains are composed by DWM at the desktop
/// composition rate (`dwm_hz`), which on mixed-refresh multi-monitor setups
/// differs from the secondary monitor's `display-fps` (`display_hz`). Driving
/// `display-resample` against a mismatched DWM clock drops ~31 % of presents;
/// falling back to `audio` avoids the clock fight. Fullscreen alone does
/// not guarantee Independent Flip. With FRC on a 165 Hz secondary display,
/// composed fullscreen still submitted 240 presents/s (mpv ratio 5 instead
/// of 3.44). Use the FRC timestamps on mismatch, even with the HUD hidden.
///
/// Windowed with Motion in: Motion FRC already delivers the smooth cadence, and
/// `display-resample` on a composed swapchain redraws every vsync (240 Hz)
/// while DWM drops 10–33 % of those presents; `audio` presents each FRC frame
/// once.
pub fn present_sync(windowed: bool, dwm_hz: f64, display_hz: f64, motion: bool) -> PresentSync {
    if windowed && motion {
        return PresentSync::Audio;
    }
    if (windowed || motion)
        && dwm_hz.is_finite()
        && display_hz.is_finite()
        && dwm_hz > 1.0
        && display_hz > 1.0
        && (dwm_hz - display_hz).abs() > 1.0
    {
        PresentSync::Audio
    } else {
        PresentSync::DisplayResample
    }
}

/// Keep RIFE and UHD interpolation on the audio clock across fullscreen
/// transitions, even before the display refresh and frame dimensions settle.
pub fn motion_clock(motion: bool, rife: bool, width: i64, height: i64, windowed: bool, refresh: Option<(f64, f64)>) -> Option<PresentSync> {
    if motion && (rife || width >= 3200 || height >= 1800) {
        return Some(PresentSync::Audio);
    }
    refresh.map(|(display, dwm)| present_sync(windowed, dwm, display, motion))
}

#[test]
fn uhd_motion_follows_audio_even_during_monitor_changes() {
    for hz in [None, Some((240., 240.)), Some((165., 240.))] {
        for windowed in [true, false] {
            assert_eq!(motion_clock(true, false, 3840, 1608, windowed, hz), Some(PresentSync::Audio));
            for (w, h) in [(0, 0), (1280, 720), (1920, 804), (1920, 1080), (3840, 2160)] {
                assert_eq!(motion_clock(true, true, w, h, windowed, hz), Some(PresentSync::Audio));
            }
        }
    }
    for (active, w) in [(false, 3840), (true, 1920)] {
        assert_eq!(motion_clock(active, false, w, 1080, false, Some((240., 240.))), Some(PresentSync::DisplayResample));
    }
}

/// Whether mpv temporal `interpolation` (`tscale=oversample`) is needed to
/// eliminate cadence judder on a display at `display_fps` showing `video_fps`.
///
/// With `video-sync=display-resample`, mpv cleanly locks any video whose
/// refresh-to-fps ratio lies within ~1 % of an integer (e.g. 23.976 on 120 /
/// 144 / 240 Hz, 47.952 on 240 Hz, 29.97 on 60 / 120 / 240 Hz) with zero
/// judder and no temporal blending. Turning `interpolation` off on integer
/// multiples saves VRAM ring buffers, per-vsync GPU redraw passes, and
/// avoids spurious `vo-delayed-frame-count` drift.
pub fn needs_interpolation(video_fps: f64, display_fps: f64) -> bool {
    if !video_fps.is_finite() || !display_fps.is_finite() || video_fps <= 1.0 || display_fps <= 1.0 {
        return false;
    }
    if video_fps >= display_fps * 0.98 {
        return false;
    }
    let ratio = display_fps / video_fps;
    let nearest = ratio.round().max(1.0);
    let rel_err = (ratio - nearest).abs() / nearest;
    rel_err > 0.01
}

/// Keep the last settled pair through unavailable/temporary monitor reports.
#[derive(Default)]
pub(crate) struct Refresh {
    last: Option<(f64, f64)>,
}
impl Refresh {
    pub fn update(&mut self, display: f64, dwm: f64, settling: bool) -> Option<(f64, f64)> {
        let valid = |v: f64| v.is_finite() && v > 1.0;
        if !settling && valid(display) {
            let old = self.last.unwrap_or_default();
            let dwm = if valid(dwm) { dwm } else { old.1 };
            self.last = Some((display, dwm));
        }
        self.last
    }
}

#[test]
fn motion_monitor_sequence_and_cadence() {
    let mut r = Refresh::default();
    assert_eq!(r.update(f64::NAN, 240., false), None);
    for (display, dwm, pending, expected) in [
        (240., 240., false, 240.), (60., 240., true, 240.), (0., 0., false, 240.),
        (165., 240., false, 165.), (240., 0., true, 165.), (165., f64::NAN, false, 165.),
        (240., 240., false, 240.)
    ] {
        let (hz, desk) = r.update(display, dwm, pending).unwrap();
        assert_eq!((hz, desk), (expected, 240.));
        assert_eq!(present_sync(false, desk, hz, true) == PresentSync::Audio, hz == 165.);
        assert_eq!(present_sync(true, desk, hz, true), PresentSync::Audio);
        for fps in [24000./1001., 24., 25., 30.] {
            assert_eq!(needs_interpolation(fps*2., hz), hz == 165. || fps == 25.);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present_sync_t(windowed: bool, dwm: f64, display: f64) -> PresentSync {
        present_sync(windowed, dwm, display, false)
    }

    #[test]
    fn motion_tracks_the_monitor_without_assuming_independent_flip() {
        assert_eq!(present_sync(true, 240.0, 240.0, true), PresentSync::Audio);
        assert_eq!(present_sync(false, 240.0, 240.0, true), PresentSync::DisplayResample);
        assert_eq!(present_sync(false, 239.785, 165.0, true), PresentSync::Audio);
        assert_eq!(present_sync(false, 165.0, 165.0, true), PresentSync::DisplayResample);
        assert_eq!(present_sync(false, 239.785, 240.0, true), PresentSync::DisplayResample);
        assert_eq!(present_sync(false, 0.0, 165.0, true), PresentSync::DisplayResample);
        assert!(needs_interpolation(48000.0 / 1001.0, 165.0));
        assert!(!needs_interpolation(48000.0 / 1001.0, 239.785));
    }

    #[test]
    fn present_sync_uses_audio_only_for_windowed_dwm_mismatch() {
        // 240 Hz primary DWM vs 165 Hz secondary monitor while windowed: Audio.
        assert_eq!(present_sync_t(true, 240.0, 165.0), PresentSync::Audio);
        // Same rates (or within 1 Hz tolerance): DisplayResample.
        assert_eq!(present_sync_t(true, 240.0, 240.0), PresentSync::DisplayResample);
        assert_eq!(present_sync_t(true, 165.0, 165.0), PresentSync::DisplayResample);
        assert_eq!(present_sync_t(true, 60.0, 59.94), PresentSync::DisplayResample);
        // Fullscreen mismatch (independent flip): DisplayResample.
        assert_eq!(present_sync_t(false, 240.0, 165.0), PresentSync::DisplayResample);
        // Unknown / invalid rates: DisplayResample.
        assert_eq!(present_sync_t(true, 0.0, 165.0), PresentSync::DisplayResample);
        assert_eq!(present_sync_t(true, 240.0, 0.0), PresentSync::DisplayResample);
        assert_eq!(present_sync_t(true, 0.0, 0.0), PresentSync::DisplayResample);
        assert_eq!(present_sync_t(true, f64::NAN, 165.0), PresentSync::DisplayResample);
    }

    #[test]
    fn interpolation_enabled_only_for_non_integer_refresh_ratios() {
        // Integer multiples (within display-resample's 1% lock window): off.
        assert!(!needs_interpolation(23.976, 240.0));
        assert!(!needs_interpolation(24.0, 240.0));
        assert!(!needs_interpolation(47.952, 240.0));
        assert!(!needs_interpolation(23.976, 120.0));
        assert!(!needs_interpolation(23.976, 144.0));
        assert!(!needs_interpolation(29.97, 60.0));
        assert!(!needs_interpolation(59.94, 60.0));
        assert!(!needs_interpolation(60.0, 240.0));
        // Non-integer ratios (3:2 pulldown etc.): on.
        assert!(needs_interpolation(23.976, 60.0));
        assert!(needs_interpolation(25.0, 60.0));
        assert!(needs_interpolation(24.0, 75.0));
        assert!(needs_interpolation(30.0, 144.0));
        assert!(needs_interpolation(25.0, 240.0));
        // Unknown / higher-than-display fps: off.
        assert!(!needs_interpolation(0.0, 240.0));
        assert!(!needs_interpolation(24.0, 0.0));
        assert!(!needs_interpolation(120.0, 60.0));
    }

    #[test]
    fn original_is_neutral_and_custom_follows_user() {
        assert_eq!(profile_values("original", [9, 9, 9, 9]), [0; 4]);
        assert_eq!(profile_values("custom", [1, 2, 3, 4]), [1, 2, 3, 4]);
        assert_eq!(profile_values("nonsense", [1, 2, 3, 4]), [0; 4]);
    }

    #[test]
    fn compositor_hz_prefers_monitor_in_fullscreen_only() {
        // Fullscreen + motion: 240 Hz monitor overrides stale 164.8 Hz DWM -> DisplayResample.
        let hz = compositor_hz(true, Some(240.0), 164.8);
        assert_eq!(hz, 240.0);
        assert_eq!(present_sync(false, hz, 239.76, true), PresentSync::DisplayResample);

        // Windowed + motion: keeps Audio regardless of monitor_hz.
        let hz_win = compositor_hz(false, Some(240.0), 164.8);
        assert_eq!(hz_win, 164.8);
        assert_eq!(present_sync(true, hz_win, 239.76, true), PresentSync::Audio);

        // Fullscreen + motion with unknown monitor_hz: falls back to DWM -> Audio on mismatch.
        let hz_fb = compositor_hz(true, None, 164.8);
        assert_eq!(hz_fb, 164.8);
        assert_eq!(present_sync(false, hz_fb, 239.76, true), PresentSync::Audio);

        // Fullscreen on 165 Hz monitor: integer 165 vs 164.8 stays within 1.0 Hz -> DisplayResample.
        let hz_165 = compositor_hz(true, Some(165.0), 240.0);
        assert_eq!(hz_165, 165.0);
        assert_eq!(present_sync(false, hz_165, 164.8, true), PresentSync::DisplayResample);

        // Integer 59 Hz monitor vs 59.94 Hz display-fps stays within 1.0 Hz tolerance -> DisplayResample.
        let hz_59 = compositor_hz(true, Some(59.0), 164.8);
        assert_eq!(present_sync(false, hz_59, 59.94, true), PresentSync::DisplayResample);
    }

    #[test]
    fn presets_stay_in_range_and_hdr_keeps_only_neutral_and_custom() {
        for (id, _, v) in PROFILES {
            assert!(v.iter().all(|x| (-100..=100).contains(x)), "{id}");
            assert_eq!(profile_ok_in_hdr(id), matches!(*id, "original" | "custom"));
        }
    }
}

impl VideoService {
    pub fn set_brightness(mpv: &MpvPlayer, value: i64) -> Result<(), MpvError> {
        mpv.set::<&str>("brightness", &value.to_string())
    }

    pub fn set_contrast(mpv: &MpvPlayer, value: i64) -> Result<(), MpvError> {
        mpv.set::<&str>("contrast", &value.to_string())
    }

    pub fn set_saturation(mpv: &MpvPlayer, value: i64) -> Result<(), MpvError> {
        mpv.set::<&str>("saturation", &value.to_string())
    }

    pub fn set_gamma(mpv: &MpvPlayer, value: i64) -> Result<(), MpvError> {
        mpv.set::<&str>("gamma", &value.to_string())
    }

    /// Whether the loaded video is HDR (PQ or HLG transfer). mpv's colour
    /// adjustments act before tone mapping, so the presets below are SDR-only.
    pub fn is_hdr(mpv: &MpvPlayer) -> bool {
        mpv.get_property_string("video-params/gamma").is_ok_and(|g| g == "pq" || g == "hlg")
    }

    pub fn apply_color(mpv: &MpvPlayer, c: [i32; 4]) {
        let _ = Self::set_brightness(mpv, i64::from(c[0]));
        let _ = Self::set_contrast(mpv, i64::from(c[1]));
        let _ = Self::set_saturation(mpv, i64::from(c[2]));
        let _ = Self::set_gamma(mpv, i64::from(c[3]));
    }

    pub fn toggle_deinterlace(mpv: &MpvPlayer) -> Result<(), MpvError> {
        mpv.command(&["cycle", "deinterlace"])
    }

    pub fn set_zoom(mpv: &MpvPlayer, value: f64) -> Result<(), MpvError> {
        mpv.set("video-zoom", value)
    }

    pub fn set_pan(mpv: &MpvPlayer, x: f64, y: f64) -> Result<(), MpvError> {
        mpv.set("video-pan-x", x)?;
        mpv.set("video-pan-y", y)
    }

    pub fn get_zoom_pan(mpv: &MpvPlayer) -> ZoomPanState {
        ZoomPanState {
            zoom: mpv.get::<f64>("video-zoom").unwrap_or(0.0),
            pan_x: mpv.get::<f64>("video-pan-x").unwrap_or(0.0),
            pan_y: mpv.get::<f64>("video-pan-y").unwrap_or(0.0),
        }
    }

    pub fn reset_zoom_pan(mpv: &MpvPlayer) -> Result<(), MpvError> {
        mpv.set("video-zoom", 0.0_f64)?;
        mpv.set("video-pan-x", 0.0_f64)?;
        mpv.set("video-pan-y", 0.0_f64)
    }

    pub fn set_aspect_ratio(mpv: &MpvPlayer, ratio: &str) -> Result<(), MpvError> {
        mpv.set::<&str>("video-aspect-override", ratio)
    }

    pub fn get_aspect_ratio(mpv: &MpvPlayer) -> String {
        mpv.get_property_string("video-aspect-override").unwrap_or_else(|_| "-1".into())
    }
}

#[derive(Clone, Copy)]
pub struct ZoomPanState {
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
}
