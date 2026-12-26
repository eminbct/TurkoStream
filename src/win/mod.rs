//! Native window chrome behind the frameless UI: file drops, fullscreen,
//! maximize, minimize, always-on-top, the title-bar drag and cursor visibility.
//!
//! mpv renders into this same window's framebuffer as an OpenGL underlay (see
//! `crate::video_render`), so there is only ONE window — no separate video
//! window to position or keep in z-order.
//!
//! Every function takes the `slint::Window` it acts on, and reads the native
//! handle from it each time rather than caching one. The handle does not exist
//! until the event loop has pumped, so a cached handle is a null that every
//! caller then has to remember to check.
//!
//! The two implementations are not symmetric, and deliberately so. Windows
//! needs a WndProc subclass to keep the non-client frame from ever being
//! painted, so it drives all of this through Win32 directly. Everywhere else
//! winit already owns the frameless window, the compositor runs the move loop
//! and file drops arrive as ordinary events — so the Unix module asks winit for
//! the four things Slint does not expose and defers to Slint for the rest.
//!
//! ## Contract
//!
//! - `attach_ui` (Windows) returns `false` while the native window does not
//!   exist yet, which is the caller's signal to keep trying. Linux hooks
//!   everything before `show` instead, through `install_event_filter`.
//! - `set_always_on_top` returns whether the request actually took effect. It
//!   cannot on Wayland, where the protocol gives a client no way to raise
//!   itself, and the UI has to show the real state rather than a dead toggle.

#[cfg(windows)]
mod transition;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    adopt_host, apply_initial_placement, attach_ui, capture_placement, dialog_needs_owner,
    dwm_refresh_hz, hide_all, host_handle, is_fullscreen, is_maximized, minimize,
    monitor_refresh_hz, monitor_size, reveal,
    set_always_on_top, set_cursor_hidden, set_drop_handler, set_edge_handler, set_f11_handler, set_overlay_bypass,
    set_placement_handler, set_reduce_motion, set_theme_handler, set_wake_handler, set_window_state_handler,
    start_drag, system_dark, toggle_fullscreen, toggle_maximize, OverlayWake,
};

#[cfg(unix)]
mod linux;
#[cfg(unix)]
pub use linux::{
    install_event_filter, minimize, set_always_on_top, set_cursor_hidden, set_drop_handler,
    set_reduce_motion, set_text_zoom, start_drag, toggle_fullscreen, toggle_maximize,
};
