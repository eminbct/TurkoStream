//! Subtitle timing of a whole Matroska file from its Cues index.
//!
//! mkvmerge and FFmpeg index every subtitle block, so the times of a film's
//! embedded subtitles (text and bitmap alike) are in two small ranges of the
//! file: its head and its Cues. A subtitle can be timed against them without
//! downloading video or waiting for the player's buffer.

use std::future::Future;

/// First read: SeekHead, Info and Tracks normally fit.
const HEAD_BYTES: usize = 64 * 1024;
/// Tracks grown by fonts or codec data, or a second SeekHead.
const ELEMENT_MAX: u64 = 1024 * 1024;
/// The index of a long film with dozens of subtitle tracks stays below this.
const CUES_MAX: u64 = 8 * 1024 * 1024;
/// Fewer entries than this are a forced track, not the dialogue.
const MIN_CUES: usize = 40;

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const INFO: u32 = 0x1549_A966;
const TRACKS: u32 = 0x1654_AE6B;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;

/// One embedded subtitle track, timed for the whole file.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexedTrack {
    pub codec: String,
    pub name: String,
    /// `(start, end)` in seconds, sorted.
    pub spans: Vec<(f64, f64)>,
}

#[derive(Debug, Default, Clone)]
struct Track {
    number: u64,
    subtitle: bool,
    forced: bool,
    codec: String,
    name: String,
}

#[derive(Debug, Default)]
struct Head {
    /// Offset of the Segment's data, which every position counts from.
    segment: u64,
    scale_ns: u64,
    cues: Option<u64>,
    tracks_at: Option<u64>,
    seek_head_at: Option<u64>,
    tracks: Option<Vec<Track>>,
    track_bytes: Vec<u8>,
}

/// An element's id, data offset and size (`None`: unknown size).
fn element(b: &[u8], at: usize) -> Option<(u32, usize, Option<u64>)> {
    let first = *b.get(at)?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = b.get(at..at + id_len)?.iter().fold(0u32, |v, &x| v << 8 | u32::from(x));
    let at = at + id_len;
    let first = *b.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mask = (1u64 << (7 * len)) - 1;
    let size = b.get(at..at + len)?.iter().fold(0u64, |v, &x| v << 8 | u64::from(x)) & mask;
    Some((id, at + len, (size != mask).then_some(size)))
}

/// The complete children of `b`; stops at the first cut or broken one.
fn children(b: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let (id, data, size) = element(b, at)?;
        let end = data.checked_add(usize::try_from(size?).ok()?)?;
        let body = b.get(data..end)?;
        at = end;
        Some((id, body))
    })
}

fn uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0, |v, &x| v << 8 | u64::from(x))
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_end_matches('\0').to_owned()
}

fn read_seek_head(body: &[u8], head: &mut Head) {
    for (_, seek) in children(body).filter(|c| c.0 == 0x4DBB) {
        let (mut id, mut pos) = (0, None);
        for (k, v) in children(seek) {
            match k {
                0x53AB => id = uint(v) as u32,
                0x53AC => pos = head.segment.checked_add(uint(v)),
                _ => {}
            }
        }
        match id {
            CUES => head.cues = head.cues.or(pos),
            TRACKS => head.tracks_at = head.tracks_at.or(pos),
            SEEK_HEAD => head.seek_head_at = head.seek_head_at.or(pos),
            _ => {}
        }
    }
}

fn read_tracks(body: &[u8]) -> Vec<Track> {
    children(body)
        .filter(|c| c.0 == 0xAE)
        .map(|(_, entry)| {
            let mut t = Track::default();
            for (k, v) in children(entry) {
                match k {
                    0xD7 => t.number = uint(v),
                    0x83 => t.subtitle = uint(v) == 0x11,
                    0x55AA => t.forced = uint(v) == 1,
                    0x86 => t.codec = text(v),
                    0x536E => t.name = text(v),
                    _ => {}
                }
            }
            t
        })
        .collect()
}

/// `None`: not Matroska.
fn read_head(b: &[u8]) -> Option<Head> {
    let (id, data, size) = element(b, 0)?;
    if id != EBML {
        return None;
    }
    let (id, segment, _) = element(b, data.checked_add(usize::try_from(size?).ok()?)?)?;
    if id != SEGMENT {
        return None;
    }
    let mut head = Head { segment: segment as u64, scale_ns: 1_000_000, ..Head::default() };
    let mut at = segment;
    while let Some((id, data, Some(size))) = element(b, at) {
        let Some(end) = usize::try_from(size).ok().and_then(|s| data.checked_add(s)) else { break };
        if id == TRACKS {
            head.tracks_at = Some(at as u64);
        }
        if id == CUES {
            head.cues = Some(at as u64);
        }
        if id == CLUSTER {
            break;
        }
        let Some(body) = b.get(data..end) else { break };
        match id {
            SEEK_HEAD => read_seek_head(body, &mut head),
            INFO => {
                if let Some((_, v)) = children(body).find(|c| c.0 == 0x2A_D7B1) {
                    head.scale_ns = uint(v).max(1);
                }
            }
            TRACKS => {
                head.tracks = Some(read_tracks(body));
                head.track_bytes = body.to_vec();
            }
            _ => {}
        }
        at = end;
    }
    Some(head)
}

/// `(time, duration)` of every index entry of the tracks in `wanted`, by track.
fn read_cues(body: &[u8], scale_ns: u64, wanted: &[Track]) -> Vec<Vec<(f64, Option<f64>)>> {
    let seconds = |v: u64| v as f64 * scale_ns as f64 / 1e9;
    let mut out = vec![Vec::new(); wanted.len()];
    for (_, point) in children(body).filter(|c| c.0 == 0xBB) {
        let Some(at) = children(point).find(|c| c.0 == 0xB3).map(|c| seconds(uint(c.1))) else { continue };
        for (_, pos) in children(point).filter(|c| c.0 == 0xB7) {
            let (mut track, mut dur) = (0, None);
            for (k, v) in children(pos) {
                match k {
                    0xF7 => track = uint(v),
                    0xB2 => dur = Some(seconds(uint(v))).filter(|d| *d > 0.0),
                    _ => {}
                }
            }
            if let Some(i) = wanted.iter().position(|t| t.number == track) {
                out[i].push((at, dur));
            }
        }
    }
    for l in &mut out {
        l.sort_by(|a, b| a.0.total_cmp(&b.0));
        l.dedup_by(|a, b| a.0 == b.0);
    }
    out
}

/// Longest time a line without a known end is taken to stay.
const OPEN_LINE_S: f64 = 3.0;

fn spans(codec: &str, entries: &[(f64, Option<f64>)]) -> Vec<(f64, f64)> {
    let timed = entries.iter().filter(|e| e.1.is_some()).count();
    if timed * 2 < entries.len() && (codec.starts_with("S_HDMV/PGS") || codec.starts_with("S_DVBSUB")) {
        return shown(&entries.iter().map(|e| e.0).collect::<Vec<_>>());
    }
    entries
        .iter()
        .enumerate()
        .map(|(i, &(at, dur))| {
            let next = entries.get(i + 1).map_or(f64::INFINITY, |n| n.0);
            (at, dur.map_or((at + OPEN_LINE_S).min(next), |d| at + d))
        })
        .collect()
}

/// Bitmap subtitles index "show" and "clear" sets alike. The most likely
/// reading of the times: a line stays one to several seconds, a silence may
/// take any time, a clear never follows a clear.
fn shown(times: &[f64]) -> Vec<(f64, f64)> {
    let bell = |d: f64, mid: f64, width: f64| {
        let x = (d.max(1e-3) / mid).ln() / width;
        -0.5 * x * x - width.ln()
    };
    let line = |d: f64| if (0.3..=12.0).contains(&d) { bell(d, 2.2, 0.55) } else { -40.0 };
    let silence = |d: f64| bell(d, 1.5, 1.7);
    // A line replaced by the next without a clear between them.
    const REPLACED: f64 = -3.0;
    if times.is_empty() {
        return Vec::new();
    }
    let (mut show, mut clear) = (0.0f64, f64::NEG_INFINITY);
    // Whether the best way into "show" came from a "show".
    let mut from_show = vec![false; times.len()];
    for i in 1..times.len() {
        let d = times[i] - times[i - 1];
        let (replaced, after_clear) = (show + line(d) + REPLACED, clear + silence(d));
        from_show[i] = replaced > after_clear;
        (show, clear) = (replaced.max(after_clear), show + line(d));
    }
    let mut state = vec![false; times.len()];
    let mut on = show > clear;
    for i in (0..times.len()).rev() {
        state[i] = on;
        on = if on { from_show[i] } else { true };
    }
    (0..times.len())
        .filter(|&i| state[i])
        .map(|i| (times[i], times.get(i + 1).map_or(times[i] + OPEN_LINE_S, |&n| n.min(times[i] + 12.0))))
        .collect()
}

/// The dialogue subtitles indexed in a Matroska file, best reference first
/// (tracks with known line ends, then the fullest). `read(offset, len)` gives
/// up to `len` bytes; `Err` holds why there is no index to use.
#[cfg(test)]
pub async fn indexed_subtitles<R, F>(read: R) -> Result<Vec<IndexedTrack>, &'static str>
where
    R: Fn(u64, usize) -> F,
    F: Future<Output = Option<Vec<u8>>>,
{
    // The element of `id` at `at`, whole.
    read_index(read).await?.subtitles()
}

pub(crate) struct Index {
    head: Head,
    body: Vec<u8>,
    ebml: Vec<u8>,
}

#[allow(clippy::future_not_send)]
pub(crate) async fn read_index<R, F>(read: R) -> Result<Index, &'static str>
where
    R: Fn(u64, usize) -> F,
    F: Future<Output = Option<Vec<u8>>>,
{
    let whole = |at: u64, id: u32, max: u64| {
        let read = &read;
        async move {
            let start = read(at, 16).await?;
            let (found, data, size) = element(&start, 0)?;
            let size = size.filter(|s| found == id && *s <= max)?;
            let body = read(at.checked_add(data as u64)?, size as usize).await?;
            (body.len() as u64 == size).then_some(body)
        }
    };
    let first = read(0, HEAD_BYTES).await.ok_or("dosya başı okunamadı")?;
    let mut head = read_head(&first).ok_or("Matroska değil")?;
    if head.tracks.is_none() {
        let at = head.tracks_at.ok_or("iz listesi yok")?;
        head.track_bytes = whole(at, TRACKS, ELEMENT_MAX).await.ok_or("iz listesi okunamadı")?;
        head.tracks = Some(read_tracks(&head.track_bytes));
    }
    if head.cues.is_none() {
        if let Some(at) = head.seek_head_at {
            if let Some(b) = whole(at, SEEK_HEAD, ELEMENT_MAX).await {
                read_seek_head(&b, &mut head);
            }
        }
    }
    let at = head.cues.ok_or("dizin yok")?;
    let body = whole(at, CUES, CUES_MAX).await.ok_or("dizin okunamadı")?;
    let segment = head.segment as usize;
    let (_, at, size) = element(&first, 0).ok_or("başlık yok")?;
    let end = at + size.ok_or("başlık boyutu yok")? as usize;
    let ebml = first.get(..end).filter(|_| end < segment).ok_or("başlık eksik")?.to_vec();
    Ok(Index { head, body, ebml })
}

impl Index {
    pub(crate) fn subtitles(&self) -> Result<Vec<IndexedTrack>, &'static str> {
        let subs: Vec<_> = self.head.tracks.iter().flatten().filter(|t| {
            let l = t.name.to_lowercase();
            t.subtitle && !t.forced && !["forced", "zorunlu", "commentary", "yorum"].iter().any(|w| l.contains(w))
        }).cloned().collect();
        if subs.is_empty() { return Err("gömülü altyazı yok"); }
        let mut found: Vec<(bool, IndexedTrack)> = read_cues(&self.body, self.head.scale_ns, &subs)
            .into_iter()
            .zip(subs)
            .filter(|(l, _)| l.len() >= MIN_CUES)
            .map(|(l, t)| {
                let timed = l.iter().filter(|e| e.1.is_some()).count() * 2 >= l.len();
                (timed, IndexedTrack { spans: spans(&t.codec, &l), codec: t.codec, name: t.name })
            })
            .filter(|(_, t)| t.spans.len() >= MIN_CUES)
            .collect();
        if found.is_empty() {
            return Err("altyazı dizinde yok");
        }
        found.sort_by_key(|(timed, t)| (!timed, std::cmp::Reverse(t.spans.len())));
        Ok(found.into_iter().map(|(_, t)| t).collect())
    }

    pub(crate) fn audio(&self, stream: usize) -> Option<AudioIndex> {
        let tracks = self.head.tracks.as_ref()?;
        let track = tracks.get(stream).filter(|t| t.codec.starts_with("A_") && t.number > 0)?;
        let video = tracks.iter().find(|t| t.codec.starts_with("V_"))?.number;
        let entry = children(&self.head.track_bytes).filter(|c| c.0 == 0xAE).nth(stream)?.1;
        let mut header = self.ebml.clone();
        header.extend(SEGMENT.to_be_bytes());
        header.extend([1, 255, 255, 255, 255, 255, 255, 255]); // unknown Segment length
        header.extend(encode(INFO, &encode(0x2A_D7B1, &self.head.scale_ns.to_be_bytes())));
        header.extend(encode(TRACKS, &encode(0xAE, entry)));
        let tick = self.head.scale_ns as f64 / 1e9;
        let mut points = Vec::new();
        for (_, point) in children(&self.body).filter(|c| c.0 == 0xBB) {
            let time = uint(children(point).find(|c| c.0 == 0xB3)?.1) as f64 * tick;
            for (_, pos) in children(point).filter(|c| c.0 == 0xB7) {
                if uint(children(pos).find(|c| c.0 == 0xF7)?.1) != video { continue; }
                let at = self.head.segment.checked_add(uint(children(pos).find(|c| c.0 == 0xF1)?.1))?;
                if let Some(&(prev, offset)) = points.last() {
                    if time < prev || at < offset { return None; }
                    if at == offset { continue; }
                }
                points.push((time, at));
            }
        }
        (points.len() >= 2).then_some(AudioIndex { points, header, tick, track: track.number })
    }
}

fn encode(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out: Vec<_> = id.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
    out.extend((data.len() as u64 | 1 << 56).to_be_bytes());
    out.extend(data);
    out
}

pub(crate) struct AudioIndex {
    points: Vec<(f64, u64)>,
    header: Vec<u8>,
    tick: f64,
    track: u64,
}

impl AudioIndex {
    // CueClusterPosition is relative to Segment, never to the file header.
    // Include preroll and stop at the first independent cluster past the end.
    pub(crate) fn range(&self, a: f64, b: f64) -> Option<(u64, usize)> {
        let i = self.points.partition_point(|p| p.0 <= a - 0.25).saturating_sub(1);
        let j = self.points.partition_point(|p| p.0 < b + 0.25);
        let (start, offset) = *self.points.get(i)?;
        let (end, limit) = *self.points.get(j)?;
        let n = usize::try_from(limit.checked_sub(offset)?).ok()?;
        (start <= a && end - start <= b - a + 24.0 && n > 0 && n <= 96 * 1024 * 1024).then_some((offset, n))
    }

    // Keep the selected audio packets only. Rebase their timecodes, leaving
    // gaps intact for the same FFmpeg timeline filter as mpv cache dumps.
    pub(crate) fn window(&self, bytes: &[u8], start: f64) -> Option<Vec<u8>> {
        let mut out = self.header.clone();
        let origin = (start / self.tick).round() as i64;
        let mut packets = 0;
        for (_, cluster) in children(bytes).filter(|c| c.0 == CLUSTER) {
            let stamp = i64::try_from(uint(children(cluster).find(|c| c.0 == 0xE7)?.1)).ok()?;
            let base = stamp.checked_sub(origin)?;
            let mut audio = encode(0xE7, &base.max(0).to_be_bytes());
            let initial = audio.len();
            for (kind, item) in children(cluster) {
                let block = match kind {
                    0xA3 => item,
                    0xA0 => children(item).find(|c| c.0 == 0xA1)?.1,
                    _ => continue,
                };
                let len = block.first()?.leading_zeros() as usize + 1;
                if len > 8 || (uint(block.get(..len)?) & ((1u64 << (7 * len)) - 1)) != self.track { continue; }
                let rel = i16::from_be_bytes(block.get(len..len + 2)?.try_into().ok()?);
                let time = base.checked_add(i64::from(rel))?;
                if time < 0 { continue; }
                let mut packet = block.to_vec();
                packet[len..len + 2].copy_from_slice(&i16::try_from(time - base.max(0)).ok()?.to_be_bytes());
                if kind == 0xA3 {
                    audio.extend(encode(kind, &packet));
                } else {
                    let mut group = Vec::new();
                    for (id, data) in children(item).filter(|c| c.0 != 0xBF) {
                        group.extend(encode(id, if id == 0xA1 { &packet } else { data }));
                    }
                    audio.extend(encode(kind, &group));
                }
                packets += 1;
                if audio.len() + out.len() > 16 * 1024 * 1024 { return None; }
            }
            if audio.len() > initial { out.extend(encode(CLUSTER, &audio)); }
        }
        (packets > 0).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        out.extend((body.len() as u64 | 1 << 56).to_be_bytes());
        out.extend(body);
        out
    }
    fn num(id: u32, v: u64) -> Vec<u8> {
        el(id, &v.to_be_bytes())
    }
    fn track(number: u64, kind: u64, codec: &str, name: &str) -> Vec<u8> {
        el(0xAE, &[num(0xD7, number), num(0x83, kind), el(0x86, codec.as_bytes()), el(0x536E, name.as_bytes())].concat())
    }
    fn cue(track: u64, ms: u64, dur: Option<u64>) -> Vec<u8> {
        let mut pos = num(0xF7, track);
        pos.extend(dur.map(|d| num(0xB2, d)).unwrap_or_default());
        el(0xBB, &[num(0xB3, ms), el(0xB7, &pos)].concat())
    }
    /// SeekHead → Cues behind `gap` bytes of "video".
    fn file(tracks: &[Vec<u8>], cues: &[Vec<u8>], gap: usize) -> Vec<u8> {
        let tracks = el(TRACKS, &tracks.concat());
        let seek = |pos: u64| el(SEEK_HEAD, &el(0x4DBB, &[num(0x53AB, u64::from(CUES)), num(0x53AC, pos)].concat()));
        let cluster = el(CLUSTER, &vec![0; gap]);
        let pos = seek(0).len() + tracks.len() + cluster.len();
        let body = [seek(pos as u64), tracks, cluster, el(CUES, &cues.concat())].concat();
        [el(EBML, &[]), el(SEGMENT, &body)].concat()
    }
    fn run(file: &[u8]) -> (Result<Vec<IndexedTrack>, &'static str>, usize) {
        let bytes = std::cell::Cell::new(0);
        let r = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(indexed_subtitles(|at, len| {
            let a = (at as usize).min(file.len());
            let part = file[a..(a + len).min(file.len())].to_vec();
            bytes.set(bytes.get() + part.len());
            async move { Some(part) }
        }));
        (r, bytes.get())
    }

    #[test]
    fn cluster_range_and_audio_clock_are_bounded() {
        let index = AudioIndex { points: vec![(0., 100), (5., 500), (10., 900), (15., 1300)],
            header: vec![], tick: 0.001, track: 2 };
        assert_eq!(index.range(6., 11.), Some((500, 800)));
        assert!(index.range(6., 16.).is_none());
        let input = el(CLUSTER, &[num(0xE7, 5000), el(0xA3, &[0x81, 4, 0, 0, 88]),
            el(0xA3, &[0x82, 4, 0, 0, 77])].concat());
        let out = index.window(&input, 6.).unwrap();
        assert_eq!(out, el(CLUSTER, &[num(0xE7, 0), el(0xA3, &[0x82, 0, 24, 0, 77])].concat()));
    }

    #[test]
    fn the_index_times_the_dialogue_without_the_video() {
        let mut cues: Vec<Vec<u8>> = (0..100).map(|i| cue(2, 5_000 + i * 10_000, Some(2_000))).collect();
        cues.extend((0..100).map(|i| cue(1, i * 1_000, None)));
        cues.extend((0..5).map(|i| cue(3, i * 60_000, Some(1_000))));
        let f = file(&[track(1, 1, "V_MPEG4", ""), track(2, 0x11, "S_TEXT/UTF8", "English"), track(3, 0x11, "S_TEXT/UTF8", "Signs")], &cues, 5_000_000);
        let (found, bytes) = run(&f);
        let found = found.unwrap();
        assert_eq!(found.len(), 1, "a sparse track is no dialogue");
        assert_eq!((found[0].spans.len(), found[0].spans[1]), (100, (15.0, 17.0)));
        assert!(bytes < 100_000, "{bytes}");
    }

    #[test]
    fn a_file_without_an_index_of_its_subtitles_says_so() {
        let video: Vec<_> = (0..100).map(|i| cue(1, i * 1_000, None)).collect();
        let subs = [track(1, 1, "V_MPEG4", ""), track(2, 0x11, "S_TEXT/UTF8", "")];
        assert_eq!(run(&file(&subs, &video, 0)).0, Err("altyazı dizinde yok"));
        assert_eq!(run(&file(&subs[..1], &video, 0)).0, Err("gömülü altyazı yok"));
        assert_eq!(run(&file(&[track(2, 0x11, "S_TEXT/UTF8", "English Forced")], &video, 0)).0, Err("gömülü altyazı yok"));
        assert_eq!(run(b"\0\0\0\x18ftypmp42").0, Err("Matroska değil"));
    }

    #[test]
    fn broken_files_end_quietly() {
        let f = file(&[track(2, 0x11, "S_TEXT/UTF8", "")], &(0..50).map(|i| cue(2, i * 1_000, None)).collect::<Vec<_>>(), 100);
        for cut in 0..f.len() {
            let _ = run(&f[..cut]);
        }
        for i in 0..f.len() {
            let mut b = f.clone();
            b[i] ^= 0xFF;
            let _ = run(&b);
        }
    }

    #[test]
    fn shows_and_clears_are_told_apart() {
        // Lines of 1.2-5 s; every seventh is replaced without a clear.
        let (mut t, mut times, mut want) = (60.0, Vec::new(), Vec::new());
        for i in 0..400u32 {
            let len = 1.2 + f64::from(i * 37 % 39) / 10.0;
            let gap = match i % 5 { 0 => 0.08, 1 => 0.6, 2 => 25.0, 3 => 1.4, _ => 4.0 };
            times.push(t);
            want.push((t, t + len));
            t += len;
            if i % 7 != 0 {
                times.push(t);
                t += gap;
            }
        }
        let got = shown(&times);
        let hit = want.iter().filter(|w| got.iter().any(|g| (g.0 - w.0).abs() < 1e-6 && (g.1 - w.1).abs() < 1e-6)).count();
        assert!(hit * 100 >= want.len() * 85, "{hit} / {}", want.len());
    }

    /// Every subtitle of `CUES_SUBS` (a folder) against the index of `CUES_URL`.
    #[test]
    #[ignore = "real network file"]
    fn live_index_against_subtitles() {
        use crate::services::{sub_sync, subtitle_extract::extract_doc_from_file};
        let url = std::env::var("CUES_URL").unwrap();
        let dur: f64 = std::env::var("CUES_DUR").unwrap().parse().unwrap();
        let t = std::time::Instant::now();
        let read = |at, len| {
            let url = url.clone();
            async move { crate::bridge::subfiles::get_range(&url, &[], at, len).await.map_err(|e| println!("{at}+{len}: {e}")).ok() }
        };
        let found = tokio::runtime::Runtime::new().unwrap().block_on(indexed_subtitles(read)).unwrap();
        println!("index in {} ms", t.elapsed().as_millis());
        for f in &found {
            println!("{} {:?} {} {:?}", f.codec, f.name, f.spans.len(), &f.spans[..8.min(f.spans.len())]);
        }
        for e in std::fs::read_dir(std::env::var("CUES_SUBS").unwrap()).unwrap().flatten() {
            let Ok(doc) = extract_doc_from_file(&e.path().to_string_lossy(), "", true) else { continue };
            let cues = sub_sync::dialogue_spans(&doc);
            let t = std::time::Instant::now();
            let plan = sub_sync::sync_to_reference(&cues, &found[0].spans, dur, &[]);
            println!("{:5} {:4} ms {} | {}", plan.verified(), t.elapsed().as_millis(), plan.summary(), e.file_name().to_string_lossy());
        }
    }
}
