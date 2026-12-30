//! Unix implementation of the window chrome described in the parent module.
//!
//! Where the Windows side reaches for Win32, this asks winit — which already
//! owns the frameless window, hands the move loop to the compositor and
//! delivers file drops as ordinary events. That is why this file is a fraction
//! of its Win32 counterpart: most of what Win32 needed by hand is one call here.
//!
//! Window state (fullscreen, maximize, minimize) goes through Slint's own API,
//! which covers all three, so winit is reached for only what Slint does not
//! expose: file drops, window level, the title-bar drag and cursor visibility.
//!
//! Every entry point is a no-op before the native window exists, which winit
//! reports by handing back `None`.

use std::cell::{Cell, RefCell};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use winit::window::WindowLevel;

thread_local! {
    static DROP_HANDLER: RefCell<Option<Box<dyn Fn(String)>>> = const { RefCell::new(None) };
    /// How much larger than the desktop's own density to draw — see
    /// `crate::appearance`.
    static ZOOM: Cell<f32> = const { Cell::new(1.0) };
    /// The scale factor the backend last chose from the display, which the zoom
    /// multiplies. Zero until the first winit event says what it is.
    static BACKEND_SCALE: Cell<f32> = const { Cell::new(0.0) };
    /// The zoom the window's current pixel size already includes. It was
    /// created unzoomed, so 1 until the first one lands.
    static SIZED_FOR: Cell<f32> = const { Cell::new(1.0) };
    /// When the screen cut a grown window short: the size it was cut to, and
    /// the size it would have had. Scaling back down from the cut size instead
    /// would leave the window smaller than it started.
    static CUT: Cell<Option<(u32, u32, f32, f32)>> = const { Cell::new(None) };
    /// Where the pointer last was over the window, in device pixels.
    static POINTER: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
    /// A title-bar drag was handed to the compositor, and the button Slint saw
    /// go down will never be seen coming up — see `start_drag`.
    static DRAG_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Register a callback for files dropped onto the window (set from `main`).
pub fn set_drop_handler(f: impl Fn(String) + 'static) {
    DROP_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// No-op on Unix; maximize transitions belong to the compositor there.
pub fn set_reduce_motion(_reduced: bool) {}

/// Whether this window is a Wayland surface rather than an X11 one.
///
/// It decides one thing: whether a raise request can be honoured. Wayland gives
/// a client no way to place itself above others — stacking belongs to the
/// compositor — so `set_window_level` is silently ignored there. Asking the
/// handle is exact, and beats reading `WAYLAND_DISPLAY`, which says what the
/// session offers rather than what this window actually got.
fn is_wayland(win: &slint::Window) -> bool {
    let slint_handle = win.window_handle();
    slint_handle
        .window_handle()
        .is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)))
}

/// Install the window's winit event filter: file drops, the text zoom, and the
/// button a drag leaves held.
///
/// Both in one because a window has one filter, and a second call replaces the
/// first. And before `show`, which is allowed — the filter lives on the window
/// adapter, which exists from `MainWindow::new` — so that it is in place for
/// the very first event. Every event, `RedrawRequested` included, passes
/// through here before the backend acts on it, which is what lets the zoom be
/// applied ahead of the frame that would otherwise have been drawn without it.
///
/// Nothing else is hooked: the frame, the icon and the drag loop already belong
/// to winit and the compositor.
pub fn install_event_filter(ui: &slint::Window) {
    ui.on_winit_window_event(|win, event| {
        use winit::event::WindowEvent;

        follow_backend_scale(win);
        if DRAG_HELD.with(Cell::take) {
            release_held_button(win);
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                POINTER.with(|p| p.set((position.x, position.y)));
            }
            WindowEvent::DroppedFile(path) => {
                let path = path.to_string_lossy().into_owned();
                DROP_HANDLER.with(|h| {
                    if let Some(f) = h.borrow().as_ref() {
                        f(path);
                    }
                });
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

/// Draw the window `zoom` times larger than the desktop's own density asks —
/// text, rows, icons and gaps together.
///
/// Through the scale factor rather than the type sizes, because it is the one
/// thing every length in the layout is already multiplied by: enlarging the
/// text alone would set it in rows measured for the old size, while this keeps
/// every proportion the layout was drawn with and stays sharp, the renderer
/// working at the device pixels it is given.
pub fn set_text_zoom(win: &slint::Window, zoom: f32) {
    ZOOM.with(|z| z.set(zoom));
    if BACKEND_SCALE.with(Cell::get) > 0.0 {
        apply_scale(win);
    }
}

/// Notice the backend setting a scale of its own — at startup, on moving to a
/// screen of another density — and multiply it. Otherwise one float compare.
///
/// Whatever this module last gave the window is the backend's factor times the
/// zoom, so any other value found there is the backend's own, and the new one
/// to multiply. Zero before the first event, which no window reports.
fn follow_backend_scale(win: &slint::Window) {
    let found = win.scale_factor();
    let given = BACKEND_SCALE.with(Cell::get) * ZOOM.with(Cell::get);
    if (found - given).abs() > f32::EPSILON {
        BACKEND_SCALE.with(|b| b.set(found));
        apply_scale(win);
    }
}

fn apply_scale(win: &slint::Window) {
    use slint::platform::WindowEvent;

    let zoom = ZOOM.with(Cell::get);
    let scale_factor = BACKEND_SCALE.with(Cell::get) * zoom;
    // How much the window has to grow for the zoom it is not yet sized for.
    // Only a change of zoom grows it: when the backend moves to a new density
    // it resizes the window itself, keeping winit's logical size — and that is
    // measured off the pixels, so the zoom they were grown by comes along with
    // them. Growing again there applied the zoom twice.
    let grow = zoom / SIZED_FOR.with(Cell::get);
    SIZED_FOR.with(|s| s.set(zoom));
    if (scale_factor - win.scale_factor()).abs() <= f32::EPSILON {
        return;
    }
    let dispatch = |event| {
        if let Err(e) = win.try_dispatch_event(event) {
            tracing::warn!(error = %e, "could not rescale the window");
        }
    };
    dispatch(WindowEvent::ScaleFactorChanged { scale_factor });

    // The window grows with its content, the way it does on a denser screen:
    // the layout's sizes are logical ones — the panels' heights above all,
    // measured against the default window — and holding the device pixels
    // instead hands it fewer of them. At the 1.22 GNOME asks for, the default
    // window came out 733 by 412, and the subtitle panel and the speed list
    // both ran off its top.
    //
    // Maximized or fullscreen, the size belongs to the compositor: there the
    // pixels stay and the layout reflows into what they now hold.
    //
    // Never past the screen it is on: "Large Text" at 1.5 took the default
    // window to 2738 pixels across a 2560 one. Capped there, the layout
    // reflows into what fits, which is still the better failure.
    let size = win.size();
    let size = if (grow - 1.0).abs() > f32::EPSILON && !win.is_maximized() && !win.is_fullscreen() {
        let screen = win
            .with_winit_window(|w| w.current_monitor().map(|m| m.size()))
            .flatten()
            .map_or((u32::MAX, u32::MAX), |m| (m.width, m.height));
        // From the size it would have had, where a cut is what it is showing.
        let (w, h) = match CUT.with(Cell::take) {
            Some((cw, ch, w, h)) if (cw, ch) == (size.width, size.height) => (w, h),
            _ => (size.width as f32, size.height as f32),
        };
        let (w, h) = (w * grow, h * grow);
        let grown = slint::PhysicalSize::new(
            (w.round() as u32).min(screen.0),
            (h.round() as u32).min(screen.1),
        );
        if (grown.width, grown.height) != (w.round() as u32, h.round() as u32) {
            CUT.with(|c| c.set(Some((grown.width, grown.height, w, h))));
        }
        win.set_size(grown);
        grown
    } else {
        size
    };
    dispatch(WindowEvent::Resized { size: size.to_logical(scale_factor) });
}

/// Hide winit's frame before the compositor's size for the restored window is
/// read, so that none of it is taken for a title bar.
///
/// Slint turns winit's decorations on while the window is fullscreen, and off
/// only once it has left: the frame is still there when that size arrives, and
/// winit subtracts the frame's title bar from it. Hiding the frame afterwards
/// keeps what is left, so every round trip took 35 pixels off the window.
///
/// Twice, because Slint applies its choice twice: at once, and again from a
/// timer at the start of the next loop iteration, after this has run. The
/// second hide is posted to that same iteration, whose user events come after
/// its timers and before the compositor is read again.
fn drop_frame_for_restore(win: &slint::Window) {
    use futures_util::FutureExt;

    let Some(Ok(w)) = win.winit_window().now_or_never() else {
        return;
    };
    w.set_decorations(false);
    let _ = slint::invoke_from_event_loop(move || w.set_decorations(false));
}

/// Toggle borderless fullscreen. Returns the new state.
pub fn toggle_fullscreen(win: &slint::Window) -> bool {
    let on = !win.is_fullscreen();
    win.set_fullscreen(on);
    if !on {
        drop_frame_for_restore(win);
    }
    on
}

/// Toggle maximize. No-op while fullscreen, matching the Windows behaviour —
/// otherwise leaving fullscreen would restore to a state the user never chose.
pub fn toggle_maximize(win: &slint::Window) {
    if win.is_fullscreen() {
        return;
    }
    win.set_maximized(!win.is_maximized());
}

/// Pin the window above the others, reporting whether that actually happened.
///
/// On X11 it does. On Wayland no protocol lets a client raise itself, so the
/// request is refused up front rather than being passed to a call that would
/// swallow it — the caller needs the truth to avoid showing a toggle that is on
/// while nothing changed.
pub fn set_always_on_top(win: &slint::Window, enabled: bool) -> bool {
    if is_wayland(win) {
        return false;
    }
    let level = if enabled { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
    win.with_winit_window(|w| w.set_window_level(level)).is_some()
}

/// Begin a window move from the title bar. winit hands this to the compositor,
/// which runs its own move loop.
///
/// That loop keeps the button's release for itself, the way the Win32 one does:
/// the window only sees the pointer leave. Slint then still has the button down
/// on the title bar, treats every later press as part of that gesture, and the
/// whole interface goes dead — no hover, no clicks — until the app restarts.
/// So the release is supplied here, on the next event: not now, from inside the
/// press Slint is still dispatching.
pub fn start_drag(win: &slint::Window) {
    if win.is_fullscreen() || win.is_maximized() {
        return;
    }
    // A compositor may refuse the request (no active pointer grab, say). That is
    // the drag not starting, which is already what the user sees, and the real
    // release still arrives.
    if win.with_winit_window(|w| w.drag_window().is_ok()) == Some(true) {
        DRAG_HELD.with(|d| d.set(true));
    }
}

/// Let go of the left button at the pointer, the one a drag left held.
fn release_held_button(win: &slint::Window) {
    let (x, y) = POINTER.with(Cell::get);
    let position = slint::PhysicalPosition::new(x as i32, y as i32).to_logical(win.scale_factor());
    let event = slint::platform::WindowEvent::PointerReleased {
        position,
        button: slint::platform::PointerEventButton::Left,
    };
    if let Err(e) = win.try_dispatch_event(event) {
        tracing::warn!(error = %e, "could not release the dragged button");
    }
}

pub fn minimize(win: &slint::Window) {
    win.set_minimized(true);
}

/// Show or hide the pointer over the window (used by the fullscreen idle
/// auto-hide). Unlike Slint's reactive `mouse-cursor`, this takes effect
/// immediately even while the pointer is stationary.
pub fn set_cursor_hidden(win: &slint::Window, hidden: bool) {
    let _ = win.with_winit_window(|w| w.set_cursor_visible(!hidden));
}
