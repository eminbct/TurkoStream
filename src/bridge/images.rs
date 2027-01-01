//! Artwork loader for the shell: HTTPS fetch (rustls, certificates verified) →
//! disk cache → bounded decode → downscale → `SharedPixelBuffer` (Send), turned
//! into a `slint::Image` on the UI thread by the caller.
//!
//! Posters are decoded at the size they are drawn at (times the display scale),
//! never at source resolution, so a page of cards stays small in RAM. The
//! ambient layer is a ~96px copy blurred once here and upscaled by the GPU with
//! smooth filtering — a frosted wash that costs nothing per frame.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use image::imageops::FilterType;
use sha2::{Digest, Sha256};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Largest response body accepted for one image.
const MAX_BYTES: usize = 12 * 1024 * 1024;
/// Disk cache budget; trimmed oldest-first once per start.
const DISK_CAP: u64 = 300 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Downscaled to the given width (aspect kept).
    Fit(u32),
    /// Intentionally undersampled, for spoiler-safe stills.
    SpoilerBlur,
    TinyUnderlay,
}

/// CS3D ImageQuality.kt (GPL-3.0, 155543e). Only rewrite known CDN path
/// segments. Never rewrite a nested URL in a query or a lookalike host.
fn upgrade_image_url(url: &str, need_px: u32) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let path = rest.split(['?', '#']).next()?;
    let mut parts = path.splitn(5, '/');
    let (host, category, size) = (parts.next()?, parts.next()?, parts.next()?);
    let (old, new, suffix) = match (host, category, size) {
        ("image.tmdb.org", "t", "p") => {
            let old = parts.next()?;
            let suffix = parts.next()?;
            if old != "original" && old.strip_prefix('w')?.parse::<u32>().is_err() {
                return None;
            }
            let new = [185, 342, 500, 780, 1280].into_iter()
                .find(|&width| width >= need_px)
                .map_or_else(|| "original".to_owned(), |width| format!("w{width}"));
            (old, new, suffix)
        }
        ("images.metahub.space" | "live.metahub.space", "poster" | "background" | "logo", "small" | "medium" | "large") => {
            let suffix = path.splitn(4, '/').nth(3)?;
            let new = match need_px { 0..=160 => "small", 161..=320 => "medium", _ => "large" };
            (size, new.to_owned(), suffix)
        }
        _ => return None,
    };
    if old == new || suffix.is_empty() {
        return None;
    }
    let pos = url.len() - rest.len() + path.len() - suffix.len() - 1 - old.len();
    let mut result = url.to_owned();
    result.replace_range(pos..pos + old.len(), &new);
    Some(result)
}

fn downscale_crisp(mut img: image::DynamicImage, target_w: u32) -> image::DynamicImage {
    let target_w = target_w.max(1);
    let (w, h) = (img.width(), img.height());
    if w <= target_w {
        return img;
    }
    let height = |width: u32| ((u64::from(h) * u64::from(width) + u64::from(w / 2)) / u64::from(w)).max(1) as u32;
    while img.width() / 2 >= target_w {
        let half = img.width() / 2;
        img = img.resize_exact(half, height(half), FilterType::Triangle);
    }
    if img.width() == target_w {
        img
    } else {
        img.resize_exact(target_w, height(target_w), FilterType::CatmullRom)
    }
}

fn client() -> &'static reqwest::Client {
    crate::util::http::client()
}

/// Where each artwork request was answered from, and what decoding cost: the
/// cache hit ratio and decode time the `perf:` log reports. Plain counters,
/// read only when logged.
pub mod stats {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    pub static MEM: AtomicU64 = AtomicU64::new(0);
    pub static DEDUP: AtomicU64 = AtomicU64::new(0);
    pub static DISK: AtomicU64 = AtomicU64::new(0);
    pub static NET: AtomicU64 = AtomicU64::new(0);
    pub static NET_BYTES: AtomicU64 = AtomicU64::new(0);
    pub static DECODES: AtomicU64 = AtomicU64::new(0);
    pub static DECODE_US: AtomicU64 = AtomicU64::new(0);

    pub fn summary() -> String {
        let (m, d, k, n) = (MEM.load(Relaxed), DEDUP.load(Relaxed), DISK.load(Relaxed), NET.load(Relaxed));
        let all = (m + d + k + n).max(1);
        let dec = DECODES.load(Relaxed);
        format!(
            "requests={} mem={m} dedup={d} disk={k} net={n} hit={:.0}% net_kb={} decodes={dec} decode_avg_ms={:.1}",
            m + d + k + n,
            (m + d + k) as f64 * 100.0 / all as f64,
            NET_BYTES.load(Relaxed) / 1024,
            DECODE_US.load(Relaxed) as f64 / 1000.0 / dec.max(1) as f64
        )
    }
}

/// Who is waiting for an image. Posters, icons and continue cards share the
/// `Normal` lane; the hero and detail banner have their own `Critical` lane so
/// a page of slow posters never queues ahead of the banner.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prio {
    Normal,
    Critical,
}

fn permits(prio: Prio) -> &'static tokio::sync::Semaphore {
    static N: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    static C: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    match prio {
        Prio::Normal => N.get_or_init(|| tokio::sync::Semaphore::new(14)),
        Prio::Critical => C.get_or_init(|| tokio::sync::Semaphore::new(4)),
    }
}

/// Decodes of the normal lane at once: a page of cache hits must not fill the
/// blocking pool (and every core) with full-size decodes. The critical lane is
/// at most a few images and is not queued behind them.
fn decode_permits() -> &'static tokio::sync::Semaphore {
    static S: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    S.get_or_init(|| {
        let n = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(2, 4);
        tokio::sync::Semaphore::new(n)
    })
}

/// A URL that just failed (HTTP error, timeout, not an image) is not asked
/// again for a while: a broken poster shown in several rows, or redrawn,
/// costs one request, not one per card.
const FAIL_TTL: Duration = Duration::from_secs(3 * 60);
const FAIL_CAP: usize = 1024;

fn failures() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static F: OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

/// Whether `url` failed within `FAIL_TTL`.
pub fn failed_recently(url: &str) -> bool {
    let mut f = failures().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match f.get(url) {
        Some(at) if at.elapsed() < FAIL_TTL => true,
        Some(_) => {
            f.remove(url);
            false
        }
        None => false,
    }
}

fn note_failure(url: &str) {
    let mut f = failures().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if f.len() >= FAIL_CAP {
        f.retain(|_, at| at.elapsed() < FAIL_TTL);
        if f.len() >= FAIL_CAP {
            f.clear();
        }
    }
    f.insert(url.to_string(), std::time::Instant::now());
}

/// Forget a failure (an explicit re-check such as the plugin health scan).
pub fn forget_failure(url: &str) {
    failures().lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(url);
}

// Include disk hits and queued compressed bytes. Blocking decoders own
// their permits until they actually finish, even if the caller goes away.
fn pipeline(prio: Prio) -> &'static tokio::sync::Semaphore {
    static NORMAL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(28);
    static CRITICAL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    match prio {
        Prio::Normal => &NORMAL,
        Prio::Critical => &CRITICAL,
    }
}

fn disk_write_permits() -> &'static tokio::sync::Semaphore {
    static S: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    &S
}

/// Requests of the normal lane one server may hold at once, and the number of
/// server gates kept before idle ones are dropped.
const HOST_PARALLEL: usize = 8;
const HOST_CAP: usize = 64;

/// One server's share of the normal lane, so an unresponsive host cannot hold
/// every network permit.
fn host_gate(url: &str) -> std::sync::Arc<tokio::sync::Semaphore> {
    static H: OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>>> = OnceLock::new();
    let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_default();
    let mut h = H.get_or_init(Default::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if h.len() >= HOST_CAP && !h.contains_key(&host) {
        // Holders and waiters keep a clone of their gate.
        h.retain(|_, gate| std::sync::Arc::strong_count(gate) > 1);
    }
    h.entry(host).or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(HOST_PARALLEL))).clone()
}

/// A server that sends no response headers is given up on well before the
/// whole-transfer timeout.
const HEADER_TIMEOUT: Duration = Duration::from_secs(8);

const RETRY_DELAY: Duration = Duration::from_millis(250);

/// Pure decision helper: whether an HTTP image fetch error is transient and
/// eligible for a single short retry before entering the 3-minute blacklist.
/// Permanent 4xx statuses (including 404/403/410) are never retried.
fn is_retryable_status(status: Option<u16>, is_timeout: bool, is_transport: bool) -> bool {
    if let Some(code) = status {
        matches!(code, 408 | 429 | 500..=599)
    } else {
        is_timeout || is_transport
    }
}

fn should_retry_fetch(attempt: u8, retryable: bool) -> bool {
    attempt == 0 && retryable
}

fn is_retryable_error(err: &reqwest::Error) -> bool {
    let status = err.status().map(|s| s.as_u16());
    let transport = err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() || err.is_decode();
    is_retryable_status(status, err.is_timeout(), transport)
}

type Bytes = std::sync::Arc<Vec<u8>>;
type Flight = std::sync::Arc<tokio::sync::OnceCell<Result<Bytes, String>>>;

/// One fetch per URL at a time: callers asking for a URL already on its way
/// wait for that answer instead of downloading it again (and writing the same
/// cache file twice).
fn flights() -> &'static std::sync::Mutex<std::collections::HashMap<String, Flight>> {
    static F: OnceLock<std::sync::Mutex<std::collections::HashMap<String, Flight>>> = OnceLock::new();
    F.get_or_init(Default::default)
}

fn cache_dir() -> PathBuf {
    crate::bridge::catalog::app_data_dir().join("cache").join("img")
}

fn key(url: &str) -> String {
    let d = Sha256::digest(url.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// The picture of `url` as the disk cache holds it, in any size.
pub(super) fn cached_file(url: &str) -> Option<PathBuf> {
    if url.is_empty() { return None; }
    let sizes = [342, 500, 780].into_iter().filter_map(|px| upgrade_image_url(url, px));
    sizes.chain([url.to_owned()]).map(|u| cache_dir().join(key(&u))).find(|p| p.is_file())
}

/// Trim the disk cache to its budget (oldest first). Run once on the shared
/// blocking pool instead of spawning a raw OS thread.
pub fn prune_disk_cache() {
    crate::bridge::runtime().spawn_blocking(|| {
        let Ok(rd) = std::fs::read_dir(cache_dir()) else { return };
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                m.is_file().then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total <= DISK_CAP {
            return;
        }
        files.sort_by_key(|f| f.0);
        for (_, len, p) in files {
            if total <= DISK_CAP * 8 / 10 {
                break;
            }
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    });
}

/// Size of the disk cache in bytes.
pub fn disk_usage() -> u64 {
    std::fs::read_dir(cache_dir())
        .map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

pub fn clear_disk_cache() {
    let _ = std::fs::remove_dir_all(cache_dir());
}

struct FetchGuard<'a>(&'a str, Option<Flight>);

impl Drop for FetchGuard<'_> {
    fn drop(&mut self) {
        let mut f = flights().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Last caller plus the map. A cancelled leader may still have waiters.
        let Some(cell) = self.1.take() else { return };
        if std::sync::Arc::strong_count(&cell) == 2 && f.get(self.0).is_some_and(|c| std::sync::Arc::ptr_eq(c, &cell)) {
            f.remove(self.0);
        }
        drop(cell); // Serialize the last two callers' reference releases.
    }
}

async fn fetch(url: &str, headers: &[(String, String)], prio: Prio) -> Result<Bytes, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("desteklenmeyen adres".into());
    }
    if failed_recently(url) {
        return Err("görsel kısa süre önce alınamadı".into());
    }
    let cell = {
        let mut f = flights().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match f.get(url) {
            Some(c) => {
                stats::DEDUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                c.clone()
            }
            None => {
                let c = Flight::default();
                f.insert(url.to_string(), c.clone());
                c
            }
        }
    };
    let guard = FetchGuard(url, Some(cell));
    let r = guard.1.as_ref().unwrap().get_or_init(|| fetch_once(url, headers, prio)).await.clone();
    if r.is_err() {
        note_failure(url);
    }
    r
}

async fn fetch_once(url: &str, headers: &[(String, String)], prio: Prio) -> Result<Bytes, String> {
    let path = cache_dir().join(key(url));
    if let Ok(b) = tokio::fs::read(&path).await {
        if !b.is_empty() {
            stats::DISK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Ok(Bytes::new(b));
        }
    }
    stats::NET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The lane's permit covers the network transfer only, not the disk write.
    let b = {
        let mut attempt = 0u8;
        loop {
            let res: Result<Vec<u8>, (String, bool)> = async {
                // Taken before the lane's permit: waiting for a slow server
                // must not use up what other servers could.
                let _host = match prio {
                    Prio::Normal => Some(host_gate(url).acquire_owned().await.map_err(|e| (e.to_string(), false))?),
                    Prio::Critical => None,
                };
                let _permit = permits(prio).acquire().await.map_err(|e| (e.to_string(), false))?;
                let mut req = client().get(url).timeout(Duration::from_secs(25));
                for (k, v) in headers {
                    req = req.header(k.as_str(), v.as_str());
                }
                let mut resp = tokio::time::timeout(HEADER_TIMEOUT, req.send())
                    .await
                    .map_err(|_| ("zaman aşımı".to_string(), is_retryable_status(None, true, false)))?
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| {
                        let retryable = is_retryable_error(&e);
                        (e.without_url().to_string(), retryable)
                    })?;
                if resp.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
                    return Err(("görsel çok büyük".into(), false));
                }
                let mut bytes = Vec::with_capacity(resp.content_length().unwrap_or(0) as usize);
                while let Some(chunk) = resp.chunk().await.map_err(|e| {
                    let retryable = is_retryable_error(&e);
                    (e.without_url().to_string(), retryable)
                })? {
                    if chunk.len() > MAX_BYTES - bytes.len() {
                        return Err(("görsel çok büyük".into(), false));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(bytes)
            }
            .await;
            match res {
                Ok(bytes) => break bytes,
                Err((_, retryable)) if should_retry_fetch(attempt, retryable) => {
                    attempt += 1;
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                Err((msg, _)) => return Err(msg),
            }
        }
    };
    stats::NET_BYTES.fetch_add(b.len() as u64, std::sync::atomic::Ordering::Relaxed);
    let b = Bytes::new(b);
    let b_disk = b.clone();
    let dir = cache_dir();
    tokio::spawn(async move {
        let Ok(_permit) = disk_write_permits().acquire().await else { return };
        let _ = tokio::fs::create_dir_all(&dir).await;
        // A temp name of this process and fetch: never shared with another writer.
        static PART: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = PART.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let part = path.with_extension(format!("{}-{n}.part", std::process::id()));
        if tokio::fs::write(&part, b_disk.as_slice()).await.is_ok() && tokio::fs::rename(&part, &path).await.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
    });
    Ok(b)
}

fn decode(bytes: &[u8], kind: Kind) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    decode_dims(bytes, kind).map(|(b, _, _)| b)
}

/// Like `decode`, also returning the image's own (pre-resize) width and height.
fn decode_dims(bytes: &[u8], kind: Kind) -> Result<(SharedPixelBuffer<Rgba8Pixel>, u32, u32), String> {
    let t0 = std::time::Instant::now();
    let r = decode_inner(bytes, kind);
    stats::DECODES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    stats::DECODE_US.fetch_add(t0.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    r
}

fn decode_inner(bytes: &[u8], kind: Kind) -> Result<(SharedPixelBuffer<Rgba8Pixel>, u32, u32), String> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(10_000);
    limits.max_image_height = Some(10_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| e.to_string())?;
    let (native_w, native_h) = (img.width(), img.height());
    let img = match kind {
        Kind::Fit(w) => downscale_crisp(img, w),
        Kind::SpoilerBlur => img.resize_exact(12, 7, FilterType::Triangle),
        Kind::TinyUnderlay => {
            let w = 40;
            let h = (native_h * w / native_w.max(1)).clamp(1, w * 2);
            img.resize_exact(w, h, FilterType::Triangle)
        }
    };
    let rgba = img.into_rgba8();
    Ok((SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()), native_w, native_h))
}

/// Fetch (or read from cache) and decode one image off the UI thread.
pub async fn load(url: String, headers: Vec<(String, String)>, kind: Kind) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    if let Kind::Fit(w) = kind {
        if let Some(candidate) = upgrade_image_url(&url, w) {
            if let Ok(buf) = load_one(&candidate, &headers, kind).await {
                return Ok(buf);
            }
        }
    }
    load_one(&url, &headers, kind).await
}

/// A poster for an upright card, `w` wide. Artwork that lies on its side is
/// set whole on a soft copy of itself instead of being cropped to its middle;
/// upright and square artwork comes back untouched.
pub async fn load_poster(url: String, headers: Vec<(String, String)>, w: u32) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    let buf = load(url, headers, Kind::Fit(w)).await?;
    if !lies_down(buf.width(), buf.height()) {
        return Ok(buf);
    }
    tokio::task::spawn_blocking(move || upright(&buf)).await.map_err(|e| e.to_string())
}

/// Wider than tall by more than a tenth. Strips and tiny pictures are left as
/// they are, for the caller to refuse by their own size.
fn lies_down(w: u32, h: u32) -> bool {
    w >= 64 && h >= 64 && w <= h * 3 && u64::from(w) * 10 > u64::from(h) * 11
}

/// The picture at its own width in the middle of a 2:3 canvas filled with its
/// blurred, darker middle. Its upper and lower edges melt into the fill.
fn upright(buf: &SharedPixelBuffer<Rgba8Pixel>) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (buf.width(), buf.height());
    let tall = w * 3 / 2;
    let img = image::RgbaImage::from_raw(w, h, buf.as_bytes().to_vec())
        .expect("RGBA buffer dimensions");
    let slice = (h * 2 / 3).clamp(1, w);
    let middle = image::imageops::crop_imm(&img, (w - slice) / 2, 0, slice, h).to_image();
    let small = image::imageops::blur(&image::imageops::resize(&middle, 32, 48, FilterType::Triangle), 3.0);
    let mut canvas = image::imageops::resize(&small, w, tall, FilterType::Triangle);
    for p in canvas.pixels_mut() {
        for c in &mut p.0[..3] {
            *c = (u16::from(*c) * 7 / 10) as u8;
        }
        p.0[3] = 255;
    }
    let top = (tall - h) / 2;
    let soft = (h / 14).max(1);
    for y in 0..h {
        let edge = ((y.min(h - 1 - y) + 1) as f32 / soft as f32).min(1.);
        for x in 0..w {
            let front = img.get_pixel(x, y).0;
            let a = edge * f32::from(front[3]) / 255.;
            let back = canvas.get_pixel_mut(x, top + y);
            for (b, f) in back.0.iter_mut().zip(front).take(3) {
                *b = f32::from(f).mul_add(a, f32::from(*b) * (1. - a)).round() as u8;
            }
        }
    }
    SharedPixelBuffer::clone_from_slice(canvas.as_raw(), w, tall)
}

async fn load_one(url: &str, headers: &[(String, String)], kind: Kind) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    let lane = pipeline(Prio::Normal).acquire().await.map_err(|e| e.to_string())?;
    let b = fetch(url, headers, Prio::Normal).await?;
    let _d = decode_permits().acquire().await.map_err(|e| e.to_string())?;
    let r = tokio::task::spawn_blocking(move || {
        let _permits = (lane, _d);
        decode(&b, kind)
    }).await.map_err(|e| e.to_string())?;
    if r.is_err() {
        note_failure(url);
    }
    r
}

// Only the digest of the winning logo goes into hero.json. Reuse the
// image cache on startup without persisting provider URLs or credentials.
pub async fn hero_logo(url: &str, headers: &[(String, String)]) -> Option<(String, SharedPixelBuffer<Rgba8Pixel>)> {
    if !url.starts_with("https://") { return None; }
    let lane = pipeline(Prio::Critical).acquire().await.ok()?;
    let b = fetch(url, headers, Prio::Critical).await.ok()?;
    let buf = tokio::task::spawn_blocking(move || {
        let _permit = lane;
        decode(&b, Kind::Fit(880))
    }).await.ok()?.map_err(|_| note_failure(url)).ok()?;
    valid_logo(&buf).then(|| (key(url), buf))
}

fn valid_logo(buf: &SharedPixelBuffer<Rgba8Pixel>) -> bool {
    let mut pixels = buf.as_bytes().chunks_exact(4);
    buf.width() >= 64 && buf.height() >= 16
        && pixels.clone().any(|p| p[3] < 128) && pixels.any(|p| p[3] >= 128)
}

pub fn cached_logo(digest: &str) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    let bytes = std::fs::read(cache_dir().join(digest)).ok()?;
    let buf = decode(&bytes, Kind::Fit(880)).ok()?;
    valid_logo(&buf).then_some(buf)
}

/// Keep a separate tiny PNG alongside the disk cache. Restoring the hero
/// must not download or decode a full-size backdrop twice.
fn underlay_path(url: &str) -> PathBuf {
    cache_dir().join(key(url)).with_extension("tiny")
}

pub fn save_underlay(url: &str, ambient: &SharedPixelBuffer<Rgba8Pixel>) {
    let Some(img) = image::RgbaImage::from_raw(ambient.width(), ambient.height(), ambient.as_bytes().to_vec()) else { return };
    let h = (img.height() * 40 / img.width().max(1)).max(1);
    let tiny = image::imageops::resize(&img, 40, h, FilterType::Triangle);
    let _ = tiny.save_with_format(underlay_path(url), image::ImageFormat::Png);
}

pub fn cached_underlay(url: &str) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let bytes = std::fs::read(underlay_path(url)).ok()?;
    decode(&bytes, Kind::TinyUnderlay).ok()
}

/// Banner artwork (hero, detail backdrop): the picture at width `w` and its
/// ambient wash, from one fetch and one decode on the critical lane. The
/// image's header is read first and artwork `accept` refuses (its native
/// size) is never decoded.
pub struct Art {
    pub fit: SharedPixelBuffer<Rgba8Pixel>,
    pub ambient: SharedPixelBuffer<Rgba8Pixel>,
    pub width: u32,
    pub height: u32,
}

/// `stage` feathers `fit` for the home hero (see `feather_stage`).
pub async fn load_art(url: String, headers: Vec<(String, String)>, w: u32, accept: fn(u32, u32) -> bool, stage: bool) -> Result<Art, String> {
    if let Some(candidate) = upgrade_image_url(&url, w) {
        if let Ok(art) = load_art_one(&candidate, &headers, w, accept, stage).await {
            return Ok(art);
        }
    }
    load_art_one(&url, &headers, w, accept, stage).await
}

async fn load_art_one(url: &str, headers: &[(String, String)], w: u32, accept: fn(u32, u32) -> bool, stage: bool) -> Result<Art, String> {
    let lane = pipeline(Prio::Critical).acquire().await.map_err(|e| e.to_string())?;
    let b = fetch(url, headers, Prio::Critical).await?;
    let r = tokio::task::spawn_blocking(move || {
        let _permit = lane;
        decode_art(&b, w, accept, stage)
    }).await.map_err(|e| e.to_string())?;
    if let Err(e) = &r {
        if e != TOO_SMALL {
            note_failure(url);
        }
    }
    r
}

const TOO_SMALL: &str = "görsel bu alan için küçük";

/// Native size from the header only (no pixel decode).
fn dims_of(bytes: &[u8]) -> Result<(u32, u32), String> {
    image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?.into_dimensions().map_err(|e| e.to_string())
}

fn decode_art(bytes: &[u8], w: u32, accept: fn(u32, u32) -> bool, stage: bool) -> Result<Art, String> {
    let (nw, nh) = dims_of(bytes)?;
    if !accept(nw, nh) {
        return Err(TOO_SMALL.into());
    }
    let (mut fit, width, height) = decode_dims(bytes, Kind::Fit(w))?;
    let ambient = ambient_from(&fit);
    // After the wash: it must stay opaque.
    if stage {
        feather_stage(&mut fit);
    }
    Ok(Art { fit, ambient, width, height })
}

/// Fade the left 34 % and top 6 % of the hero art to transparent, so it melts
/// into the wash behind it. Only alpha changes (the buffer is not premultiplied).
fn feather_stage(buf: &mut SharedPixelBuffer<Rgba8Pixel>) {
    let smooth = |i: usize, edge: f32| {
        let t = (i as f32 / edge).min(1.);
        t * t * 2.0f32.mul_add(-t, 3.)
    };
    let (w, h) = (buf.width() as usize, buf.height() as usize);
    if w == 0 || h == 0 {
        return;
    }
    let (left, up) = ((w as f32 * 0.34).max(1.), (h as f32 * 0.06).max(1.));
    let columns: Vec<f32> = (0..w).map(|x| smooth(x, left)).collect();
    for (y, row) in buf.make_mut_slice().chunks_exact_mut(w).enumerate() {
        let top = smooth(y, up);
        for (p, l) in row.iter_mut().zip(&columns) {
            p.a = (f32::from(p.a) * l * top).round() as u8;
        }
    }
}

/// Reuse the downscaled picture for the ambient wash.
fn ambient_from(buf: &SharedPixelBuffer<Rgba8Pixel>) -> SharedPixelBuffer<Rgba8Pixel> {
    let img = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(buf.width(), buf.height(), buf.as_bytes())
        .expect("RGBA buffer dimensions");
    let w = 96u32;
    let h = (u64::from(img.height()) * u64::from(w) / u64::from(img.width().max(1))).clamp(1, 160) as u32;
    let rgba = image::imageops::blur(&image::imageops::resize(&img, w, h, FilterType::Triangle), 5.0);
    SharedPixelBuffer::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height())
}

/// A GPU-stretched veil spanning the last half of the hero and the first
/// half-height of shelves. Both halves meet at full opacity with zero slope.
/// Use the blurred decode, never the screen. Keep left/right colour variation.
pub fn horizon(buf: &SharedPixelBuffer<Rgba8Pixel>, dark: bool) -> SharedPixelBuffer<Rgba8Pixel> {
    let w = buf.width() as usize;
    let mut result = SharedPixelBuffer::<Rgba8Pixel>::new(buf.width(), 192);
    let base = if dark { [14., 15., 17.] } else { [244., 243., 240.] };
    let tint = ambient_tint(buf, dark);
    let global = [tint.red(), tint.green(), tint.blue()];
    for x in 0..w {
        let mut rgb = [0f32; 3];
        let mut weight = 0.;
        for (y, row) in buf.as_slice().chunks_exact(w).enumerate() {
            let p = row[x];
            let v = (y as f32 + 0.5) / buf.height() as f32;
            let a = 0.12 + v * v * v;
            weight += a;
            for (sum, channel) in rgb.iter_mut().zip([p.r, p.g, p.b]) {
                *sum += a * channel as f32;
            }
        }
        let mean = rgb.iter().sum::<f32>() / (3. * weight);
        let color = std::array::from_fn::<_, 3, _>(|i| {
            let local = mean + (rgb[i] / weight - mean) * 1.48;
            let strength = if dark { 0.21 } else { 0.18 };
            (base[i] * (0.84 - strength) + global[i] as f32 * 0.16 + local * strength)
                .clamp(0., 255.) as u8
        });
        for (y, row) in result.make_mut_slice().chunks_exact_mut(w).enumerate() {
            let t = (y.min(191 - y) as f32 / 94.).min(1.);
            let alpha = (255. * t * t * (3. - 2. * t)).round() as u8;
            row[x] = Rgba8Pixel { r: color[0], g: color[1], b: color[2], a: alpha };
        }
    }
    result
}

/// A restrained tint from the artwork: average colour, saturation and
/// lightness clamped so it can sit under text in either theme.
pub fn ambient_tint(buf: &SharedPixelBuffer<Rgba8Pixel>, dark: bool) -> slint::Color {
    let px = buf.as_slice();
    if px.is_empty() {
        return slint::Color::from_argb_u8(0, 0, 0, 0);
    }
    let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
    for p in px {
        r += u64::from(p.r);
        g += u64::from(p.g);
        b += u64::from(p.b);
    }
    let n = px.len() as u64;
    let (r, g, b) = ((r / n) as f32 / 255.0, (g / n) as f32 / 255.0, (b / n) as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    let s = if d == 0.0 { 0.0 } else { d / (1.0 - (2.0 * l - 1.0).abs()) };
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let s = s.clamp(0.0, 0.45);
    let l = if dark { l.clamp(0.16, 0.30) } else { l.clamp(0.80, 0.90) };
    let (r, g, b) = hsl(h.rem_euclid(360.0), s, l);
    slint::Color::from_rgb_u8((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

fn hsl(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match h as u32 {
        0..=59 => (c, x, 0.0),
        60..=119 => (x, c, 0.0),
        120..=179 => (0.0, c, x),
        180..=239 => (0.0, x, c),
        240..=299 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

/// A stable, calm colour for `name` (fallback artwork where a repo or plugin has
/// no icon): hue from a hash of the name, fixed saturation and lightness.
pub fn tint_of(name: &str) -> slint::Color {
    let d = Sha256::digest(name.trim().to_lowercase().as_bytes());
    let hue = (u16::from(d[0]) << 8 | u16::from(d[1])) % 360;
    let (r, g, b) = hsl(f32::from(hue), 0.42, 0.40);
    slint::Color::from_rgb_u8((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

/// `posterHeaders`-style JSON object → header pairs.
pub fn headers_of(v: Option<&serde_json::Value>) -> Vec<(String, String)> {
    v.and_then(serde_json::Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op108_cancelled_fetch_keeps_waiters_only() {
        let url = "op108-test";
        let cell = Flight::default();
        flights().lock().unwrap().insert(url.into(), cell.clone());
        let leader = FetchGuard(url, Some(cell.clone()));
        let waiter = FetchGuard(url, Some(cell));
        drop(leader);
        assert!(flights().lock().unwrap().contains_key(url));
        drop(waiter);
        assert!(!flights().lock().unwrap().contains_key(url));
    }

    #[test]
    fn horizon_meets_at_opaque_center_and_preserves_sides() {
        let buf = SharedPixelBuffer::clone_from_slice(&[255u8,0,0,255,0,0,255,255], 2, 1);
        for dark in [false, true] {
            let veil = horizon(&buf, dark);
            let p = veil.as_slice();
            assert_eq!((p[0].a, p[190].a, p[192].a, p[382].a), (0,255,255,0));
            assert!(p[190].r > p[190].b && p[191].r < p[191].b);
            assert!(p[..192].chunks_exact(2).map(|row| row[0].a).is_sorted());
        }
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 40, 40, 255]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn landscape_art_is_set_whole_on_an_upright_canvas() {
        assert!(lies_down(160, 90) && lies_down(120, 100));
        // Upright and square posters, strips and icons are not touched.
        assert!(!lies_down(200, 300) && !lies_down(200, 200) && !lies_down(400, 100) && !lies_down(60, 30));
        let buf = decode(&png(160, 90), Kind::Fit(160)).unwrap();
        let out = upright(&buf);
        assert_eq!((out.width(), out.height()), (160, 240));
        let at = |x: usize, y: usize| out.as_slice()[y * 160 + x];
        // The picture itself keeps its colour; the fill is a darker copy.
        assert_eq!((at(80, 120).r, at(80, 120).g), (200, 40));
        assert!(at(80, 5).r < 160 && at(80, 5).r > 100 && at(80, 5).a == 255);
    }

    #[test]
    fn upgrade_image_url_selects_smallest_sufficient_bucket() {
        for (px, bucket) in [(160, "w185"), (186, "w342"), (343, "w500"), (600, "w780"), (1280, "w1280"), (1281, "original")] {
            let url = "https://image.tmdb.org/t/p/w92/a.jpg?q=w92";
            assert_eq!(upgrade_image_url(url, px), Some(format!("https://image.tmdb.org/t/p/{bucket}/a.jpg?q=w92")));
        }
        assert_eq!(upgrade_image_url("https://image.tmdb.org/t/p/original/a", 300).unwrap(), "https://image.tmdb.org/t/p/w342/a");
        assert_eq!(upgrade_image_url("https://images.metahub.space/poster/small/a", 320).unwrap(), "https://images.metahub.space/poster/medium/a");
        assert_eq!(upgrade_image_url("https://live.metahub.space/background/medium/a", 321).unwrap(), "https://live.metahub.space/background/large/a");
        assert!(upgrade_image_url("https://other.invalid/?url=image.tmdb.org/t/p/w92/a", 500).is_none());
    }

    #[test]
    fn downscale_crisp_hits_physical_width_without_rounding_drift() {
        let img = downscale_crisp(image::DynamicImage::new_rgb8(1002, 1503), 201);
        assert_eq!((img.width(), img.height()), (201, 302));
        assert_eq!(downscale_crisp(img, 400).width(), 201);
    }

    #[test]
    fn spoiler_and_underlay_have_fixed_widths() {
        let bytes = png(240, 360);
        let veil = decode(&bytes, Kind::SpoilerBlur).unwrap();
        assert_eq!((veil.width(), veil.height()), (12, 7));
        assert_eq!(decode(&bytes, Kind::TinyUnderlay).unwrap().width(), 40);
    }

    #[test]
    fn failures_are_remembered_until_forgotten() {
        let url = "https://example.invalid/neg-cache-test.jpg";
        assert!(!failed_recently(url));
        note_failure(url);
        assert!(failed_recently(url));
        forget_failure(url);
        assert!(!failed_recently(url));
    }

    #[test]
    fn hero_logo_requires_transparency_and_visible_ink() {
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(100, 32);
        assert!(!valid_logo(&buf));
        buf.make_mut_bytes().fill(255);
        assert!(!valid_logo(&buf));
        buf.make_mut_bytes()[3] = 0;
        assert!(valid_logo(&buf));
        assert!(cached_logo("../invalid").is_none());
    }

    #[test]
    fn banner_art_is_refused_from_the_header_and_made_in_one_decode() {
        let wide = |w: u32, h: u32| w >= 1000 && w * 10 >= h * 12;
        assert_eq!(decode_art(&png(400, 600), 1600, wide, false).err().as_deref(), Some(TOO_SMALL));
        let a = decode_art(&png(1280, 720), 1600, wide, false).unwrap();
        assert_eq!((a.width, a.height), (1280, 720));
        assert_eq!(a.fit.width(), 1280, "never upscaled");
        assert_eq!((a.ambient.width(), a.ambient.height()), (96, 54));
    }

    #[test]
    fn hero_stage_feathers_only_the_alpha_of_the_left_and_top_edges() {
        let wide = |_: u32, _: u32| true;
        let plain = decode_art(&png(1280, 720), 1600, wide, false).unwrap();
        let a = decode_art(&png(1280, 720), 1600, wide, true).unwrap();
        let w = a.fit.width() as usize;
        let at = |x: usize, y: usize| a.fit.as_slice()[y * w + x];
        assert_eq!(at(0, 0).a, 0);
        assert_eq!(at(640, 360).a, 255);
        assert!((1..w).all(|x| at(x, 360).a >= at(x - 1, 360).a));
        assert!((1..720).all(|y| at(640, y).a >= at(640, y - 1).a));
        assert!(a.fit.as_slice().iter().zip(plain.fit.as_slice()).all(|(p, q)| (p.r, p.g, p.b) == (q.r, q.g, q.b)));
        assert!(a.ambient.as_slice().iter().all(|p| p.a == 255));
    }

    #[tokio::test]
    async fn one_slow_host_cannot_take_the_whole_lane() {
        let slow = "https://slow.invalid/poster.jpg";
        let mut held = Vec::new();
        for _ in 0..HOST_PARALLEL {
            held.push(host_gate(slow).try_acquire_owned().unwrap());
        }
        // Same server, other path: full. Another server: not affected.
        assert!(host_gate("https://slow.invalid/other.jpg").try_acquire_owned().is_err());
        assert!(host_gate("https://fast.invalid/poster.jpg").try_acquire_owned().is_ok());
        let waiter = tokio::spawn(host_gate(slow).acquire_owned());
        // Idle gates are dropped at the cap; a busy one survives.
        for i in 0..HOST_CAP * 3 {
            host_gate(&format!("https://h{i}.invalid/a"));
        }
        assert!(host_gate(slow).try_acquire_owned().is_err());
        held.pop();
        assert!(waiter.await.unwrap().is_ok());
    }

    #[test]
    fn transient_fetch_errors_retry_once_but_permanent_4xx_do_not() {
        // Transport / timeout errors retry once (attempt 0 -> true, attempt 1 -> false).
        assert!(is_retryable_status(None, true, false));
        assert!(is_retryable_status(None, false, true));
        assert!(should_retry_fetch(0, is_retryable_status(None, true, false)));
        assert!(!should_retry_fetch(1, is_retryable_status(None, true, false)));
        // Transient HTTP statuses retry once.
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(should_retry_fetch(0, is_retryable_status(Some(code), false, false)), "{code}");
            assert!(!should_retry_fetch(1, is_retryable_status(Some(code), false, false)), "{code}");
        }
        // Permanent 4xx statuses must never be retried.
        for code in [400, 401, 403, 404, 410] {
            assert!(!is_retryable_status(Some(code), false, false), "{code}");
            assert!(!should_retry_fetch(0, is_retryable_status(Some(code), false, false)), "{code}");
        }
        assert_eq!(RETRY_DELAY, Duration::from_millis(250));
    }
}
