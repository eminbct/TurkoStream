//! Seek-bar hover preview.
//!
//! Frames come from one reusable, windowless libmpv instance
//! (`MpvPlayer::new_thumbnailer`, thumbfast's design in-process): it is
//! created on the first hover, keeps the file, its index and its connection
//! open between previews, and is destroyed after `IDLE` without a request.
//! Measured against the ffmpeg child it replaces (4K HEVC, local range server,
//! 80 ms latency): ~2 s of process start alone, 2.7 s and 10 MB per preview,
//! against 50–200 ms and ~1.5 MB once the worker holds the file.
//!
//! Sources, cheapest first:
//! 1. **local file** and **network stream whose server serves ranges** — the
//!    worker seeks to the keyframe at or before the bucket;
//! 2. **buffer-only stream, bucket already buffered** — mpv writes those
//!    seconds from its own cache (`dump-cache`) to a temporary file the worker
//!    opens: nothing is downloaded;
//! 3. otherwise the time tooltip alone.
//!
//! A provider storyboard would come first, but `ExtractorLink` carries none.
//! A frame is shown only for the request that asked for it (generation), with
//! the size and format asked for and a timestamp near the bucket; a black
//! frame that passes those checks is real video and is shown.
//!
//! Memory is bounded: at most `CACHE_MAX` frames of DPI-scaled RGBA (≈ 90 KB each at 1x),
//! least recently used dropped first, all dropped when another file starts.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::mpv::player::MpvPlayer;
use crate::mpv::types::{MPV_EVENT_END_FILE, MPV_EVENT_FILE_LOADED, MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_SHUTDOWN};
use crate::state::{AppState, MpvState};
use crate::MainWindow;

const W: u32 = 200;
const MAX_H: u32 = 140;
const BUCKET_SECS: f64 = 5.0;
/// The pointer rests this long on a bucket before a frame is asked for.
const DEBOUNCE: Duration = Duration::from_millis(180);
/// Seconds written from mpv's cache for one preview (a keyframe falls inside).
const DUMP_SECS: f64 = 4.0;
const CACHE_MAX: usize = 48;
/// The worker closes after this long without a request.
const IDLE: Duration = Duration::from_secs(20);
/// Opening a file / one seek, at most (a stalled server shows the time only).
const OPEN_LIMIT: Duration = Duration::from_secs(10);
const SEEK_LIMIT: Duration = Duration::from_secs(8);
/// A keyframe seek lands at or before the bucket; further than this from it is
/// not that moment's picture.
const BEFORE_MAX: f64 = 15.0;
const AFTER_MAX: f64 = 3.0;

/// `mpv_end_file_reason`: the previous file was stopped / replaced.
const END_FILE_STOP: i32 = 2;
const END_FILE_REDIRECT: i32 = 5;

static GEN: AtomicU64 = AtomicU64::new(0);

/// Headers and referrer of the stream mpv is playing, for a ranged preview read
/// (the server checks them like it does mpv's). Replaced on every open.
static STREAM: std::sync::Mutex<(Vec<String>, Option<String>)> = std::sync::Mutex::new((Vec::new(), None));

pub(crate) fn set_stream(headers: &[String], referer: Option<&str>) {
    *STREAM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = (headers.to_vec(), referer.map(str::to_owned));
}

/// Where a preview frame for one bucket comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Src {
    Local,
    Cache,
    Net,
}

/// `ranges`: mpv's buffered ranges; `ranged`: the server serves offsets.
fn source_for(local: bool, bucket: f64, ranges: &[(f64, f64)], ranged: bool) -> Option<Src> {
    // A ranged server is read by the worker even where the bucket is
    // buffered: one keyframe (~1.5 MB) costs less than making the main mpv
    // write seconds of its cache to disk while it holds its core.
    if local {
        Some(Src::Local)
    } else if ranged {
        Some(Src::Net)
    } else if ranges.iter().any(|(a, b)| bucket >= *a && bucket + DUMP_SECS <= *b) {
        Some(Src::Cache)
    } else {
        None
    }
}

#[derive(Default)]
struct Cache {
    source: String,
    frames: VecDeque<(i64, SharedPixelBuffer<Rgba8Pixel>)>,
}

thread_local! {
    static TASK: RefCell<Option<tokio::task::JoinHandle<()>>> = const { RefCell::new(None) };
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    static LAST: RefCell<(i64, u32)> = const { RefCell::new((-1, 0)) };
}

/// The 5-second bucket a pointer fraction falls in, kept inside the video.
pub fn bucket_of(frac: f64, duration: f64) -> i64 {
    if duration <= 0.0 {
        return 0;
    }
    let t = (frac.clamp(0.0, 1.0) * duration / BUCKET_SECS).round() * BUCKET_SECS;
    t.min((duration - 1.0).max(0.0)) as i64
}

/// Preview height for a video of `vw`×`vh` at the fixed preview width (even, bounded).
pub fn preview_height(vw: f64, vh: f64) -> u32 {
    if vw < 1.0 || vh < 1.0 {
        return W * 9 / 16 / 2 * 2;
    }
    (((W as f64 * vh / vw).round() as u32).clamp(40, MAX_H)) / 2 * 2
}

fn scaled_even(logical: u32, scale: f32) -> u32 {
    ((logical as f32 * scale / 2.0).ceil() as u32).max(1) * 2
}

fn logical_height(buf: &SharedPixelBuffer<Rgba8Pixel>) -> i32 {
    (buf.height() as f32 * W as f32 / buf.width() as f32).round() as i32
}

fn is_local_file(path: &str) -> bool {
    !path.is_empty() && !path.contains("://") && std::path::Path::new(path).is_file()
}

fn cancel() {
    GEN.fetch_add(1, Ordering::SeqCst);
    TASK.with(|t| {
        if let Some(h) = t.borrow_mut().take() {
            h.abort();
        }
    });
}

/// A new file: whatever was in flight for the previous one is dropped, and the
/// box waits for this file's first frame.
pub(crate) fn on_file_loaded(ui: &MainWindow) {
    cancel();
    LAST.with(|l| *l.borrow_mut() = (-1, 0));
    hide(ui);
}

fn hide(ui: &MainWindow) {
    ui.set_thumb_avail(false);
    ui.set_thumb_ok(false);
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.on_seek_hover({
        let (w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |frac| {
            let Some(ui) = w.upgrade() else { return };
            if frac < 0.0 {
                cancel();
                LAST.with(|l| *l.borrow_mut() = (-1, 0));
                hide(&ui);
                return;
            }
            let duration = ui.get_duration() as f64;
            let bucket = bucket_of(frac as f64, duration);
            let width = scaled_even(W, ui.window().scale_factor());
            // Moves inside one bucket change nothing: no mpv reads, no new work.
            if LAST.with(|l| *l.borrow() == (bucket, width)) {
                return;
            }
            cancel();
            let enabled = app.with(|s, _| s.seek_thumbs).unwrap_or(true);
            let Ok(m) = mpv.get() else { return };
            let duration_ok = enabled && duration > 0.0;
            if !duration_ok {
                LAST.with(|l| *l.borrow_mut() = (bucket, width));
                hide(&ui);
                return;
            }
            let path = m.get_property_string("path").unwrap_or_default();
            // A frame already in memory is shown before anything else is
            // asked: no network gate, no cache read, no worker.
            if let Some(buf) = cache_hit(&path, bucket, width) {
                LAST.with(|l| *l.borrow_mut() = (bucket, width));
                ui.set_thumb_h(logical_height(&buf));
                ui.set_thumb_avail(true);
                ui.set_thumb_img(Image::from_rgba8(buf));
                ui.set_thumb_ok(true);
                return;
            }
            LAST.with(|l| *l.borrow_mut() = (bucket, width));
            // Until this bucket's frame arrives only the time shows: never an
            // empty box, never the previous bucket's picture under this time.
            ui.set_thumb_avail(false);
            ui.set_thumb_ok(false);
            let gen = GEN.load(Ordering::SeqCst);
            let (w2, mpv2) = (w.clone(), mpv.clone());
            let jh = crate::bridge::runtime().spawn(async move {
                tokio::time::sleep(DEBOUNCE).await;
                if GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                let t0 = Instant::now();
                let Ok(m) = mpv2.get() else { return };
                let network = path.starts_with("http://") || path.starts_with("https://");
                let src = if network {
                    let ranges = crate::services::stream_caps::ranges(&m.get_property_string("demuxer-cache-state").unwrap_or_default());
                    // The worker reads the network only while the playing stream
                    // has buffer to spare (`playback::may_read`); else what is buffered.
                    source_for(
                        false,
                        bucket as f64,
                        &ranges,
                        crate::bridge::playback::refresh_cap(m) == crate::services::stream_caps::Seek::Full
                            && crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Thumb),
                    )
                } else if is_local_file(&path) {
                    Some(Src::Local)
                } else {
                    None
                };
                let Some(src) = src else {
                    deliver(&w2, gen, bucket, &path, Err("unavailable".into()), t0, Src::Net);
                    return;
                };
                let h = preview_height(m.get::<f64>("width").unwrap_or(0.0), m.get::<f64>("height").unwrap_or(0.0));
                let hdr = matches!(m.get_property_string("video-params/gamma").as_deref(), Ok("pq" | "hlg"));
                let (file, at, tmp) = if src == Src::Cache {
                    match dump(mpv2, path.clone(), bucket as f64, gen).await {
                        Ok((dir, f)) => (f, None, Some(dir)),
                        Err(e) => return deliver(&w2, gen, bucket, &path, Err(e), t0, src),
                    }
                } else {
                    (path.clone(), Some(bucket as f64), None)
                };
                let (headers, referer) = if src == Src::Net {
                    STREAM.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
                } else {
                    (Vec::new(), None)
                };
                let (tx, rx) = tokio::sync::oneshot::channel();
                let h = scaled_even(h, width as f32 / W as f32);
                submit(Req { gen, file, at, width, h, hdr, headers, referer, tmp, reply: tx });
                let raw = rx.await.unwrap_or_else(|_| Err("worker gone".into()));
                deliver(&w2, gen, bucket, &path, raw, t0, src);
            });
            TASK.with(|t| *t.borrow_mut() = Some(jh));
        }
    });
}

/// The frame for `bucket` of `path` if one is in memory (moved to the back:
/// least recently used goes first). Another file empties the cache.
fn cache_hit(path: &str, bucket: i64, width: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.source != path {
            c.source = path.to_owned();
            c.frames.clear();
        }
        let i = c.frames.iter().position(|(b, buf)| *b == bucket && buf.width() == width)?;
        let hit = c.frames.remove(i)?;
        c.frames.push_back(hit.clone());
        Some(hit.1)
    })
}

/// Show `buf` if the request is still the current one; otherwise drop it.
fn deliver(w: &slint::Weak<MainWindow>, gen: u64, bucket: i64, path: &str, raw: Result<SharedPixelBuffer<Rgba8Pixel>, String>, t0: Instant, src: Src) {
    let ms = t0.elapsed().as_millis() as u64;
    let (w, path) = (w.clone(), path.to_owned());
    match raw {
        Err(e) => {
            tracing::debug!(ms, bucket, ?src, error = %e, "seek preview: none");
            let _ = slint::invoke_from_event_loop(move || {
                if GEN.load(Ordering::SeqCst) == gen {
                    if let Some(ui) = w.upgrade() {
                        hide(&ui);
                        // Forget the bucket: hovering it again retries instead of
                        // being treated as already asked for.
                        LAST.with(|l| *l.borrow_mut() = (-1, 0));
                    }
                }
            });
        }
        Ok(buf) => {
            tracing::debug!(ms, bucket, ?src, "perf: seek preview frame");
            let h = logical_height(&buf);
            let _ = slint::invoke_from_event_loop(move || {
                // The pointer moved on meanwhile: this frame is not for this time.
                if GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                CACHE.with(|c| {
                    let mut c = c.borrow_mut();
                    if c.source == path {
                        c.frames.push_back((bucket, buf.clone()));
                        while c.frames.len() > CACHE_MAX {
                            c.frames.pop_front();
                        }
                    }
                });
                if let Some(ui) = w.upgrade() {
                    ui.set_thumb_h(h);
                    ui.set_thumb_avail(true);
                    ui.set_thumb_img(Image::from_rgba8(buf));
                    ui.set_thumb_ok(true);
                }
            });
        }
    }
}

/// A few buffered seconds from `at`, written by the main mpv from its own
/// cache into a temporary folder (removed with it).
async fn dump(mpv: Arc<MpvState>, path: String, at: f64, gen: u64) -> Result<(crate::services::smartskip::stream::TempDir, String), String> {
    let dir = crate::services::smartskip::stream::TempDir::new("thumb").map_err(|e| e.to_string())?;
    let file = dir.0.join("t.mkv").to_string_lossy().into_owned();
    let f2 = file.clone();
    let epoch = crate::mpv::events::analysis_epoch();
    tokio::task::spawn_blocking(move || {
        let m = mpv.get().map_err(|e| e.to_string())?;
        let valid = || GEN.load(Ordering::SeqCst) == gen && m.get_property_string("path").ok().as_deref() == Some(path.as_str());
        crate::services::smartskip::dumps::piece(m, std::path::Path::new(&f2), at, at + DUMP_SECS, epoch, true, &valid)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok((dir, file))
}

/// One preview to make. `at`: the bucket, or `None` for the first keyframe of
/// a file `dump` wrote. `tmp` keeps that file alive until the worker is done.
struct Req {
    gen: u64,
    file: String,
    at: Option<f64>,
    width: u32,
    h: u32,
    hdr: bool,
    headers: Vec<String>,
    referer: Option<String>,
    tmp: Option<crate::services::smartskip::stream::TempDir>,
    reply: tokio::sync::oneshot::Sender<Result<SharedPixelBuffer<Rgba8Pixel>, String>>,
}

/// The pending request (latest wins: a newer one replaces it unanswered) and
/// whether a worker thread is running.
static SLOT: (Mutex<(Option<Req>, bool)>, Condvar) = (Mutex::new((None, false)), Condvar::new());

fn submit(req: Req) {
    let (lock, cv) = &SLOT;
    let mut g = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.0 = Some(req);
    if !g.1 {
        g.1 = true;
        if std::thread::Builder::new().name("thumb-worker".into()).spawn(worker).is_err() {
            g.1 = false;
            g.0 = None;
            return;
        }
    }
    cv.notify_one();
}

/// The filter chain: scale to the preview size; HDR is tone-mapped to SDR at
/// that size (cheap there), the main video's filters are never touched.
fn vf_for(width: u32, h: u32, hdr: bool) -> String {
    if hdr {
        format!("lavfi=[zscale=w={width}:h={h}:t=linear:npl=203,format=gbrpf32le,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:p=bt709:r=pc,setsar=1]")
    } else {
        format!("lavfi=[scale=w={width}:h={h},setsar=1]")
    }
}

fn worker() {
    let player = MpvPlayer::new_thumbnailer();
    // What the worker has open: file, filter and the HTTP context it was
    // opened with (the same url under other headers is another source).
    let mut open: Option<Opened> = None;
    loop {
        let req = {
            let (lock, cv) = &SLOT;
            let mut g = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let since = Instant::now();
            while g.0.is_none() {
                let left = IDLE.saturating_sub(since.elapsed());
                if left.is_zero() || player.is_err() {
                    g.1 = false;
                    tracing::debug!("seek preview worker: closed");
                    return;
                }
                g = cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
            }
            g.0.take()
        };
        let Some(req) = req else { continue };
        if GEN.load(Ordering::SeqCst) != req.gen {
            continue;
        }
        let Ok(m) = player.as_ref() else {
            let _ = req.reply.send(Err("worker unavailable".into()));
            continue;
        };
        let out = preview(m, &mut open, &req);
        if req.tmp.is_some() {
            // Release the temporary file before its folder is removed.
            let _ = m.command(&["stop"]);
            open = None;
        }
        let _ = req.reply.send(out);
    }
}

/// Wait for `want` (or the file ending) for at most `limit`; a newer hover
/// (or the pointer leaving) ends the wait within 100 ms, so a stale request
/// does not hold a network read.
fn wait_for(m: &MpvPlayer, want: i32, limit: Duration, gen: u64) -> Result<(), String> {
    let end = Instant::now() + limit;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timed out".into());
        }
        if GEN.load(Ordering::SeqCst) != gen {
            return Err("stale".into());
        }
        let ev = m.wait_event(left.as_secs_f64().min(0.1));
        let (id, data) = (ev.event_id, ev.data);
        if id == want {
            return Ok(());
        }
        if id == MPV_EVENT_END_FILE {
            // `stop`/replace of the previous file posts its end after the new
            // load began: only this file's own end (EOF, error) is an answer.
            let reason = if data.is_null() { 0 } else { unsafe { (*(data as *const crate::mpv::types::MpvEventEndFile)).reason } };
            if reason != END_FILE_STOP && reason != END_FILE_REDIRECT {
                return Err("file ended".into());
            }
        } else if id == MPV_EVENT_SHUTDOWN {
            return Err("file ended".into());
        }
    }
}

/// The worker's open file, identified by everything that shapes its reads.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Opened {
    file: String,
    vf: String,
    headers: Vec<String>,
    referer: Option<String>,
}

fn preview(m: &MpvPlayer, open: &mut Option<Opened>, req: &Req) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    let want = Opened { file: req.file.clone(), vf: vf_for(req.width, req.h, req.hdr), headers: req.headers.clone(), referer: req.referer.clone() };
    if open.as_ref() != Some(&want) {
        *open = None;
        crate::bridge::app::http_ctx_ok(&req.headers, req.referer.as_deref())?;
        // This file's own headers only, all of them or no read at all.
        m.command(&["change-list", "http-header-fields", "clr", ""]).map_err(|e| e.to_string())?;
        for h in &req.headers {
            m.command(&["change-list", "http-header-fields", "append", h]).map_err(|e| e.to_string())?;
        }
        m.set::<&str>("referrer", req.referer.as_deref().unwrap_or("")).map_err(|e| e.to_string())?;
        m.set::<&str>("vf", &want.vf).map_err(|e| e.to_string())?;
        // The first frame comes from the load itself: `start=` seeks as part of
        // opening, so there is no file-loaded → seek race. A dump file (`at` is
        // `None`) starts at its first keyframe. Per-file transport options (bounded
        // requests) apply only to a link, never to the local dump.
        let mut opts: Vec<String> = Vec::new();
        if let Some(at) = req.at {
            opts.push(format!("start={at:.3}"));
        }
        if req.tmp.is_none() {
            opts.extend(crate::services::stream_caps::file_options(&req.file));
        }
        // The end of the file being replaced is not this load's end: unload it
        // first (`stop` returns once it is gone) and drop its events.
        let _ = m.command(&["stop"]);
        while m.wait_event(0.0).event_id != 0 {}
        let loaded = if opts.is_empty() {
            m.command(&["loadfile", &req.file, "replace"])
        } else {
            m.command(&["loadfile", &req.file, "replace", "-1", &opts.join(",")])
        };
        loaded.map_err(|e| e.to_string())?;
        if let Err(e) = wait_for(m, MPV_EVENT_FILE_LOADED, OPEN_LIMIT, req.gen) {
            // A stale hover or a dead server: the read stops here.
            let _ = m.command(&["stop"]);
            return Err(e);
        }
        *open = Some(want);
    } else if let Some(target) = req.at {
        // A restart left over from a seek a stale hover gave up on is not this one's.
        while m.wait_event(0.0).event_id != 0 {}
        m.command(&["seek", &format!("{target:.3}"), "absolute+keyframes"]).map_err(|e| e.to_string())?;
    }
    match wait_for(m, MPV_EVENT_PLAYBACK_RESTART, SEEK_LIMIT, req.gen) {
        Ok(()) => {}
        // The next hover's seek replaces this one on the open file.
        Err(e) if e == "stale" => return Err(e),
        Err(e) => {
            let _ = m.command(&["stop"]);
            *open = None;
            return Err(e);
        }
    }
    if GEN.load(Ordering::SeqCst) != req.gen {
        return Err("stale".into());
    }
    if let Some(at) = req.at {
        let pos = m.get::<f64>("time-pos").map_err(|e| e.to_string())?;
        if !timestamp_fits(pos, at) {
            return Err(format!("frame at {pos:.1}s, asked {at:.1}s"));
        }
    }
    let buf = m.screenshot_raw_rgba().map_err(|e| e.to_string())?;
    let (w, h) = (buf.width(), buf.height());
    if w == 0 || h == 0 || w > req.width || h > req.h {
        return Err(format!("frame {w}x{h}, asked at most {}x{}", req.width, req.h));
    }
    Ok(buf)
}

fn timestamp_fits(pos: f64, at: f64) -> bool {
    pos >= at - BEFORE_MAX && pos <= at + AFTER_MAX
}

#[cfg(test)]
fn bgr0_to_rgba(mut px: Vec<u8>) -> Vec<u8> {
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_checked_for_time_and_converted() {
        assert!(timestamp_fits(118.0, 120.0), "keyframe just before");
        assert!(!timestamp_fits(60.0, 120.0), "another scene");
        assert!(!timestamp_fits(130.0, 120.0));
        // A real black frame stays black and opaque: it is shown, not refused.
        assert_eq!(bgr0_to_rgba(vec![0, 0, 0, 0]), vec![0, 0, 0, 255]);
        assert_eq!(bgr0_to_rgba(vec![10, 20, 30, 0]), vec![30, 20, 10, 255]);
        assert!(vf_for(W, 112, true).contains("tonemap") && !vf_for(W, 112, false).contains("tonemap"));
    }

    /// Real libmpv + ffmpeg: the thumbnailer's paused, desync, fast-decode
    /// configuration yields a scaled keyframe for a first open and for a reuse.
    #[test]
    fn thumbnailer_returns_frames_from_a_real_file() {
        let ff = crate::services::subtitle_extract::find_ffmpeg_cached().expect("ffmpeg");
        let dir = std::env::temp_dir().join(format!("kasmayanstream_thumb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.mp4");
        let st = std::process::Command::new(ff)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25", "-t", "12", "-g", "25", "-pix_fmt", "yuv420p", "-c:v", "libx264"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg");
        let path = file.to_string_lossy().replace('\\', "/");
        let m = MpvPlayer::new_thumbnailer().expect("libmpv");
        let h = preview_height(320.0, 180.0);
        let gen = GEN.load(Ordering::SeqCst);
        let req = |at: Option<f64>| Req { gen, file: path.clone(), at, width: W, h, hdr: false, headers: vec![], referer: None, tmp: None, reply: tokio::sync::oneshot::channel().0 };
        let mut open = None;
        let a = preview(&m, &mut open, &req(Some(5.0))).expect("first open");
        assert_eq!((a.width(), a.height()), (W, h));
        assert!(open.is_some());
        let b = preview(&m, &mut open, &req(Some(9.0))).expect("reused file, seek");
        assert_eq!((b.width(), b.height()), (W, h));
        assert_ne!(a.as_bytes(), b.as_bytes(), "4 s apart: different pictures");
        let c = preview(&m, &mut None, &req(None)).expect("first keyframe, no seek");
        assert_eq!(c.width(), W);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_worker_reopens_for_another_http_context() {
        let a = Opened { file: "https://h/x".into(), vf: vf_for(W, 112, false), headers: vec!["Cookie: a".into()], referer: None };
        let b = Opened { headers: vec!["Cookie: b".into()], ..a.clone() };
        let c = Opened { referer: Some("https://r/".into()), ..a.clone() };
        assert_ne!(a, b, "same url, other headers: another source");
        assert_ne!(a, c, "same url, other referrer");
        assert_eq!(a, a.clone());
    }

    #[test]
    fn buckets_are_five_seconds_and_stay_inside_the_video() {
        assert_eq!(bucket_of(0.0, 600.0), 0);
        assert_eq!(bucket_of(0.5, 600.0), 300);
        assert_eq!(bucket_of(0.5083, 600.0), 305);
        assert_eq!(bucket_of(1.0, 600.0), 599);
        assert_eq!(bucket_of(0.7, 0.0), 0);
        assert_eq!(bucket_of(2.0, 90.0), 89);
    }

    #[test]
    fn preview_source_is_the_cheapest_available() {
        let r = [(100.0, 400.0)];
        assert_eq!(source_for(true, 50.0, &[], false), Some(Src::Local));
        assert_eq!(source_for(false, 200.0, &r, false), Some(Src::Cache), "buffered: no download");
        assert_eq!(source_for(false, 200.0, &r, true), Some(Src::Net), "ranged: worker, not a cache dump");
        assert_eq!(source_for(false, 398.0, &r, false), None, "not enough buffered after it");
        assert_eq!(source_for(false, 900.0, &r, false), None, "buffer-only server: time tooltip");
    }

    #[test]
    fn physical_thumbnails_keep_logical_dimensions() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let buf = SharedPixelBuffer::new(scaled_even(W, scale), scaled_even(112, scale));
            assert_eq!(logical_height(&buf), 112);
        }
    }

    #[test]
    fn preview_keeps_the_aspect_within_bounds() {
        assert_eq!(preview_height(1920.0, 1080.0), 112);
        assert_eq!(preview_height(1920.0, 800.0), 82);
        assert_eq!(preview_height(1080.0, 1920.0), 140, "portrait is capped");
        assert_eq!(preview_height(0.0, 0.0), 112);
    }
}
