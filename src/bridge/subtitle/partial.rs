//! Cache-only subtitle timing and separate, opt-in fMP4 HLS audio reads
//! (`services::hls_audio`): the fetching side.

use super::*;
use crate::services::hls_audio::{self, Init};
use crate::services::smartskip::{online::join_all, stream::TempDir};
use crate::services::subtitle_extract::HlsTimedSegment;
use std::sync::atomic::AtomicBool;

/// Cache slices by their actual subtitle content. Demux timestamps and the
/// source language are part of the key, playback URLs and headers never are.
pub(super) fn window_path(root: &std::path::Path, doc: &services::subtitle_extract::SubDoc, lang: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"window-v5\0");
    hash.update(services::translate::source_language(lang));
    hash.update([0]);
    hash.update(doc.render());
    root.join(format!("{:x}.{}", hash.finalize(), doc.format.ext()))
}

/// A capability for local mpv bytes only. Constructed here from buffer_dump,
/// never from AudioReader::dump, a rendition, a playlist or fusion::Reads.
struct CacheOnly {
    buffer: fusion::sync::Dump,
    center: bool,
}

impl CacheOnly {
    async fn piece(&self, at: f64, len: f64) -> Option<Vec<f32>> {
        if !(0.0..=30.).contains(&len) || len <= 0. { return None; }
        let (_dir, list, audio) = (self.buffer)(at, at + len).await.ok()?;
        services::subtitle_extract::cache_pcm_16k(&list, audio, len, self.center, true).await
    }
}

/// Call before any manifest, remote text or range probe. A local lock is
/// scoped to playback and must not be persisted as a verified SyncPlan.
/// The caller owns the temporary delay and rolls it back on cancellation.
pub(super) async fn align_from_cache_live(
    doc: &services::subtitle_extract::SubDoc,
    mpv: &Arc<MpvPlayer>,
    video_path: &str,
    alive: &(dyn Fn() -> bool + Send + Sync),
    progress: &mut (dyn FnMut(sub_sync::SyncProgress) + Send),
) -> Option<sub_sync::SyncProgress> {
    use sub_sync::{SyncPhase, SyncProgress};
    if !alive() || !services::subtitle_extract::local_dump_path(&crate::brand::data_dir()) { return None; }
    let epoch = crate::mpv::events::analysis_epoch();
    let generation = SYNC_GEN.load(Ordering::SeqCst);
    let current = move || epoch == crate::mpv::events::analysis_epoch() && generation == SYNC_GEN.load(Ordering::SeqCst);
    let stream = current_reference_audio(mpv)??;
    let valid = || alive() && current() && mpv.get_property_string("current-tracks/audio/ff-index")
        .ok().and_then(|s| s.parse::<u32>().ok()) == Some(stream);
    if !valid() { return None; }
    let position = mpv.get::<f64>("time-pos").ok().filter(|v| v.is_finite() && *v >= 0.)?;
    let state = mpv.get_property_string("demuxer-cache-state").ok()?;
    let ranges = services::smartskip::stream::parse_cache_state(&state)?.ranges;
    let cues = Arc::new(sub_sync::dialogue_spans(doc));
    if cues.len() < 6 { return None; }
    let avoid = crate::bridge::smartskip::known_ranges();
    let (start, len, left, right) = sub_sync::live_window(&cues, &ranges, &avoid, position)?;
    let reader = CacheOnly {
        buffer: crate::bridge::fusion::buffer_dump(mpv.clone(), video_path.to_owned(), Some(stream), current),
        center: mpv.get_property_string("audio-params/channels").is_ok_and(|s|
            s.starts_with("5.1") || s.starts_with("7.1") || s.split('+').any(|ch| ch == "fc")),
    };
    let expand = right - left >= 60.;
    let total = if expand { right - left } else { len };
    let mut event = SyncProgress {
        phase: SyncPhase::Listening, analyzed_secs: 0., progress: 0., offset_secs: None, locked: false,
    };
    progress(event);
    let Some(mut pcm) = reader.piece(start, len).await else {
        if valid() {
            progress(SyncProgress { phase: SyncPhase::Unverified, progress: 1., ..event });
        }
        return None;
    };
    let (mut a, mut b) = (start, start + len);
    let mut first = true;
    loop {
        if !valid() { return None; }
        event.analyzed_secs = pcm.len() as f64 / 16_000.;
        event.progress = (event.analyzed_secs / total).min(1.) as f32;
        event.phase = SyncPhase::Matching;
        progress(event);
        let hit = sub_sync::match_cache_pcm(cues.clone(), a, position, pcm.clone()).await;
        if !valid() { return None; }
        event.offset_secs = hit.map(|h| h.0);
        event.locked = hit.is_some_and(|h| h.1);
        let done = event.locked || !expand || !first;
        first = false;
        if done { event.progress = 1.; }
        event.phase = match hit {
            Some((_, true)) => SyncPhase::Locked,
            Some(_) => SyncPhase::Preview,
            None if done => SyncPhase::Unverified,
            None => SyncPhase::Listening,
        };
        progress(event);
        if done { return hit.map(|_| event); }
        // Extend only within the same safe interval. Each <= 30 s request
        // still goes through dump_window's byte-rate and demux lock guards.
        while a - left > 0.001 || right - b > 0.001 {
            if !valid() { return None; }
            let before = a - left > 0.001;
            let size = if before { a - left } else { right - b }.min(30.);
            let at = if before { a - size } else { b };
            let Some(mut piece) = reader.piece(at, size).await else {
                if !valid() { return None; }
                event.progress = 1.;
                event.phase = if hit.is_some() { SyncPhase::Preview } else { SyncPhase::Unverified };
                progress(event);
                return hit.map(|_| event);
            };
            if !valid() { return None; }
            if before {
                piece.append(&mut pcm);
                pcm = piece;
                a = at;
            } else {
                pcm.append(&mut piece);
                b += size;
            }
            event.phase = SyncPhase::Listening;
            event.analyzed_secs = pcm.len() as f64 / 16_000.;
            event.progress = (event.analyzed_secs / total).min(1.) as f32;
            progress(event);
        }
    }
}

const OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const WINDOW_TIMEOUT: Duration = Duration::from_secs(12);
/// Requests at a time.
const PARALLEL: usize = 8;

pub(super) struct AudioReader {
    ctx: HttpCtx,
    init: Init,
    timeline: Vec<HlsTimedSegment>,
    origin: f64,
    turns: tokio::sync::Semaphore,
    /// The server answers one range at a time.
    single: AtomicBool,
    failed: AtomicBool,
}

/// The stream's headers, credentials only for its own origin.
fn headers(ctx: &HttpCtx, url: &str) -> Vec<(String, String)> {
    fusion::sync::headers_for(ctx, url).into_iter().collect()
}

impl AudioReader {
    /// `None`: the stream does not offer it (`hls_audio::Init::parse`), or
    /// its length is not the video's.
    pub(super) async fn open(ctx: &HttpCtx, playlist: &str, duration_s: f64, origin: f64) -> Option<Arc<Self>> {
        let open = async {
            let (mut text, mut base) = (playlist.to_owned(), ctx.url.clone());
            if let Some(url) = hls_audio::lightest_variant(playlist, &base) {
                text = String::from_utf8_lossy(&subfiles::get_bytes(&url, &headers(ctx, &url), &url).await.ok()?).into_owned();
                base = url;
            }
            let timeline = services::subtitle_extract::parse_hls_sub_timeline(&text, &base)?;
            let length = timeline.last().map_or(0.0, |s| s.start_s + s.dur_s);
            if (length - duration_s).abs() > 2.0 { return None; }
            let url = hls_audio::init_url(&text, &base)?;
            let init = Init::parse(&subfiles::get_range(&url, &headers(ctx, &url), 0, hls_audio::MAX_INIT).await.ok()?)?;
            tracing::info!(segments = timeline.len(), origin, "sub_sync: audio bytes can be read alone");
            Some(Arc::new(Self { ctx: ctx.clone(), init, timeline, origin, turns: tokio::sync::Semaphore::new(PARALLEL), single: AtomicBool::new(false), failed: AtomicBool::new(false) }))
        };
        tokio::time::timeout(OPEN_TIMEOUT, open).await.ok().flatten()
    }

    /// Whether windows still come this way.
    pub(super) fn usable(&self) -> bool {
        !self.failed.load(Ordering::SeqCst)
    }

    async fn read(&self, url: String, runs: Vec<(u64, usize)>) -> Option<Vec<u8>> {
        let headers = headers(&self.ctx, &url);
        if runs.len() > 1 && !self.single.load(Ordering::Relaxed) {
            let _turn = self.turns.acquire().await.ok()?;
            if let Ok(b) = subfiles::get_ranges(&url, &headers, &runs).await {
                return Some(b);
            }
            tracing::info!("sub_sync: no multi-range reads here");
            self.single.store(true, Ordering::Relaxed);
        }
        let (url, headers) = (&url, &headers);
        let parts = join_all(runs.into_iter().map(|(at, len)| async move {
            let _turn = self.turns.acquire().await.map_err(|_| ())?;
            subfiles::get_range(url, headers, at, len).await.map_err(|_| ())
        }).collect()).await;
        Some(parts.into_iter().collect::<Result<Vec<_>, ()>>().ok()?.concat())
    }

    /// `[a, b]` as `sync::Dump` hands it on. A failure is the reader's last.
    async fn window(&self, a: f64, b: f64) -> Result<(Box<dyn Send>, String, usize), String> {
        let t = std::time::Instant::now();
        let got = tokio::time::timeout(WINDOW_TIMEOUT, hls_audio::window(&self.init, &self.timeline, a, b, self.origin, |url, runs| self.read(url, runs))).await
            .unwrap_or(Err("ses baytları zamanında gelmedi"));
        let write = |bytes: &[u8]| -> std::io::Result<_> {
            let dir = TempDir::new("audio")?;
            let file = dir.0.join("a.mp4");
            std::fs::write(&file, bytes)?;
            let list = dir.0.join("list.ffconcat");
            // `inpoint 0`: the file's own zero is the window's start.
            std::fs::write(&list, format!("ffconcat version 1.0\nfile '{}'\ninpoint 0\n", file.to_string_lossy().replace('\\', "/")))?;
            Ok((Box::new(dir) as Box<dyn Send>, list.to_string_lossy().into_owned(), 0))
        };
        match got.map_err(str::to_owned).and_then(|bytes| Ok((bytes.len(), write(&bytes).map_err(|e| e.to_string())?))) {
            Ok((bytes, out)) => {
                tracing::info!(at = a, bytes, ms = t.elapsed().as_millis() as u64, "sub_sync: audio bytes read alone");
                Ok(out)
            }
            Err(error) => {
                self.failed.store(true, Ordering::SeqCst);
                tracing::info!(at = a, ms = t.elapsed().as_millis() as u64, "sub_sync: audio bytes not read alone");
                Err(error)
            }
        }
    }

    /// This reader first, `buffer` for what it cannot give.
    pub(super) fn dump(self: Arc<Self>, buffer: fusion::sync::Dump) -> fusion::sync::Dump {
        Arc::new(move |a, b| {
            let (me, buffer) = (self.clone(), buffer.clone());
            Box::pin(async move {
                if me.usable() {
                    if let Ok(out) = me.window(a, b).await { return Ok(out); }
                }
                buffer(a, b).await
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cache_only_miss_stops_at_the_buffer() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let reader = CacheOnly {
            buffer: Arc::new(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err("not buffered".to_owned()) })
            }),
            center: false,
        };
        assert!(reader.piece(10., 24.).await.is_none());
        assert!(reader.piece(10., 60.).await.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    async fn pcm(args: &[&str]) -> Vec<f32> {
        let out = tokio::process::Command::new("ffmpeg").args(["-v", "error", "-nostdin"]).args(args)
            .args(["-map", "0:a:0", "-af", "aresample=async=1:first_pts=0", "-ac", "1", "-ar", "8000", "-t", "20", "-f", "f32le", "pipe:1"]).output().await.unwrap();
        out.stdout.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect()
    }

    /// `TURKOSTREAM_TEST_HLS`: a file with a playlist's address, the headers
    /// as `Name: value` lines, an empty line and the playlist. The audio read
    /// alone must lie where ffmpeg's own read of the stream puts it.
    #[tokio::test]
    #[ignore = "live: needs a playlist file and ffmpeg on PATH"]
    async fn live_audio_alone_lies_where_a_whole_read_puts_it() {
        let text = std::fs::read_to_string(std::env::var("TURKOSTREAM_TEST_HLS").unwrap()).unwrap().replace("\r\n", "\n");
        let (head, playlist) = text.split_once("\n\n").unwrap();
        let mut lines = head.lines();
        let url = lines.next().unwrap();
        let ctx = HttpCtx::from_lines(url, &lines.map(str::to_owned).collect::<Vec<_>>(), None);
        let timeline = services::subtitle_extract::parse_hls_sub_timeline(playlist, url).unwrap();
        let duration = timeline.last().map(|s| s.start_s + s.dur_s).unwrap();
        let sent: String = ctx.headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
        let reader = AudioReader::open(&ctx, playlist, duration, 0.0).await.expect("fMP4 with one audio track");
        for at in [265.0, 690.0, 2158.5] {
            let t = std::time::Instant::now();
            let (_dir, list, _) = reader.window(at, at + 20.0).await.expect("window");
            let took = t.elapsed();
            let ours = pcm(&["-copyts", "-f", "concat", "-safe", "0", "-i", &list]).await;
            let whole = pcm(&["-headers", &sent, "-ss", &at.to_string(), "-i", url]).await;
            let n = ours.len().min(whole.len());
            // Lag in samples of 1/8000 s, up to a quarter of a second.
            let score = |lag: i64| (4000..n as i64 - 4000).step_by(3).map(|i| f64::from(ours[i as usize]) * f64::from(whole[(i + lag) as usize])).sum::<f64>();
            let best = (-2000..=2000).max_by(|a, b| score(*a).total_cmp(&score(*b))).unwrap();
            let energy = |x: &[f32]| x.iter().step_by(3).map(|v| f64::from(*v).powi(2)).sum::<f64>();
            let fit = score(best) / (energy(&ours[..n]) * energy(&whole[..n])).sqrt();
            println!("at={at} lag_ms={:.2} fit={fit:.3} read_ms={}", best as f64 / 8.0, took.as_millis());
            assert!(best.abs() <= 160 && fit > 0.8);
        }
    }
}
