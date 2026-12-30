//! Video adjustments (brightness/contrast/saturation, zoom/pan, aspect,
//! deinterlace) and the audio equalizer / normalization / volume-boost.

use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::error::LogErr;
use crate::services::audio_fx::AudioFxService;
use crate::services::playback::PlaybackService;
use crate::services::video::{profile_ok_in_hdr, profile_values, VideoService, PROFILES};
use crate::state::{AppState, MpvState};
use crate::util;
use crate::MainWindow;

const ASPECT_RATIOS: &[&str] = &["-1", "16:9", "4:3", "21:9", "2.35:1"];

/// Cycle to the next aspect-ratio preset (keyboard shortcut).
pub(crate) fn cycle_aspect(mpv_state: &Arc<MpvState>) {
    let Ok(mpv) = mpv_state.get() else { return };
    let cur = VideoService::get_aspect_ratio(mpv);
    let idx = ASPECT_RATIOS.iter().position(|r| *r == cur).unwrap_or(0);
    let next = ASPECT_RATIOS[(idx + 1) % ASPECT_RATIOS.len()];
    VideoService::set_aspect_ratio(mpv, next).log_err("cycle aspect ratio");
}

pub(crate) fn nudge_zoom(mpv_state: &Arc<MpvState>, delta: f64) {
    let Ok(mpv) = mpv_state.get() else { return };
    let z = VideoService::get_zoom_pan(mpv).zoom;
    let _ = VideoService::set_zoom(mpv, z + delta);
}

pub(crate) fn nudge_pan(mpv_state: &Arc<MpvState>, dx: f64, dy: f64) {
    let Ok(mpv) = mpv_state.get() else { return };
    let s = VideoService::get_zoom_pan(mpv);
    let _ = VideoService::set_pan(mpv, s.pan_x + dx, s.pan_y + dy);
}

/// Apply the panel's 5-band equalizer values to mpv (when enabled).
fn apply_eq(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let bands = ui.get_eq_bands();
    let arr: [f64; 5] = std::array::from_fn(|i| f64::from(bands.row_data(i).unwrap_or(0)));
    if let Ok(m) = mpv_state.get() {
        AudioFxService::set_equalizer(m, &arr).log_err("apply equalizer");
    }
}

fn ui_color(ui: &MainWindow) -> [i32; 4] {
    [ui.get_brightness(), ui.get_contrast(), ui.get_saturation(), ui.get_gamma()]
}

fn show_color(ui: &MainWindow, id: &str, c: [i32; 4]) {
    ui.set_display_profile(id.into());
    ui.set_brightness(c[0]);
    ui.set_contrast(c[1]);
    ui.set_saturation(c[2]);
    ui.set_gamma(c[3]);
}

/// What mpv should show for the current profile: HDR video keeps the neutral
/// picture unless the profile is one that is safe there.
fn push_to_mpv(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let Ok(m) = mpv_state.get() else { return };
    let id = ui.get_display_profile();
    let c = if ui.get_hdr() && !profile_ok_in_hdr(id.as_str()) { [0; 4] } else { ui_color(ui) };
    VideoService::apply_color(m, c);
}

/// Switch to a named profile: sliders, mpv and the saved choice all follow.
fn set_profile(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, id: &str) {
    let custom = app_state.with(|s, _| s.custom_color).unwrap_or([0; 4]);
    show_color(ui, id, profile_values(id, custom));
    push_to_mpv(ui, mpv_state);
    let _ = app_state.with(|s, _| s.display_profile = id.to_string());
    crate::bridge::persist::save_debounced(app_state);
}

/// Start-up: show the saved profile in the controls (mpv is not up yet).
pub(crate) fn restore_profile(ui: &MainWindow, app_state: &Arc<AppState>) {
    let Ok((id, custom)) = app_state.with(|s, _| (s.display_profile.clone(), s.custom_color)) else { return };
    let id = if PROFILES.iter().any(|p| p.0 == id) { id } else { "original".into() };
    show_color(ui, &id, profile_values(&id, custom));
}

/// A new file is loaded: learn whether it is HDR and apply the profile.
pub(crate) fn sync_profile(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let hdr = mpv_state.get().is_ok_and(|m| VideoService::is_hdr(m));
    ui.set_hdr(hdr);
    push_to_mpv(ui, mpv_state);
}

static SETTLING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn settle_display(mpv: &Arc<MpvState>) {
    thread_local! { static TIMER: slint::Timer = slint::Timer::default(); }
    let mpv = mpv.clone();
    SETTLING.store(true, std::sync::atomic::Ordering::Release);
    crate::mpv::motion_trace::change("display transition");
    TIMER.with(|timer| timer.start(slint::TimerMode::SingleShot, super::vision::SETTLE, move || {
        SETTLING.store(false, std::sync::atomic::Ordering::Release);
        crate::mpv::motion_trace::change("display settled");
        if super::motion::wants_inputs() {
            super::motion::on_metadata_changed();
        } else {
            crate::mpv::io::exec(&mpv, sync_interpolation);
        }
    }));
}

pub(super) fn refresh(mpv: &crate::mpv::player::MpvPlayer) -> Option<(f64, f64)> {
    let display = mpv.get::<f64>("display-fps").unwrap_or_default();
    #[cfg(windows)]
    let comp_hz = {
        let fullscreen = crate::win::is_fullscreen();
        let monitor_hz = crate::win::monitor_refresh_hz();
        let dwm_hz = crate::win::dwm_refresh_hz().unwrap_or_default();
        crate::services::video::compositor_hz(fullscreen, monitor_hz, dwm_hz)
    };
    #[cfg(not(windows))]
    let comp_hz = 0.;
    mpv.refresh.lock().ok()?.update(display, comp_hz, SETTLING.load(std::sync::atomic::Ordering::Acquire))
}

/// Shared `MpvState` captured in `wire` so `bridge::window` can dispatch
/// `sync_interpolation` via `mpv::io::exec` on fullscreen changes.
#[cfg(windows)]
static MPV_STATE: std::sync::OnceLock<Arc<MpvState>> = std::sync::OnceLock::new();

#[cfg(windows)]
pub(crate) fn mpv_state() -> Option<&'static Arc<MpvState>> {
    MPV_STATE.get()
}

/// Sync mpv `video-sync` (Windows DWM/monitor present mode) and `interpolation`
/// (only when the display refresh rate is not an integer multiple of the
/// effective video frame rate in `display-resample` mode). Read back so redundant
/// mpv property writes are skipped.
#[cfg(windows)]
pub(crate) fn sync_interpolation(mpv: &crate::mpv::player::MpvPlayer) {
    use crate::services::video::PresentSync;
    // GPU Motion lives in these two properties: judged below, the 24 fps under
    // it would switch it off, or 4K would put it on the audio clock.
    if crate::bridge::motion::gpu_active() {
        hold_gpu_motion(mpv);
        return;
    }
    let rates = refresh(mpv);
    let rife = crate::bridge::motion::rife_active();
    let windowed = !crate::win::is_fullscreen();
    let sync = match crate::services::video::ab("vsync") {
        Some("display-resample") => PresentSync::DisplayResample,
        Some("audio") => PresentSync::Audio,
        _ => match crate::services::video::motion_clock(rife, windowed, rates) {
            Some(clock) => clock,
            None => return,
        },
    };
    let display_fps = rates.unwrap_or_default().0;
    let vsync_str = match sync {
        PresentSync::DisplayResample => "display-resample",
        PresentSync::Audio => "audio",
    };
    if mpv.get_property_string("video-sync").as_deref().ok() != Some(vsync_str) {
        if mpv.set::<&str>("video-sync", vsync_str).is_err() { return; }
        crate::mpv::motion_trace::change(vsync_str);
        let dwm_hz = crate::win::dwm_refresh_hz().unwrap_or_default();
        let monitor_hz = crate::win::monitor_refresh_hz().unwrap_or_default();
        tracing::info!(
            mode = vsync_str,
            windowed,
            motion = rife,
            dwm_hz,
            monitor_hz,
            display_hz = display_fps,
            "video: present sync"
        );
    }
    // Never stack mpv's temporal display interpolation on top of RIFE.
    if sync == PresentSync::Audio || (rife && crate::services::video::ab("interp").is_none()) {
        set_interpolation(mpv, false);
        return;
    }

    // With Motion in, the planned FRC rate: right after `vf add` mpv's
    // estimate still reports the undoubled source (24 on 120 Hz looked like
    // an integer multiple, then 48 judders at 2.5×). Without it, the demuxer
    // rate; the estimate only as a last resort (it lags a removed FRC).
    let target = crate::bridge::motion::target_fps();
    let video_fps = if target > 1.0 {
        target
    } else {
        let container_fps = mpv.get::<f64>("container-fps").unwrap_or(0.0);
        let demux_fps = mpv.get::<f64>("current-tracks/video/demux-fps").unwrap_or(0.0);
        if container_fps > 1.0 {
            container_fps
        } else if demux_fps > 1.0 {
            demux_fps
        } else {
            mpv.get::<f64>("estimated-vf-fps").unwrap_or(0.0)
        }
    };
    if video_fps <= 1.0 || display_fps <= 1.0 {
        return;
    }
    // Display-sync paces frames in wall time: at 1.5× a 48 fps output is
    // shown at 72 fps, which 240 Hz cannot hold in a whole-vsync cadence.
    let speed = mpv.get::<f64>("speed").unwrap_or(1.0);
    let speed = if speed.is_finite() && speed > 0.0 { speed } else { 1.0 };
    let want = match crate::services::video::ab("interp") {
        Some("yes") => true,
        Some("no") => false,
        _ => crate::services::video::needs_interpolation(video_fps * speed, display_fps),
    };
    set_interpolation(mpv, want);
}

#[cfg(windows)]
fn set_interpolation(mpv: &crate::mpv::player::MpvPlayer, want: bool) {
    let value = if want { "yes" } else { "no" };
    // Read as text: `motion` is not a flag.
    if mpv.get_property_string("interpolation").as_deref().ok() != Some(value)
        && mpv.set::<&str>("interpolation", value).is_ok() {
        crate::mpv::motion_trace::change(if want { "interp on" } else { "interp off" });
    }
}

/// The display clock and libplacebo's motion interpolation, written only where
/// they differ. `false` when mpv refuses one of them.
pub(super) fn hold_gpu_motion(mpv: &crate::mpv::player::MpvPlayer) -> bool {
    [("video-sync", "display-resample"), ("interpolation", "motion")].into_iter().all(|(k, v)| {
        mpv.get_property_string(k).as_deref().ok() == Some(v) || mpv.set::<&str>(k, v).is_ok()
    })
}

#[cfg(unix)]
pub(crate) fn sync_interpolation(_mpv: &crate::mpv::player::MpvPlayer) {}

/// Slider moves: whatever the profile was, the picture is now the user's own.
fn for_each_slider(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let manual = {
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let c = ui_color(&ui);
            ui.set_display_profile("custom".into());
            let _ = app.with(|s, _| { s.custom_color = c; s.display_profile = "custom".into(); });
            crate::bridge::persist::save_debounced(&app);
            // An explicit slider move is applied even over HDR.
            if let Ok(m) = mpv.get() { VideoService::apply_color(m, c); }
        }
    };
    ui.on_set_brightness({ let f = manual.clone(); move |_| f() });
    ui.on_set_contrast({ let f = manual.clone(); move |_| f() });
    ui.on_set_saturation({ let f = manual.clone(); move |_| f() });
    ui.on_set_gamma(move |_| manual());
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    #[cfg(windows)]
    let _ = MPV_STATE.set(mpv_state.clone());
    ui.on_set_aspect({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |ratio| {
            if let Ok(m) = mpv.get() { VideoService::set_aspect_ratio(m, ratio.as_str()).log_err("set aspect ratio"); }
            if let Some(ui) = ui_w.upgrade() { ui.set_current_aspect(util::match_aspect(ratio.as_str()).into()); }
        }
    });
    restore_profile(ui, app_state);
    for_each_slider(ui, mpv_state, app_state);
    ui.on_set_display_profile({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |id| {
            let Some(ui) = ui_w.upgrade() else { return };
            if ui.get_hdr() && !profile_ok_in_hdr(id.as_str()) {
                ui.set_toast("Bu profil HDR içerikte kullanılamaz".into());
                return;
            }
            set_profile(&ui, &mpv, &app, id.as_str());
        }
    });
    ui.on_set_vid_zoom({ let mpv = mpv_state.clone(); move |v| { if let Ok(m) = mpv.get() { let _ = VideoService::set_zoom(m, f64::from(v)); } } });
    ui.on_toggle_deinterlace({ let mpv = mpv_state.clone(); move || { if let Ok(m) = mpv.get() { VideoService::toggle_deinterlace(m).log_err("toggle deinterlace"); } } });
    ui.on_reset_video({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = ui_w.upgrade() {
                ui.set_vid_zoom(0.0);
                set_profile(&ui, &mpv, &app, "original");
            }
            if let Ok(m) = mpv.get() {
                let _ = VideoService::reset_zoom_pan(m);
            }
        }
    });
    ui.on_toggle_volume_boost({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let boost = ui.get_volume_boost();
            let _ = app.with(|s, _| { s.volume_boost = boost; s.save().log_err("save volume boost"); });
            ui.set_max_volume(if boost { 200.0 } else { 100.0 });
            if let Ok(m) = mpv.get() {
                m.set::<&str>("volume-max", if boost { "200" } else { "100" }).log_err("set volume-max");
                if boost && ui.get_volume() <= 100.0 { ui.set_volume(130.0); PlaybackService::set_volume(m, 130.0).log_err("set volume"); }
                else if !boost && ui.get_volume() > 100.0 { ui.set_volume(100.0); PlaybackService::set_volume(m, 100.0).log_err("set volume"); }
            }
        }
    });
    ui.on_toggle_normalization({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || { if let (Some(ui), Ok(m)) = (ui_w.upgrade(), mpv.get()) { AudioFxService::set_normalization(m, ui.get_normalization()).log_err("set normalization"); } }
    });
    ui.on_toggle_eq({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let on = !ui.get_eq_enabled();
            ui.set_eq_enabled(on);
            let _ = app.with(|s, _| { s.equalizer_enabled = on; s.save().log_err("save equalizer toggle"); });
            if on { apply_eq(&ui, &mpv); }
            else if let Ok(m) = mpv.get() { AudioFxService::reset_equalizer(m).log_err("reset equalizer"); }
        }
    });
    ui.on_set_eq({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |_i, _v| { if let Some(ui) = ui_w.upgrade() { if ui.get_eq_enabled() { apply_eq(&ui, &mpv); } } }
    });
    ui.on_set_eq_preset({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |name| {
            let p: [i32; 5] = match name.as_str() {
                "Bass" => [8, 5, 0, 0, 0], "Treble" => [0, 0, 0, 4, 8], "Vocal" => [-2, 0, 4, 4, 0], "Rock" => [4, 2, -1, 2, 4], _ => [0, 0, 0, 0, 0],
            };
            if let Some(ui) = ui_w.upgrade() {
                ui.set_eq_bands(ModelRc::new(VecModel::from(p.to_vec())));
                if ui.get_eq_enabled() { apply_eq(&ui, &mpv); }
            }
        }
    });
    ui.on_reset_eq({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || {
            if let Some(ui) = ui_w.upgrade() { ui.set_eq_bands(ModelRc::new(VecModel::from(vec![0, 0, 0, 0, 0]))); }
            if let Ok(m) = mpv.get() { AudioFxService::reset_equalizer(m).log_err("reset equalizer"); }
        }
    });
}
