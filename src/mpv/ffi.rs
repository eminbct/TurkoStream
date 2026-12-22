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
const STANDARD: &str = "88504ee5560942a955405e99dfb5971368e4cf851321f36565bf2a667271db1b";
#[cfg(windows)]
const VSSCRIPT_SHA256: &str = "97c095603191daf0b3d4faf0f393fc2b267f0d1d8f3e09cb764f5162104dc775";
#[cfg(windows)]
const LIBVAPOURSYNTH_SHA256: &str = "7085e291aa73fb60515b22fe87d0b76fa5b076cd069f2e49aebadf8b93bacb63";
#[cfg(windows)]
const SVPFLOW1_SHA256: &str = "ce598857f357c744d6880e428a2a81a6dab49f1bb31c9e6d4e1d7f4ca4ff2d0a";
#[cfg(windows)]
const SVPFLOW2_SHA256: &str = "b400f607ce4610c9930a8bd11de519906e6efaffb2e4b02778f2f4619e3fa8fa";

#[cfg(windows)]
static VS_READY: OnceLock<bool> = OnceLock::new();

#[cfg(windows)]
fn strip_verbatim(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
}

/// Optional, outside the VapourSynth autoload directory. A missing model
/// must never prevent the default interpolator from loading.
pub(crate) fn rife_path() -> Option<String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        for root in exe.ancestors().skip(1).take(if cfg!(test) { 4 } else { 1 }) {
            let root = root.canonicalize().ok()?;
            let dll = "media/vapoursynth/rife/rife.dll";
            if !root.join(dll).is_file() { continue; }
            let _dll = verified_file(&root, dll, "36a25b471be88e6f915320c818022dc8657dd9beac22a8c3158bd7f4260cc410")?;
            let model = "media/vapoursynth/rife/models/rife-v4.25-lite_ensembleFalse/flownet";
            let _bin = verified_file(&root, &format!("{model}.bin"), "350a15e464bea5ad378e06c0fb43996e90a0d35653d5a6ef6bc980d832538fb7")?;
            let _param = verified_file(&root, &format!("{model}.param"), "f750ec6723f05a800c8fb07ac0bf3537e741b6ff7fe61b3894e407bd10373a63")?;
            return Some(strip_verbatim(&root.join(dll)));
        }
    }
    None
}

#[cfg(windows)]
fn verify_vapoursynth_root(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let vs_dir = root.join("media/vapoursynth");
    if !vs_dir.join("python3.dll").is_file() || !vs_dir.join("python.exe").is_file() {
        return None;
    }
    let vsscript_rel = if vs_dir.join("Lib/site-packages/vapoursynth/vsscript.dll").is_file() {
        "media/vapoursynth/Lib/site-packages/vapoursynth/vsscript.dll"
    } else if vs_dir.join("VSScript.dll").is_file() {
        "media/vapoursynth/VSScript.dll"
    } else {
        return None;
    };
    let _vs = verified_file(root, vsscript_rel, VSSCRIPT_SHA256)?;
    let _core = verified_file(
        root,
        "media/vapoursynth/Lib/site-packages/vapoursynth/libvapoursynth.dll",
        LIBVAPOURSYNTH_SHA256,
    )?;
    let _svp1 = verified_file(
        root,
        "media/vapoursynth/Lib/site-packages/vapoursynth/plugins/svpflow1_vs.dll",
        SVPFLOW1_SHA256,
    )?;
    let _svp2 = verified_file(
        root,
        "media/vapoursynth/Lib/site-packages/vapoursynth/plugins/svpflow2_vs.dll",
        SVPFLOW2_SHA256,
    )?;
    Some(root.join(vsscript_rel))
}

/// Make the portable runtime's dependency directories loadable even when the
/// process restricted its DLL search path (`SetDefaultDllDirectories`):
/// `AddDllDirectory` covers `LOAD_LIBRARY_SEARCH_USER_DIRS`, and the front of
/// `PATH` covers the legacy search used by `vf_vapoursynth`'s own loads.
#[cfg(windows)]
fn harden_vapoursynth_dll_dirs(root: &std::path::Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn AddDllDirectory(dir: *const u16) -> *mut core::ffi::c_void;
    }
    let vs = root.join("media/vapoursynth");
    let dirs = [vs.join("Lib/site-packages/vapoursynth"), vs];
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    let mut front = std::ffi::OsString::new();
    for dir in dirs.iter().filter(|d| d.is_dir()) {
        let clean = strip_verbatim(dir);
        let wide: Vec<u16> = std::ffi::OsStr::new(&clean).encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated absolute path that outlives the call.
        if unsafe { AddDllDirectory(wide.as_ptr()) }.is_null() {
            tracing::debug!(dir = %clean, "motion: AddDllDirectory failed");
        }
        front.push(&clean);
        front.push(";");
    }
    front.push(&path);
    path = front;
    std::env::set_var("PATH", path);
}

/// Locate, verify, and configure the isolated portable VapourSynth + Open-SVPFlow
/// runtime under `media/vapoursynth/`. Sets `VSSCRIPT_PATH` and clears global
/// Python overrides so `libmpv`'s `vf_vapoursynth` bridge never depends on a
/// system Python/VapourSynth installation.
pub fn init_vapoursynth_env() -> bool {
    #[cfg(windows)]
    {
        *VS_READY.get_or_init(|| {
            let Ok(exe) = std::env::current_exe() else { return false };
            let Some(exe_dir) = exe.parent().and_then(|p| p.canonicalize().ok()) else { return false };
            #[cfg_attr(not(any(debug_assertions, test)), allow(unused_mut))]
            let mut candidates = vec![exe_dir.clone()];
            #[cfg(any(debug_assertions, test))]
            {
                let mut cur = exe_dir.as_path();
                for _ in 0..4 {
                    if let Some(parent) = cur.parent() {
                        candidates.push(parent.to_path_buf());
                        cur = parent;
                    } else {
                        break;
                    }
                }
            }
            for root in candidates {
                if let Some(vsscript) = verify_vapoursynth_root(&root) {
                    let clean = strip_verbatim(&vsscript);
                    harden_vapoursynth_dll_dirs(&root);
                    std::env::set_var("VSSCRIPT_PATH", &clean);
                    std::env::set_var("PYTHONNOUSERSITE", "1");
                    std::env::set_var("PYTHONUTF8", "1");
                    std::env::remove_var("PYTHONPATH");
                    std::env::remove_var("PYTHONHOME");
                    tracing::info!("motion: isolated VapourSynth + Open-SVPFlow runtime verified");
                    return true;
                }
            }
            tracing::debug!("motion: portable VapourSynth + Open-SVPFlow runtime not found");
            false
        })
    }
    #[cfg(not(windows))]
    {
        false
    }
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
        let _ = init_vapoursynth_env();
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
    fn vapoursynth_root_rejects_missing_or_tampered_files() {
        let dir = std::env::temp_dir().join(format!("ks-vs-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(dir.join("media/vapoursynth/Lib/site-packages/vapoursynth/plugins")).unwrap();
        let root = dir.canonicalize().unwrap();
        assert!(verify_vapoursynth_root(&root).is_none());
        std::fs::write(root.join("media/vapoursynth/python3.dll"), b"stub").unwrap();
        std::fs::write(root.join("media/vapoursynth/python.exe"), b"stub").unwrap();
        std::fs::write(root.join("media/vapoursynth/Lib/site-packages/vapoursynth/vsscript.dll"), b"bad").unwrap();
        assert!(verify_vapoursynth_root(&root).is_none(), "tampered vsscript.dll must be rejected");
        assert_eq!(strip_verbatim(std::path::Path::new(r"\\?\C:\foo\vsscript.dll")), r"C:\foo\vsscript.dll");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
