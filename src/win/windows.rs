//! Windows implementation of the window chrome described in the parent module:
//! app icon, drag-and-drop (WM_DROPFILES), fullscreen / maximize /
//! always-on-top / minimize, and the frameless chrome.
//!
//! All of it goes through Win32 rather than winit, because the non-client frame
//! has to be suppressed by a WndProc subclass — winit's femtovg backend
//! re-decorates the window on activation, and a native caption flashes in.
//!
//! Three windows, not one: a host, mpv's video child inside it, and Slint's
//! window as a top-level owned by the host. `create_host` says why that shape
//! and no other.
//!
//! Neither of this player's windows carries a native frame, and neither carries
//! `WS_CAPTION` — refusing to lay one out or paint one is not enough, because
//! the compositor draws a window from its style on the way back from the
//! taskbar. What the host keeps is what it has to be: the taskbar button, the
//! icon, and a sizing border.
//!
//! The chrome therefore acts on the HOST, not on the window it is handed. The
//! `slint::Window` parameter stays in every signature because the Unix side
//! does read it and the parent module publishes one API for both; here it is
//! the host that gets moved, resized and pinned, and the overlay follows.
//!
//! The window state that has no Win32 query (`WIN_STATE`, the pre-fullscreen
//! rect) stays in statics here.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use super::transition;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    BOOL, FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, TRUE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetCompositionTimingInfo, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_DEFAULT,
    DWMWA_COLOR_NONE, DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWM_TIMING_INFO,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplaySettingsW, GetMonitorInfoW, GetStockObject, MonitorFromRect,
    MonitorFromWindow, RedrawWindow, ScreenToClient, BLACK_BRUSH, DEVMODEW,
    ENUM_CURRENT_SETTINGS, HBRUSH, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
    RDW_INVALIDATE, RDW_NOERASE, RDW_UPDATENOW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_F11, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, CallWindowProcW, CreateWindowExW, DefWindowProcW, DeferWindowPos,
    EndDeferWindowPos, GetClientRect, GetCursorPos,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, LoadImageW, PostMessageW, RegisterClassW,
    SendMessageW, SetClassLongPtrW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
    GetCursor, GetForegroundWindow, IsChild, WindowFromPoint, IDC_ARROW, HTCLIENT, WM_ACTIVATEAPP,
    ShowWindow, CW_USEDEFAULT, GCLP_HBRBACKGROUND, GCLP_HICON, GCLP_HICONSM, GWLP_WNDPROC, GWL_STYLE, HTCAPTION,
    HWND_NOTOPMOST, HWND_TOPMOST, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, SM_CXICON, SM_CXSMICON,
    WINDOW_EX_STYLE,
    SM_CYICON, SM_CYSMICON, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    GetWindow, GW_CHILD, GW_HWNDNEXT, GW_HWNDPREV, WM_MOVE, SW_HIDE, SW_MINIMIZE, SW_SHOWNORMAL, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_DROPFILES, WM_EXITSIZEMOVE, WM_KEYDOWN, WM_LBUTTONUP, WM_NCACTIVATE,
    WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE, WM_NCLBUTTONDOWN,
    WM_NCPAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SETFOCUS, WM_SYSKEYDOWN,
    IsIconic, IsWindowVisible, KillTimer, SetTimer, SIZE_MINIMIZED, WM_QUERYOPEN, WM_SYSCOMMAND, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, WM_SETTINGCHANGE, WM_SIZE, WM_TIMER,
    WM_GETMINMAXINFO, WM_WINDOWPOSCHANGED, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT,
    HTTOP, HTTOPLEFT, MINMAXINFO,
    HTTOPRIGHT, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, LoadCursorW, SetCursor,
    WNDCLASSW,
    WS_CAPTION, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

type WndProcFn = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

static ORIG_WNDPROC: AtomicIsize = AtomicIsize::new(0);

const BEGIN_CAPTION_DRAG: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
const FOLLOW_OVERLAY: u32 = BEGIN_CAPTION_DRAG + 1;
/// The ghost has finished animating; wParam is the transition it belongs to.
const TRANSITION_DONE: u32 = FOLLOW_OVERLAY + 1;

// Window state: 0 = normal, 1 = maximized (work area), 2 = fullscreen (monitor).
const NORMAL: u8 = 0;
const MAXIMIZED: u8 = 1;
const FULLSCREEN: u8 = 2;
static WIN_STATE: AtomicU8 = AtomicU8::new(NORMAL);
/// Remembered display state before entering fullscreen (NORMAL vs MAXIMIZED),
/// so `Maximized -> Fullscreen -> Exit Fullscreen` restores MAXIMIZED cleanly.
static PRE_FS_STATE: AtomicU8 = AtomicU8::new(NORMAL);
static ALWAYS_ON_TOP: AtomicBool = AtomicBool::new(false);
static SAVED_RECT: Mutex<Option<RECT>> = Mutex::new(None);
/// Set once the player has been put on screen, so the first finished frame
/// reveals it and every frame after that costs nothing.
static REVEALED: AtomicBool = AtomicBool::new(false);
/// True while the fullscreen overlay HWND is cloaked so DWM can promote mpv's
/// D3D11 swapchain directly to MPO / Independent Flip with zero overlay blending.
static OVERLAY_BYPASS: AtomicBool = AtomicBool::new(false);
static REDUCE_MOTION: AtomicBool = AtomicBool::new(false);
/// Set when the player is about to come back from the taskbar with both windows
/// cloaked, so the first finished frame grows it back instead of popping it up.
static RESTORE_PENDING: AtomicBool = AtomicBool::new(false);
/// An overlay bypass asked for while a transition owned the cloak.
static BYPASS_PENDING: AtomicBool = AtomicBool::new(false);
static TRANSITION_ID: AtomicUsize = AtomicUsize::new(0);
static BYPASS_CURSOR_X: AtomicI32 = AtomicI32::new(0);
static BYPASS_CURSOR_Y: AtomicI32 = AtomicI32::new(0);

/// Input that arrived on the host window while the fullscreen overlay was
/// cloaked for DirectFlip/MPO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayWake {
    Move,
    LeftClick,
    DoubleClick,
    RightClick(i32, i32),
    Wheel(i16),
}

fn caption_edge(y: i32, dpi: u32) -> bool {
    y >= 0 && i64::from(y) * 96 < 8 * i64::from(dpi.max(96))
}

// The first press over a cloaked overlay belongs to mpv's child. Replay it on
// the persistent Slint caption so the same drag threshold and double-click
// tracking apply across the wake. Never turn this press into a pause.
fn wake_caption(host: HWND, mut pt: POINT, double: bool) -> bool {
    // SAFETY: the host is processing WM_SETCURSOR on the UI thread.
    unsafe {
        if !ScreenToClient(host, &raw mut pt).as_bool() || !caption_edge(pt.y, GetDpiForWindow(host)) {
            return false;
        }
        if exit_overlay_bypass() {
            emit_wake(OverlayWake::Move);
            if double {
                toggle_host_maximize(host);
            } else {
                let raw = OVERLAY.load(Ordering::Relaxed);
                if raw != 0 {
                    let ui = HWND(raw as _);
                    // Fullscreen overlay overhangs the client by one physical pixel.
                    let lp = LPARAM((((pt.y + 1) << 16) | ((pt.x + 1) & 0xffff)) as isize);
                    let _ = PostMessageW(Some(ui), WM_MOUSEMOVE, WPARAM(0), lp);
                    if PostMessageW(Some(ui), WM_LBUTTONDOWN, WPARAM(1), lp).is_ok() {
                        // Keep the real move/up on this HWND even on a quick release.
                        let _ = SetCapture(ui);
                    }
                }
            }
        }
    }
    true
}

fn should_wake_move(bx: i32, by: i32, x: i32, y: i32) -> bool {
    (x - bx).abs() >= 2 || (y - by).abs() >= 2
}

/// Where the overlay waits until there is a frame to show. Far outside any
/// arrangement of real monitors — it is the corner Windows itself parks
/// minimized windows in.
const OFFSCREEN: i32 = -32000;

/// The two undocumented messages Windows uses to draw a window's themed
/// border, and the reason a frameless window can still end up wearing one.
///
/// `WM_NCCALCSIZE` and `WM_NCPAINT` cover the painting a window asks for.
/// These two are painting the *system* does to it, and they arrive on paths
/// that do not consult either — most visibly on the way back from the taskbar,
/// where they drew a white border and a row of classic caption buttons over the
/// interface for a frame or two. Blocking them is what every custom-chrome
/// Win32 app ends up doing; the canonical borderless-window implementation
/// blocks them with the note that they "are sent to draw themed window borders"
/// and must be stopped "to prevent drawing borders over the client area".
const WM_NCUAHDRAWCAPTION: u32 = 0x00AE;
const WM_NCUAHDRAWFRAME: u32 = 0x00AF;

/// Identifies the one Win32 timer this window sets: the floor under the
/// renderer after a restore, so the interface cannot stay cloaked forever if no
/// frame follows.
const UNCLOAK_TIMER: usize = 1;
/// Watchdog for a transition whose completion message never arrived.
const TRANSITION_TIMER: usize = 2;

/// Both windows cloaked for the length of a transition. Dropping it gives them
/// back, on every path out — except that a minimized player keeps its overlay
/// cloaked until `reveal`, as it always does.
struct CloakGuard {
    host: HWND,
    overlay: HWND,
}

impl CloakGuard {
    fn new(host: HWND, overlay: HWND) -> Option<Self> {
        // Built first, so a half-done pair is undone by the drop below.
        let guard = Self { host, overlay };
        (set_cloaked(host, true) && set_cloaked(overlay, true)).then_some(guard)
    }
}

impl Drop for CloakGuard {
    fn drop(&mut self) {
        set_cloaked(self.host, false);
        // Said either way: measured, giving the host back also gave back the
        // overlay it owns, which a minimized player must keep hidden.
        let shown = REVEALED.load(Ordering::Relaxed) && !minimized(self.host);
        set_cloaked(self.overlay, !shown);
    }
}

struct Transition {
    id: usize,
    /// The host is minimized once the ghost has shrunk away.
    minimizes: bool,
    // Declared before the ghost: the windows are back before it closes.
    _cloak: CloakGuard,
    ghost: transition::Ghost,
}

thread_local! {
    // The idle request can survive Alt+Tab. Only undo a shape we cleared.
    static CURSOR_HIDDEN: Cell<bool> = const { Cell::new(false) };
    static CURSOR_CLEARED: Cell<bool> = const { Cell::new(false) };
    static TRANSITION: RefCell<Option<Transition>> = const { RefCell::new(None) };
    static THEME_HANDLER: RefCell<Option<Box<dyn Fn(bool)>>> = const { RefCell::new(None) };
    static DROP_HANDLER: RefCell<Option<Box<dyn Fn(String)>>> = const { RefCell::new(None) };
    static WAKE_HANDLER: RefCell<Option<Box<dyn Fn(OverlayWake)>>> = const { RefCell::new(None) };
    static EDGE_HANDLER: RefCell<Option<Box<dyn Fn(i32, u32)>>> = const { RefCell::new(None) };
    static F11_HANDLER: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static STATE_HANDLER: RefCell<Option<Box<dyn Fn(bool, bool)>>> = const { RefCell::new(None) };
    static PLACEMENT_HANDLER: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// First-launch default size when no saved geometry exists (proportional desktop size).
const DEFAULT_LOGICAL_WIDTH: i32 = 1220;
const DEFAULT_LOGICAL_HEIGHT: i32 = 740;

/// The smallest the host may be dragged, in the logical pixels the UI is laid
/// out in. Must equal `MainWindow`'s `min-width`/`min-height` in
/// `ui/app.slint`: the overlay is sized from the host, so anything the host
/// accepts the layout has to survive.
///
/// Nothing enforced this before. winit holds the overlay to its minimum only
/// for resizes it performs itself, and the overlay is placed by hand here — so
/// the host could be dragged down to a couple of hundred pixels and the layout
/// went with it, overflowing and taking the right-hand end of the control bar
/// off the window. Fullscreen was the last button on that end.
const MIN_LOGICAL_WIDTH: i32 = 640;
const MIN_LOGICAL_HEIGHT: i32 = 360;

/// The brush the host is erased with. A stock object, so it is never freed and
/// costs nothing to ask for repeatedly.
///
/// Black because that is what the app itself shows with no file loaded, and
/// because it is the right colour behind video: the host is only ever seen for
/// the instant the overlay has not caught up, and black against a letterbox is
/// nothing to see.
fn black_brush() -> HBRUSH {
    // SAFETY: stock objects are process-wide and outlive every window.
    HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0)
}

/// The messages that have to be refused for a window to carry no native frame,
/// and the answer to give them. `None` means this is not one of them.
///
/// Both of this player's windows need the same refusals, which is why they are
/// here rather than written twice:
///   • `WM_NCCALCSIZE` with a non-zero wParam → 0: the client area covers the
///     whole window, so there is no frame to lay out.
///   • `WM_NCPAINT` → 0: never paint the frame the window asks to paint.
///   • The two UAH messages → 0: never paint the frame the *system* paints by
///     itself, which the two above do not cover.
///
/// `WM_NCACTIVATE` belongs with these and is not here: it has to be answered by
/// chaining to default handling with an lParam of -1, and the two windows chain
/// to different procedures.
const fn frameless_reply(msg: u32, w: WPARAM) -> Option<LRESULT> {
    match msg {
        WM_NCCALCSIZE if w.0 != 0 => Some(LRESULT(0)),
        WM_NCPAINT | WM_NCUAHDRAWCAPTION | WM_NCUAHDRAWFRAME => Some(LRESULT(0)),
        _ => None,
    }
}

/// Monitor the host was last on (`HMONITOR` as isize; 0 = unknown).
static HOST_MONITOR: AtomicIsize = AtomicIsize::new(0);

/// The host moved to another monitor: tell mpv's child window.
///
/// mpv re-reads the display (`display-fps`, the monitor Motion and
/// interpolation are planned for) in its `WM_MOVE` handler, but a child
/// window does not get `WM_MOVE` when its parent moves — its position in the
/// parent is unchanged. Measured: dragging the window from the 165 Hz to the
/// 240 Hz monitor left `display-fps` at 165 for the rest of the file. A
/// `WM_MOVE` carrying the child's unchanged client position makes mpv look
/// again; posted only when the monitor actually changed, so no polling.
fn notify_children_on_monitor_change(host: HWND) {
    // SAFETY: `host` is the live host window this wndproc is running for.
    let mon = unsafe { MonitorFromWindow(host, MONITOR_DEFAULTTONEAREST) }.0 as isize;
    let prev = HOST_MONITOR.swap(mon, Ordering::Relaxed);
    if prev == 0 || prev == mon {
        return;
    }
    // SAFETY: plain window-tree walk of our own host's children; each handle
    // is only queried and posted to, never dereferenced.
    unsafe {
        let mut child = GetWindow(host, GW_CHILD).unwrap_or_default();
        while !child.is_invalid() {
            let mut r = RECT::default();
            if GetWindowRect(child, &raw mut r).is_ok() {
                let mut pt = POINT { x: r.left, y: r.top };
                let _ = ScreenToClient(host, &raw mut pt);
                let lp = ((pt.y as u32 & 0xFFFF) << 16) | (pt.x as u32 & 0xFFFF);
                let _ = PostMessageW(Some(child), WM_MOVE, WPARAM(0), LPARAM(lp as isize));
            }
            child = GetWindow(child, GW_HWNDNEXT).unwrap_or_default();
        }
    }
    tracing::info!("window: monitor changed, display re-read requested");
}

#[derive(Debug, PartialEq, Eq)]
enum SizeCommand {
    Default,
    Ignore,
    Toggle,
    Restore,
    Minimize,
}

/// What a `WM_SYSCOMMAND` means for a window that keeps its own size state.
/// The low four bits of the command belong to the system.
fn system_size_command(command: usize, state: u8, iconic: bool) -> SizeCommand {
    match (command as u32 & 0xFFF0, iconic) {
        (SC_MINIMIZE, false) => SizeCommand::Minimize,
        (SC_MAXIMIZE, true) => SizeCommand::Restore,
        (SC_MAXIMIZE, false) if state == NORMAL => SizeCommand::Toggle,
        (SC_MAXIMIZE, false) => SizeCommand::Ignore,
        (SC_RESTORE, false) if state == MAXIMIZED => SizeCommand::Toggle,
        _ => SizeCommand::Default,
    }
}

/// The host's own message handling: the frameless chrome, dropped files, and
/// keeping the overlay glued on top through every move and resize.
///
/// mpv's child needs nothing from here — libmpv resizes it to cover the parent
/// by itself, which is exactly the behaviour its `--wid` documentation promises.
unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if let Some(reply) = frameless_reply(msg, w) {
        return reply;
    }
    match msg {
        FOLLOW_OVERLAY => {
            let raw = OVERLAY.load(Ordering::Relaxed);
            if raw != 0 && !minimized(hwnd) {
                follow_overlay_monitor(hwnd, HWND(raw as *mut core::ffi::c_void));
            }
            return LRESULT(0);
        }
        TRANSITION_DONE => {
            if TRANSITION.with(|slot| slot.borrow().as_ref().is_some_and(|t| t.id == w.0)) {
                finish_transition(true);
            }
            return LRESULT(0);
        }
        BEGIN_CAPTION_DRAG => {
            // A quick release may already have ended the gesture.
            // SAFETY: query this UI thread's input queue.
            if unsafe { GetKeyState(i32::from(VK_LBUTTON.0)) } < 0 {
                begin_caption_drag(hwnd);
            }
            return LRESULT(0);
        }
        WM_NCACTIVATE => {
            // SAFETY: standard default handling; -1 suppresses the NC repaint.
            return unsafe { DefWindowProcW(hwnd, msg, w, LPARAM(-1)) };
        }
// Every geometry change, in one message: WM_SIZE and WM_MOVE each miss
        // cases this one catches, and a stale overlay is a UI hanging off the
        // side of the video.
        //
        // Answered after the move and not before it. Placing the overlay from
        // the pending position in WINDOWPOSCHANGING was tried, to land both in
        // the same frame: moving another window from inside that message
        // disturbs the positioning already in flight, and maximize, fullscreen
        // and edge-resize all stopped working — maximize left the window its
        // old size at a new position. The frame of lag is the lesser problem,
        // and the host's black brush is what makes it not show.
        WM_WINDOWPOSCHANGED => {
            let raw = OVERLAY.load(Ordering::Relaxed);
            if raw != 0 {
                sync_overlay(hwnd, HWND(raw as *mut core::ffi::c_void));
            }
            notify_children_on_monitor_change(hwnd);
        }
        // Per-Monitor DPI v2 change: apply the OS-suggested scaled physical RECT
        // and immediately resync the owned Slint overlay.
        WM_DPICHANGED => {
            if l.0 != 0 {
                // SAFETY: Windows supplies a valid RECT pointer in lParam for WM_DPICHANGED.
                let suggested = unsafe { *(l.0 as *const RECT) };
                if WIN_STATE.load(Ordering::Relaxed) == NORMAL {
                    set_rect(hwnd, suggested, ALWAYS_ON_TOP.load(Ordering::Relaxed));
                } else if WIN_STATE.load(Ordering::Relaxed) == MAXIMIZED {
                    if let Some(r) = monitor_rect(hwnd, true) {
                        set_rect(hwnd, r, ALWAYS_ON_TOP.load(Ordering::Relaxed));
                    }
                } else if WIN_STATE.load(Ordering::Relaxed) == FULLSCREEN {
                    if let Some(r) = monitor_rect(hwnd, false) {
                        set_rect(hwnd, r, ALWAYS_ON_TOP.load(Ordering::Relaxed));
                    }
                }
                let raw = OVERLAY.load(Ordering::Relaxed);
                if raw != 0 {
                    sync_overlay(hwnd, HWND(raw as *mut core::ffi::c_void));
                }
                return LRESULT(0);
            }
        }
        // After the user finishes dragging or resizing the host, persist placement.
        WM_EXITSIZEMOVE => {
            if WIN_STATE.load(Ordering::Relaxed) == NORMAL {
                remember_rect(hwnd);
            }
            notify_placement_changed();
        }
        // Minimizing hides the interface until it has something to show again.
        //
        // Not what fixed the old-looking frame that flashed on the way back
        // from the taskbar — that was the host's own `WS_CAPTION`, and taking
        // it out of the style is what stopped it. This is the same rule the
        // first frame of the run follows, applied at the only other moment it
        // comes up: the overlay is an owned window, so the shell takes it down
        // with its owner and brings it back before Slint has drawn into it.
        // Measured across restores, it loses WS_VISIBLE for about three
        // milliseconds and regains it either way; cloaked, it is simply not
        // composited until `reveal` has a finished frame.
        //
        // Only the overlay. The host keeps its taskbar thumbnail, and behind
        // the interface it is black, which is what belongs there. It is cloaked
        // on the way back only, in `WM_QUERYOPEN`.
        WM_SIZE => {
            let raw = OVERLAY.load(Ordering::Relaxed);
            if raw != 0 {
                if w.0 == SIZE_MINIMIZED as usize {
                    finish_transition(false);
                    RESTORE_PENDING.store(false, Ordering::Relaxed);
                    OVERLAY_BYPASS.store(false, Ordering::SeqCst);
                    set_cloaked(HWND(raw as *mut core::ffi::c_void), true);
                    REVEALED.store(false, Ordering::Relaxed);
                } else if !REVEALED.load(Ordering::Relaxed) {
                    // Coming back. A floor under the renderer, armed here and
                    // not on the way out: if no frame follows the restore,
                    // nothing would ever uncloak the interface and the player
                    // would come back without one — worse than the flash.
                    // SAFETY: `hwnd` is live; SetTimer only schedules WM_TIMER.
                    unsafe { SetTimer(Some(hwnd), UNCLOAK_TIMER, 400, None) };
                }
            }
        }
        WM_TIMER if w.0 == UNCLOAK_TIMER => {
            // SAFETY: `hwnd` is live; killing a timer that already fired is a
            // no-op.
            unsafe {
                let _ = KillTimer(Some(hwnd), UNCLOAK_TIMER);
            }
            show_windows();
            return LRESULT(0);
        }
        WM_TIMER if w.0 == TRANSITION_TIMER => {
            finish_transition(true);
            return LRESULT(0);
        }
        // Maximize and restore as the system asks for them. The frameless
        // window is maximized by hand, so the default would zoom it past the
        // work area, over the taskbar, with `WIN_STATE` knowing nothing of it.
        WM_SYSCOMMAND => {
            let state = WIN_STATE.load(Ordering::Relaxed);
            match system_size_command(w.0, state, minimized(hwnd)) {
                SizeCommand::Default => {}
                SizeCommand::Ignore => return LRESULT(0),
                SizeCommand::Toggle => {
                    toggle_host_maximize(hwnd);
                    return LRESULT(0);
                }
                // The taskbar button: the same way down as the window's own.
                SizeCommand::Minimize => {
                    minimize_host(hwnd);
                    return LRESULT(0);
                }
                SizeCommand::Restore => {
                    // SAFETY: default handling of a plain restore.
                    let answer = unsafe { DefWindowProcW(hwnd, msg, WPARAM(SC_RESTORE as usize), l) };
                    // Still cloaked here, so the size changes unseen and the
                    // restore that follows grows to the maximized rectangle.
                    if state == NORMAL && !minimized(hwnd) {
                        toggle_host_maximize(hwnd);
                    }
                    return answer;
                }
            }
        }
        // Sent before a minimized window is restored. Cloaked here, the host is
        // not seen at full size before the ghost has grown it back. Default
        // handling below still answers that the restore may go ahead.
        WM_QUERYOPEN => {
            if !REDUCE_MOTION.load(Ordering::Relaxed)
                && !REVEALED.load(Ordering::Relaxed)
                && OVERLAY.load(Ordering::Relaxed) != 0
            {
                set_cloaked(hwnd, true);
                RESTORE_PENDING.store(true, Ordering::Relaxed);
            }
        }
        // Focus belongs to the overlay: it is the window with the UI in it, and
        // the one Slint reads the keyboard from.
        WM_SETFOCUS => {
            let raw = OVERLAY.load(Ordering::Relaxed);
            if raw != 0 {
                // SAFETY: the overlay handle is live while the atomic is set.
                unsafe { let _ = SetFocus(Some(HWND(raw as *mut core::ffi::c_void))); }
                return LRESULT(0);
            }
        }
        // The floor the sizing loop is not allowed past. In physical pixels,
        // so it has to be scaled per window rather than stated once.
        WM_GETMINMAXINFO => {
            // Default handling first, then one field. The struct carries the
            // maximised size and position as well as the limits, and every
            // field left unwritten is whatever it already held — answering this
            // without filling it in flattened the window to 276x45.
            // SAFETY: lParam is a MINMAXINFO the caller owns and expects the
            // window procedure to write; `DefWindowProcW` fills it first.
            unsafe {
                let res = DefWindowProcW(hwnd, msg, w, l);
                let scale = f64::from(GetDpiForWindow(hwnd)).max(1.0) / 96.0;
                let info = &mut *(l.0 as *mut MINMAXINFO);
                info.ptMinTrackSize.x = (f64::from(MIN_LOGICAL_WIDTH) * scale) as i32;
                info.ptMinTrackSize.y = (f64::from(MIN_LOGICAL_HEIGHT) * scale) as i32;
                return res;
            }
        }
        WM_SETCURSOR if OVERLAY_BYPASS.load(Ordering::Relaxed) => {
            // While the fullscreen overlay is cloaked for DirectFlip/MPO, pointer
            // hit-testing lands on mpv's child window and bubbles WM_SETCURSOR up
            // to this host. Uncloak immediately on real pointer motion or clicks.
            let trigger = ((l.0 as u32) >> 16) as u32;
            let mut pt = POINT::default();
            // SAFETY: `pt` is a live stack local.
            let got_pt = unsafe { GetCursorPos(&raw mut pt) }.is_ok();
            if got_pt && matches!(trigger, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK)
                && wake_caption(hwnd, pt, trigger == WM_LBUTTONDBLCLK)
            {
                return LRESULT(1);
            }
            let wake = match trigger {
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if !got_pt => Some(OverlayWake::Move),
                WM_LBUTTONDOWN => Some(OverlayWake::LeftClick),
                WM_LBUTTONDBLCLK => Some(OverlayWake::DoubleClick),
                WM_RBUTTONDOWN => {
                    let (mut cx, mut cy) = (0, 0);
                    if got_pt {
                        // SAFETY: `hwnd` is live; converts screen pixels to logical client coords.
                        unsafe {
                            let _ = ScreenToClient(hwnd, &raw mut pt);
                            let scale = f64::from(GetDpiForWindow(hwnd)).max(1.0) / 96.0;
                            cx = (f64::from(pt.x) / scale) as i32;
                            cy = (f64::from(pt.y) / scale) as i32;
                        }
                    }
                    Some(OverlayWake::RightClick(cx, cy))
                }
                WM_MOUSEMOVE if got_pt && should_wake_move(BYPASS_CURSOR_X.load(Ordering::Relaxed), BYPASS_CURSOR_Y.load(Ordering::Relaxed), pt.x, pt.y) => {
                    Some(OverlayWake::Move)
                }
                _ => None,
            };
            if let Some(ev) = wake {
                if exit_overlay_bypass() {
                    emit_wake(ev);
                }
            } else if hide_client_cursor(l) {
                // Keep the cursor hidden over mpv's child window while stationary.
                clear_player_cursor();
                return LRESULT(1);
            }
        }
        WM_SETCURSOR if hide_client_cursor(l) => {
            clear_player_cursor();
            return LRESULT(1);
        }
        WM_MOUSEWHEEL if OVERLAY_BYPASS.load(Ordering::Relaxed) => {
            let delta = ((w.0 as u32) >> 16) as i16;
            if delta != 0 && exit_overlay_bypass() {
                emit_wake(OverlayWake::Wheel(delta));
                return LRESULT(0);
            }
        }
        WM_DROPFILES => {
            deliver_dropped_file(w);
            return LRESULT(0);
        }
        // Windows' light/dark "app mode" changed: broadcast to top-level
        // windows with "ImmersiveColorSet" in lParam. Event-driven, no polling.
        WM_SETTINGCHANGE if l.0 != 0 => {
            // SAFETY: for this message lParam is null or a NUL-terminated wide string.
            let name = unsafe { PCWSTR(l.0 as *const u16).to_string() }.unwrap_or_default();
            if name == "ImmersiveColorSet" {
                let dark = system_dark();
                THEME_HANDLER.with(|h| {
                    if let Some(f) = h.borrow().as_ref() {
                        f(dark);
                    }
                });
            }
        }
        // The host is the window with the close button, so its closing is the
        // application's. Slint's loop is asked to end rather than the process
        // being torn down here, so the shutdown in `main` still runs.
        //
        // Off the screen first, and that is not cosmetic. The shutdown takes
        // long enough to see, and a window still on screen through it gets
        // repainted by a process that is tearing its theming down — which is
        // what drew the grey, square-cornered frames that flashed up on the way
        // out. What is hidden cannot be repainted.
        WM_CLOSE if OVERLAY.load(Ordering::Relaxed) != 0 => {
            // Route taskbar close through the same animated Slint close request.
            let ui = HWND(OVERLAY.load(Ordering::Relaxed) as *mut core::ffi::c_void);
            if unsafe { PostMessageW(Some(ui), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
                return LRESULT(0);
            }
            hide_windows();
            let _ = slint::quit_event_loop();
            return LRESULT(0);
        }
        WM_CLOSE | WM_DESTROY => {
            hide_windows();
            let _ = slint::quit_event_loop();
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default handling for everything not intercepted above.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

/// Pull the first dropped path out of an HDROP and hand it to the app.
///
/// Shared because both windows can receive the drop: the host owns the frame,
/// but the overlay covers all of it, and which one Windows picks depends on
/// where the pointer was.
fn deliver_dropped_file(w: WPARAM) {
    // SAFETY: wparam is a valid HDROP owned by us until DragFinish.
    unsafe {
        let hdrop = HDROP(w.0 as *mut core::ffi::c_void);
        let len = DragQueryFileW(hdrop, 0, None) as usize;
        if len > 0 {
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, 0, Some(&mut buf));
            let path = String::from_utf16_lossy(&buf[..len]);
            DragFinish(hdrop);
            DROP_HANDLER.with(|h| {
                if let Some(f) = h.borrow().as_ref() {
                    f(path);
                }
            });
        } else {
            DragFinish(hdrop);
        }
    }
}

/// The top-level window the user actually manipulates, and the one all the
/// chrome below acts on. Created before Slint's, so its handle can be handed to
/// both mpv and the winit attributes hook.
///
/// Zero until `create_host` runs, which is the first thing `main` does.
static HOST: AtomicIsize = AtomicIsize::new(0);

/// The host window, once it exists.
pub fn host() -> Option<HWND> {
    let raw = HOST.load(Ordering::Relaxed);
    (raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
}

/// Build the host and return its handle for mpv's `wid` and for Slint's owner.
///
/// Three windows, and the arrangement is the only one that works. mpv is given
/// the host as `wid`, so libmpv creates a child covering it — and a Win32 child
/// always paints above its parent's client area, which is where a UI drawn by
/// the host itself would go. Slint therefore cannot be the host, and it cannot
/// be a second child either: measured, its femtovg surface never presents a
/// pixel from a child window, transparent or opaque, however hard it is pushed
/// to repaint.
///
/// What does work is ownership. Slint's window stays an ordinary top-level —
/// which is the one shape it reliably presents from — owned by the host, and
/// Windows keeps an owned window above its owner for nothing. The video lands
/// in the host's child, the UI composites over it with per-pixel alpha, and the
/// UI repaints only when the UI changes rather than once per video frame.
pub fn create_host() -> isize {
    // Before the first window, and before winit gets the chance: DPI awareness
    // is a process-wide setting that only takes the first answer. Left to
    // default, this window is created unaware while winit's is not, and the two
    // then disagree about what a pixel is — measured at 175% scaling, a host
    // asked for 900x520 came back 1575x910, with the overlay stretched to match
    // and the video with it.
    //
    // Per-monitor v2 is what winit asks for, so asking for it here first keeps
    // both windows in the same coordinate space and lets the overlay follow the
    // host across monitors of different scale.
    // SAFETY: plain process-wide setting; failure means it was already set, and
    // the only sensible response is to carry on.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let class: Vec<u16> = "TurkoStreamHost\0".encode_utf16().collect();
    // SAFETY: standard class registration and window creation; every pointer
    // passed lives for the duration of the call.
    let hwnd = unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else { return 0 };
        let hinst = HINSTANCE(hmod.0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_proc),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hInstance: hinst,
            lpszClassName: PCWSTR(class.as_ptr()),
            // Black, and not `None`.
            //
            // The host is covered by mpv's child and the overlay above it, so
            // in theory it never shows. In practice it does: during a drag or a
            // resize the host moves first and the two catch up a frame later,
            // and with no brush Windows does not erase — it leaves whatever the
            // buffer held, which showed up as a white window flashing behind
            // the player. Black is what belongs in a video window's dead space
            // anyway, so the frame nobody was supposed to see is at worst
            // invisible.
            hbrBackground: black_brush(),
            ..Default::default()
        };
        RegisterClassW(&raw const wc);
        let title: Vec<u16> = "TurkoStream\0".encode_utf16().collect();
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            // WS_CLIPCHILDREN keeps the host from painting over mpv's child.
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            DEFAULT_LOGICAL_WIDTH,
            DEFAULT_LOGICAL_HEIGHT,
            None,
            None,
            Some(hinst),
            None,
        ) else {
            return 0;
        };
        hwnd
    };
    HOST.store(hwnd.0 as isize, Ordering::Relaxed);
    // Sized again now that there is a window to read a scale factor from.
    // `CreateWindowExW` takes physical pixels and the constants above are
    // logical, so on a scaled display the window was born smaller than the
    // layout it has to hold — at 175% it opened at 512x288 logical, under its
    // own 640x360 minimum, and came up clamped.
    // SAFETY: `hwnd` is live; both calls are reads and a resize.
    unsafe {
        let scale = f64::from(GetDpiForWindow(hwnd)).max(1.0) / 96.0;
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            (f64::from(DEFAULT_LOGICAL_WIDTH) * scale) as i32,
            (f64::from(DEFAULT_LOGICAL_HEIGHT) * scale) as i32,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    // No caption in the style, not merely none painted.
    //
    // Answering WM_NCCALCSIZE with zero stops the frame being laid out, and
    // WM_NCPAINT and the two UAH messages stop it being painted — but none of
    // that reaches the compositor's own rendering of a window on the way back
    // from the taskbar, which works from the style. Measured across restores at
    // twenty thousand style reads a second, the overlay drops WS_VISIBLE for a
    // few milliseconds there; the host is exposed for exactly that long, and a
    // host still carrying WS_CAPTION is drawn with the classic frame and
    // caption buttons. That is the old-looking white border seen flashing.
    //
    // What stays is everything the window still has to be: WS_THICKFRAME to be
    // resizable, WS_SYSMENU and the two box styles for the taskbar and the
    // minimize and maximize the shell performs.
    enforce_frameless(hwnd);
    ensure_app_icon(hwnd);
    disable_dwm_transitions(hwnd);
    apply_corner_style();
    // Shown, and cloaked so that showing it costs nothing to look at.
    //
    // The window has to be shown here rather than at the end: a window shown
    // for the first time gets the shell's appear animation, and there is no way
    // to put one on screen later without it. Cloaked, it can be shown now and
    // still be invisible — and `reveal` then only has to stop hiding it, which
    // no animation follows.
    set_cloaked(hwnd, true);
    // SAFETY: `hwnd` is live; these change show state and the drop policy.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        DragAcceptFiles(hwnd, true);
    }
    hwnd.0 as isize
}

/// Build the host and arrange for Slint's window to be born owned by it.
///
/// Returns the handle mpv wants for `wid`, or `None` if the host could not be
/// created — in which case the caller falls back to letting mpv open a window
/// of its own rather than starting a player that shows nothing.
///
/// Must run before the first `MainWindow::new`: an owner is a window attribute,
/// and attributes are fixed when the window is created.
pub fn adopt_host() -> Result<Option<i64>, slint::PlatformError> {
    let host = create_host();
    if host == 0 {
        tracing::error!("could not create the host window");
        return Ok(None);
    }
    // Where the overlay has to be born, rather than where winit would put it.
    //
    // Left to itself the window is created at the top-left of the screen at its
    // declared size, and only reaches the host when `attach_ui` runs — measured
    // at 77 ms later, because `ui.show()` maps the window and the rest of the
    // startup runs before the attach timer gets a turn. For those 77 ms an
    // unrendered window sat in the corner of the desktop: the second, pale
    // window that appeared behind the player on every launch.
    let place = client_rect_on_screen(HWND(host as *mut core::ffi::c_void));
    // Slint has no API for this, the same way it has none for the Unix window
    // level — the attributes hook is the seam it does provide.
    //
    // A failure here ends the run and is returned rather than warned about.
    // Selecting the backend builds the event loop, which can only happen once:
    // carrying on would reach `MainWindow::new` and fail there with "EventLoop
    // can't be recreated", which tells nobody anything. And without the hook
    // the window would not be an overlay at all — it would be a second
    // top-level beside the video, which is not a degraded player but a broken
    // one.
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |attrs| {
            use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
            attrs
                .with_owner_window(host)
                // The host carries the frame, the taskbar button and the icon.
                // The overlay is a pane floating over it and should look like
                // nothing at all on its own.
                .with_decorations(false)
                .with_skip_taskbar(true)
                // Born hidden, like the host, and shown with it. `ui.show()`
                // creates the native window — it has to, or there is no handle
                // to glue — but mapping it there puts the interface on screen
                // over a host that is not up yet, which is the same two-window
                // opening from the other side.
                .with_visible(false)
                // Born off the screen, and brought onto it by `reveal`.
                //
                // `with_visible(false)` above is not enough on its own: Slint's
                // `show()` maps the window, and measured, that put it on screen
                // 80 ms before anything else — bare, unpainted, sometimes still
                // carrying a caption. Hiding it again afterwards is a race that
                // cannot be won, because the handle is not reachable until
                // after the mapping. Off the screen it can be mapped whenever
                // winit likes: it renders, nobody sees it, and the first
                // finished frame moves it into place.
                //
                // The size is the host's, so the very first layout is the one
                // the window will keep.
                .with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(
                    OFFSCREEN, OFFSCREEN,
                ))
                .with_inner_size(slint::winit_030::winit::dpi::PhysicalSize::new(place.2, place.3))
        })
        .select()?;
    Ok(Some(host as i64))
}

/// Take every window this player owns off screen at once.
///
/// Three of them, and hiding one is not enough: the overlay is what
/// `slint::Window::hide` reaches, while the host and mpv's child inside it go on
/// showing the picture. Hiding the host takes its child with it, so the order
/// here is overlay first — it is the one that has to be gone before the video
/// is, or the last thing seen is an interface floating over nothing.
pub fn hide_all(_ui: &slint::Window) {
    hide_windows();
}

/// Take every window this player owns off the screen, overlay first.
///
/// Both handles come from statics rather than from the `slint::Window`, because
/// the host's own WndProc has to do this too — on a close that never reaches
/// the interface, such as Alt+F4, the taskbar menu or the system menu — and it
/// has nothing to reach the interface through.
///
/// Hiding the host is not enough on its own: an owned window is a top-level,
/// and hiding its owner leaves it on screen. The order matters for the same
/// reason — the overlay has to go before the video does, or the last thing seen
/// is an interface floating over nothing.
fn hide_windows() {
    finish_transition(false);
    RESTORE_PENDING.store(false, Ordering::Relaxed);
    OVERLAY_BYPASS.store(false, Ordering::SeqCst);
    let overlay = OVERLAY.load(Ordering::Relaxed);
    // Cloaked before being hidden, for the reason `reveal` uncloaks rather than
    // shows: hiding a window plays the shell's closing transition, and a window
    // still being composited while the process tears down is what drew the
    // unthemed grey frames that flashed on the way out. Cloaking stops the
    // drawing in the same frame; hiding then has nothing left to animate.
    // SAFETY: both handles are live while their statics are set; ShowWindow
    // only changes show state.
    unsafe {
        if overlay != 0 {
            let hwnd = HWND(overlay as *mut core::ffi::c_void);
            set_cloaked(hwnd, true);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if let Some(h) = host() {
            set_cloaked(h, true);
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// The window Slint draws into: a top-level owned by the host, glued over its
/// client area. `None` until the event loop has created it.
///
/// Only Slint's own handle answers this. Finding the window by ownership was
/// tried, to attach the chrome before the window could be seen: the host owns
/// more than the overlay — an IME window, winit's 14x14 event target — and the
/// search bound the chrome to one of those, which left the real interface
/// unsubclassed and deaf to every click. The window is not needed that early
/// anyway, now that the host is on screen from the start.
fn overlay(win: &slint::Window) -> Option<HWND> {
    hwnd_of(win)
}

/// The host's client area in screen coordinates, as `(x, y, width, height)`.
///
/// This is the overlay's geometry: it has to cover exactly what mpv's child
/// covers, and nothing else. Zeroes if the window cannot be measured, which
/// only happens once it is gone.
fn client_rect_on_screen(hwnd: HWND) -> (i32, i32, u32, u32) {
    let mut c = RECT::default();
    let mut origin = POINT { x: 0, y: 0 };
    // SAFETY: `hwnd` is live; both calls only read and fill structs we own.
    unsafe {
        if GetClientRect(hwnd, &raw mut c).is_err() {
            return (0, 0, 0, 0);
        }
        let _ = ClientToScreen(hwnd, &raw mut origin);
    }
    (origin.x, origin.y, (c.right - c.left) as u32, (c.bottom - c.top) as u32)
}

/// Pure target geometry for the owned Slint overlay given the host's client
/// area in screen coordinates. In fullscreen, expands 1 px past every edge to
/// disqualify DWM's direct-scanout fullscreen optimization on the transparent
/// overlay while preserving composition (see `sync_overlay`).
fn overlay_rect(
    client_origin_x: i32,
    client_origin_y: i32,
    w: i32,
    h: i32,
    fullscreen: bool,
) -> (i32, i32, i32, i32) {
    if fullscreen {
        (client_origin_x - 1, client_origin_y - 1, w + 2, h + 2)
    } else {
        (client_origin_x, client_origin_y, w, h)
    }
}

/// Put the overlay exactly over the host's client area, and directly above it
/// in the z-order.
///
/// An owned window is a top-level, so the position is in screen coordinates —
/// it does not inherit the host's origin the way a child would, and every host
/// move or resize has to be answered with one of these.
///
/// The z-order is not a detail. Windows keeps an owned window above its owner
/// only while nothing reorders them, and plenty does: clicking the taskbar
/// button, alt-tab, and `set_always_on_top`, which makes the host topmost while
/// the overlay is not. Any of those puts the host — and so mpv's video, which
/// fills it — *over* the interface. The window then looks perfectly normal and
/// nothing in it can be clicked, because every press lands on the video.
///
/// So the order is repaired here — but only when it is actually wrong.
/// Reordering on every geometry message disturbs the modal loops Windows runs
/// for a drag or a resize, the same way moving the overlay from
/// WM_WINDOWPOSCHANGING did: measured, fullscreen stopped working and a corner
/// drag came out hundreds of pixels off. Checked first, it costs one call in
/// the common case and nothing else moves.
fn sync_overlay(host: HWND, ui: HWND) {
    let (cx, cy, cw, ch) = client_rect_on_screen(host);
    if cw == 0 {
        return;
    }
    // Fullscreen, and one pixel past the monitor on every side. The overhang is
    // the whole point.
    //
    // A window that covers its monitor exactly, with nothing above it, is what
    // Windows calls a fullscreen optimization: the compositor stops composing
    // and hands that window's own surface straight to the display. The overlay
    // is that window here — and it is transparent, because Slint's winit
    // backend creates it with `transparent: true` and winit implements that
    // with `DwmEnableBlurBehindWindow`, which is a rule for the *compositor*.
    // Scanned out directly there is no compositor to follow it: every pixel the
    // interface did not paint, which is all of the picture, is alpha zero over
    // black. The video is in the host's child window behind, never composited,
    // never seen. Audio plays on, the controls still answer the mouse, and
    // leaving fullscreen puts the picture back — which is exactly the report.
    //
    // Measured: fullscreen, `AcquireNextFrame` fails with DXGI_ERROR_ACCESS_LOST
    // (887a0026), the code for the desktop leaving composition, while a GDI
    // capture of the composed desktop shows the frame perfectly. Windowed,
    // both agree. The Tauri build never sees it because a WebView2 window is
    // WS_EX_NOREDIRECTIONBITMAP and composes through DirectComposition, which
    // is not eligible for that path at all.
    //
    // One pixel over the edge is what disqualifies it: the window no longer
    // matches the output it covers, so the compositor keeps composing and the
    // alpha keeps meaning what it says. Nothing is lost to the overhang — the
    // outermost pixel of the interface is the edge of a gradient.
    let (x, y, w, h) = overlay_rect(
        cx,
        cy,
        cw as i32,
        ch as i32,
        WIN_STATE.load(Ordering::Relaxed) == FULLSCREEN,
    );
    // SAFETY: both handles are live; the call moves a window.
    unsafe {
        // The window directly above the host should be the overlay. Inserting
        // after the host also carries the topmost flag across, which is what
        // keeps `set_always_on_top` from burying the interface.
        let stacked = GetWindow(host, GW_HWNDPREV).unwrap_or_default() == ui;
        let order = if stacked { SWP_NOZORDER } else { SWP_NOACTIVATE };
        let after = if stacked { None } else { Some(host) };
        let _ = SetWindowPos(ui, after, x, y, w, h, SWP_NOACTIVATE | order);
    }
}

/// Keep the overlay glued to the host as it moves and resizes.
///
/// Registered by `attach_ui` once both windows exist. The host's WndProc cannot
/// do it alone: it has no way to reach the Slint window, which is created after
/// it and owned by nothing the host knows about.
static OVERLAY: AtomicIsize = AtomicIsize::new(0);

/// The HWND behind a Slint window, via the raw-window-handle bridge. `None`
/// until the event loop has created the native window.
fn hwnd_of(win: &slint::Window) -> Option<HWND> {
    let slint_handle = win.window_handle();
    let handle = slint_handle.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(raw) => Some(HWND(raw.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

/// Whether Windows is in dark "app mode" (`AppsUseLightTheme` == 0).
/// Defaults to dark when the value is missing (older builds, policies).
pub fn system_dark() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the out-pointers point at locals sized as declared.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            windows::core::w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut v).cast()),
            Some(&raw mut size),
        )
    };
    if r.is_ok() { v == 0 } else { true }
}

/// Register a callback for Windows theme changes (UI thread).
pub fn set_theme_handler(f: impl Fn(bool) + 'static) {
    THEME_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// Register a callback for files dropped onto the window (set from `main`).
pub fn set_drop_handler(f: impl Fn(String) + 'static) {
    DROP_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

/// Register a callback invoked when input wakes the cloaked fullscreen overlay.
pub fn set_wake_handler(f: impl Fn(OverlayWake) + 'static) {
    WAKE_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
}

fn emit_wake(ev: OverlayWake) {
    WAKE_HANDLER.with(|h| {
        if let Some(f) = h.borrow().as_ref() {
            f(ev);
        }
    });
}

fn exit_overlay_bypass() -> bool {
    if !OVERLAY_BYPASS.swap(false, Ordering::SeqCst) {
        return false;
    }
    let raw = OVERLAY.load(Ordering::Relaxed);
    if raw != 0 {
        let ui = HWND(raw as *mut core::ffi::c_void);
        set_cloaked(ui, false);
        // SAFETY: `ui` is live while `OVERLAY` is set; keep keyboard shortcuts routed to Slint.
        unsafe {
            let foreground = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            if Some(foreground) == host() || foreground == ui {
                let _ = SetFocus(Some(ui));
            }
        }
    }
    true
}

/// Cloak or uncloak the transparent Slint overlay HWND during idle fullscreen
/// playback so DWM can remove it from composition and promote mpv's D3D11
/// swapchain directly to MPO / Independent Flip.
pub fn set_overlay_bypass(_win: &slint::Window, bypass: bool) {
    let busy = bypass && TRANSITION.with(|slot| slot.borrow().is_some());
    BYPASS_PENDING.store(busy, Ordering::Relaxed);
    if !busy {
        apply_overlay_bypass(bypass);
    }
}

fn apply_overlay_bypass(bypass: bool) {
    let raw = OVERLAY.load(Ordering::Relaxed);
    let Some(host) = host() else { return };
    if raw == 0 {
        return;
    }
    if bypass {
        if crate::services::video::ab("cloak") == Some("off") {
            return;
        }
        if !REVEALED.load(Ordering::Relaxed)
            || WIN_STATE.load(Ordering::Relaxed) != FULLSCREEN
            || minimized(host)
        {
            return;
        }
        let mut pt = POINT::default();
        // SAFETY: `pt` is a live stack local.
        if unsafe { GetCursorPos(&raw mut pt) }.is_ok() {
            BYPASS_CURSOR_X.store(pt.x, Ordering::Relaxed);
            BYPASS_CURSOR_Y.store(pt.y, Ordering::Relaxed);
        }
        if !OVERLAY_BYPASS.swap(true, Ordering::SeqCst) {
            set_cloaked(HWND(raw as *mut core::ffi::c_void), true);
            tracing::debug!("win: fullscreen overlay cloaked (MPO/DirectFlip bypass)");
        }
    } else if exit_overlay_bypass() {
        tracing::debug!("win: fullscreen overlay uncloaked");
    }
}

/// Install the brand icon on winit's window class (once).
fn ensure_app_icon(hwnd: HWND) {
    // SAFETY: module handle is this exe; LoadImageW reads its embedded icon.
    unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else { return };
        let hinst = HINSTANCE(hmod.0);
        let load = |cx, cy| LoadImageW(Some(hinst), PCWSTR(1 as _), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR | LR_SHARED).ok();
        if let Some(big) = load(GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)) {
            SetClassLongPtrW(hwnd, GCLP_HICON, big.0 as isize);
        }
        if let Some(small) = load(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) {
            SetClassLongPtrW(hwnd, GCLP_HICONSM, small.0 as isize);
        }
    }
}

/// Strip the native title bar. winit's `no-frame` window is occasionally
/// created decorated under the femtovg backend (a classic caption appears); we
/// force it off, keeping the sizing border (WS_THICKFRAME) for resizing.
fn enforce_frameless(hwnd: HWND) {
    // SAFETY: `hwnd` valid; we only clear WS_CAPTION and refresh the frame.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let caption = i64::from(WS_CAPTION.0) as isize;
        if style & caption != 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style & !caption);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
    }
}

/// Hide a window from the compositor without changing whether it is shown.
///
/// This is the difference between a window that is not there and one the
/// compositor simply does not draw. A cloaked window is mapped, sized, focusable
/// and — the part that matters — still rendering; it just does not reach the
/// screen. Uncloaking puts it there in one frame.
///
/// Showing a window the ordinary way cannot do that. `ShowWindow` on a window
/// arriving on screen asks the compositor for its appear animation, and the
/// interface scaled up into place over the host: measured at the title bar, the
/// close button sat 45 px too far from the window's edge and eased in over six
/// frames. `DWMWA_TRANSITIONS_FORCEDISABLED` does not cover that animation, and
/// showing with `SetWindowPos` instead skips it only by leaving the window in
/// the state Windows keeps minimized ones in — which cost the player every
/// click. Cloaking is the only one of the three with no side effect: there is
/// no appearance to animate, because the window was already there.
///
/// Reports whether DWM took the change.
pub(super) fn set_cloaked(hwnd: HWND, cloaked: bool) -> bool {
    let value: BOOL = if cloaked { TRUE } else { FALSE };
    // SAFETY: `hwnd` is live; the attribute pointer is a live BOOL of the size
    // the attribute expects.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            std::ptr::addr_of!(value).cast(),
            core::mem::size_of::<BOOL>() as u32,
        )
        .is_ok()
    }
}

/// Stop the compositor animating this window's own state changes — the fade
/// and slide it plays on maximize, minimize and restore. The player drives all
/// three by hand, to rectangles of its own choosing, and an animation between
/// two of those is a window sliding to somewhere it was never asked to be.
///
/// It does not cover a window appearing: see `set_cloaked`.
fn disable_dwm_transitions(hwnd: HWND) {
    let yes: BOOL = TRUE;
    // SAFETY: `hwnd` valid; the attribute pointer is a live BOOL.
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, std::ptr::addr_of!(yes).cast(), core::mem::size_of::<BOOL>() as u32);
    }
}

/// Ask Windows 11 for its rounded corners — but only while the window floats.
///
/// Dropping WS_CAPTION in `enforce_frameless` is what costs them: the compositor
/// rounds a window with a title bar on its own, and a frameless one has to ask.
/// The Tauri build gets the same look from CSS instead, which it has no choice
/// about — a WebView cannot clip itself, so that window is transparent and the
/// page draws the corners. Here mpv owns the back buffer, so the same trick
/// would leave video in the corners and cost the direct-scanout path; the
/// compositor clips after composition, whoever painted the pixel.
///
/// The attribute is sticky, and that is the whole reason this takes the state
/// rather than being set once at startup. Windows rounds a *floating* window;
/// maximized and fullscreen ones sit flush against the screen edge with square
/// corners, and the shell applies that rule to a titled window by itself. A
/// frameless window that asked once keeps the rounding — so a film played
/// fullscreen was shown with four clipped corners and DWM's border stroked
/// around it, over video that is supposed to reach the edge of the screen.
///
/// The border goes with the corners for the same reason: DWM strokes it in the
/// system colour, which is a pale hairline against a dark frame. It belongs on
/// a floating window and nowhere near one covering the display.
///
/// Pre-11 neither attribute exists and both calls fail, which is why the
/// results are discarded — Windows 10 rounds nothing, so square is right there.
/// Both windows, because both have corners. The compositor rounds the host,
/// but the overlay sits exactly on top of it with corners of its own — rounding
/// one and not the other leaves the square ones showing over the round ones,
/// which is what "the border is not rounded" was.
fn apply_corner_style() {
    if let Some(host) = host() {
        set_corner_style(host);
    }
    let overlay = OVERLAY.load(Ordering::Relaxed);
    if overlay != 0 {
        set_corner_style(HWND(overlay as *mut core::ffi::c_void));
    }
}

fn set_corner_style(hwnd: HWND) {
    let floating = WIN_STATE.load(Ordering::Relaxed) == NORMAL;
    let pref: DWM_WINDOW_CORNER_PREFERENCE = if floating { DWMWCP_ROUND } else { DWMWCP_DONOTROUND };
    let border: u32 = if floating { DWMWA_COLOR_DEFAULT } else { DWMWA_COLOR_NONE };
    // SAFETY: `hwnd` valid; each attribute pointer is a live value of the size
    // the matching attribute expects.
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, std::ptr::addr_of!(pref).cast(), core::mem::size_of_val(&pref) as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, std::ptr::addr_of!(border).cast(), core::mem::size_of_val(&border) as u32);
    }
}

/// Hook the overlay once the event loop has created it: cloak it, subclass it
/// for file drops and the resize border, strip the frame winit gave it, and put
/// it over the host.
///
/// All of it happens while the window is cloaked, and that is the point: none of
/// these steps is visible, so the player is never seen half-dressed. Reporting
/// whether the window was there is what tells the caller to stop asking.
///
/// Safe to call again — every step checks first — which the caller relies on,
/// because the first finished frame and the init timer both arrive here.
pub fn attach_ui(ui: &slint::Window) -> bool {
    let (Some(hwnd), Some(host)) = (overlay(ui), host()) else { return false };
    OVERLAY.store(hwnd.0 as isize, Ordering::Relaxed);
    // Cloaked first, before anything else is done to it: from here on it can be
    // moved, resized and restyled without any of it reaching the screen.
    set_cloaked(hwnd, true);
    // The subclass goes on first, before the window is touched and long before
    // it is shown. It is what answers WM_NCCALCSIZE with zero, so until it is
    // installed Windows still computes a native frame for this window and
    // paints it once — which is exactly what the first frame of every launch
    // showed: a grey captioned window inset inside the host, the "second
    // window" behind the player. Installed here, no caption is ever computed.
    //
    // Once only. This runs again if the caller asks a second time, and
    // subclassing an already-subclassed window stores `ui_subclass` as its own
    // original: the first message it chained would call itself until the stack
    // ran out.
    // SAFETY: documented subclassing technique; we chain to the original proc.
    if ORIG_WNDPROC.load(Ordering::Relaxed) == 0 {
        unsafe {
            let orig =
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ui_subclass as WndProcFn as usize as isize);
            ORIG_WNDPROC.store(orig, Ordering::Relaxed);
            DragAcceptFiles(hwnd, true);
        }
    }
    // Black behind the interface, for the frames where there is no interface
    // yet.
    //
    // winit registers its class with no background brush, so Windows never
    // erases this window: an area it has not painted shows whatever the buffer
    // held, which reads as white. A strip like that is exposed whenever the
    // window grows faster than Slint repaints — a corner drag, a maximize.
    //
    // A brush costs nothing in the steady state, because every frame presents
    // over the whole client area, and in the gap it gives the same black the
    // host shows behind the video. Measured after this, the flash that was
    // being chased changed from white to dark — which is how it became clear
    // that what was left of it was something else entirely, and it turned out
    // to be the host's caption.
    // SAFETY: `hwnd` is live; the brush is a stock object that outlives it.
    unsafe {
        SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, black_brush().0 as isize);
    }
    enforce_frameless(hwnd);
    // Now that it exists, it gets the corners the host has, and the same
    // freedom from DWM's transitions: it is the window with the interface in
    // it. Without this the compositor plays its open animation on the overlay
    // alone — the interface grew into place over a host that was already
    // there, which is the "player appearing inside the black window" this looks
    // like from outside. The host has had this since it was created.
    disable_dwm_transitions(hwnd);
    apply_corner_style();
    // Placed over the host now, cloaked, so the move is over and done with
    // before anything is visible. Left until the reveal, this same move is what
    // the compositor treats as the window arriving, and animates.
    sync_overlay(host, hwnd);
    true
}

/// Put the player on screen: the host first, the overlay over it, once.
///
/// Called from the first finished frame, and that timing is the whole point.
/// Everything before it is a window that is not the player yet — winit's
/// caption on a window that has not painted, a host with nothing in it — and
/// showing any of it is what made the player look like two applications
/// opening: a bare rectangle, and then the interface arriving in it.
///
/// The host goes up first so the overlay never floats over a hole, and the
/// foreground last: SW_SHOW alone leaves a window on screen without bringing it
/// forward, and behind another application every click on the overlay lands in
/// that one instead.
pub fn reveal(ui: &slint::Window) -> bool {
    // Cheapest check first: this runs on every frame the player ever draws, and
    // all but the first have nothing to do.
    if REVEALED.load(Ordering::Relaxed) || !attach_ui(ui) {
        return false;
    }
    let (Some(overlay), Some(host)) = (overlay(ui), host()) else { return false };
    if minimized(host) || REVEALED.swap(true, Ordering::Relaxed) {
        return false;
    }
    if !(RESTORE_PENDING.swap(false, Ordering::Relaxed) && start_restore(host)) {
        uncloak(host, overlay);
    }
    // SAFETY: the handle is live; this only moves focus.
    unsafe {
        let _ = SetForegroundWindow(overlay);
    }
    true
}

/// Let the compositor draw both windows again, whether this is the first frame
/// of the run or the first after coming back from the taskbar.
///
/// Neither window is arriving — both were shown long ago and have been cloaked
/// since — so there is no appearance for the shell to animate. The host goes
/// first, so the overlay is never over a hole for even one frame.
fn uncloak(host: HWND, overlay: HWND) {
    OVERLAY_BYPASS.store(false, Ordering::SeqCst);
    set_cloaked(host, false);
    set_cloaked(overlay, false);
}

/// The same thing from a context with no `slint::Window` to hand — the host's
/// own WndProc. Marks the player shown, so the frame that arrives afterwards
/// does not repeat the work.
fn show_windows() {
    let raw = OVERLAY.load(Ordering::Relaxed);
    let (Some(host), true) = (host(), raw != 0) else { return };
    // A transition under way gives the windows back itself.
    if minimized(host) || TRANSITION.with(|slot| slot.borrow().is_some()) {
        return;
    }
    RESTORE_PENDING.store(false, Ordering::Relaxed);
    REVEALED.store(true, Ordering::Relaxed);
    uncloak(host, HWND(raw as *mut core::ffi::c_void));
}

/// Whether the player is sitting in the taskbar.
///
/// Asked before anything uncloaks, because the interface can go on drawing
/// while minimized — a timer firing is enough — and a frame arriving then would
/// uncloak the overlay where nobody can see it, handing the restore back the
/// very race the cloak was there to win.
fn minimized(host: HWND) -> bool {
    // SAFETY: `host` is live; IsIconic only reads.
    unsafe { IsIconic(host).as_bool() }
}

pub fn set_edge_handler(cb: impl Fn(i32, u32) + 'static) {
    EDGE_HANDLER.with(|slot| *slot.borrow_mut() = Some(Box::new(cb)));
}

unsafe extern "system" fn ui_subclass(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Win+Shift+Arrow can target the focused Slint HWND alone. Let the
    // shell and winit finish moving it before touching its owner.
    if msg == WM_WINDOWPOSCHANGED && REVEALED.load(Ordering::Relaxed) {
        if let Some(owner) = host() {
            // SAFETY: both windows are live on this UI thread.
            unsafe {
                if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
                    != MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST)
                {
                    let _ = PostMessageW(Some(owner), FOLLOW_OVERLAY, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    // No native frame on this window either, by the same refusals as the host —
    // and it needs them for a reason of its own: winit's femtovg backend
    // re-decorates the window on activation, so a classic caption can appear on
    // a window that was asked to have none. `WS_THICKFRAME` stays, so the sizing
    // border still exists for `grabbed_edge` to find.
    if let Some(reply) = frameless_reply(msg, w) {
        return reply;
    }
    if msg == WM_NCACTIVATE {
        // Chain to winit (so it still tracks focus/activation, which drives input
        // and redraws) but force lParam = -1 so the native caption is never
        // repainted on focus changes.
        let orig = ORIG_WNDPROC.load(Ordering::Relaxed);
        // SAFETY: `orig` is winit's replaced proc; -1 suppresses the NC repaint.
        return unsafe {
            let f: WndProcFn = core::mem::transmute(orig);
            CallWindowProcW(Some(f), hwnd, msg, w, LPARAM(-1))
        };
    }
    if msg == WM_ACTIVATEAPP {
        // Keep the idle request across Alt+Tab, but release our cursor on blur.
        apply_player_cursor(w.0 != 0 && CURSOR_HIDDEN.get());
    } else if msg == WM_CLOSE || msg == WM_DESTROY {
        request_player_cursor(false);
    }
    if msg == WM_DROPFILES {
        deliver_dropped_file(w);
        return LRESULT(0);
    }
    // Winit already tracks client leave. Never claim HTMAXBUTTON here:
    // this HWND is the owned Slint overlay, not the resizable host.
    const WM_MOUSELEAVE: u32 = 0x02a3;
    if matches!(msg, WM_MOUSEMOVE | WM_MOUSELEAVE | WM_EXITSIZEMOVE)
        && !OVERLAY_BYPASS.load(Ordering::Relaxed)
    {
        EDGE_HANDLER.with(|slot| {
            if let Some(cb) = slot.borrow().as_ref() {
                let y = if msg == WM_MOUSEMOVE { (l.0 >> 16) as i16 as i32 } else { -1 };
                // SAFETY: hwnd is the live window receiving this message.
                cb(y, unsafe { GetDpiForWindow(hwnd) }.max(1));
            }
        });
    }
    // Global F11 fullscreen toggle across catalog, player, modals, and TextInputs.
    if (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) && w.0 == VK_F11.0 as usize {
        let is_repeat = (l.0 as usize & (1 << 30)) != 0;
        if !is_repeat {
            F11_HANDLER.with(|cell| {
                if let Some(cb) = cell.borrow().as_ref() {
                    cb();
                }
            });
        }
        return LRESULT(0);
    }
    // The overlay covers the host completely, sizing border included, so the
    // edges have to be handed back or the window cannot be resized by hand at
    // all. HTTRANSPARENT is the documented way to drop a hit through to the
    // window beneath and it does nothing here — measured, the window did not
    // move a pixel. What does work is the trick the title-bar drag already
    // uses: let Windows run its own modal loop, on the host, told which edge
    // was grabbed.
    if msg == WM_SETCURSOR {
        if let Some(edge) = grabbed_edge(hwnd) {
            // SAFETY: loading a stock cursor and setting it; no ownership.
            unsafe {
                if let Ok(c) = LoadCursorW(None, edge_cursor(edge)) {
                    SetCursor(Some(c));
                }
            }
            return LRESULT(1);
        }
        if hide_client_cursor(l) {
            clear_player_cursor();
            return LRESULT(1);
        }
    }
    if msg == WM_LBUTTONDOWN {
        if let Some(edge) = grabbed_edge(hwnd) {
            begin_host_resize(edge);
            return LRESULT(0);
        }
    }
    let orig = ORIG_WNDPROC.load(Ordering::Relaxed);
    // SAFETY: `orig` is the replaced proc; chaining keeps winit/Slint working.
    unsafe {
        let f: WndProcFn = core::mem::transmute(orig);
        CallWindowProcW(Some(f), hwnd, msg, w, l)
    }
}

/// Which edge of the window the pointer is over, as the hit-test code Windows
/// wants for a sizing drag — or `None` when it is over the UI proper.
///
/// Read from the cursor rather than a message's coordinates, because the two
/// messages that need this carry the position in different forms and neither in
/// screen space.
///
/// The band is deliberately a little wider than the system's sizing border: it
/// is the only way to resize a frameless window by hand, and a few pixels are
/// the difference between a window that resizes and one that appears not to.
fn grabbed_edge(hwnd: HWND) -> Option<u32> {
    const BAND: i32 = 6;
    if WIN_STATE.load(Ordering::Relaxed) != NORMAL {
        return None;
    }
    let mut pt = POINT::default();
    let mut r = RECT::default();
    // SAFETY: `hwnd` valid; both calls only read.
    unsafe {
        GetCursorPos(&raw mut pt).ok()?;
        GetWindowRect(hwnd, &raw mut r).ok()?;
    }
    let (left, right) = (pt.x - r.left < BAND, r.right - pt.x < BAND);
    let (top, bottom) = (pt.y - r.top < BAND, r.bottom - pt.y < BAND);
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(HTTOPLEFT),
        (_, true, true, _) => Some(HTTOPRIGHT),
        (true, _, _, true) => Some(HTBOTTOMLEFT),
        (_, true, _, true) => Some(HTBOTTOMRIGHT),
        (true, ..) => Some(HTLEFT),
        (_, true, ..) => Some(HTRIGHT),
        (_, _, true, _) => Some(HTTOP),
        (_, _, _, true) => Some(HTBOTTOM),
        _ => None,
    }
}

/// The stock cursor that says which way an edge will size.
const fn edge_cursor(edge: u32) -> PCWSTR {
    match edge {
        HTLEFT | HTRIGHT => IDC_SIZEWE,
        HTTOP | HTBOTTOM => IDC_SIZENS,
        HTTOPLEFT | HTBOTTOMRIGHT => IDC_SIZENWSE,
        _ => IDC_SIZENESW,
    }
}

/// Hand the sizing drag to Windows, on the host.
///
/// Same shape as `start_drag`, and for the same reason: the modal loop belongs
/// to Windows, and it has to be told which window and which edge. The mouse-up
/// repair afterwards is not optional — that loop swallows the release, and
/// without a synthetic one Slint goes on believing the button is held and
/// ignores every later click.
fn begin_host_resize(edge: u32) {
    let Some(host) = host() else { return };
    // SAFETY: `host` is valid; both are the standard frameless-resize sequence.
    unsafe {
        let _ = ReleaseCapture();
        SendMessageW(host, WM_NCLBUTTONDOWN, Some(WPARAM(edge as usize)), Some(LPARAM(0)));
    }
    release_stuck_button();
}

/// Clear the left button Slint is still holding after a modal loop.
///
/// Both the title-bar drag and the edge resize hand the loop to Windows, and
/// that loop swallows the mouse-up: `SendMessageW` returns only once the loop
/// has ended, with the release already consumed. winit therefore still has the
/// button down, Slint treats every later press as part of the same gesture, and
/// the interface goes dead — every button, close included — for the rest of the
/// run. Synthesising the release at the cursor clears it.
///
/// It has to be posted to the overlay. That is the window winit reads input
/// from; the host has no input state to correct, and sending it there is the
/// same as sending nothing, which is the bug this used to have.
fn release_stuck_button() {
    let raw = OVERLAY.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let ui = HWND(raw as *mut core::ffi::c_void);
    let mut pt = POINT::default();
    // SAFETY: the overlay is live while the atomic is set; both calls take a
    // POINT this frame owns.
    unsafe {
        if GetCursorPos(&raw mut pt).is_ok() {
            let _ = ScreenToClient(ui, &raw mut pt);
            let lp = LPARAM(((pt.y << 16) | (pt.x & 0xffff)) as isize);
            let _ = PostMessageW(Some(ui), WM_LBUTTONUP, WPARAM(0), lp);
        }
    }
}

fn monitor_rect(hwnd: HWND, work_area: bool) -> Option<RECT> {
    // SAFETY: `hwnd` valid; `mi` is a live MONITORINFO with cbSize set.
    unsafe {
        let mut mi = MONITORINFO { cbSize: core::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &raw mut mi)
            .as_bool()
            .then_some(if work_area { mi.rcWork } else { mi.rcMonitor })
    }
}

fn follow_overlay_monitor(host: HWND, ui: HWND) {
    let (Some(from), Some(to)) = (monitor_rect(host, false), monitor_rect(ui, false)) else { return };
    // A host-driven move may already have synchronized both windows.
    if from == to || minimized(ui) { return; }
    let state = WIN_STATE.load(Ordering::Relaxed);
    let target = match state {
        FULLSCREEN => to,
        MAXIMIZED => {
            let Some(work) = monitor_rect(ui, true) else { return };
            work
        }
        _ => {
            let (Some(mut r), Some(outer)) = (current_rect(ui), current_rect(host)) else { return };
            let (x, y, w, h) = client_rect_on_screen(host);
            if w == 0 || h == 0 { return; }
            r.left += outer.left - x;
            r.top += outer.top - y;
            r.right += outer.right - x - w as i32;
            r.bottom += outer.bottom - y - h as i32;
            r
        }
    };
    if state != NORMAL {
        // Restore on the new screen, including when it is narrower.
        if let (Some(work), Ok(mut saved)) = (monitor_rect(ui, true), SAVED_RECT.lock()) {
            if let Some(r) = saved.as_mut() {
                let width = (r.right - r.left).min(work.right - work.left);
                let height = (r.bottom - r.top).min(work.bottom - work.top);
                r.left = (to.left + (r.left - from.left)).clamp(work.left, work.right - width);
                r.top = (to.top + (r.top - from.top)).clamp(work.top, work.bottom - height);
                r.right = r.left + width;
                r.bottom = r.top + height;
            }
        }
    }
    set_rect_with_overlay(host, target, ALWAYS_ON_TOP.load(Ordering::Relaxed));
    if state == NORMAL { remember_rect(host); }
    notify_placement_changed();
}

fn set_rect(hwnd: HWND, r: RECT, topmost: bool) {
    let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: `hwnd` valid; SetWindowPos moves/resizes; winit picks up WM_SIZE.
    unsafe {
        let _ = SetWindowPos(hwnd, Some(after), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOACTIVATE);
    }
}

/// Atomically position the host and its owned Slint overlay in a single
/// `DeferWindowPos` batch so fullscreen / maximize transitions land both HWNDs
/// together instead of waiting a frame for `WM_WINDOWPOSCHANGED -> sync_overlay`.
/// Falls back to `set_rect` if the overlay is unregistered, client insets cannot
/// be measured, or any Defer call fails.
fn set_rect_with_overlay(host: HWND, r: RECT, topmost: bool) {
    let raw = OVERLAY.load(Ordering::Relaxed);
    if raw == 0 {
        set_rect(host, r, topmost);
        return;
    }
    let Some(wr) = current_rect(host) else {
        set_rect(host, r, topmost);
        return;
    };
    let (cx, cy, cw, ch) = client_rect_on_screen(host);
    if cw == 0 {
        set_rect(host, r, topmost);
        return;
    }
    let inset_left = cx - wr.left;
    let inset_top = cy - wr.top;
    let inset_right = wr.right - (cx + cw as i32);
    let inset_bottom = wr.bottom - (cy + ch as i32);
    let target_cx = r.left + inset_left;
    let target_cy = r.top + inset_top;
    let target_cw = (r.right - r.left - inset_left - inset_right).max(1);
    let target_ch = (r.bottom - r.top - inset_top - inset_bottom).max(1);
    let (ox, oy, ow, oh) = overlay_rect(
        target_cx,
        target_cy,
        target_cw,
        target_ch,
        WIN_STATE.load(Ordering::Relaxed) == FULLSCREEN,
    );
    let ui = HWND(raw as *mut core::ffi::c_void);
    let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: both `host` and `ui` are live HWNDs on the UI thread. On any
    // `DeferWindowPos` error, Windows invalidates the HDWP so we must not call
    // `EndDeferWindowPos` and instead fall back to `set_rect`.
    let applied = unsafe {
        BeginDeferWindowPos(2)
            .and_then(|hdwp| {
                DeferWindowPos(
                    hdwp,
                    host,
                    Some(after),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE,
                )
            })
            .and_then(|hdwp| DeferWindowPos(hdwp, ui, Some(host), ox, oy, ow, oh, SWP_NOACTIVATE))
            .and_then(|hdwp| EndDeferWindowPos(hdwp))
    };
    if applied.is_err() {
        set_rect(host, r, topmost);
    }
}

fn current_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: `hwnd` valid; GetWindowRect only reads.
    unsafe { GetWindowRect(hwnd, &raw mut r).ok()?; }
    Some(r)
}

/// Clamp a physical RECT onto the nearest monitor's work area so disconnected
/// monitors or resolution changes never strand the window offscreen.
fn clamp_rect_to_work_area(r: RECT, min_w: i32, min_h: i32) -> RECT {
    // SAFETY: MonitorFromRect + GetMonitorInfoW read display geometry only.
    let work = unsafe {
        let mon = MonitorFromRect(&raw const r, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: core::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &raw mut info).as_bool() {
            info.rcWork
        } else {
            return r;
        }
    };
    let work_w = (work.right - work.left).max(min_w);
    let work_h = (work.bottom - work.top).max(min_h);
    let w = (r.right - r.left).clamp(min_w, work_w);
    let h = (r.bottom - r.top).clamp(min_h, work_h);
    let x = r.left.clamp(work.left, work.right - w);
    let y = r.top.clamp(work.top, work.bottom - h);
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

fn notify_state_changed() {
    let st = WIN_STATE.load(Ordering::Relaxed);
    let max = st == MAXIMIZED;
    let fs = st == FULLSCREEN;
    STATE_HANDLER.with(|cell| {
        if let Some(cb) = cell.borrow().as_ref() {
            cb(max, fs);
        }
    });
    notify_placement_changed();
}

fn notify_placement_changed() {
    PLACEMENT_HANDLER.with(|cell| {
        if let Some(cb) = cell.borrow().as_ref() {
            cb();
        }
    });
}

pub fn set_f11_handler<F: Fn() + 'static>(cb: F) {
    F11_HANDLER.with(|cell| *cell.borrow_mut() = Some(Box::new(cb)));
}

pub fn set_window_state_handler<F: Fn(bool, bool) + 'static>(cb: F) {
    STATE_HANDLER.with(|cell| *cell.borrow_mut() = Some(Box::new(cb)));
}

pub fn set_placement_handler<F: Fn() + 'static>(cb: F) {
    PLACEMENT_HANDLER.with(|cell| *cell.borrow_mut() = Some(Box::new(cb)));
}

pub fn is_maximized() -> bool {
    WIN_STATE.load(Ordering::Relaxed) == MAXIMIZED
}

pub fn is_fullscreen() -> bool {
    WIN_STATE.load(Ordering::Relaxed) == FULLSCREEN
}

/// Desktop Window Manager composition refresh rate in Hz, from
/// `DwmGetCompositionTimingInfo(NULL)` (`rateRefresh` numerator / denominator).
pub fn dwm_refresh_hz() -> Option<f64> {
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` has `cbSize` set to its exact byte size; a null HWND queries
    // the desktop composition timing as documented for Windows 8+.
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &raw mut info) }.ok()?;
    let num = info.rateRefresh.uiNumerator;
    let den = info.rateRefresh.uiDenominator;
    if num == 0 || den == 0 {
        return None;
    }
    let hz = f64::from(num) / f64::from(den);
    (hz.is_finite() && hz > 0.0).then_some(hz)
}

/// Pixel size of the monitor hosting the main window.
pub fn monitor_size() -> Option<(u32, u32)> {
    let hwnd = host()?;
    let mut mi = MONITORINFO { cbSize: core::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `hwnd` is live while `HOST` is set; `mi` is a sized stack local.
    let ok = unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &raw mut mi) };
    let r = mi.rcMonitor;
    let size = (u32::try_from(r.right - r.left).ok()?, u32::try_from(r.bottom - r.top).ok()?);
    (ok.as_bool() && size.0 > 0 && size.1 > 0).then_some(size)
}

/// Refresh rate in Hz of the monitor hosting the main window, queried via
/// `MonitorFromWindow` -> `GetMonitorInfoW` (`MONITORINFOEXW`) ->
/// `EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS)`. Returns `None` when the host
/// does not exist, the query fails, or Windows reports `0`/`1` (hardware default).
pub fn monitor_refresh_hz() -> Option<f64> {
    let hwnd = host()?;
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = core::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `hwnd` is live while `HOST` is set; `info` is a stack local with
    // `monitorInfo.cbSize` initialized to `size_of::<MONITORINFOEXW>()`, and
    // `MONITORINFOEXW` is `#[repr(C)]` with `MONITORINFO` as its first field.
    let ok = unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(mon, (&raw mut info).cast::<MONITORINFO>()).as_bool()
    };
    if !ok {
        return None;
    }
    let mut mode = DEVMODEW {
        dmSize: core::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: `info.szDevice` is a NUL-terminated UTF-16 device name populated
    // by `GetMonitorInfoW`; `mode` is a stack local with `dmSize` initialized.
    let got = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &raw mut mode,
        )
        .as_bool()
    };
    if !got || mode.dmDisplayFrequency <= 1 {
        return None;
    }
    let hz = f64::from(mode.dmDisplayFrequency);
    (hz.is_finite() && hz > 1.0).then_some(hz)
}

/// Snapshot current floating geometry + display mode for persistence.
pub fn capture_placement() -> Option<crate::services::settings::WindowPlacement> {
    let host = host()?;
    let state = WIN_STATE.load(Ordering::Relaxed);
    let r = if state == NORMAL {
        current_rect(host)?
    } else {
        SAVED_RECT
            .lock()
            .ok()
            .and_then(|s| *s)
            .or_else(|| current_rect(host))?
    };
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w < 200 || h < 150 {
        return None;
    }
    Some(crate::services::settings::WindowPlacement {
        x: r.left,
        y: r.top,
        width: w,
        height: h,
        maximized: state == MAXIMIZED || (state == FULLSCREEN && PRE_FS_STATE.load(Ordering::Relaxed) == MAXIMIZED),
        fullscreen: state == FULLSCREEN,
    })
}

/// Apply saved window placement on startup (or a well-proportioned centered
/// default on first launch). Returns `(maximized, fullscreen)`.
pub fn apply_initial_placement(
    saved: Option<&crate::services::settings::WindowPlacement>,
) -> (bool, bool) {
    let Some(host) = host() else { return (false, false) };
    let scale = unsafe { f64::from(GetDpiForWindow(host)).max(1.0) / 96.0 };
    let min_w = (f64::from(MIN_LOGICAL_WIDTH) * scale) as i32;
    let min_h = (f64::from(MIN_LOGICAL_HEIGHT) * scale) as i32;

    if let Some(p) = saved {
        let raw = RECT {
            left: p.x,
            top: p.y,
            right: p.x + p.width,
            bottom: p.y + p.height,
        };
        let clamped = clamp_rect_to_work_area(raw, min_w, min_h);
        if let Ok(mut slot) = SAVED_RECT.lock() {
            *slot = Some(clamped);
        }
        set_rect(host, clamped, ALWAYS_ON_TOP.load(Ordering::Relaxed));
        if p.fullscreen {
            PRE_FS_STATE.store(if p.maximized { MAXIMIZED } else { NORMAL }, Ordering::Relaxed);
            WIN_STATE.store(FULLSCREEN, Ordering::Relaxed);
            apply_corner_style();
            if let Some(r) = monitor_rect(host, false) {
                set_rect(host, r, ALWAYS_ON_TOP.load(Ordering::Relaxed));
            }
            return (false, true);
        }
        if p.maximized {
            WIN_STATE.store(MAXIMIZED, Ordering::Relaxed);
            apply_corner_style();
            if let Some(r) = monitor_rect(host, true) {
                set_rect(host, r, ALWAYS_ON_TOP.load(Ordering::Relaxed));
            }
            return (true, false);
        }
        return (false, false);
    }

    // First launch: center a comfortable desktop rectangle (~74% of work area,
    // capped to sensible logical bounds).
    if let Some(work) = monitor_rect(host, true) {
        let ww = work.right - work.left;
        let wh = work.bottom - work.top;
        let w = ((ww as f64 * 0.74) as i32)
            .clamp((1120.0 * scale) as i32, (1440.0 * scale) as i32)
            .min(ww);
        let h = ((wh as f64 * 0.76) as i32)
            .clamp((660.0 * scale) as i32, (860.0 * scale) as i32)
            .min(wh);
        let x = work.left + (ww - w) / 2;
        let y = work.top + (wh - h) / 2;
        let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
        if let Ok(mut slot) = SAVED_RECT.lock() {
            *slot = Some(r);
        }
        set_rect(host, r, false);
    }
    (false, false)
}

/// Remember where the window floats, so leaving fullscreen or maximize can put
/// it back. Windows tracks this for a window it maximizes itself; these are
/// hand-placed rectangles, so it has to be kept here.
fn remember_rect(hwnd: HWND) {
    if let (Some(r), Ok(mut saved)) = (current_rect(hwnd), SAVED_RECT.lock()) {
        *saved = Some(r);
    }
}

/// Target rectangle where `remember_rect` left the floating window, clamped to
/// the nearest monitor work area.
fn restore_target_rect(hwnd: HWND) -> Option<RECT> {
    let r = SAVED_RECT.lock().ok().and_then(|saved| *saved)?;
    let scale = unsafe { f64::from(GetDpiForWindow(hwnd)).max(1.0) / 96.0 };
    Some(clamp_rect_to_work_area(
        r,
        (f64::from(MIN_LOGICAL_WIDTH) * scale) as i32,
        (f64::from(MIN_LOGICAL_HEIGHT) * scale) as i32,
    ))
}

/// Put it back where `remember_rect` left it, clamped to the nearest monitor
/// work area and at the pin level the user chose.
fn restore_rect(hwnd: HWND) {
    if let Some(clamped) = restore_target_rect(hwnd) {
        set_rect_with_overlay(hwnd, clamped, ALWAYS_ON_TOP.load(Ordering::Relaxed));
    }
}

/// Mirror the UI's reduce-motion / low-effects flag so window transitions snap immediately.
pub fn set_reduce_motion(reduced: bool) {
    REDUCE_MOTION.store(reduced, Ordering::Relaxed);
}

/// The overlay, when there is something on screen that can be animated.
fn animatable(host: HWND) -> Option<HWND> {
    let raw = OVERLAY.load(Ordering::Relaxed);
    let on_screen = !REDUCE_MOTION.load(Ordering::Relaxed)
        && REVEALED.load(Ordering::Relaxed)
        && !minimized(host)
        // SAFETY: `host` is live; IsWindowVisible only reads.
        && unsafe { IsWindowVisible(host) }.as_bool();
    (on_screen && raw != 0).then_some(HWND(raw as *mut core::ffi::c_void))
}

/// Host and overlay rectangles, in the ghost's thumbnail order.
fn window_rects(host: HWND, overlay: HWND) -> Option<[RECT; 2]> {
    Some([current_rect(host)?, current_rect(overlay)?])
}

/// Put the ghost up over both windows and cloak them. `false` leaves everything
/// as it was, and the caller takes the instant path.
fn begin_transition(
    host: HWND,
    overlay: HWND,
    from: [RECT; 2],
    from_opacity: u8,
    to: RECT,
    duration: Duration,
    minimizes: bool,
) -> bool {
    let Some(monitor) = monitor_rect(host, false) else { return false };
    let id = TRANSITION_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let Some(ghost) = transition::Ghost::prepare(transition::Spec {
        cover: transition::cover_rect(monitor, from[0], to),
        sources: [host.0 as isize, overlay.0 as isize],
        from,
        from_opacity,
        duration,
        message: TRANSITION_DONE,
        id,
    }) else {
        tracing::warn!("window: transition unavailable");
        return false;
    };
    // The ghost is composed by now, so cloaking swaps like for like.
    let Some(cloak) = CloakGuard::new(host, overlay) else { return false };
    TRANSITION.with(|slot| *slot.borrow_mut() = Some(Transition { id, minimizes, _cloak: cloak, ghost }));
    // SAFETY: `host` is live; SetTimer only schedules WM_TIMER on this thread.
    unsafe { SetTimer(Some(host), TRANSITION_TIMER, transition::LIMIT.as_millis() as u32, None) };
    true
}

fn run_transition(to: [RECT; 2], opacity: u8) {
    TRANSITION.with(|slot| {
        if let Some(t) = slot.borrow().as_ref() {
            t.ghost.run(to, opacity);
        }
    });
}

/// End the transition under way, if any. `complete` carries out a minimize still
/// pending; without it the newer request wins and the window stays.
fn finish_transition(complete: bool) {
    // Taken out first: minimizing sends WM_SIZE back into this function.
    let Some(t) = TRANSITION.with(|slot| slot.borrow_mut().take()) else { return };
    if let Some(host) = host() {
        // SAFETY: `host` is live; killing a timer that already fired is a no-op,
        // and ShowWindow only changes show state.
        unsafe {
            let _ = KillTimer(Some(host), TRANSITION_TIMER);
            if complete && t.minimizes {
                let _ = ShowWindow(host, SW_MINIMIZE);
            }
        }
    }
    drop(t);
    if BYPASS_PENDING.swap(false, Ordering::Relaxed) {
        apply_overlay_bypass(true);
    }
}

/// Run `apply`, which gives both windows their new geometry once, and have the
/// ghost carry the picture from the old rectangle to the new one meanwhile.
fn animate_geometry(host: HWND, target: Option<RECT>, duration: Duration, apply: impl FnOnce()) {
    let overlay = target.and_then(|to| {
        let overlay = animatable(host)?;
        let from = window_rects(host, overlay)?;
        (from[0] != to && begin_transition(host, overlay, from, u8::MAX, to, duration, false)).then_some(overlay)
    });
    apply();
    if let Some(overlay) = overlay {
        match window_rects(host, overlay) {
            Some(to) => run_transition(to, u8::MAX),
            None => finish_transition(true),
        }
    }
}

fn start_minimize(host: HWND) -> bool {
    let Some(overlay) = animatable(host) else { return false };
    // The transition owns the overlay's cloak from here on.
    let _ = exit_overlay_bypass();
    let (Some(from), Some(monitor), Some(work)) =
        (window_rects(host, overlay), monitor_rect(host, false), monitor_rect(host, true))
    else {
        return false;
    };
    let to = transition::minimized_rect(from[0], monitor, work);
    if !begin_transition(host, overlay, from, u8::MAX, to, transition::MINIMIZE, true) {
        return false;
    }
    run_transition([to, to], 0);
    true
}

fn start_restore(host: HWND) -> bool {
    OVERLAY_BYPASS.store(false, Ordering::SeqCst);
    let Some(overlay) = animatable(host) else { return false };
    let (Some(to), Some(monitor), Some(work)) =
        (window_rects(host, overlay), monitor_rect(host, false), monitor_rect(host, true))
    else {
        return false;
    };
    let from = transition::minimized_rect(to[0], monitor, work);
    if !begin_transition(host, overlay, [from, from], 0, to[0], transition::RESTORE, false) {
        return false;
    }
    run_transition(to, u8::MAX);
    true
}

/// Toggle borderless fullscreen (covers the whole monitor). Returns the new state.
/// Preserves whether the window was NORMAL or MAXIMIZED before entering fullscreen.
pub fn toggle_fullscreen(_win: &slint::Window) -> bool {
    let Some(host) = host() else { return false };
    finish_transition(false);
    let entering = WIN_STATE.load(Ordering::Relaxed) != FULLSCREEN;
    let (state, target) = if entering {
        let cur = WIN_STATE.load(Ordering::Relaxed);
        PRE_FS_STATE.store(cur, Ordering::Relaxed);
        if cur == NORMAL {
            remember_rect(host);
        }
        (FULLSCREEN, monitor_rect(host, false))
    } else {
        let _ = exit_overlay_bypass();
        if PRE_FS_STATE.load(Ordering::Relaxed) == MAXIMIZED {
            (MAXIMIZED, monitor_rect(host, true))
        } else {
            (NORMAL, restore_target_rect(host))
        }
    };
    set_window_state(host, state, target, transition::FULLSCREEN);
    restore_transition_cursor();
    entering
}

/// Caption double-click always restores fullscreen to the saved normal rect.
pub fn toggle_maximize(_win: &slint::Window) {
    if let Some(host) = host() {
        toggle_host_maximize(host);
    }
}

fn toggle_host_maximize(host: HWND) {
    finish_transition(false);
    match WIN_STATE.load(Ordering::Relaxed) {
        FULLSCREEN => {
            let _ = exit_overlay_bypass();
            set_window_state(host, NORMAL, restore_target_rect(host), transition::FULLSCREEN);
        }
        MAXIMIZED => set_window_state(host, NORMAL, restore_target_rect(host), transition::MAXIMIZE),
        _ => {
            remember_rect(host);
            set_window_state(host, MAXIMIZED, monitor_rect(host, true), transition::MAXIMIZE);
        }
    }
    restore_transition_cursor();
}

fn restore_transition_cursor() {
    if CURSOR_HIDDEN.get() { return; }
    let Some((host, ui)) = foreground_player() else { return };
    // SAFETY: restore only a stale busy cursor over this player's windows.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{IDC_APPSTARTING, IDC_WAIT};
        let mut pt = POINT::default();
        if GetCursorPos(&raw mut pt).is_err() { return; }
        let hit = WindowFromPoint(pt);
        if hit != host && hit != ui && !IsChild(host, hit).as_bool() { return; }
        let current = GetCursor();
        if current.is_invalid() || [IDC_WAIT, IDC_APPSTARTING].iter().any(|&id| LoadCursorW(None, id).ok() == Some(current)) {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        }
    }
}

/// Enter `state` at `target`. The state and the geometry are final as soon as
/// this returns; only the picture of them is still moving.
fn set_window_state(host: HWND, state: u8, target: Option<RECT>, duration: Duration) {
    animate_geometry(host, target, duration, || {
        WIN_STATE.store(state, Ordering::Relaxed);
        apply_corner_style();
        if let Some(r) = target {
            set_rect_with_overlay(host, r, ALWAYS_ON_TOP.load(Ordering::Relaxed));
        }
        notify_state_changed();
    });
}

/// Pin the window above the others. Always honoured here — the return exists
/// for the Wayland case on the other side of the parent module's contract.
pub fn set_always_on_top(_win: &slint::Window, enabled: bool) -> bool {
    ALWAYS_ON_TOP.store(enabled, Ordering::Relaxed);
    let Some(host) = host() else { return false };
    let after = if enabled { HWND_TOPMOST } else { HWND_NOTOPMOST };
    // SAFETY: `host` valid; SWP only reorders.
    unsafe {
        let _ = SetWindowPos(host, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    true
}

/// Queue the native caption move outside the Slint input callback.
pub fn start_drag(_win: &slint::Window) {
    let Some(host) = host() else { return };
    // Return from Slint's pointer handler first. Inside it winit buffers redraws,
    // so a restore followed by a synchronous move loop leaves a black surface.
    // SAFETY: the message carries no borrowed data and targets our own host.
    unsafe { let _ = PostMessageW(Some(host), BEGIN_CAPTION_DRAG, WPARAM(0), LPARAM(0)); }
}

fn begin_caption_drag(host: HWND) {
    finish_transition(false);
    let cur = WIN_STATE.load(Ordering::Relaxed);
    if matches!(cur, MAXIMIZED | FULLSCREEN) {
        let _ = exit_overlay_bypass();
        let mut pt = POINT::default();
        let has_pt = unsafe { GetCursorPos(&raw mut pt).is_ok() };
        let max_rect = current_rect(host);
        let saved = restore_target_rect(host);
        WIN_STATE.store(NORMAL, Ordering::Relaxed);
        apply_corner_style();
        if let (true, Some(mr), Some(sr)) = (has_pt, max_rect, saved) {
            let max_w = (mr.right - mr.left).max(1) as f64;
            let frac = ((pt.x - mr.left) as f64 / max_w).clamp(0.15, 0.85);
            let rw = sr.right - sr.left;
            let rh = sr.bottom - sr.top;
            let nx = pt.x - (rw as f64 * frac) as i32;
            // SAFETY: the drag is queued to this live host.
            let inset = (18 * unsafe { GetDpiForWindow(host) }.max(96) / 96) as i32;
            let ny = (pt.y - inset).max(mr.top);
            set_rect_with_overlay(
                host,
                RECT { left: nx, top: ny, right: nx + rw, bottom: ny + rh },
                ALWAYS_ON_TOP.load(Ordering::Relaxed),
            );
        } else {
            restore_rect(host);
        }
        notify_state_changed();
        // The resize invalidated the overlay. Paint its new size once before
        // Windows moves it, without first erasing it with the black class brush.
        let raw = OVERLAY.load(Ordering::Relaxed);
        if raw != 0 {
            let ui = HWND(raw as _);
            // SAFETY: live overlay on this UI thread, outside Slint dispatch.
            unsafe {
                let _ = RedrawWindow(Some(ui), None, None, RDW_INVALIDATE | RDW_NOERASE | RDW_UPDATENOW);
            }
        }
    }
    // SAFETY: the host is live. HTCAPTION expects signed screen coordinates.
    unsafe {
        let _ = ReleaseCapture();
        let mut pt = POINT::default();
        if GetCursorPos(&raw mut pt).is_ok() {
            let screen = (pt.x as u16 as isize) | ((pt.y as u16 as isize) << 16);
            SendMessageW(host, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(screen)));
        }
    }
    release_stuck_button();
}

pub fn minimize(_win: &slint::Window) {
    if let Some(host) = host() {
        minimize_host(host);
    }
}

fn minimize_host(host: HWND) {
    finish_transition(false);
    if !start_minimize(host) {
        // SAFETY: `host` valid; ShowWindow only changes show-state.
        unsafe {
            let _ = ShowWindow(host, SW_MINIMIZE);
        }
    }
}

/// Slint supplies the idle request. Never change ShowCursor's thread counter.
pub fn set_cursor_hidden(_win: &slint::Window, hidden: bool) {
    request_player_cursor(hidden);
}

fn request_player_cursor(hidden: bool) {
    if CURSOR_HIDDEN.replace(hidden) != hidden {
        apply_player_cursor(hidden);
    }
}

fn foreground_player() -> Option<(HWND, HWND)> {
    let host = host()?;
    let ui = HWND(OVERLAY.load(Ordering::Relaxed) as _);
    // SAFETY: read-only query on the window thread.
    let active = unsafe { GetForegroundWindow() };
    (!ui.is_invalid() && (active == host || active == ui)).then_some((host, ui))
}

fn hide_client_cursor(l: LPARAM) -> bool {
    l.0 as u16 == HTCLIENT as u16 && CURSOR_HIDDEN.get()
        && foreground_player().is_some()
}

fn clear_player_cursor() {
    // SAFETY: called only for our active player client on its UI thread.
    unsafe { SetCursor(None); }
    CURSOR_CLEARED.set(true);
}

fn apply_player_cursor(hidden: bool) {
    // SAFETY: UI thread only. SetCursor affects this input queue. Leave other
    // windows and stock shapes (links, text and sizing edges) alone.
    unsafe {
        if !hidden {
            if CURSOR_CLEARED.replace(false) && GetCursor().is_invalid() {
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(arrow));
                }
            }
            return;
        }
        let Some((host, ui)) = foreground_player() else { return };
        let mut pt = POINT::default();
        if GetCursorPos(&raw mut pt).is_err() { return; }
        let hit = WindowFromPoint(pt);
        if (hit == ui && grabbed_edge(ui).is_none())
            || (OVERLAY_BYPASS.load(Ordering::Relaxed) && (hit == host || IsChild(host, hit).as_bool()))
        {
            clear_player_cursor();
        }
    }
}

/// The host's handle for anything outside this module that needs to name the
/// player's window — a native dialog's owner, and nothing else so far.
///
/// The host rather than the overlay, because it is the window the shell knows:
/// it carries the taskbar button, and a dialog owned by it is modal to the
/// player as a whole.
pub fn host_handle() -> Option<std::num::NonZeroIsize> {
    std::num::NonZeroIsize::new(HOST.load(Ordering::Relaxed))
}

/// Whether a native dialog has to be owned by the player to be seen at all.
///
/// Ownership is what puts a dialog above a topmost window, and the player is
/// topmost only while pinned. Everywhere else it buys nothing —
/// and it is not free: an owned dialog talks to its owner's thread while it
/// opens, and this player's is busy drawing video. Owned from a normal window,
/// the picker came up markedly later than the same dialog does from
/// applications whose main thread is idle.
pub fn dialog_needs_owner() -> bool {
    WIN_STATE.load(Ordering::Relaxed) == FULLSCREEN || ALWAYS_ON_TOP.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::{
        overlay_rect, should_wake_move, system_size_command, SizeCommand, FULLSCREEN, MAXIMIZED,
        NORMAL, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE,
    };

    #[test]
    fn system_maximize_and_restore_follow_the_state_kept_here() {
        // The mouse adds low bits to the command; they must not matter.
        let max = SC_MAXIMIZE as usize | 2;
        let restore = SC_RESTORE as usize | 2;
        assert_eq!(system_size_command(max, NORMAL, false), SizeCommand::Toggle);
        assert_eq!(system_size_command(max, MAXIMIZED, false), SizeCommand::Ignore);
        assert_eq!(system_size_command(max, FULLSCREEN, false), SizeCommand::Ignore);
        assert_eq!(system_size_command(restore, MAXIMIZED, false), SizeCommand::Toggle);
        assert_eq!(system_size_command(restore, NORMAL, false), SizeCommand::Default);
        assert_eq!(system_size_command(SC_MINIMIZE as usize, MAXIMIZED, false), SizeCommand::Minimize);
        assert_eq!(system_size_command(SC_MINIMIZE as usize, NORMAL, true), SizeCommand::Default);
        // Coming back from the taskbar stays with the system.
        assert_eq!(system_size_command(restore, MAXIMIZED, true), SizeCommand::Default);
        assert_eq!(system_size_command(max, MAXIMIZED, true), SizeCommand::Restore);
    }

    #[test]
    fn caption_hit_test_scales_to_eight_logical_pixels() {
        for (dpi, end) in [(96, 8), (120, 10), (144, 12), (192, 16)] {
            assert!(!super::caption_edge(-1, dpi));
            assert!(super::caption_edge(0, dpi));
            assert!(super::caption_edge(end - 1, dpi));
            assert!(!super::caption_edge(end, dpi));
        }
    }

    #[test]
    fn bypass_move_threshold_ignores_stationary_jitter_and_wakes_on_motion() {
        assert!(!should_wake_move(500, 300, 500, 300));
        assert!(!should_wake_move(500, 300, 501, 299));
        assert!(should_wake_move(500, 300, 502, 300));
        assert!(should_wake_move(500, 300, 500, 298));
    }

    #[test]
    fn overlay_rect_windowed_matches_client_and_fullscreen_overhangs_by_1px() {
        assert_eq!(overlay_rect(100, 50, 1280, 720, false), (100, 50, 1280, 720));
        assert_eq!(overlay_rect(0, 0, 1920, 1080, true), (-1, -1, 1922, 1082));
        assert_eq!(overlay_rect(-1920, 0, 1920, 1080, true), (-1921, -1, 1922, 1082));
    }
}
