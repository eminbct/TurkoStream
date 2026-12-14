//! Streams: fingerprints from what mpv has already buffered.
//!
//! Nothing is downloaded a second time. mpv's demuxer cache already holds the
//! packets it read ahead (and keeps some behind); `dump-cache` writes a time
//! range of them to a file, ffmpeg decodes only the audio of those files and
//! the usual Chromaprint matcher compares it with earlier episodes.
//!
//! - `dump-cache` runs on mpv's core and holds it while it writes, so a window
//!   is dumped in small pieces (about 8 MiB each, a few milliseconds on an SSD)
//!   from a background thread, with a pause between pieces.
//! - Every piece must lie inside one cached range: a hole (a seek, an evicted
//!   back buffer) aborts the window rather than shift the times.
//! - A dump starts at the video keyframe before the asked start, is rebased to
//!   0 and its audio stops at the asked end; the ffconcat list trims each piece
//!   to its last `end - start` seconds of audio, so the audio is continuous
//!   from the window start (checked against the same episode on disk in
//!   `mpv_dump_cache_prototype`).
//! - The pieces live in a temporary folder that is removed afterwards.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::mpv::player::MpvPlayer;

/// What `demuxer-cache-state` says about the buffered stream.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CacheState {
    pub ranges: Vec<(f64, f64)>,
    pub eof_cached: bool,
    /// The demuxer stopped reading: the cache is full or the end is in.
    pub idle: bool,
    /// Bytes per second of the cached media (0 = unknown).
    pub byte_rate: f64,
}

#[must_use]
pub fn parse_cache_state(json: &str) -> Option<CacheState> {
    let v: Value = serde_json::from_str(json).ok()?;
    let ranges = v
        .get("seekable-ranges")?
        .as_array()?
        .iter()
        .filter_map(|r| Some((r.get("start")?.as_f64()?, r.get("end")?.as_f64()?)))
        .filter(|(a, b)| a.is_finite() && b.is_finite() && b > a)
        .collect();
    let bytes = v.get("total-bytes").and_then(Value::as_f64).unwrap_or(0.0);
    let secs = v.get("cache-duration").and_then(Value::as_f64).unwrap_or(0.0);
    Some(CacheState {
        ranges,
        eof_cached: v.get("eof-cached").and_then(Value::as_bool).unwrap_or(false),
        idle: v.get("idle").and_then(Value::as_bool).unwrap_or(false),
        byte_rate: if secs > 1.0 && bytes > 0.0 { bytes / secs } else { 0.0 },
    })
}

impl CacheState {
    /// Whether `[a, b]` lies inside one cached range.
    #[must_use]
    pub fn covers(&self, a: f64, b: f64) -> bool {
        self.ranges.iter().any(|&(s, e)| s <= a + 0.05 && e >= b - 0.05)
    }
}

/// Smallest stretch worth dumping: a third of the shortest intro twice over.
const MIN_WINDOW: f64 = 30.0;
const PIECE_BYTES: f64 = 8.0 * 1024.0 * 1024.0;

/// Seconds per piece so one `dump-cache` writes about 8 MiB.
#[must_use]
pub fn piece_secs(byte_rate: f64) -> f64 {
    if byte_rate <= 0.0 {
        return 5.0;
    }
    (PIECE_BYTES / byte_rate).clamp(2.0, 30.0)
}

/// Head pieces are fingerprinted as they arrive, at most this long each:
/// short enough that the first intro evidence comes within a minute.
pub const HEAD_PIECE: f64 = 50.0;
/// A stretch the cache stopped growing at is taken from this length (lowered
/// automatically for high-bitrate 4K streams whose entire buffer is ~20 s).
const MIN_PIECE: f64 = 30.0;
const HI_RATE_BPS: f64 = 3.0 * 1024.0 * 1024.0;

fn min_piece_for(byte_rate: f64) -> f64 {
    if byte_rate >= HI_RATE_BPS { 12.0 } else { MIN_PIECE }
}

/// The next piece of the head window `[0, head_end]` to dump: the first
/// stretch mpv holds that is not in `done` (a resume starts mid-head; pieces
/// are never read twice). A stretch the demuxer is still filling waits until
/// it is `HEAD_PIECE` long, or until the cache stops growing (end of stream,
/// or idle with the same end as at the previous look `prev`; `idle` alone is
/// also true between two HLS segment fetches). Returns the piece and the
/// cache end to pass as `prev` next time.
#[must_use]
pub fn plan_head_piece(cs: &CacheState, done: &[(f64, f64)], head_end: f64, prev: Option<f64>) -> (Option<(f64, f64)>, Option<f64>) {
    let min_p = min_piece_for(cs.byte_rate);
    for &(s, e) in &cs.ranges {
        let a0 = if s <= 0.5 { 0.0 } else { s };
        for (a, b) in super::local::gaps(a0, e.min(head_end), done) {
            let filling = b >= e - 0.05 && e < head_end - 0.05;
            let stalled = cs.eof_cached || (cs.idle && prev.is_some_and(|p| p >= e - 0.5));
            let w = if b - a >= HEAD_PIECE {
                Some((a, a + HEAD_PIECE))
            } else if (!filling && b - a >= 2.0) || (stalled && b - a >= min_p) {
                Some((a, b))
            } else {
                None
            };
            if w.is_some() || filling {
                return (w, Some(e));
            }
        }
    }
    (None, None)
}

/// The tail window to dump now: the cached stretch from `tail_start` (or as
/// near as the buffer still reaches) to the end of the stream once that is
/// cached; before, a stretch from `tail_start` as soon as the buffer holds
/// one long enough (a stream whose buffer never reaches the end — a cache
/// limit, a slow host — still gets its credits analysed). On high-bitrate 4K
/// remuxes (~20 s total buffer), accepts down to 15 s instead of 60 s.
#[must_use]
pub fn plan_tail(cs: &CacheState, tail_start: f64, duration: f64) -> Option<(f64, f64)> {
    let min_tail = if cs.byte_rate >= HI_RATE_BPS { 15.0 } else { MIN_WINDOW * 2.0 };
    if !cs.eof_cached {
        // Inside the tail, not yet at the end: the stretch the buffer holds
        // past `tail_start`, once it is a full window.
        let &(s, e) = cs.ranges.iter().find(|&&(_, e)| e > tail_start && e < duration - 1.5)?;
        let start = s.max(tail_start);
        return (e - start >= min_tail).then_some((start, e));
    }
    let &(s, e) = cs.ranges.iter().find(|&&(_, e)| e >= duration - 1.5)?;
    let (start, end) = (s.max(tail_start), e.min(duration));
    (end - start >= min_tail).then_some((start, end))
}

/// The pieces `[a, b)` of a window.
#[must_use]
pub fn pieces(start: f64, end: f64, step: f64) -> Vec<(f64, f64)> {
    let mut v = Vec::new();
    let mut a = start;
    while a < end - 0.01 {
        let b = (a + step).min(end);
        v.push((a, b));
        a = b;
    }
    v
}

/// EBML variable-length integer at `b[*i]`. Element ids keep their length
/// marker, sizes do not.
fn vint(b: &[u8], i: &mut usize, keep_marker: bool) -> Option<u64> {
    let first = *b.get(*i)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = if keep_marker { u64::from(first) } else { u64::from(first) & (0xff >> len) };
    for k in 1..len {
        v = (v << 8) | u64::from(*b.get(*i + k)?);
    }
    *i += len;
    Some(v)
}

/// End in seconds of the audio in a Matroska dump: the last audio block's
/// time plus one packet (its gap to the block before). The file's Duration
/// will not do: `dump-cache` keeps video up to the next keyframe after the
/// asked end, while audio stops at it.
#[must_use]
#[cfg(test)]
pub fn mkv_audio_end(b: &[u8]) -> Option<f64> {
    mkv_audio(b).map(|(end, _)| end)
}

/// `mkv_audio_end` of the audio track that has packets, and its place among
/// the file's audio streams (`0:a:N`). A dump declares every track of the
/// source but carries packets only for the selected audio: not always the first.
#[must_use]
pub fn mkv_audio(b: &[u8]) -> Option<(f64, usize)> {
    let mut m = Mkv { scale: 1_000_000, audio: Vec::new(), cluster: 0, blocks: HashMap::new() };
    m.walk(b, 0, b.len(), 0);
    let (&track, &(last, prev, _)) = m.blocks.iter().max_by_key(|(_, (_, _, n))| *n)?;
    let end = last + (last - prev.unwrap_or(last)).max(0);
    Some((end as f64 * m.scale as f64 / 1e9, m.audio.iter().position(|&t| t == track)?))
}

struct Mkv {
    scale: u64,
    /// Audio track numbers, in the file's order.
    audio: Vec<u64>,
    cluster: i64,
    /// Per audio track: last block time, the one before, count.
    blocks: HashMap<u64, (i64, Option<i64>, u32)>,
}

fn uint(d: &[u8]) -> u64 {
    d.iter().fold(0, |a, &x| (a << 8) | u64::from(x))
}

impl Mkv {
    /// Elements in `b[i..end]`. Returns the (TrackNumber, TrackType) seen at
    /// this level, which is what a TrackEntry wants. A truncated file ends
    /// the walk where it breaks.
    fn walk(&mut self, b: &[u8], mut i: usize, end: usize, depth: u8) -> (u64, u64) {
        let mut track = (0, 0);
        while i < end && depth < 8 {
            let Some(id) = vint(b, &mut i, true) else { break };
            let Some(width) = b.get(i).map(|x| x.leading_zeros() + 1) else { break };
            let Some(size) = vint(b, &mut i, false) else { break };
            let unknown = width <= 8 && size == (1u64 << (7 * width)) - 1;
            let stop = if unknown { end } else { usize::try_from(size).map_or(end, |s| i.saturating_add(s).min(end)) };
            let data = &b[i..stop];
            match id {
                // Segment, Tracks, Cluster, BlockGroup
                0x1853_8067 | 0x1654_AE6B | 0x1F43_B675 | 0xA0 => {
                    self.walk(b, i, stop, depth + 1);
                }
                0xAE => {
                    let (n, t) = self.walk(b, i, stop, depth + 1);
                    if t == 2 {
                        self.audio.push(n);
                    }
                }
                0x2A_D7B1 => self.scale = uint(data).max(1),
                0xD7 => track.0 = uint(data),
                0x83 => track.1 = uint(data),
                0xE7 => self.cluster = i64::try_from(uint(data)).unwrap_or(0),
                // SimpleBlock, Block: track number, 16-bit relative time.
                0xA3 | 0xA1 => {
                    let mut j = 0;
                    if let (Some(t), Some(rel)) = (vint(data, &mut j, false), data.get(j..j + 2)) {
                        if self.audio.contains(&t) {
                            let at = self.cluster + i64::from(i16::from_be_bytes([rel[0], rel[1]]));
                            let e = self.blocks.entry(t).or_insert((at, None, 0));
                            if e.2 > 0 {
                                *e = (at, Some(e.0), e.2);
                            }
                            e.2 += 1;
                        }
                    }
                }
                _ => {}
            }
            i = stop;
        }
        track
    }
}

/// The ffconcat list for the dumped pieces `(file, a, b, audio end)`. A dump
/// starts at the keyframe before the asked start and is rebased to 0, so the
/// piece for `[a, b)` holds audio `[k, b)` with `k <= a`: keep its last
/// `b - a` s.
#[must_use]
pub fn concat_list(files: &[(PathBuf, f64, f64, f64)]) -> String {
    let mut s = String::from("ffconcat version 1.0\n");
    for (p, a, b, len) in files {
        // Forward slashes; `TempDir` refuses paths with quotes or newlines.
        let path = p.to_string_lossy().replace('\\', "/");
        let inpoint = (len - (b - a)).max(0.0);
        s.push_str(&format!("file '{path}'\ninpoint {inpoint:.3}\noutpoint {len:.3}\n"));
    }
    s
}

/// A temporary folder for one window's pieces, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> std::io::Result<Self> {
        // Concurrent Fusion probes and cancelled blocking tasks can outlive their callers.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = crate::brand::data_dir().join("tmp").join(format!("smartskip-{tag}-{}-{id}", std::process::id()));
        let ok = p.to_string_lossy().chars().all(|c| c != '\'' && c != '\n');
        if !ok {
            return Err(std::io::Error::other("unsuitable temp path"));
        }
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::create_dir(&p)?;
        Ok(Self(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A dumped piece holds less audio than asked. mpv's recorder queues at most
/// 256 packets a stream until the video has 16, and a stream that filled up
/// stays stuck for the whole dump: audio with many packets a second (TrueHD,
/// 1200/s) comes out as its first ~0.2 s. Not a cache gap, so the cache of
/// that file is no use for audio at all.
pub const SHORT_PIECE: &str = "eksik parça";

/// Dump `[start, end]` from mpv's cache in pieces into `dir` and write the
/// concat list, and which of its audio streams holds the audio (`0:a:N`).
/// Blocking: call from a blocking thread. `alive` is asked before every piece
/// (same session, same file); a piece that is no longer cached aborts the window.
pub fn dump_window(m: &MpvPlayer, dir: &Path, start: f64, end: f64, alive: &dyn Fn() -> bool) -> Result<(PathBuf, usize), String> {
    let cs = m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(parse_cache_state).ok_or("önbellek durumu yok")?;
    if !cs.covers(start, end) { return Err("kopuk önbellek aralığı".into()); }
    let epoch = crate::mpv::events::analysis_epoch();
    let audio_id = m.get::<i64>("current-tracks/audio/id").map_err(|_| "seçili ses yok")?;
    let valid = || alive() && m.get::<i64>("current-tracks/audio/id").ok() == Some(audio_id)
        && m.get::<bool>("current-tracks/audio/external").ok() == Some(false);
    let step = piece_secs(cs.byte_rate);
    let mut files = Vec::new();
    let mut audio = None;
    for (i, (a, b)) in pieces(start, end, step).into_iter().enumerate() {
        if !alive() {
            return Err("oturum değişti".into());
        }
        let cs = m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(parse_cache_state).ok_or("önbellek durumu yok")?;
        if !cs.covers(a, b) {
            return Err(format!("önbellekte yok: {a:.1}-{b:.1}"));
        }
        let f = dir.join(format!("p{i:03}.mkv"));
        super::dumps::piece(m, &f, a, b, epoch, false, &valid)?;
        let (len, k) = std::fs::read(&f).ok().as_deref().and_then(mkv_audio).ok_or("parça süresi okunamadı")?;
        if *audio.get_or_insert(k) != k {
            return Err("parçalarda ses izi değişti".into());
        }
        if len < (b - a) - 0.5 {
            return Err(format!("{SHORT_PIECE}: {a:.1}-{b:.1} ({len:.1} sn)"));
        }
        files.push((f, a, b, len));
        // Leave the core alone between pieces.
        std::thread::sleep(Duration::from_millis(60));
    }
    let list = dir.join("list.ffconcat");
    std::fs::write(&list, concat_list(&files)).map_err(|e| e.to_string())?;
    if !valid() || epoch != crate::mpv::events::analysis_epoch() { return Err("stale".into()); }
    Ok((list, audio.ok_or("seçili ses yok")?))
}

/// Dump `[start, end]` (one short slice, any tracks) from mpv's cache as a
/// single file for picture analysis. No audio length check: TrueHD's short
/// pieces (`SHORT_PIECE`) do not matter for the picture.
pub fn dump_slice(m: &MpvPlayer, dir: &Path, start: f64, end: f64, alive: &dyn Fn() -> bool) -> Result<PathBuf, String> {
    let cs = m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(parse_cache_state).ok_or("önbellek durumu yok")?;
    if !alive() {
        return Err("oturum değişti".into());
    }
    if !cs.covers(start, end) {
        return Err(format!("önbellekte yok: {start:.1}-{end:.1}"));
    }
    let f = dir.join("v.mkv");
    super::dumps::piece(m, &f, start, end, crate::mpv::events::analysis_epoch(), false, alive)?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::smartskip::fingerprint as fp;
    use crate::services::smartskip::local;
    use std::time::Instant;

    #[test]
    fn motion_dumps_do_not_bridge_disconnected_ranges() {
        let cs = CacheState { ranges: vec![(0.,5.),(6.,10.)], ..Default::default() };
        assert!(cs.covers(0.,5.) && cs.covers(6.,10.));
        assert!(!cs.covers(0.,10.));
    }

    #[test]
    fn cache_state_and_plans() {
        let s = r#"{"cache-end":147.1,"cache-duration":106.8,"eof":false,"idle":true,"total-bytes":204350672,
            "seekable-ranges":[{"start":8.35,"end":145.06}],"eof-cached":false}"#;
        let cs = parse_cache_state(s).unwrap();
        assert!(cs.idle && !cs.eof_cached && (cs.byte_rate - 1_913_396.0).abs() < 10.0);
        assert!(cs.covers(10.0, 140.0) && !cs.covers(0.0, 20.0) && !cs.covers(140.0, 150.0));
        // The start is no longer cached (a resume): the head from where the cache starts.
        assert_eq!(plan_head_piece(&cs, &[], 600.0, None), (Some((8.35, 58.35)), Some(145.06)), "50 s pieces: first evidence early");
        assert_eq!(plan_head_piece(&cs, &[(8.35, 58.35)], 600.0, None).0, Some((58.35, 108.35)));
        assert_eq!(plan_head_piece(&cs, &[(8.35, 128.35)], 600.0, None), (None, Some(145.06)), "16 s still filling");
        assert_eq!(plan_head_piece(&cs, &[(8.35, 128.35)], 600.0, Some(145.06)).0, None, "cache full, under 30 s: wait for more");
        assert_eq!(plan_head_piece(&cs, &[(8.35, 110.0)], 600.0, Some(145.06)).0, Some((110.0, 145.06)), "cache full: take what is there");
        let mut full = cs.clone();
        full.ranges = vec![(0.0, 90.0)];
        let first = [(0.0, 50.0)];
        assert_eq!(plan_head_piece(&full, &[], 600.0, None).0, Some((0.0, HEAD_PIECE)));
        assert_eq!(plan_head_piece(&full, &first, 600.0, None).0, None, "idle once: maybe between fetches");
        assert_eq!(plan_head_piece(&full, &first, 600.0, Some(80.0)).0, None, "still growing");
        assert_eq!(plan_head_piece(&full, &first, 600.0, Some(90.0)).0, Some((50.0, 90.0)));
        full.idle = false;
        assert_eq!(plan_head_piece(&full, &first, 600.0, Some(90.0)).0, None, "still reading: wait");
        assert_eq!(plan_head_piece(&full, &first, 90.0, None).0, Some((50.0, 90.0)), "window reached");
        full.ranges = vec![(0.0, 700.0)];
        assert_eq!(plan_head_piece(&full, &[(0.0, 120.0), (240.0, 600.0)], 600.0, None).0, Some((120.0, 170.0)), "a hole between pieces");
        assert_eq!(plan_head_piece(&full, &[(0.0, 600.0)], 600.0, None), (None, None), "head done");
        // Tail: only with the end in the cache; never more than is buffered.
        let t = CacheState { ranges: vec![(2400.0, 2700.0)], eof_cached: true, idle: true, byte_rate: 1e6 };
        assert_eq!(plan_tail(&t, 2280.0, 2700.0), Some((2400.0, 2700.0)));
        // End not cached yet: start once a full window past `tail_start` is buffered.
        let early = CacheState { ranges: vec![(2200.0, 2400.0)], eof_cached: false, ..t.clone() };
        assert_eq!(plan_tail(&early, 2280.0, 2700.0), Some((2280.0, 2400.0)));
        let early_short = CacheState { ranges: vec![(2200.0, 2320.0)], eof_cached: false, ..t.clone() };
        assert_eq!(plan_tail(&early_short, 2280.0, 2700.0), None, "under a minute of tail");
        assert_eq!(plan_tail(&CacheState { ranges: vec![(1000.0, 2000.0)], eof_cached: false, ..t.clone() }, 2280.0, 2700.0), None, "not in the tail yet");
        let short = CacheState { ranges: vec![(2650.0, 2700.0)], ..t };
        assert_eq!(plan_tail(&short, 2280.0, 2700.0), None, "too little left");
        // High-bitrate 4K remux (~10 MB/s, ~20 s total buffer): adaptive 12 s head / 15 s tail floors trigger!
        let k4 = CacheState { ranges: vec![(0.0, 18.0)], eof_cached: false, idle: true, byte_rate: 10.0 * 1024.0 * 1024.0 };
        assert_eq!(plan_head_piece(&k4, &[], 600.0, Some(18.0)).0, Some((0.0, 18.0)));
        let k4_tail = CacheState { ranges: vec![(2680.0, 2700.0)], eof_cached: true, idle: true, byte_rate: 10.0 * 1024.0 * 1024.0 };
        assert_eq!(plan_tail(&k4_tail, 2280.0, 2700.0), Some((2680.0, 2700.0)));
    }

    #[test]
    fn pieces_and_list() {
        assert_eq!(piece_secs(1_913_396.0).round(), 4.0);
        assert_eq!(piece_secs(120_000.0), 30.0);
        let p = pieces(0.0, 10.0, 4.0);
        assert_eq!(p, vec![(0.0, 4.0), (4.0, 8.0), (8.0, 10.0)]);
        // The second piece starts at a keyframe 1.5 s before its range.
        let l = concat_list(&[(PathBuf::from(r"C:\t\p000.mkv"), 0.0, 4.0, 4.04), (PathBuf::from(r"C:\t\p001.mkv"), 4.0, 8.0, 5.5)]);
        assert_eq!(l, "ffconcat version 1.0\nfile 'C:/t/p000.mkv'\ninpoint 0.040\noutpoint 4.040\nfile 'C:/t/p001.mkv'\ninpoint 1.500\noutpoint 5.500\n");
        // A dump as libavformat writes it: Segment of unknown size, video
        // track 1, audio track 2, audio blocks at 1000 and 1021 ms.
        let el = |id: &[u8], body: &[u8]| [id, &[0x80 | u8::try_from(body.len()).unwrap()], body].concat();
        let tracks = el(&[0x16, 0x54, 0xAE, 0x6B], &[el(&[0xAE], &[el(&[0xD7], &[1]), el(&[0x83], &[1])].concat()), el(&[0xAE], &[el(&[0xD7], &[2]), el(&[0x83], &[2])].concat())].concat());
        let cluster = el(&[0x1F, 0x43, 0xB6, 0x75], &[el(&[0xE7], &[0x03, 0xE8]), el(&[0xA3], &[0x82, 0, 0, 0x80]), el(&[0xA3], &[0x81, 0, 30, 0x80]), el(&[0xA3], &[0x82, 0, 21, 0x80])].concat());
        let info = el(&[0x15, 0x49, 0xA9, 0x66], &el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]));
        let mkv = [&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF][..], &info, &tracks, &cluster].concat();
        assert!((mkv_audio_end(&mkv).unwrap() - 1.042).abs() < 1e-9);
        assert_eq!(mkv_audio(&mkv).map(|x| x.1), Some(0));
        // Several audio tracks declared (a dump keeps them all), packets only
        // for the selected one, the second: that one is measured and named.
        let tracks2 = el(&[0x16, 0x54, 0xAE, 0x6B], &[el(&[0xAE], &[el(&[0xD7], &[1]), el(&[0x83], &[1])].concat()), el(&[0xAE], &[el(&[0xD7], &[2]), el(&[0x83], &[2])].concat()), el(&[0xAE], &[el(&[0xD7], &[3]), el(&[0x83], &[2])].concat())].concat());
        let cluster2 = el(&[0x1F, 0x43, 0xB6, 0x75], &[el(&[0xE7], &[0x03, 0xE8]), el(&[0xA3], &[0x82, 0, 5, 0x80]), el(&[0xA3], &[0x83, 0, 0, 0x80]), el(&[0xA3], &[0x83, 0, 21, 0x80]), el(&[0xA3], &[0x83, 0, 42, 0x80])].concat());
        let mkv2 = [&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF][..], &info, &tracks2, &cluster2].concat();
        let (end, k) = mkv_audio(&mkv2).unwrap();
        assert!((end - 1.063).abs() < 1e-9 && k == 1, "{end} {k}");
        assert_eq!(mkv_audio_end(&mkv[..mkv.len() - 7]).map(|e| (e * 1000.0).round()), Some(1000.0), "truncated last block");
        assert_eq!(mkv_audio_end(&mkv[..40]), None);
    }

    /// One cached window of a local file (`TURKOSTREAM_DUMP_FILE`), dumped
    /// mid-GOP: every piece must hold its whole range of audio.
    #[test]
    #[ignore = "needs libmpv and a media file"]
    fn mpv_dump_window_holds_the_whole_range() {
        let file = std::env::var("TURKOSTREAM_DUMP_FILE").expect("TURKOSTREAM_DUMP_FILE");
        let m = MpvPlayer::new(None).expect("mpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.set::<&str>("cache", "yes").unwrap();
        m.command(&["loadfile", &file]).unwrap();
        let t0 = Instant::now();
        let (a, b) = (23.0, 38.0);
        loop {
            let _ = m.wait_event(0.2);
            if m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(parse_cache_state).is_some_and(|c| c.covers(a, b)) {
                break;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "not cached");
        }
        let dir = TempDir::new("dumptest").unwrap();
        let r = dump_window(&m, &dir.0, a, b, &|| true);
        for e in std::fs::read_dir(&dir.0).unwrap().filter_map(Result::ok).filter(|e| e.path().extension().is_some_and(|x| x == "mkv")) {
            let bytes = std::fs::read(e.path()).unwrap();
            if let Ok(k) = std::env::var("TURKOSTREAM_SS_KEEP") {
                let _ = std::fs::copy(e.path(), Path::new(&k).join(e.file_name()));
            }
            let o = std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name,start_time,duration:format=start_time,duration", "-of", "compact"]).arg(e.path()).output().unwrap();
            println!("{}: mkv_audio {:?} | {}", e.file_name().to_string_lossy(), mkv_audio(&bytes), String::from_utf8_lossy(&o.stdout).replace('\n', " ; "));
        }
        println!("{r:?}");
        r.expect("dump");
    }

    /// Prototype and end-to-end check on a real stream: play an HLS URL
    /// headless, let the cache fill, dump the head and the tail in pieces,
    /// fingerprint them and compare with the same episode on disk (must match
    /// at zero shift) and with a sibling (intro/credits as from the files).
    ///
    /// `TURKOSTREAM_SS_HLS` = stream URL, `TURKOSTREAM_SS_LOCAL` = the same
    /// episode on disk, `TURKOSTREAM_SS_SIB` = a sibling episode on disk.
    #[test]
    #[ignore = "needs libmpv, ffmpeg and a local HLS server"]
    fn mpv_dump_cache_prototype() {
        let url = std::env::var("TURKOSTREAM_SS_HLS").expect("TURKOSTREAM_SS_HLS");
        let local_same = std::env::var("TURKOSTREAM_SS_LOCAL").expect("TURKOSTREAM_SS_LOCAL");
        let sib = std::env::var("TURKOSTREAM_SS_SIB").expect("TURKOSTREAM_SS_SIB");
        let m = MpvPlayer::new(None).expect("mpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.command(&["loadfile", &url]).unwrap();
        let t0 = Instant::now();
        let state = |m: &MpvPlayer| m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(parse_cache_state);
        let tp = |m: &MpvPlayer| m.get::<f64>("time-pos").unwrap_or(-1.0);
        // Looks every 2 s, as the player does.
        let wait = |m: &MpvPlayer, plan: &dyn Fn(&CacheState, Option<f64>, f64) -> Option<(f64, f64)>| {
            let mut prev = None;
            let mut last = Instant::now() - Duration::from_secs(2);
            loop {
            let _ = m.wait_event(0.2);
            let d = m.get::<f64>("duration").unwrap_or(0.0);
            if last.elapsed() < Duration::from_secs(2) {
                continue;
            }
            last = Instant::now();
            let c = state(m);
            if let Some(w) = c.as_ref().filter(|_| d > 0.0).and_then(|c| plan(c, prev, d)) {
                println!("cache after {:?} at {:.1}: {:?}", t0.elapsed(), tp(m), state(m).unwrap());
                break w;
            }
            prev = c.as_ref().and_then(|c| plan_head_piece(c, &[], d, None).1);
            assert!(t0.elapsed() < Duration::from_secs(90), "no plan: {:?}", state(m));
            }
        };

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for name in ["head", "tail"] {
            let (a, b) = if name == "head" {
                wait(&m, &|c, p, d| plan_head_piece(c, &[], local::head_window(d).1, p).0)
            } else {
                let d = m.get::<f64>("duration").unwrap();
                m.command(&["seek", &format!("{:.1}", d - 100.0), "absolute"]).unwrap();
                wait(&m, &|c, _, d| plan_tail(c, local::tail_window(d).0, d))
            };
            let dir = TempDir::new(name).unwrap();
            let (p0, w) = (tp(&m), Instant::now());
            // The longest property read while dumping = how long the core was held.
            let done = std::sync::atomic::AtomicBool::new(false);
            let ((list, audio), held) = std::thread::scope(|sc| {
                let probe = sc.spawn(|| {
                    let mut worst = Duration::ZERO;
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        let t = Instant::now();
                        let _ = m.get::<f64>("time-pos");
                        worst = worst.max(t.elapsed());
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    worst
                });
                let list = dump_window(&m, &dir.0, a, b, &|| true).expect("dump");
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                (list, probe.join().unwrap())
            });
            println!("{name}: core held at most {held:?}");
            let took = w.elapsed();
            if let Ok(k) = std::env::var("TURKOSTREAM_SS_KEEP") {
                let to = Path::new(&k).join(name);
                let _ = std::fs::create_dir_all(&to);
                for e in std::fs::read_dir(&dir.0).unwrap().filter_map(Result::ok) {
                    let _ = std::fs::copy(e.path(), to.join(e.file_name()));
                }
            }
            println!("{name} {a:.1}-{b:.1}: dumped in {took:?}, playback {p0:.2} -> {:.2}, {} pieces", tp(&m), std::fs::read_dir(&dir.0).unwrap().count() - 1);
            for e in std::fs::read_dir(&dir.0).unwrap().filter_map(Result::ok).filter(|e| e.path().extension().is_some_and(|x| x == "mkv")) {
                let o = std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_type,start_time,duration:format=start_time,duration", "-of", "compact"]).arg(e.path()).output().unwrap();
                println!("  {}: {}", e.file_name().to_string_lossy(), String::from_utf8_lossy(&o.stdout).replace('\n', " ; "));
            }
            rt.block_on(async {
                let t = Instant::now();
                let got = fp::extract_concat(&list.to_string_lossy(), audio, b - a).await.expect("extract");
                println!("{name}: {} points in {:?}", got.len(), t.elapsed());
                let pl = fp::probe(&local_same).await.unwrap();
                let same = fp::extract(&local_same, pl.audio[0].index, a, b - a).await.unwrap();
                let whole = fp::shared_ranges(&got, &same, 10.0, 1e9);
                println!("{name} vs same file: {whole:?}");
                assert!(whole.first().is_some_and(|r| r.0 < 1.0 && r.1 > (b - a) * 0.8), "aligned at zero shift");
                let ps = fp::probe(&sib).await.unwrap();
                let (sa, sl) = if name == "head" { local::head_window(ps.duration) } else { local::tail_window(ps.duration) };
                let s = fp::extract(&sib, ps.audio[0].index, sa, sl).await.unwrap();
                let (mn, mx) = if name == "head" { (fp::MIN_INTRO, fp::MAX_INTRO) } else { (fp::MIN_OUTRO, fp::MAX_OUTRO) };
                let from_stream: Vec<_> = fp::shared_ranges(&got, &s, mn, mx).into_iter().map(|(x, y)| (a + x, a + y)).collect();
                let from_file: Vec<_> = fp::shared_ranges(&same, &s, mn, mx).into_iter().map(|(x, y)| (a + x, a + y)).collect();
                println!("{name} shared with sibling — stream: {from_stream:?}, file: {from_file:?}");
            });
            assert!(!dir.0.join("list.ffconcat").exists() || std::fs::read_dir(&dir.0).is_ok());
        }
    }
}
