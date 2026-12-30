//! UI bridge: wires the Slint `MainWindow` callbacks to the services/mpv layer.
//! One module per domain — each owns its helpers and registers its own
//! callbacks in `wire`. `app` additionally drives the mpv lifecycle and the
//! event-to-UI marshalling.

use std::sync::{Arc, OnceLock};

use crate::state::{AppState, MpvState};
use crate::MainWindow;

/// Shared tokio runtime for off-thread work (HTTP search/translate, ffmpeg, and
/// the system file dialog). Lives for the whole program; results marshal back
/// via `slint::invoke_from_event_loop`.
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        // The work here waits on the network and the engine; CPU-heavy parts
        // (image decode, ffmpeg) run on the blocking pool. One worker per core
        // (12 on a 6-core SMT CPU) only added idle threads.
        let n = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 4));
        tokio::runtime::Builder::new_multi_thread().worker_threads(n).enable_all().build().expect("tokio runtime")
    })
}

/// The window a system dialog should belong to, or `None` when it is better off
/// belonging to nothing.
///
/// Owned dialogs remain above fullscreen and explicitly pinned players.
/// Fullscreen itself uses the normal z-order so Alt+Tab can switch apps.
///
/// Only there, though: `win::dialog_needs_owner` says what ownership costs
/// everywhere else.
#[cfg(windows)]
pub(crate) fn dialog_parent() -> Option<DialogParent> {
    crate::win::dialog_needs_owner()
        .then(crate::win::host_handle)
        .flatten()
        .map(DialogParent)
}

/// A bare window handle that can cross to the thread the dialog runs on.
///
/// The dialog is opened off the UI thread — see `pick_async` — and an `HWND` is
/// not `Send`. Carrying the handle as an integer and rebuilding it there is
/// sound because the window outlives every dialog it owns: it is the player's
/// own window, and closing it ends the process.
#[cfg(windows)]
pub(crate) struct DialogParent(std::num::NonZeroIsize);

// SAFETY: the value is an integer in transit; the window it names is owned by
// the process and outlives any dialog raised over it.
#[cfg(windows)]
unsafe impl Send for DialogParent {}

#[cfg(windows)]
impl raw_window_handle::HasWindowHandle for DialogParent {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        let raw = raw_window_handle::Win32WindowHandle::new(self.0);
        // SAFETY: the handle names a live window for as long as `self` exists.
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(raw.into()) })
    }
}

#[cfg(windows)]
impl raw_window_handle::HasDisplayHandle for DialogParent {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(raw_window_handle::DisplayHandle::windows())
    }
}

/// A file dialog that belongs to the player's window. Every picker is built
/// through here, for the reason `dialog_parent` gives.
pub(crate) fn dialog() -> rfd::FileDialog {
    let d = rfd::FileDialog::new();
    #[cfg(windows)]
    if let Some(parent) = dialog_parent() {
        return d.set_parent(&parent);
    }
    d
}

/// Run a system file dialog OFF the UI thread, then hand the picked value back
/// to the UI thread. Every rfd picker must go through here: a blocking dialog on
/// the event-loop thread stalls the render loop — the video image freezes (audio
/// keeps going) and folder browsing fights mpv's decode for the CPU.
pub(crate) fn pick_async<T: Send + 'static>(
    pick: impl FnOnce() -> Option<T> + Send + 'static,
    then: impl FnOnce(T) + Send + 'static,
) {
    runtime().spawn_blocking(move || {
        if let Some(v) = pick() {
            let _ = slint::invoke_from_event_loop(move || then(v));
        }
    });
}

pub mod app;
pub mod catalog;
pub mod credits;
pub mod detail_check;
pub mod episodes;
pub mod fusion;
pub mod fusion_visual;
pub mod health;
pub mod images;
pub mod keys;
pub use turkostream_sources::media_id;
pub mod motion;
#[cfg(windows)]
pub mod nav;
pub mod now_playing;
pub mod panels;
pub mod party;
pub mod persist;
pub mod playback;
pub mod playlist;
pub mod settings;
pub mod smartskip;
pub mod sources;
pub mod thumb;
pub mod subfiles;
pub mod subtitle;
pub mod tracks;
pub mod video;
pub mod vision;
pub mod window;

/// Register every domain's callbacks on the window.
pub fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    now_playing::wire(ui, mpv_state, app_state);
    party::wire(ui, mpv_state, app_state);
    app::wire(ui, mpv_state, app_state);
    playback::wire(ui, mpv_state, app_state);
    window::wire(ui, app_state);
    crate::liquid_glass::wire(ui);
    tracks::wire(ui, mpv_state, app_state);
    subtitle::wire(ui, mpv_state, app_state);
    video::wire(ui, mpv_state, app_state);
    vision::wire(ui, mpv_state, app_state);
    motion::wire(ui, mpv_state, app_state);
    playlist::wire(ui, mpv_state);
    settings::wire(ui, mpv_state, app_state);
    panels::wire(ui, mpv_state, app_state);
    keys::wire(ui, mpv_state, app_state);
    thumb::wire(ui, mpv_state, app_state);
    catalog::wire(ui, mpv_state, app_state);
    smartskip::wire(ui, mpv_state, app_state);
    fusion::wire(ui, mpv_state, app_state);
}
