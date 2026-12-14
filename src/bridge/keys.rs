//! The keyboard handler: fixed numpad pan/zoom + F11, then the rebindable
//! shortcut table dispatched to the relevant domain.

use std::sync::Arc;

use slint::ComponentHandle;

use crate::bridge::panels::refresh_panel;
use crate::bridge::playback::{adjust_volume, screenshot_to_toast, set_speed, toggle_mute};
use crate::bridge::tracks::cycle_track;
use crate::bridge::video::{cycle_aspect, nudge_pan, nudge_zoom};
use crate::bridge::window::toggle_fullscreen;
use crate::error::LogErr;
use crate::keybindings;
use crate::services::playback::PlaybackService;
use crate::services::playlist::PlaylistService;
use crate::services::video::VideoService;
use crate::state::{AppState, MpvState};
use crate::MainWindow;

/// Handle a key event: non-rebindable numpad pan/zoom + F11 first, then resolve
/// against the (rebindable) keybindings and run the matching action.
fn handle_key(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, key: &str, ctrl: bool, shift: bool, alt: bool) {
    // Without playback only the window-wide shortcuts apply (the shell passes
    // its Ctrl combos here); a stray key must never step a playlist or toggle
    // a video filter from the catalog.
    if !ui.get_has_file() {
        let custom = app_state.with(|s, _| s.keybindings.clone()).unwrap_or_default();
        match (key, keybindings::resolve(&custom, key, ctrl, shift, alt)) {
            ("F11", _) | (_, Some("fullscreen")) => toggle_fullscreen(ui),
            (_, Some("catalog")) => {
                let sh = ui.global::<crate::Shell>();
                sh.set_page("search".into());
                sh.set_focus_search_tick(sh.get_focus_search_tick() + 1);
            }
            _ => {}
        }
        return;
    }
    // Enter: the SmartSkip panel's primary action when one is up.
    if key == "Enter" && !ctrl && !shift && !alt && crate::bridge::smartskip::primary(ui, mpv_state) {
        return;
    }
    let Ok(mpv) = mpv_state.get().map(Arc::clone) else { return };
    // Numpad pan/zoom + F11 are fixed (not rebindable), matching the original.
    match key {
        "8" => return nudge_pan(mpv_state, 0.0, -0.02),
        "2" => return nudge_pan(mpv_state, 0.0, 0.02),
        "4" => return nudge_pan(mpv_state, 0.02, 0.0),
        "6" => return nudge_pan(mpv_state, -0.02, 0.0),
        "5" => return VideoService::reset_zoom_pan(&mpv).log_err("reset zoom/pan"),
        "*" => return nudge_zoom(mpv_state, 0.1),
        "/" => return nudge_zoom(mpv_state, -0.1),
        "F11" => return toggle_fullscreen(ui),
        _ => {}
    }

    let custom = app_state.with(|s, _| s.keybindings.clone()).unwrap_or_default();
    let Some(action) = keybindings::resolve(&custom, key, ctrl, shift, alt) else { return };
    match action {
        "togglePause" => PlaybackService::toggle_pause(&mpv).log_err("toggle pause"),
        "seekForward" => crate::bridge::playback::seek_by(ui, &mpv, 5.0),
        "seekForwardLong" => crate::bridge::playback::seek_by(ui, &mpv, 30.0),
        "seekBack" => crate::bridge::playback::seek_by(ui, &mpv, -5.0),
        "seekBackLong" => crate::bridge::playback::seek_by(ui, &mpv, -30.0),
        "nextFile" => PlaylistService::next(&mpv).log_err("next file"),
        "prevFile" => PlaylistService::prev(&mpv).log_err("previous file"),
        "frameNext" => PlaybackService::frame_step(&mpv).log_err("frame step"),
        "framePrev" => PlaybackService::frame_back_step(&mpv).log_err("frame back"),
        "speedUp" => set_speed(ui, mpv_state, (ui.get_speed() + 0.25).min(4.0)),
        "speedDown" => set_speed(ui, mpv_state, (ui.get_speed() - 0.25).max(0.25)),
        "volumeUp" => adjust_volume(ui, mpv_state, app_state, 5.0),
        "volumeDown" => adjust_volume(ui, mpv_state, app_state, -5.0),
        "mute" => toggle_mute(ui, mpv_state),
        "fullscreen" => toggle_fullscreen(ui),
        "screenshot" => screenshot_to_toast(ui, mpv_state),
        "aspectRatio" => cycle_aspect(mpv_state),
        "visionToggle" => crate::bridge::vision::toggle(ui, app_state),
        "cycleSub" => cycle_track(mpv_state, "sub"),
        "cycleAudio" => {
            cycle_track(mpv_state, "audio");
            crate::bridge::fusion::sync_ui(ui);
        }
        "catalog" => {
            use slint::ComponentHandle as _;
            let sh = ui.global::<crate::Shell>();
            if ui.get_has_file() {
                sh.invoke_player_back();
            }
            sh.set_page("search".into());
            sh.set_focus_search_tick(sh.get_focus_search_tick() + 1);
        }
        "mediaInfo" => { ui.set_active_panel("info".into()); refresh_panel(ui, mpv_state, app_state, "info"); }
        _ => {}
    }
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.on_seek_relative({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |s| {
            if let (Some(ui), Ok(m)) = (ui_w.upgrade(), mpv.get()) {
                crate::bridge::playback::seek_by(&ui, m, f64::from(s));
            }
        }
    });
    ui.on_key({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |key, ctrl, shift, alt| {
            if let Some(ui) = ui_w.upgrade() {
                handle_key(&ui, &mpv, &app, key.as_str(), ctrl, shift, alt);
            }
        }
    });
}
