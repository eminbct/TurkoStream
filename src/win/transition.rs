//! Window transitions done by the compositor: a short-lived "ghost" window shows
//! DWM thumbnails of the host and the overlay and moves those, while the real
//! windows sit cloaked and take their new rectangle once.
//!
//! Resizing the real windows frame by frame relays out the whole interface and
//! rebuilds mpv's swapchain at every step. Here a frame costs one
//! `DwmUpdateThumbnailProperties` per window and is paced by `DwmFlush`, on a
//! thread that exists only for the length of the transition.
//!
//! The ghost thread never moves the real windows. It tells the host when the
//! animation is over, and the UI thread uncloaks and closes it by dropping
//! [`Ghost`].

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Once;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, RECT, TRUE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmRegisterThumbnail, DwmSetWindowAttribute, DwmUnregisterThumbnail,
    DwmUpdateThumbnailProperties, DWMWA_TRANSITIONS_FORCEDISABLED, DWM_THUMBNAIL_PROPERTIES,
    DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, IsIconic, PeekMessageW,
    PostMessageW, RegisterClassW, ShowWindow, MSG, PM_REMOVE, SW_SHOWNOACTIVATE, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, HTTRANSPARENT, IDC_ARROW, LoadCursorW, SetCursor, WM_NCHITTEST, WM_SETCURSOR,
};

pub(super) const MAXIMIZE: Duration = Duration::from_millis(220);
pub(super) const FULLSCREEN: Duration = Duration::from_millis(260);
pub(super) const MINIMIZE: Duration = Duration::from_millis(180);
pub(super) const RESTORE: Duration = Duration::from_millis(200);
/// No side waits longer than this for the other.
pub(super) const LIMIT: Duration = Duration::from_millis(600);
/// How long the UI thread waits for the ghost to be on screen.
const READY_TIMEOUT: Duration = Duration::from_millis(150);

/// Decelerating curve: fast out of the old rectangle, settling into the new one.
fn ease_out_quint(t: f64) -> f64 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(5)
}

fn lerp(a: i32, b: i32, t: f64) -> i32 {
    (f64::from(a) + f64::from(b - a) * t.clamp(0.0, 1.0)).round() as i32
}

fn lerp_rect(a: RECT, b: RECT, t: f64) -> RECT {
    RECT {
        left: lerp(a.left, b.left, t),
        top: lerp(a.top, b.top, t),
        right: lerp(a.right, b.right, t),
        bottom: lerp(a.bottom, b.bottom, t),
    }
}

/// Where a window shrinks to on its way to the taskbar, and grows from on its
/// way back: a fifth of its size, centred against the taskbar's edge (bottom
/// when the taskbar hides itself and the work area is the whole monitor).
pub(super) fn minimized_rect(from: RECT, monitor: RECT, work: RECT) -> RECT {
    let (w, h) = ((from.right - from.left) / 5, (from.bottom - from.top) / 5);
    let centre_x = (monitor.left + monitor.right - w) / 2;
    let centre_y = (monitor.top + monitor.bottom - h) / 2;
    let (x, y) = if work.top > monitor.top {
        (centre_x, work.top)
    } else if work.left > monitor.left {
        (work.left, centre_y)
    } else if work.right < monitor.right {
        (work.right - w, centre_y)
    } else {
        (centre_x, work.bottom - h)
    };
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// The ghost's rectangle: the monitor and one pixel past it (an exact match is
/// eligible for DWM's fullscreen optimization), grown to hold both ends.
pub(super) fn cover_rect(monitor: RECT, from: RECT, to: RECT) -> RECT {
    RECT {
        left: (monitor.left - 1).min(from.left).min(to.left),
        top: (monitor.top - 1).min(from.top).min(to.top),
        right: (monitor.right + 1).max(from.right).max(to.right),
        bottom: (monitor.bottom + 1).max(from.bottom).max(to.bottom),
    }
}

/// What the ghost needs to put itself on screen. Window handles travel as
/// `isize` because `HWND` is not `Send`.
pub(super) struct Spec {
    pub cover: RECT,
    /// Host, then overlay: registration order is the thumbnails' z-order.
    pub sources: [isize; 2],
    /// Screen rectangles the two thumbnails start in.
    pub from: [RECT; 2],
    pub from_opacity: u8,
    pub duration: Duration,
    /// Posted to the host (`sources[0]`) with `id` once the animation is over.
    pub message: u32,
    pub id: usize,
}

struct Go {
    to: [RECT; 2],
    opacity: u8,
}

/// The UI thread's end of a ghost on screen. Dropping it closes the ghost.
pub(super) struct Ghost(Sender<Go>);

impl Ghost {
    /// Put the ghost on screen at the starting rectangles. `None` if any window
    /// or DWM call failed, in which case nothing is left behind.
    pub(super) fn prepare(spec: Spec) -> Option<Self> {
        let (go_tx, go_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("window-ghost".into())
            .spawn(move || animate(&spec, &go_rx, &ready_tx))
            .ok()?;
        ready_rx.recv_timeout(READY_TIMEOUT).ok()?;
        Some(Self(go_tx))
    }

    /// Start moving towards `to`. The duration counts from here.
    pub(super) fn run(&self, to: [RECT; 2], opacity: u8) {
        let _ = self.0.send(Go { to, opacity });
    }
}

/// The ghost window and its thumbnails, owned by the thread that created them.
struct Surface {
    hwnd: HWND,
    origin: (i32, i32),
    thumbs: Vec<isize>,
}

unsafe extern "system" fn ghost_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the arguments are the ones Windows passed to this procedure.
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_SETCURSOR => {
            // SAFETY: shared system cursor on the ghost's own input queue.
            unsafe {
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(arrow));
                }
            }
            LRESULT(1)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

impl Surface {
    fn create(spec: &Spec) -> Option<Self> {
        static CLASS: Once = Once::new();
        let class = w!("TurkoStreamGhost");
        // SAFETY: standard registration and creation with 'static strings; every
        // handle passed to DWM is checked by DWM itself.
        unsafe {
            let hinst = HINSTANCE(GetModuleHandleW(None).ok()?.0);
            CLASS.call_once(|| {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(ghost_proc),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hInstance: hinst,
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassW(&raw const wc);
            });
            let r = spec.cover;
            // No redirection bitmap: the window has no surface of its own, so
            // only the thumbnails reach the screen.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                class,
                None,
                WS_POPUP,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                None,
                None,
                Some(hinst),
                None,
            )
            .ok()?;
            let mut surface = Self { hwnd, origin: (r.left, r.top), thumbs: Vec::with_capacity(2) };
            let off: BOOL = TRUE;
            DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, (&raw const off).cast(), size_of::<BOOL>() as u32).ok()?;
            for source in spec.sources {
                surface.thumbs.push(DwmRegisterThumbnail(hwnd, HWND(source as *mut core::ffi::c_void)).ok()?);
            }
            if !surface.draw(spec.from, spec.from_opacity) {
                return None;
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            pump();
            DwmFlush().ok()?;
            Some(surface)
        }
    }

    fn draw(&self, rects: [RECT; 2], opacity: u8) -> bool {
        let (ox, oy) = self.origin;
        self.thumbs.iter().zip(rects).all(|(&id, r)| {
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT { left: r.left - ox, top: r.top - oy, right: r.right - ox, bottom: r.bottom - oy },
                opacity,
                fVisible: TRUE,
                fSourceClientAreaOnly: TRUE,
                ..Default::default()
            };
            // SAFETY: `id` is registered to this window and `props` is live.
            unsafe { DwmUpdateThumbnailProperties(id, &raw const props) }.is_ok()
        })
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: the thumbnails and the window belong to this thread.
        unsafe {
            for &id in &self.thumbs {
                let _ = DwmUnregisterThumbnail(id);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Keep the ghost thread's queue empty, so nothing that broadcasts waits on it.
fn pump() {
    let mut msg = MSG::default();
    // SAFETY: `msg` is a live stack local; only this thread's queue is drained.
    unsafe {
        while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&raw const msg);
        }
    }
}

/// Let the compositor draw what was just uncloaked before the ghost goes.
fn settle() {
    // SAFETY: no arguments; a failure only means there is nothing to wait for.
    for _ in 0..2 {
        pump();
        unsafe { let _ = DwmFlush(); }
    }
    pump();
}

fn wait_pumping<T>(rx: &Receiver<T>, limit: Duration, mut dispatch: impl FnMut()) -> Result<T, RecvTimeoutError> {
    let end = Instant::now() + limit;
    loop {
        dispatch();
        let left = end.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left.min(Duration::from_millis(4))) {
            Err(RecvTimeoutError::Timeout) if Instant::now() < end => continue,
            result => return result,
        }
    }
}

fn animate(spec: &Spec, go: &Receiver<Go>, ready: &Sender<()>) {
    let Some(surface) = Surface::create(spec) else { return };
    if ready.send(()).is_err() {
        return;
    }
    let Ok(Go { to, opacity }) = wait_pumping(go, LIMIT, pump) else { return };
    let started = Instant::now();
    loop {
        if matches!(go.try_recv(), Err(TryRecvError::Disconnected)) {
            settle();
            return;
        }
        let t = (started.elapsed().as_secs_f64() / spec.duration.as_secs_f64()).min(1.0);
        let eased = ease_out_quint(t);
        let rects = [lerp_rect(spec.from[0], to[0], eased), lerp_rect(spec.from[1], to[1], eased)];
        // The fade is linear: on the decelerating curve it would be over within
        // the first third of the movement.
        let alpha = lerp(i32::from(spec.from_opacity), i32::from(opacity), t) as u8;
        // SAFETY: no arguments.
        if !surface.draw(rects, alpha) || unsafe { DwmFlush() }.is_err() || t >= 1.0 {
            break;
        }
        pump();
    }
    let host = HWND(spec.sources[0] as *mut core::ffi::c_void);
    // SAFETY: a message with no borrowed data, to a window of this process.
    let _ = unsafe { PostMessageW(Some(host), spec.message, WPARAM(spec.id), LPARAM(0)) };
    if matches!(wait_pumping(go, LIMIT, pump), Err(RecvTimeoutError::Timeout)) {
        // The UI thread never answered. Nothing may stay cloaked, so it is
        // undone from here before the ghost goes.
        tracing::warn!("window: transition was not finished, uncloaking");
        super::windows::set_cloaked(host, false);
        // SAFETY: IsIconic only reads.
        if !unsafe { IsIconic(host) }.as_bool() {
            super::windows::set_cloaked(HWND(spec.sources[1] as *mut core::ffi::c_void), false);
        }
    }
    settle();
}

#[cfg(test)]
mod tests {
    use super::{cover_rect, ease_out_quint, lerp_rect, minimized_rect, RECT};

    #[test]
    fn wait_dispatches_until_go_and_detects_disconnect() {
        let (tx, rx) = super::mpsc::channel();
        let mut calls = 0;
        let got = super::wait_pumping(&rx, super::LIMIT, || {
            calls += 1;
            if calls == 2 { tx.send(7).unwrap(); }
        });
        assert_eq!(got, Ok(7));
        drop(tx);
        assert_eq!(super::wait_pumping(&rx, super::LIMIT, || {}), Err(super::RecvTimeoutError::Disconnected));
    }

    const MONITOR: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };

    #[test]
    fn easing_decelerates_and_rects_move_monotonically_to_the_target() {
        assert_eq!(ease_out_quint(-1.0), 0.0);
        assert_eq!(ease_out_quint(0.0), 0.0);
        assert_eq!(ease_out_quint(1.0), 1.0);
        assert_eq!(ease_out_quint(2.0), 1.0);
        assert!(ease_out_quint(0.5) > 0.9);

        let a = RECT { left: 200, top: 120, right: 1400, bottom: 860 };
        let b = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert_eq!(lerp_rect(a, b, 0.0), a);
        assert_eq!(lerp_rect(a, b, 1.0), b);

        let (mut prev, mut step_before) = (a, i32::MAX);
        for step in 1..=10 {
            let cur = lerp_rect(a, b, ease_out_quint(f64::from(step) / 10.0));
            assert!(cur.left <= prev.left && cur.left >= b.left);
            assert!(cur.top <= prev.top && cur.top >= b.top);
            assert!(cur.right >= prev.right && cur.right <= b.right);
            assert!(cur.bottom >= prev.bottom && cur.bottom <= b.bottom);
            // Each tenth covers no more ground than the one before (±1 px of rounding).
            let moved = cur.right - prev.right;
            assert!(moved <= step_before.saturating_add(1));
            (prev, step_before) = (cur, moved);
        }
        assert_eq!(prev, b);
    }

    #[test]
    fn minimized_rect_sits_against_the_taskbar_edge() {
        let from = RECT { left: 100, top: 100, right: 1100, bottom: 700 };
        let at = |work: RECT| minimized_rect(from, MONITOR, work);
        assert_eq!(at(RECT { bottom: 1032, ..MONITOR }), RECT { left: 860, top: 912, right: 1060, bottom: 1032 });
        // Auto-hidden taskbar: the work area is the monitor.
        assert_eq!(at(MONITOR), RECT { left: 860, top: 960, right: 1060, bottom: 1080 });
        assert_eq!(at(RECT { top: 48, ..MONITOR }), RECT { left: 860, top: 48, right: 1060, bottom: 168 });
        assert_eq!(at(RECT { left: 60, ..MONITOR }), RECT { left: 60, top: 480, right: 260, bottom: 600 });
        assert_eq!(at(RECT { right: 1860, ..MONITOR }), RECT { left: 1660, top: 480, right: 1860, bottom: 600 });
    }

    #[test]
    fn ghost_overhangs_the_monitor_and_holds_both_ends() {
        let inside = RECT { left: 10, top: 10, right: 500, bottom: 400 };
        assert_eq!(cover_rect(MONITOR, inside, MONITOR), RECT { left: -1, top: -1, right: 1921, bottom: 1081 });
        let straddling = RECT { left: -300, top: 10, right: 500, bottom: 1200 };
        assert_eq!(cover_rect(MONITOR, straddling, inside), RECT { left: -300, top: -1, right: 1921, bottom: 1200 });
    }
}
