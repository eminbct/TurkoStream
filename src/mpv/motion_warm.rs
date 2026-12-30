//! GPU Motion's shaders, compiled before a film needs them.
//!
//! libplacebo builds them on the VO thread at the first interpolated frame.
//! Measured on an RX 7800 XT with an empty shader cache, that froze the picture
//! for 1.7–2.1 s, and for about 1 s again at another quality. The compiled code
//! lands in `shader-cache`, which every instance reads, so a second player
//! builds it beforehand from a generated test picture in a window nobody sees.
//! After it the first switch in a film took 68 ms. Once per libmpv and GPU.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::player::MpvPlayer;
use crate::services::motion::{gpu_motion_options, gpu_motion_pacing, Quality};

const UNKNOWN: u8 = 0;
const RUNNING: u8 = 1;
const READY: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

/// All shader sizes are uniforms: a small picture builds the code of a 4K one.
const SOURCE: &str = "av://lavfi:testsrc2=s=320x180:r=24,format=nv12";
/// One quality takes 1–2 s here. Past this the film compiles what is missing.
const LIMIT: Duration = Duration::from_secs(20);

/// The number goes up when the options that shape the shaders change.
fn marker(gpu: &str) -> PathBuf {
    let gpu: String = gpu.chars().filter(char::is_ascii_alphanumeric).collect();
    crate::brand::data_dir().join("motion").join(format!("gpu-shaders2-{}-{gpu}", &super::ffi::STANDARD[..12]))
}

/// GPU Motion can start without freezing the picture.
pub(crate) fn ready(gpu: &str) -> bool {
    if STATE.load(Ordering::Acquire) == UNKNOWN && marker(gpu).is_file() {
        STATE.store(READY, Ordering::Release);
    }
    STATE.load(Ordering::Acquire) == READY
}

/// Compile in the background and call `done` at the end. Nothing happens when
/// it is done or under way. A failure counts as ready for this run: GPU Motion
/// then works as it would without this, with the one freeze.
pub(crate) fn prepare(gpu: &str, done: fn()) {
    if ready(gpu) || STATE.compare_exchange(UNKNOWN, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let marker = marker(gpu);
    let started = std::thread::Builder::new().name("motion-warm".into()).spawn(move || {
        let t = Instant::now();
        let complete = compile();
        if complete {
            let _ = marker.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(&marker, "");
        }
        tracing::info!(complete, ms = t.elapsed().as_millis() as u64, "motion: GPU Motion shaders");
        STATE.store(READY, Ordering::Release);
        done();
    });
    if started.is_err() {
        STATE.store(READY, Ordering::Release);
        done();
    }
}

fn compile() -> bool {
    let Some(window) = Hidden::new() else { return false };
    let wid = window.id().to_string();
    let cache = crate::brand::data_dir().join("shader-cache");
    let cache = cache.to_string_lossy();
    let player = MpvPlayer::headless(&[
        ("vo", "gpu-next"),
        ("gpu-api", "d3d11"),
        ("wid", &wid),
        ("video-sync", "display-resample"),
        ("gpu-shader-cache", "yes"),
        ("gpu-shader-cache-dir", &cache),
        ("osd-level", "0"),
        ("pause", "no"),
    ]);
    let Ok(m) = player else { return false };
    for (k, v, _) in gpu_motion_pacing() {
        let _ = m.set::<&str>(k, v);
    }
    if m.command(&["loadfile", SOURCE]).is_err() {
        return false;
    }
    let deadline = Instant::now() + LIMIT;
    // Every tier: the governor steps between them while a film plays.
    let all = [Quality::Balanced, Quality::Performance, Quality::Quality].into_iter().all(|q| {
        for (k, v) in gpu_motion_options(q) {
            let _ = m.set::<&str>(k, v);
        }
        if m.set::<&str>("interpolation", "motion").is_err() {
            return false;
        }
        // The passes are read on the VO thread, behind a frame being compiled.
        // Several readings: the later passes start a frame or two after.
        let mut seen = 0;
        while seen < 5 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(80));
            seen += usize::from(m.vo_motion_ms().is_some());
        }
        seen == 5
    });
    // The player first: it draws into the window.
    drop(m);
    all
}

/// A window that is never shown. It lives and dies on the thread that made it.
#[cfg(windows)]
struct Hidden(windows::Win32::Foundation::HWND);

#[cfg(windows)]
impl Hidden {
    fn new() -> Option<Self> {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP};
        // SAFETY: a system window class, no parent, no creation data.
        unsafe {
            CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("STATIC"), None, WS_POPUP, 0, 0, 320, 180, None, None, None, None)
        }
        .ok()
        .map(Self)
    }

    fn id(&self) -> isize {
        self.0 .0 as isize
    }
}

#[cfg(windows)]
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: made by `new` on this thread, destroyed once.
        let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.0) };
    }
}

#[cfg(not(windows))]
struct Hidden;

#[cfg(not(windows))]
impl Hidden {
    fn new() -> Option<Self> {
        None
    }

    fn id(&self) -> isize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_follows_the_library_and_the_gpu() {
        let a = marker("AMD Radeon RX 7800 XT");
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.contains(&super::super::ffi::STANDARD[..12]) && name.ends_with("AMDRadeonRX7800XT"));
        assert_ne!(a, marker("NVIDIA GeForce RTX 4060"));
    }
}
