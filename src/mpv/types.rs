use std::ffi::c_void;
use std::os::raw::{c_char, c_int};

/// mpv property format identifiers.
pub const MPV_FORMAT_NONE: c_int = 0;
pub const MPV_FORMAT_STRING: c_int = 1;
pub const MPV_FORMAT_FLAG: c_int = 3;
pub const MPV_FORMAT_INT64: c_int = 4;
pub const MPV_FORMAT_DOUBLE: c_int = 5;
pub const MPV_FORMAT_NODE: c_int = 6;
pub const MPV_FORMAT_NODE_ARRAY: c_int = 7;
pub const MPV_FORMAT_NODE_MAP: c_int = 8;
pub const MPV_FORMAT_BYTE_ARRAY: c_int = 9;

/// `mpv_node` (client.h). Only read for `screenshot-raw`'s result map.
#[repr(C)]
pub struct MpvNode {
    pub u: MpvNodeU,
    pub format: c_int,
}
#[repr(C)]
pub union MpvNodeU {
    pub string: *mut c_char,
    pub flag: c_int,
    pub int64: i64,
    pub double_: f64,
    pub list: *mut MpvNodeList,
    pub ba: *mut MpvByteArray,
}
#[repr(C)]
pub struct MpvNodeList {
    pub num: c_int,
    pub values: *mut MpvNode,
    pub keys: *mut *mut c_char,
}
#[repr(C)]
pub struct MpvByteArray {
    pub data: *mut c_void,
    pub size: usize,
}

/// mpv event identifiers (from client.h's `mpv_event_id`).
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
pub const MPV_EVENT_LOG_MESSAGE: c_int = 2;
pub const MPV_EVENT_START_FILE: c_int = 6;
pub const MPV_EVENT_END_FILE: c_int = 7;
pub const MPV_EVENT_FILE_LOADED: c_int = 8;
pub const MPV_EVENT_SEEK: c_int = 20;
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
pub const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;
pub const MPV_EVENT_HOOK: c_int = 25;

/// Payload of `MPV_EVENT_HOOK`.
#[repr(C)]
pub struct MpvEventHook {
    pub name: *const c_char,
    pub id: u64,
}

/// Raw mpv event as returned by `mpv_wait_event`.
#[repr(C)]
pub struct MpvEvent {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

/// `mpv_event_end_file`: why a file stopped (`mpv_end_file_reason`).
#[repr(C)]
pub struct MpvEventEndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
}

/// `mpv_event_start_file`.
#[repr(C)]
pub struct MpvEventStartFile {
    pub playlist_entry_id: i64,
}
pub const MPV_END_FILE_REASON_ERROR: c_int = 4;

/// `mpv_event_log_message`.
#[repr(C)]
pub struct MpvEventLogMessage {
    pub prefix: *const c_char,
    pub level: *const c_char,
    pub text: *const c_char,
    pub log_level: c_int,
}

/// Property change data within an mpv event.
#[repr(C)]
pub struct MpvEventProperty {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

// ---------------------------------------------------------------------------
// Render API (render.h / render_gl.h) — the OpenGL underlay path.
//
// mpv renders the current frame into an OpenGL framebuffer we own, inside
// Slint's `BeforeRendering` notifier, so the video sits under the UI in the
// SAME window (no second HWND). ABI-stable since libmpv's render API landed.
// ---------------------------------------------------------------------------

/// Opaque render-context handle (`mpv_render_context*`).
#[cfg(unix)]
pub type MpvRenderContext = *mut c_void;

/// `mpv_render_param_type` — only the values we use.
#[cfg(unix)]
pub const MPV_RENDER_PARAM_INVALID: c_int = 0;
#[cfg(unix)]
pub const MPV_RENDER_PARAM_API_TYPE: c_int = 1;
#[cfg(unix)]
pub const MPV_RENDER_PARAM_OPENGL_INIT_PARAMS: c_int = 2;
#[cfg(unix)]
pub const MPV_RENDER_PARAM_OPENGL_FBO: c_int = 3;
#[cfg(unix)]
pub const MPV_RENDER_PARAM_FLIP_Y: c_int = 4;
// Whether `mpv_render_context_render` blocks until the frame it drew is due on
// screen. Passed per render; see `crate::video_render` for why this one is
// turned off.
#[cfg(unix)]
pub const MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
// The display-server connection, handed over at context creation. This is what
// lets libmpv open a VA display and hardware-decode: without it the interop
// cannot be initialised and mpv falls back to software decoding in silence.
// Absent on Windows, where mpv owns its window and opens its own interop.
#[cfg(unix)]
pub const MPV_RENDER_PARAM_X11_DISPLAY: c_int = 8;
#[cfg(unix)]
pub const MPV_RENDER_PARAM_WL_DISPLAY: c_int = 9;

/// `MPV_RENDER_API_TYPE_OPENGL` — the NUL-terminated API-type string.
#[cfg(unix)]
pub const MPV_RENDER_API_TYPE_OPENGL: &[u8] = b"opengl\0";

/// One entry of the NUL-terminated (`type == 0`) render-param array.
#[cfg(unix)]
#[repr(C)]
pub struct MpvRenderParam {
    pub type_: c_int,
    pub data: *mut c_void,
}

/// `mpv_opengl_init_params` — how mpv resolves GL functions at context creation.
#[cfg(unix)]
#[repr(C)]
pub struct MpvOpenGLInitParams {
    pub get_proc_address: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    pub get_proc_address_ctx: *mut c_void,
}

/// `mpv_opengl_fbo` — the target framebuffer mpv draws into.
#[cfg(unix)]
#[repr(C)]
pub struct MpvOpenGLFbo {
    pub fbo: c_int,
    pub w: c_int,
    pub h: c_int,
    pub internal_format: c_int,
}

/// The update-callback signature mpv calls when a new frame is available.
#[cfg(unix)]
pub type MpvRenderUpdateFn = unsafe extern "C" fn(*mut c_void);
