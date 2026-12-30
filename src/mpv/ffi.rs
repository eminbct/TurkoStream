use std::ffi::c_void;
use std::os::raw::{c_char, c_double, c_int};
use std::sync::{Arc, Mutex, OnceLock};

use libloading::Library;

use super::types::{MpvEvent, MpvNode};
#[cfg(unix)]
use super::types::{MpvRenderContext, MpvRenderParam, MpvRenderUpdateFn};
use crate::error::MpvError;

type MpvHandle = *mut c_void;

/// All mpv function pointers, resolved once at startup. The `Library` is kept
/// alive to ensure the pointers remain valid.
pub struct MpvFfi {
    _lib: Library,
    pub create: unsafe extern "C" fn() -> MpvHandle,
    pub initialize: unsafe extern "C" fn(MpvHandle) -> c_int,
    pub terminate_destroy: unsafe extern "C" fn(MpvHandle),
    pub set_option_string: unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int,
    // Typed pre-init options. Only `wid` needs it: mpv takes the window handle
    // as an int64 and rejects it as a string.
    pub set_option: unsafe extern "C" fn(MpvHandle, *const c_char, c_int, *const c_void) -> c_int,
    pub command: unsafe extern "C" fn(MpvHandle, *const *const c_char) -> c_int,
    // A command with a result node: the hover-preview worker's `screenshot-raw`.
    pub command_ret: unsafe extern "C" fn(MpvHandle, *const *const c_char, *mut MpvNode) -> c_int,
    pub free_node_contents: unsafe extern "C" fn(*mut MpvNode),
    pub set_property: unsafe extern "C" fn(MpvHandle, *const c_char, c_int, *const c_void) -> c_int,
    pub set_property_string: unsafe extern "C" fn(MpvHandle, *const c_char, *const c_char) -> c_int,
    pub get_property: unsafe extern "C" fn(MpvHandle, *const c_char, c_int, *mut c_void) -> c_int,
    pub get_property_string: unsafe extern "C" fn(MpvHandle, *const c_char) -> *mut c_char,
    pub observe_property: unsafe extern "C" fn(MpvHandle, u64, *const c_char, c_int) -> c_int,
    pub wait_event: unsafe extern "C" fn(MpvHandle, c_double) -> *mut MpvEvent,
    pub wakeup: unsafe extern "C" fn(MpvHandle),
    pub hook_add: unsafe extern "C" fn(MpvHandle, u64, *const c_char, c_int) -> c_int,
    pub hook_continue: unsafe extern "C" fn(MpvHandle, u64) -> c_int,
    // Log messages as events: Vision listens at error level for libplacebo
    // rejecting a user shader, and only while it has shaders loaded.
    pub request_log_messages: unsafe extern "C" fn(MpvHandle, *const c_char) -> c_int,
    pub free: unsafe extern "C" fn(*mut c_void),
    // Render API, and so the underlay only — Windows gives mpv a window and
    // never resolves these.
    #[cfg(unix)]
    pub render_context_create: unsafe extern "C" fn(*mut MpvRenderContext, MpvHandle, *mut MpvRenderParam) -> c_int,
    #[cfg(unix)]
    pub render_context_set_update_callback: unsafe extern "C" fn(MpvRenderContext, MpvRenderUpdateFn, *mut c_void),
    // Acknowledges the update callback and re-arms it: mpv coalesces frame
    // notifications until this is called, so it must run each render.
    #[cfg(unix)]
    pub render_context_update: unsafe extern "C" fn(MpvRenderContext) -> u64,
    #[cfg(unix)]
    pub render_context_render: unsafe extern "C" fn(MpvRenderContext, *mut MpvRenderParam) -> c_int,
    #[cfg(unix)]
    pub render_context_free: unsafe extern "C" fn(MpvRenderContext),
}

// Function pointers are just addresses — safe to share across threads.
unsafe impl Send for MpvFfi {}
unsafe impl Sync for MpvFfi {}

static START: Mutex<()> = Mutex::new(());
static FFI: OnceLock<Arc<MpvFfi>> = OnceLock::new();

/// What to do about a libmpv that will not load, one step per line.
///
/// Failing to find it is the one error that stops the app dead, and the fix is
/// not guessable from a list of sonames. Written once because it is read twice:
/// the window says it to the user, who is looking at a player that will not
/// play, and the log line says it to whoever reads logs. A distribution's
/// package name is exactly the sort of detail that rots when it is kept in two
/// places.
#[cfg(unix)]
pub const INSTALL_STEPS: &str =
    "Arch: pacman -S mpv\nDebian/Ubuntu: apt install libmpv2\nFedora: dnf install mpv-libs";

#[cfg(windows)]
pub const INSTALL_STEPS: &str = "Oynatma bileşeni eksik veya uyumsuz. TurkoStream kurulumunu onarın.";

#[cfg(windows)]
pub(crate) const LIB_CANDIDATES: &[&str] = &[
    "media/standard/libmpv-2.dll", "libmpv-2.dll", "binaries/libmpv-2.dll",
];
#[cfg(windows)]
pub(crate) const STANDARD: &str = "2955580b1d90a3942d07c3b3e201869e9ed3b5c26805f1980359fc89377aeb0b";
#[cfg(windows)]
const RIFE_MODEL_SHA256: &str = "272865839c49405985e58851e9ffaf49024c0d9509e14db5138dbd6403c9befb";
/// `media/rife/rife.dll`, the engine behind libmpv's `rife` filter.
/// Both DLLs come from the media build repository, see `THIRD_PARTY.md`.
#[cfg(windows)]
const RIFE_DLL_SHA256: &str = "ab9ea3ecdd3b4f7f03dc2b6ee52be1e6bb3ccf05696906d28825ee980afc9861";

#[cfg(windows)]
fn strip_verbatim(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
}

/// What `vf_rife` loads: absolute paths of files with the pinned hashes.
#[derive(Debug)]
pub(crate) struct RifeFiles {
    pub dll: String,
    pub model: String,
    /// Open without write or delete sharing: nobody can put other files in
    /// their place between this check and libmpv loading them.
    _held: [std::fs::File; 2],
}

/// `media/rife` beside the exe, checked once. `None`: not there, or not ours.
pub(crate) fn rife_files() -> Option<&'static RifeFiles> {
    #[cfg(windows)]
    {
        static FILES: OnceLock<Option<RifeFiles>> = OnceLock::new();
        FILES
            .get_or_init(|| {
                let root = std::env::current_exe().ok()?.parent()?.canonicalize().ok()?;
                verify_rife(&root, RIFE_DLL_SHA256, RIFE_MODEL_SHA256)
            })
            .as_ref()
    }
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
fn verify_rife(root: &std::path::Path, dll_sha256: &str, model_sha256: &str) -> Option<RifeFiles> {
    const DLL: &str = r"media\rife\rife.dll";
    const MODEL: &str = r"media\rife\models\rife-4.25.lite-exits.gguf";
    let held = [verified_file(root, DLL, dll_sha256)?, verified_file(root, MODEL, model_sha256)?];
    Some(RifeFiles { dll: strip_verbatim(&root.join(DLL)), model: strip_verbatim(&root.join(MODEL)), _held: held })
}

#[cfg(windows)]
fn verified_file(root: &std::path::Path, name: &str, expected: &str) -> Option<std::fs::File> {
    use sha2::{Digest, Sha256};
    use std::os::windows::fs::OpenOptionsExt;
    let path = root.join(name);
    // Hold a read-only share through LoadLibraryEx. Reject links outside the installation.
    let mut file = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).ok()?;
    if path.canonicalize().ok()? != path { return None; }
    let mut hash = Sha256::new();
    std::io::copy(&mut std::io::BufReader::with_capacity(256 * 1024, &mut file), &mut hash).ok()?;
    (format!("{:x}", hash.finalize()) == expected).then_some(file)
}

impl MpvFfi {
    #[cfg(unix)]
    pub fn global() -> Result<&'static Self, MpvError> {
        FFI.get().map(Arc::as_ref).ok_or(MpvError::NotInitialized)
    }

    pub fn init() -> Result<Arc<Self>, MpvError> {
        if let Some(ffi) = FFI.get() { return Ok(ffi.clone()); }
        let _guard = START.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ffi) = FFI.get() { return Ok(ffi.clone()); }
        #[cfg(windows)]
        let lib = LIB_CANDIDATES.iter().find_map(|name| Self::pinned(name, STANDARD));
        #[cfg(unix)]
        let lib = ["libmpv.so.2", "libmpv.so.1", "libmpv.so"].iter().find_map(|name| {
            Self::resolve(unsafe { Library::new(name).ok()? }).ok()
        });
        let ffi = Arc::new(lib.ok_or_else(|| MpvError::LibraryLoad(INSTALL_STEPS.into()))?);
        Ok(FFI.get_or_init(|| ffi).clone())
    }

    #[cfg(windows)]
    fn pinned(name: &str, expected: &str) -> Option<Self> {
        use windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32;
        let root = std::env::current_exe().ok()?.parent()?.canonicalize().ok()?;
        let _file = verified_file(&root, name, expected)?;
        // Both pinned builds import only system/driver libraries.
        let lib = unsafe {
            libloading::os::windows::Library::load_with_flags(root.join(name), LOAD_LIBRARY_SEARCH_SYSTEM32.0)
        }.ok()?;
        Self::resolve(lib.into()).ok()
    }

    fn resolve(lib: Library) -> Result<Self, MpvError> {
        unsafe {
            let ffi = Self {
                create: *lib.get(b"mpv_create").map_err(|e| MpvError::symbol("mpv_create", e))?,
                initialize: *lib.get(b"mpv_initialize").map_err(|e| MpvError::symbol("mpv_initialize", e))?,
                terminate_destroy: *lib.get(b"mpv_terminate_destroy").map_err(|e| MpvError::symbol("mpv_terminate_destroy", e))?,
                set_option_string: *lib.get(b"mpv_set_option_string").map_err(|e| MpvError::symbol("mpv_set_option_string", e))?,
                set_option: *lib.get(b"mpv_set_option").map_err(|e| MpvError::symbol("mpv_set_option", e))?,
                command: *lib.get(b"mpv_command").map_err(|e| MpvError::symbol("mpv_command", e))?,
                command_ret: *lib.get(b"mpv_command_ret").map_err(|e| MpvError::symbol("mpv_command_ret", e))?,
                free_node_contents: *lib.get(b"mpv_free_node_contents").map_err(|e| MpvError::symbol("mpv_free_node_contents", e))?,
                set_property: *lib.get(b"mpv_set_property").map_err(|e| MpvError::symbol("mpv_set_property", e))?,
                set_property_string: *lib.get(b"mpv_set_property_string").map_err(|e| MpvError::symbol("mpv_set_property_string", e))?,
                get_property: *lib.get(b"mpv_get_property").map_err(|e| MpvError::symbol("mpv_get_property", e))?,
                get_property_string: *lib.get(b"mpv_get_property_string").map_err(|e| MpvError::symbol("mpv_get_property_string", e))?,
                observe_property: *lib.get(b"mpv_observe_property").map_err(|e| MpvError::symbol("mpv_observe_property", e))?,
                wait_event: *lib.get(b"mpv_wait_event").map_err(|e| MpvError::symbol("mpv_wait_event", e))?,
                hook_add: *lib.get(b"mpv_hook_add").map_err(|e| MpvError::symbol("mpv_hook_add", e))?,
                hook_continue: *lib.get(b"mpv_hook_continue").map_err(|e| MpvError::symbol("mpv_hook_continue", e))?,
                wakeup: *lib.get(b"mpv_wakeup").map_err(|e| MpvError::symbol("mpv_wakeup", e))?,
                request_log_messages: *lib.get(b"mpv_request_log_messages").map_err(|e| MpvError::symbol("mpv_request_log_messages", e))?,
                free: *lib.get(b"mpv_free").map_err(|e| MpvError::symbol("mpv_free", e))?,
                #[cfg(unix)]
                render_context_create: *lib.get(b"mpv_render_context_create").map_err(|e| MpvError::symbol("mpv_render_context_create", e))?,
                #[cfg(unix)]
                render_context_set_update_callback: *lib.get(b"mpv_render_context_set_update_callback").map_err(|e| MpvError::symbol("mpv_render_context_set_update_callback", e))?,
                #[cfg(unix)]
                render_context_update: *lib.get(b"mpv_render_context_update").map_err(|e| MpvError::symbol("mpv_render_context_update", e))?,
                #[cfg(unix)]
                render_context_render: *lib.get(b"mpv_render_context_render").map_err(|e| MpvError::symbol("mpv_render_context_render", e))?,
                #[cfg(unix)]
                render_context_free: *lib.get(b"mpv_render_context_free").map_err(|e| MpvError::symbol("mpv_render_context_free", e))?,
                _lib: lib,
            };
            Ok(ffi)
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn motion_dll_local_files_require_exact_digest() {
        let dir = std::env::temp_dir().join(format!("ks-mpv-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir(&dir).unwrap();
        let root = dir.canonicalize().unwrap();
        let name = LIB_CANDIDATES[0];
        assert!(verified_file(&root, name, STANDARD).is_none());
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"abc").unwrap();
        assert!(verified_file(&root, name, STANDARD).is_none());
        assert!(verified_file(&root, name, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rife_files_needs_both_files_unlinked_and_unchanged() {
        const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let dir = std::env::temp_dir().join(format!("ks-rife-{}-{:?}", std::process::id(), std::thread::current().id()));
        let real = dir.join("real/media/rife");
        std::fs::create_dir_all(real.join("models")).unwrap();
        let root = dir.join("real").canonicalize().unwrap();
        let (dll, model) = (real.join("rife.dll"), real.join("models/rife-4.25.lite-exits.gguf"));
        let check = |root: &std::path::Path| verify_rife(root, ABC, ABC);
        assert!(check(&root).is_none(), "nothing there");
        std::fs::write(&dll, b"abc").unwrap();
        assert!(check(&root).is_none(), "no model");
        std::fs::write(&model, b"abd").unwrap();
        assert!(check(&root).is_none(), "another model");
        std::fs::write(&model, b"abc").unwrap();
        assert!(verify_rife(&root, "", ABC).is_none(), "no build is pinned");

        let ok = check(&root).expect("both are ours");
        for (path, file) in [(&ok.dll, &dll), (&ok.model, &model)] {
            assert!(!path.starts_with(r"\\?\") && std::path::Path::new(path).is_absolute() && !path.contains('/'), "{path}");
            assert_eq!(std::fs::read(path).unwrap(), b"abc");
            // Held: neither changed nor replaced while the app runs.
            assert!(std::fs::write(file, b"evil").is_err() && std::fs::remove_file(file).is_err());
        }
        drop(ok);
        std::fs::write(&dll, b"evil").unwrap();
        assert!(check(&root).is_none(), "tampered");
        std::fs::write(&dll, b"abc").unwrap();

        // The right files, reached through a directory junction.
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(other.join("media")).arg(dir.join("real").join("media")).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(other.join("media/rife/rife.dll").is_file());
        assert!(check(&other.canonicalize().unwrap()).is_none(), "a junction");
        std::fs::remove_dir(other.join("media")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
