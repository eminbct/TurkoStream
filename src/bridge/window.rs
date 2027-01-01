//! Window-chrome callbacks: fullscreen, always-on-top, minimize / maximize /
//! close, and title-bar drag. Thin wrappers over `crate::win`.

#[cfg(unix)]
use std::time::Duration;

use std::sync::Arc;

use slint::ComponentHandle;

#[cfg(unix)]
use crate::error::LogErr;
use crate::state::AppState;
use crate::win;
use crate::MainWindow;

/// How long the window stays gone before the process quits. Wayland only —
/// see `close_app`.
///
///
/// This is not a wait anyone sits through — the window is already off screen.
/// It is what buys the shell its close animation, which needs the surface
/// destroyed *and* the client still connected to play; quitting immediately
/// pulled the connection out from under it and the window just vanished.
/// GNOME's runs for about 200 ms.
#[cfg(unix)]
const COMPOSITOR_ANIMATION: Duration = Duration::from_millis(250);

/// Take the window off screen now; quit once the shell has had its moment.
///
/// The order is the whole point. Dying takes this process the better part of a
/// second — 4K buffers, the nvdec context, the driver's share of both — and
/// under Wayland the surface stays on screen for every bit of that, because it
/// only goes when the connection does. Hiding first spends that second with
/// nobody watching.
///
/// The render context is abandoned rather than freed because freeing it *is*
/// most of that second, and `hide()` does it before dropping the surface:
/// measured at 391 ms of frozen window, against 0.7 ms when it is skipped. That
/// leaks nothing the kernel will not reclaim — this process exits without
/// unwinding regardless, so the mpv core is never destroyed either, which is the
/// one thing libmpv forbids while a render context is alive. The context was in
/// fact never freed before this function existed; the difference is that now it
/// is deliberate.
///
/// On Windows, fade the overlay first and hide both native windows together.
pub(crate) fn close_app(ui: &MainWindow) {
    #[cfg(unix)]
    {
        crate::video_render::abandon_context_on_teardown();
        ui.window().hide().log_err("hide window on close");
        slint::Timer::single_shot(COMPOSITOR_ANIMATION, || {
            let _ = slint::quit_event_loop();
        });
    }
    #[cfg(windows)]
    {
        if ui.get_closing() { return; }
        if let Some(ms) = crate::bridge::video::mpv_state() {
            crate::mpv::io::exec(ms, |m| {
                let _ = m.set("mute", true);
            });
        }
        ui.set_closing(true);
        let weak = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(ui.get_exit_duration() as u64), move || {
            if let Some(ui) = weak.upgrade() { win::hide_all(ui.window()); }
            let _ = slint::quit_event_loop();
        });
    }
}

#[cfg_attr(unix, allow(unused_variables))]
fn request_close(ui: &MainWindow, app: &Arc<AppState>) -> slint::CloseRequestResponse {
    if ui.get_has_file() {
        ui.global::<crate::Shell>().invoke_player_back();
        return slint::CloseRequestResponse::KeepWindowShown;
    }
    #[cfg(windows)]
    save_window_placement(app);
    close_app(ui);
    #[cfg(windows)]
    return slint::CloseRequestResponse::KeepWindowShown;
    #[cfg(unix)]
    slint::CloseRequestResponse::HideWindow
}

/// Toggle borderless fullscreen and reflect the new state in the UI.
pub(crate) fn toggle_fullscreen(ui: &MainWindow) {
    let fs = win::toggle_fullscreen(ui.window());
    ui.set_fullscreen(fs);
    crate::mpv::motion_trace::change(if fs { "F11 enter" } else { "F11 exit" });
    #[cfg(windows)]
    {
        ui.set_host_maximized(win::is_maximized());
        if let Some(mpv) = crate::bridge::video::mpv_state() {
            crate::mpv::io::exec(mpv, crate::bridge::video::sync_interpolation);
        }
    }
}

#[cfg(windows)]
fn save_window_placement(app_state: &Arc<AppState>) {
    if let Some(p) = win::capture_placement() {
        let _ = app_state.with(|s, _| {
            s.window = Some(p);
        });
        crate::bridge::persist::save_debounced(app_state);
    }
}

#[cfg(any(windows, test))]
fn edge_delay(y: i32, dpi: u32, open: bool) -> Option<(bool, u64)> {
    let y = i64::from(y) * 96;
    let dpi = i64::from(dpi);
    if open {
        // Keep a continuous path across the top into the caption capsule.
        return (!(0..=60 * dpi).contains(&y)).then_some((false, 120));
    }
    if (0..=2 * dpi).contains(&y) {
        Some((true, 140))
    } else if (0..=8 * dpi).contains(&y) {
        Some((true, 450))
    } else {
        None
    }
}

#[cfg(windows)]
fn wire_edge(ui: &MainWindow) {
    use std::rc::Rc;
    use std::cell::Cell;
    let weak = ui.as_weak();
    let timer = slint::Timer::default();
    let pending = Rc::new(Cell::new(None));
    win::set_edge_handler(move |y, dpi| {
        let Some(ui) = weak.upgrade() else { return };
        let sh = ui.global::<crate::Shell>();
        let next = edge_delay(if ui.get_has_file() || !ui.get_fullscreen() { -1 } else { y }, dpi, sh.get_chrome_open());
        // Horizontal movement within a band must not restart the dwell.
        if pending.replace(next) == next { return; }
        timer.stop();
        if let Some((show, ms)) = next {
            let (weak, pending) = (weak.clone(), pending.clone());
            timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(ms), move || {
                pending.set(None);
                if let Some(ui) = weak.upgrade() {
                    ui.global::<crate::Shell>().set_chrome_open(show && !ui.get_has_file());
                }
            });
        }
    });
}

#[test]
fn edge_dwell_scales_and_leaves_without_polling() {
    for scale in [1, 2] {
        let dpi = (96 * scale) as u32;
        assert_eq!(edge_delay(2 * scale, dpi, false), Some((true, 140)));
        assert_eq!(edge_delay(8 * scale, dpi, false), Some((true, 450)));
        assert_eq!(edge_delay(8 * scale + 1, dpi, false), None);
        assert_eq!(edge_delay(52 * scale, dpi, true), None);
        assert_eq!(edge_delay(61 * scale, dpi, true), Some((false, 120)));
        assert_eq!(edge_delay(-1, dpi, true), Some((false, 120)));
    }
}

pub(crate) fn wire(ui: &MainWindow, app_state: &Arc<AppState>) {
    #[cfg(windows)]
    wire_edge(ui);
    ui.on_toggle_fullscreen({
        let ui_w = ui.as_weak();
        move || { if let Some(ui) = ui_w.upgrade() { toggle_fullscreen(&ui); } }
    });
    ui.on_set_always_on_top({
        let ui_w = ui.as_weak();
        move |on| {
            let Some(ui) = ui_w.upgrade() else { return };
            // Show what happened, not what was asked for. A Wayland client
            // cannot raise itself — stacking belongs to the compositor — so the
            // toggle has to fall back rather than sit lit over a window that
            // never moved.
            let applied = win::set_always_on_top(ui.window(), on);
            ui.set_pinned(on && applied);
            if on && !applied {
                ui.set_toast("Bu masaüstünde 'her zaman üstte' kullanılamıyor".into());
            }
        }
    });
    ui.on_win_minimize({
        let ui_w = ui.as_weak();
        move || { if let Some(ui) = ui_w.upgrade() { win::minimize(ui.window()); } }
    });
    ui.on_win_maximize({
        let ui_w = ui.as_weak();
        move || {
            if let Some(ui) = ui_w.upgrade() {
                win::toggle_maximize(ui.window());
                #[cfg(windows)]
                {
                    ui.set_host_maximized(win::is_maximized());
                    ui.set_fullscreen(win::is_fullscreen());
                    if let Some(mpv) = crate::bridge::video::mpv_state() {
                        crate::mpv::io::exec(mpv, crate::bridge::video::sync_interpolation);
                    }
                }
            }
        }
    });
    ui.on_win_close({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || {
            if let Some(ui) = ui_w.upgrade() { let _ = request_close(&ui, &app); }
        }
    });
    ui.on_start_window_drag({
        let ui_w = ui.as_weak();
        move || { if let Some(ui) = ui_w.upgrade() { win::start_drag(ui.window()); } }
    });
    ui.on_set_os_cursor_hidden({
        let ui_w = ui.as_weak();
        move |hidden| { if let Some(ui) = ui_w.upgrade() { win::set_cursor_hidden(ui.window(), hidden); } }
    });
    ui.on_set_overlay_bypass({
        #[cfg(windows)]
        let ui_w = ui.as_weak();
        move |bypass| {
            #[cfg(windows)]
            if let Some(ui) = ui_w.upgrade() {
                win::set_overlay_bypass(ui.window(), bypass);
                let ts = ui.global::<crate::Ts>();
                crate::liquid_glass::sync_environment(ts.get_dark(), ts.get_low_effects(), ts.get_reduce_motion(), bypass);
            }
            #[cfg(not(windows))]
            let _ = bypass;
        }
    });
    #[cfg(windows)]
    win::set_f11_handler({
        let ui_w = ui.as_weak();
        move || {
            let ui_w = ui_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    toggle_fullscreen(&ui);
                }
            });
        }
    });
    #[cfg(windows)]
    win::set_window_state_handler({
        let ui_w = ui.as_weak();
        move |max, fs| {
            let ui_w = ui_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    ui.set_host_maximized(max);
                    // Native caption drag can leave fullscreen without the F11 callback.
                    if ui.get_fullscreen() != fs {
                        ui.set_fullscreen(fs);
                        if let Some(mpv) = crate::bridge::video::mpv_state() {
                            crate::mpv::io::exec(mpv, crate::bridge::video::sync_interpolation);
                        }
                    }
                }
            });
        }
    });
    #[cfg(windows)]
    win::set_placement_handler({
        let app = app_state.clone();
        move || {
            let app = app.clone();
            let _ = slint::invoke_from_event_loop(move || {
                save_window_placement(&app);
            });
        }
    });
    #[cfg(windows)]
    win::set_wake_handler({
        let ui_w = ui.as_weak();
        move |ev| {
            let ui_w = ui_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                match ev {
                    win::OverlayWake::Move => ui.invoke_wake_overlay(0, 0.0, 0.0),
                    win::OverlayWake::LeftClick => ui.invoke_wake_overlay(1, 0.0, 0.0),
                    win::OverlayWake::DoubleClick => ui.invoke_wake_overlay(2, 0.0, 0.0),
                    win::OverlayWake::RightClick(x, y) => ui.invoke_wake_overlay(3, x as f32, y as f32),
                    win::OverlayWake::Wheel(d) => ui.invoke_wake_overlay(if d > 0 { 4 } else { 5 }, 0.0, 0.0),
                }
            });
        }
    });
    ui.window().on_close_requested({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || ui_w.upgrade().map_or(slint::CloseRequestResponse::HideWindow, |ui| request_close(&ui, &app))
    });
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires a Windows desktop and its own Slint event loop"]
fn player_cursor_follows_idle_and_exits() {
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};

    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new().with_winit_event_loop_builder(builder).select().unwrap();
    let ui = MainWindow::new().unwrap();
    ui.set_has_file(true);
    ui.set_playing(true);
    ui.set_controls_visible(false);
    assert!(ui.get_cursor_hidden());
    ui.set_ctx_show(true);
    assert!(!ui.get_cursor_hidden());
    ui.set_ctx_show(false);
    ui.set_active_panel("info".into());
    assert!(!ui.get_cursor_hidden());
    ui.set_active_panel("".into());
    assert!(ui.get_cursor_hidden());
    ui.set_playing(false);
    assert!(!ui.get_cursor_hidden());
    ui.set_playing(true);
    ui.set_mpv_error("error".into());
    assert!(!ui.get_cursor_hidden());
    ui.set_mpv_error("".into());
    assert!(ui.get_cursor_hidden());
    // Returning to the catalog precedes the asynchronous mpv stop.
    ui.set_has_file(false);
    ui.set_controls_visible(false);
    assert!(!ui.get_cursor_hidden());
    ui.set_controls_visible(true);
    ui.set_has_file(true);
    assert!(!ui.get_cursor_hidden());
    ui.set_controls_visible(false);
    assert!(ui.get_cursor_hidden());
    ui.set_closing(true);
    assert!(!ui.get_cursor_hidden());
}
