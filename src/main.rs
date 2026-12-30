// TurkoStream — libmpv video player in Slint (based on vayou-slint, MIT).
//
// A single frameless Slint window. mpv renders the video (subtitles included)
// into the window's OpenGL framebuffer UNDER the UI via Slint's rendering
// notifier (the recommended "OpenGL underlay" approach — see `video_render`).
// Single process, GPU video, no WebView, no second window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
use std::rc::Rc;
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;

use slint::ComponentHandle;

// The desktop's interface font and text size — Linux only; see its docs.
#[cfg(unix)]
mod appearance;
#[cfg(test)]
mod scroll_tests;
mod brand;
mod bridge;
mod error;
// Claiming the media file types is a Windows registry affair the running program
// does for itself. Elsewhere the association comes from the `.desktop` entry a
// package installs, so there is nothing for the binary to register.
//
// Absent from a debug build, and not merely unused: registration rewrites the
// machine's associations to whatever executable is running, so every `cargo run`
// pointed the user's whole media library at `target/debug/TurkoStream.exe` — which has
// no libmpv beside it, and which the shell launches without the PATH `dev.bat`
// sets. Double-clicking a film then opened a console with a load error, on a
// machine where the installed copy was working perfectly.
#[cfg(all(windows, not(debug_assertions)))]
mod file_assoc;
mod catalog;
mod engine;
mod keybindings;
mod liquid_glass;
mod mpv;
mod services;
mod state;
mod update;
mod util;
// The OpenGL underlay, and the only video path Wayland offers. Windows gives
// mpv a window of its own instead — see `win::windows::create_host`.
#[cfg(unix)]
mod video_render;
mod win;

use state::{AppState, MpvState};

slint::include_modules!();

// The in-app switches govern both native Slint animations and the glass lenses.
// Only change our UI context, never the OS or another process.
#[cfg(windows)]
fn sync_motion(ui: &MainWindow) {
    use i_slint_core::MotionPreference;
    let reduced = ui.global::<Ts>().get_reduce_motion();
    let _ = i_slint_core::with_existing_context(|ctx| {
        ctx.set_motion_preference(if reduced {
            MotionPreference::Reduced
        } else {
            MotionPreference::NoPreference
        });
    });
}

/// The identity the desktop matches the running window against: the Wayland
/// `app_id` and the X11 `WM_CLASS`, both of which have to equal the basename of
/// the installed `turkostream.desktop`.
///
/// winit sets neither unless asked — it only calls `set_app_id` when the
/// attributes carry a name — and with both unset the compositor cannot tie the
/// window to the entry: the dock and the switcher show a nameless window
/// wearing a fallback icon, however correctly the entry itself is installed.
#[cfg(unix)]
const APP_ID: &str = "turkostream";

/// Select the backend with that identity attached, and spend the activation
/// token the launcher handed us on the window it was meant for.
///
/// The renderer choice still comes from `SLINT_BACKEND` (set below), which the
/// selector reads when the builder does not name one — this only adds the hook.
///
/// The token is the other half of `StartupNotify=true` in the `.desktop` entry:
/// the shell puts one in the environment, then runs a busy cursor and a pulsing
/// icon until a window comes back carrying it. winit sends it only when the
/// window attributes hold one, so leaving it unread does not merely cost the
/// window its focus — it leaves the launch feedback running until the shell
/// times it out, tens of seconds of spinner over a window that has been on
/// screen since millisecond fifty.
#[cfg(unix)]
fn announce_desktop_identity() -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit::platform::startup_notify::{
        reset_activation_token_env, WindowAttributesExtStartupNotify,
    };
    use slint::winit_030::winit::platform::wayland::WindowAttributesExtWayland;
    use slint::winit_030::winit::platform::x11::WindowAttributesExtX11;
    use slint::winit_030::winit::window::ActivationToken;

    // Wayland's variable first: it is the one a session that set both is
    // actually speaking. Read here rather than through winit's
    // `read_token_from_env`, which wants an `ActiveEventLoop` that does not
    // exist this early.
    let token = std::env::var("XDG_ACTIVATION_TOKEN")
        .or_else(|_| std::env::var("DESKTOP_STARTUP_ID"))
        .ok()
        .map(ActivationToken::from_raw);

    // Unconditionally, and before any child is spawned: a token is single-use,
    // and one left in the environment is inherited by every ffmpeg we run,
    // which would spend ours raising a window of their own.
    reset_activation_token_env();

    // A `Cell`, because the hook runs at every window creation: handing an
    // already-spent token to a second window asks the compositor to raise it
    // over whatever the user had focused by then.
    let token = std::cell::Cell::new(token);

    // Both names, because a build runs on either display server and each reads
    // its own: Wayland the app_id, X11 the WM_CLASS.
    // Selecting the backend is what builds the event loop, and it can only
    // happen once — so a failure here is the end of the run, not a missing
    // refinement. Reported rather than warned about, because the alternative is
    // what this used to do: log a warning, carry on to `MainWindow::new`, and
    // fail there with "EventLoop can't be recreated", which says nothing about
    // the display that could not be opened.
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |attributes| {
            let attributes = WindowAttributesExtWayland::with_name(attributes, APP_ID, APP_ID);
            let attributes = WindowAttributesExtX11::with_name(attributes, APP_ID, APP_ID);
            match token.take() {
                Some(token) => attributes.with_activation_token(token),
                None => attributes,
            }
        })
        .select()
}

/// Draw in the desktop's interface face, at its size.
///
/// The face only where the desktop names one; otherwise the platform default
/// set just before stays. Idempotent, so the first answer arriving both at
/// startup and through the watcher costs nothing twice.
#[cfg(unix)]
fn wear_desktop_text(ui: &MainWindow, text: &appearance::Text) {
    if let Some(family) = &text.family {
        ui.set_ui_font(family.as_str().into());
    }
    win::set_text_zoom(ui.window(), text.zoom);
}

/// Logging to stderr: warn+ by default; `TURKOSTREAM_LOG=debug` (`KASMAYANSTREAM_LOG`/`VAYOU_LOG` still work) for dev detail,
/// which is what `tools/bench-linux.sh` reads.
///
/// Colour only when a terminal is watching: redirected, the escape codes are
/// noise in a file someone is expected to send on.
fn install_tracing() {
    let level = match crate::brand::env("TURKOSTREAM_LOG", &["KASMAYANSTREAM_LOG", "VAYOU_LOG"]).and_then(|v| v.into_string().ok()).as_deref() {
        Some("trace") => tracing::Level::TRACE,
        Some("debug") => tracing::Level::DEBUG,
        Some("info") => tracing::Level::INFO,
        Some("error") => tracing::Level::ERROR,
        _ => tracing::Level::WARN,
    };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_max_level(level)
        .with_target(false)
        .compact()
        .try_init();
}

/// Process start, as early as `main` can take it: the zero of the `perf:`
/// startup times.
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() -> Result<(), slint::PlatformError> {
    STARTED.get_or_init(std::time::Instant::now);
    // Answered before anything is built, so asking a windowed player what it is
    // does not open a window. A bug report is worth little without it, and
    // tools/bench-linux.sh puts it at the top of every log it writes.
    if std::env::args().skip(1).any(|a| a == "--version" || a == "-V") {
        println!("TurkoStream {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if let Some(e) = brand::agent_isolation_error() {
        eprintln!("TurkoStream: {e}");
        std::process::exit(2);
    }
    install_tracing();
    brand::migrate_legacy();

    // The OpenGL underlay needs the femtovg/GL renderer so the rendering
    // notifier yields a NativeOpenGL context for mpv to render into.
    if std::env::var_os("SLINT_BACKEND").is_none() {
        std::env::set_var("SLINT_BACKEND", "winit-femtovg");
    }

    // Must happen before the first window is built, since the hook runs at
    // window creation.
    #[cfg(unix)]
    announce_desktop_identity()?;

    // The host window, and Slint's window hung off it as an owned overlay.
    // Both have to exist before `MainWindow::new`, because the owner is a
    // window attribute and attributes are fixed at creation.
    #[cfg(windows)]
    let video_window = win::adopt_host()?;

    let mpv_state = Arc::new(MpvState::default());
    let app_state = Arc::new(AppState::default());

    // Apply the saved UI language before any window is built.
    if let Ok(lang) = app_state.with(|s, _| {
        if !s.language_chosen {
            s.language = "tr".into();
        }
        s.language.clone()
    }) {
        if !lang.is_empty() && lang != "en" {
            let _ = slint::select_bundled_translation(&lang);
        }
    }

    let ui = MainWindow::new()?;
    #[cfg(windows)]
    {
        use slint::winit_030::{winit::event::{ElementState, MouseButton, WindowEvent}, EventResult, WinitWindowAccessor};
        sync_motion(&ui);
        let weak = ui.as_weak();
        let mut cursor = slint::PhysicalPosition::default();
        let mut plain = true;
        let focus = services::gamepad::Focus::default();
        services::gamepad::start(focus.clone(), {
            let (weak, mpv) = (ui.as_weak(), mpv_state.clone());
            move |action| {
                let mpv = mpv.clone();
                let _ = weak.upgrade_in_event_loop(move |ui| bridge::nav::pad(&ui, action, &mpv));
            }
        });
        ui.window().on_winit_window_event(move |win, event| {
            // Winit samples SPI_GETCLIENTAREAANIMATION *after* this filter.
            if matches!(event, WindowEvent::Focused(true)) {
                let _ = weak.upgrade_in_event_loop(|ui| bridge::catalog::sync_glass_env(&ui));
            }
            match event {
                WindowEvent::Focused(focused) => focus.set(*focused),
                WindowEvent::ModifiersChanged(m) => plain = m.state().is_empty(),
                WindowEvent::KeyboardInput { event, is_synthetic: false, .. } if event.state == ElementState::Pressed => {
                    if weak.upgrade().is_some_and(|ui| bridge::nav::key(&ui, &event.logical_key, plain)) {
                        return EventResult::PreventDefault;
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let at = slint::PhysicalPosition::new(position.x as i32, position.y as i32);
                    // A page scrolling under a resting pointer sends the same place again.
                    if (at.x - cursor.x).abs() + (at.y - cursor.y).abs() > 2 {
                        if let Some(ui) = weak.upgrade() { ui.global::<Nav>().set_shown(false); }
                    }
                    cursor = at;
                }
                // During playback the menu opens wherever the click lands, bars,
                // buttons and panels included; their touch areas would swallow it.
                WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } => {
                    if let Some(ui) = weak.upgrade().filter(|ui| ui.get_has_file() && !ui.get_cp_show() && !ui.get_url_show()) {
                        let at = cursor.to_logical(win.scale_factor());
                        ui.invoke_request_context_menu(at.x, at.y);
                        return EventResult::PreventDefault;
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }
    #[cfg(unix)]
    ui.set_entering(false);

    // Restore saved window position, size, and display state (or centered desktop
    // default on first launch) before the window is shown.
    #[cfg(windows)]
    {
        let saved_win = app_state.with(|s, _| s.window.clone()).ok().flatten();
        let (is_max, is_fs) = win::apply_initial_placement(saved_win.as_ref());
        ui.set_host_maximized(is_max);
        ui.set_fullscreen(is_fs);
    }

    if let Ok((vol, spd)) = app_state.with(|s, _| (s.volume, s.speed)) {
        ui.set_volume(vol as f32);
        ui.set_speed(spd as f32);
    }
    ui.set_max_volume(bridge::playback::max_volume(&app_state));

    // The font families this platform actually has, before the first frame is
    // drawn — the UI's own family and the list the subtitle picker offers.
    ui.set_ui_font(services::settings::UI_FONT.into());
    // On Linux, the desktop's own face and size instead, where it says — and
    // followed while the player runs. Before `show`, so the first frame is
    // already drawn at them; see `appearance` for why this is needed at all.
    #[cfg(unix)]
    {
        win::install_event_filter(ui.window());
        let ui_w = ui.as_weak();
        let now = appearance::follow(move |text| {
            let ui_w = ui_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    wear_desktop_text(&ui, &text);
                }
            });
        });
        if let Some(text) = now {
            wear_desktop_text(&ui, &text);
        }
    }
    // Whether this install can rewrite itself. Asked once — the answer cannot
    // change while the binary runs — so the About page never probes the disk.
    ui.set_install_kind(update::install_kind().into());
    ui.set_sub_fonts(slint::ModelRc::new(slint::VecModel::from(
        services::settings::SUBTITLE_FONTS.iter().map(|f| slint::SharedString::from(*f)).collect::<Vec<_>>(),
    )));

    ui.show()?;
    tracing::info!(ms = STARTED.get().map_or(0, |t| t.elapsed().as_millis() as u64), "perf: startup -> window shown");

    // Files dropped onto the window — WM_DROPFILES in the Win32 subclass, an
    // ordinary winit event everywhere else.
    win::set_drop_handler({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |path| {
            if let Some(ui) = ui_w.upgrade() { ui.set_has_file(true); }
            bridge::app::open_file(&path, &mpv, &app);
        }
    });

    bridge::wire(&ui, &mpv_state, &app_state);

    // The file passed on the command line (Explorer "Open with" / double-click).
    let cli = std::env::args().skip(1).find(|a| !a.starts_with('-') && std::path::Path::new(a).exists());

    // Install the OpenGL underlay: mpv draws each frame into this window's
    // framebuffer, under the Slint UI, via the rendering notifier. mpv itself is
    // created on a background thread (warm-up blocks); the render context is
    // built lazily once it's up. The CLI file is opened from `on_ready` — only
    // after the render context exists — so mpv's vo is ready and keeps the video
    // track (loading earlier makes mpv drop video for "no render context").
    let request_redraw = {
        let ui_w = ui.as_weak();
        move || {
            let ui_w = ui_w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_w.upgrade() {
                    ui.window().request_redraw();
                }
            });
        }
    };
    // The same request, minus the hop: the render loop calls this one from
    // inside the rendering notifier, already on the UI thread.
    let redraw_now = {
        let ui_w = ui.as_weak();
        move || {
            if let Some(ui) = ui_w.upgrade() {
                ui.window().request_redraw();
            }
        }
    };
    let on_ready = {
        let (ui_w, mpv2, app2) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                let Some(path) = cli else { return };
                ui.set_has_file(true);
                bridge::app::open_file(&path, &mpv2, &app2);
            });
        }
    };
    // Asked for once, when the render context is built — by which time winit has
    // created the native window this reads the display connection from.
    #[cfg(unix)]
    {
        let native_display = {
            let ui_w = ui.as_weak();
            move || ui_w.upgrade().and_then(|ui| video_render::native_display(ui.window()))
        };
        if let Err(e) = video_render::install(ui.window(), mpv_state.clone(), request_redraw, redraw_now, on_ready, native_display) {
            tracing::error!(error = %e, "could not install the video render notifier");
        }
    }
    #[cfg(windows)]
    drop((request_redraw, redraw_now));
    // Kept for the shutdown below, which runs after both have been handed over.
    let (mpv_at_exit, app_at_exit) = (mpv_state.clone(), app_state.clone());
    // With a window of its own, mpv is ready the moment it is created, but it is
    // created on a background thread: opening the file from here raced it, and a
    // lost race left the player empty ("not initialized").
    #[cfg(windows)]
    bridge::app::spawn_mpv(ui.as_weak(), mpv_state, app_state, video_window, on_ready);
    #[cfg(unix)]
    bridge::app::spawn_mpv(ui.as_weak(), mpv_state, app_state, None, || {});

    // The native window only exists once the event loop starts pumping — `show`
    // only queues its creation — so keep asking until it does, then hook it:
    // file drops, plus the chrome Win32 hands over by hand. `attach_ui` reports
    // whether the window was there, which is the signal to stop asking.
    //
    // Windows only: on Linux everything is hooked before `show`, through the
    // window adapter, which exists from `MainWindow::new`.
    #[cfg(windows)]
    let init_timer = Rc::new(slint::Timer::default());
    #[cfg(windows)]
    {
        let (ui_w, t) = (ui.as_weak(), init_timer.clone());
        init_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if win::attach_ui(ui.window()) {
                t.stop();
            }
        });
    }

    // Nothing is on screen yet: on Windows both of this player's windows are
    // up but cloaked, and the first finished frame is what the compositor is
    // allowed to draw. Every moment before that is a window that is not the
    // player — winit's caption on a surface that has not painted, a host with
    // nothing in it — and showing any of it is what made one player look like
    // two applications opening.
    #[cfg(windows)]
    {
        let ui_w = ui.as_weak();
        let mut first = true;
        let trace_scroll = std::env::var_os("TURKOSTREAM_SCROLL_TRACE").as_deref() == Some("1".as_ref());
        if trace_scroll {
            ui.global::<Shell>().set_trace_scroll(true);
            ui.global::<Shell>().on_page_sample(bridge::catalog::scroll_trace::page_changed);
            ui.global::<Shell>().on_scroll_sample(bridge::catalog::scroll_trace::moved);
        }
        ui.window()
            .set_rendering_notifier(move |state, api| {
                liquid_glass::on_rendering_state(&state, api, &ui_w);
                if matches!(state, slint::RenderingState::AfterRendering) {
                    bridge::catalog::posters_after_render();
                    let was_first = std::mem::take(&mut first);
                    if was_first {
                        tracing::info!(ms = STARTED.get().map_or(0, |t| t.elapsed().as_millis() as u64), "perf: startup -> first frame");
                    }
                    if let Some(ui) = ui_w.upgrade() {
                        if trace_scroll { bridge::catalog::scroll_trace::rendered(ui.get_has_file()); }
                        if was_first {
                            // Slint 1.19 pre-renders this frame before the window is mapped, and
                            // Windows discards it: uncloaking now shows a black window. Reveal
                            // on the next frame, which is drawn into the mapped window.
                            ui.window().request_redraw();
                        } else {
                            if win::reveal(ui.window()) {
                                let _ = ui_w.upgrade_in_event_loop(|ui| {
                                    ui.set_entering(false);
                                });
                            }
                        }
                    }
                }
            })
            .map(|_| bridge::catalog::enable_frame_pump())
            .unwrap_or_else(|e| tracing::error!("no rendering notifier: {e}"));

        // And a floor under it. A renderer that never reports a frame would
        // otherwise leave the player running with no window at all, which is a
        // worse failure than the flicker this avoids.
        let ui_w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(1500), move || {
            if let Some(ui) = ui_w.upgrade() {
                win::reveal(ui.window());
                ui.set_entering(false);
            }
        });
    }

    slint::run_event_loop_until_quit()?;
    tracing::info!("perf: images {}", bridge::images::stats::summary());
    #[cfg(windows)]
    let _ = init_timer;

    // Snapshot final window bounds before flushing settings on exit so any
    // close path (title bar, Alt+F4, taskbar) persists exact geometry/mode.
    #[cfg(windows)]
    if let Some(p) = win::capture_placement() {
        let _ = app_at_exit.with(|s, _| {
            s.window = Some(p);
        });
    }

    // A slider released a fraction of a second before the window closed still
    // has its write sitting on a timer the event loop will never run again.
    bridge::persist::flush(&app_at_exit);

    // Quitting is the one way out that no mpv event announces: the playhead is
    // saved on END_FILE, on SHUTDOWN and every 30 seconds, and closing a playing
    // file fires none of them — so without this, reopening resumes up to half a
    // minute behind where the viewer actually stopped.
    if let Ok(mpv) = mpv_at_exit.get() {
        mpv::events::save_position(mpv, &app_at_exit);
    }

    // Close the sandboxed JVM engine (stdin EOF, bounded kill fallback)
    // before process::exit bypasses destructors.
    bridge::catalog::shutdown_on_exit();

    // Leave without unwinding.
    //
    // Slint's clipboard support runs a worker thread that sits in
    // `wl_display_read_events` on the Wayland connection. Returning from `main`
    // tears that connection down underneath it, and the thread faults on it
    // often enough to matter — a segfault on close, intermittent, which costs
    // the user a core dump written synchronously before the process can die.
    // Measured here: ~250ms to close cleanly against ~1.4s when it crashes, on a
    // 478 KB test clip. The dump scales with whatever mpv was holding, so a real
    // film makes that wait several seconds, which is what "closing hangs" was.
    //
    // There is nothing left worth releasing by hand: the settings are on disk
    // (above), and the kernel reclaims the rest better than the teardown does.
    std::process::exit(0);
}
