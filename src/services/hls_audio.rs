//! Only the audio of a muxed fMP4 HLS stream: each segment's index (`moof`)
//! says where its audio samples lie, and only those bytes are read. 45 s of a
//! 4K stream are about 1 MB instead of 100 MB (measured on one).

use super::subtitle_extract::HlsTimedSegment;
use std::ops::Range;

/// The first read of a segment: its `moof` fits (5.5 KB for 6 s, measured).
const HEAD: usize = 16 * 1024;
/// A larger `moof` is no index worth reading.
const MAX_MOOF: usize = 256 * 1024;
pub const MAX_INIT: usize = 256 * 1024;
/// Audio bytes of one segment, against a damaged index.
const MAX_AUDIO: u64 = 8 * 1024 * 1024;

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Boxes lying wholly in `b[within]`: type and payload. `None`: a damaged one.
fn boxes(b: &[u8], within: Range<usize>) -> Option<Vec<([u8; 4], Range<usize>)>> {
    let (mut at, mut out) = (within.start, Vec::new());
    while at + 8 <= within.end {
        let (n, head) = match be32(b, at)? {
            1 => (usize::try_from(be64(b, at + 8)?).ok()?, 16),
            n => (n as usize, 8),
        };
        let end = at.checked_add(n)?;
        if n < head || end > within.end { return None; }
        out.push((b.get(at + 4..at + 8)?.try_into().ok()?, at + head..end));
        at = end;
    }
    Some(out)
}

fn child(b: &[u8], within: &Range<usize>, name: &[u8; 4]) -> Option<Range<usize>> {
    boxes(b, within.clone())?.into_iter().find(|(t, _)| t == name).map(|(_, r)| r)
}

/// The init segment's only audio track.
#[derive(Debug)]
pub struct Init {
    /// The init segment with every other track blanked.
    bytes: Vec<u8>,
    track: u32,
    timescale: u32,
    default_duration: u32,
    default_size: u32,
}

impl Init {
    /// `None`: not fMP4, or not exactly one audio track.
    pub fn parse(b: &[u8]) -> Option<Self> {
        let moov = child(b, &(0..b.len()), b"moov")?;
        let (mut bytes, mut found) = (b.to_vec(), None);
        for (_, trak) in boxes(b, moov.clone())?.into_iter().filter(|(t, _)| t == b"trak") {
            let mdia = child(b, &trak, b"mdia")?;
            let hdlr = child(b, &mdia, b"hdlr")?;
            if b.get(hdlr.start + 8..hdlr.start + 12)? != b"soun" {
                bytes[trak.start - 4..trak.start].copy_from_slice(b"free");
                continue;
            }
            let (tkhd, mdhd) = (child(b, &trak, b"tkhd")?, child(b, &mdia, b"mdhd")?);
            let after = |r: &Range<usize>, v0: usize, v1: usize| Some(r.start + if *b.get(r.start)? == 1 { v1 } else { v0 });
            let one = (be32(b, after(&tkhd, 12, 20)?)?, be32(b, after(&mdhd, 12, 20)?)?);
            if one.1 == 0 || found.replace(one).is_some() { return None; }
        }
        let (track, timescale) = found?;
        let trex = child(b, &moov, b"mvex").and_then(|m| boxes(b, m)).unwrap_or_default().into_iter()
            .find(|(t, r)| t == b"trex" && be32(b, r.start + 4) == Some(track)).map(|(_, r)| r.start);
        let default = |at: usize| trex.and_then(|r| be32(b, r + at)).unwrap_or(0);
        Some(Self { track, timescale, default_duration: default(12), default_size: default(16), bytes })
    }
}

/// Where one segment's audio lies.
#[derive(Debug, PartialEq)]
struct Fragment {
    /// Decode time of the first sample, in the track's timescale.
    time: u64,
    /// Duration and size of each sample.
    samples: Vec<(u32, u32)>,
    /// Byte runs holding the samples in order.
    runs: Vec<(u64, usize)>,
}

/// The size a segment's `moof` needs from the segment's start.
fn moof_end(b: &[u8]) -> Option<usize> {
    let mut at = 0usize;
    loop {
        let n = be32(b, at)? as usize;
        if n < 8 { return None; }
        let end = at.checked_add(n)?;
        if b.get(at + 4..at + 8)? == b"moof" { return Some(end); }
        at = end;
    }
}

fn fragment(init: &Init, b: &[u8]) -> Option<Fragment> {
    let end = moof_end(b)?;
    let (_, moof) = boxes(b, 0..end)?.into_iter().find(|(t, _)| t == b"moof")?;
    let start = (moof.start - 8) as u64;
    for (i, (_, traf)) in boxes(b, moof)?.into_iter().filter(|(t, _)| t == b"traf").enumerate() {
        let tfhd = child(b, &traf, b"tfhd")?.start;
        if be32(b, tfhd + 4)? != init.track { continue; }
        let flags = be32(b, tfhd)? & 0xff_ffff;
        let mut at = tfhd + 8;
        let mut field = |bit: u32, wide: usize| -> Option<usize> { (flags & bit != 0).then(|| { at += wide; at - wide }) };
        let base = match field(1, 8) {
            Some(p) => be64(b, p)?,
            // Without either flag it follows the track before it.
            None if flags & 0x2_0000 != 0 || i == 0 => start,
            None => return None,
        };
        field(2, 4);
        let duration = field(8, 4).map_or(Some(init.default_duration), |p| be32(b, p))?;
        let size = field(16, 4).map_or(Some(init.default_size), |p| be32(b, p))?;
        let tfdt = child(b, &traf, b"tfdt")?.start;
        let time = if *b.get(tfdt)? == 1 { be64(b, tfdt + 4)? } else { u64::from(be32(b, tfdt + 4)?) };
        let mut out = Fragment { time, samples: Vec::new(), runs: Vec::new() };
        let (mut next, mut total) = (base, 0u64);
        for (_, run) in boxes(b, traf)?.into_iter().filter(|(t, _)| t == b"trun") {
            let (flags, n) = (be32(b, run.start)? & 0xff_ffff, be32(b, run.start + 4)? as usize);
            let mut at = run.start + 8;
            if flags & 1 != 0 {
                next = base.checked_add_signed(i64::from(be32(b, at)? as i32))?;
                at += 4;
            }
            if flags & 4 != 0 { at += 4; }
            if n > run.len() && flags & 0xf00 != 0 || n > 100_000 { return None; }
            let from = next;
            for _ in 0..n {
                let mut value = |bit: u32, or: u32| -> Option<u32> {
                    if flags & bit == 0 { return Some(or); }
                    at += 4;
                    be32(b, at - 4)
                };
                let sample = (value(0x100, duration)?, value(0x200, size)?);
                value(0x400, 0)?;
                value(0x800, 0)?;
                next = next.checked_add(u64::from(sample.1))?;
                out.samples.push(sample);
            }
            total += next - from;
            if total > MAX_AUDIO { return None; }
            match out.runs.last_mut() {
                Some((a, len)) if *a + *len as u64 == from => *len += (next - from) as usize,
                _ if next > from => out.runs.push((from, (next - from) as usize)),
                _ => {}
            }
        }
        return (!out.samples.is_empty() && !out.runs.is_empty()).then_some(out);
    }
    None
}

fn boxed(name: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let mut out = ((8 + parts.iter().map(|p| p.len()).sum::<usize>()) as u32).to_be_bytes().to_vec();
    out.extend(name);
    parts.iter().for_each(|p| out.extend(*p));
    out
}

/// One playable file of the samples in `[a, b]`, its time zero at `a`.
/// `origin`: the stream's own time where the player's clock is zero.
fn assemble(init: &Init, parts: &[(Fragment, Vec<u8>)], a: f64, b: f64, origin: f64) -> Option<Vec<u8>> {
    let ts = f64::from(init.timescale);
    let zero = ((a + origin) * ts).round() as i64;
    let last = ((b + origin) * ts).round() as i64;
    let mut out = init.bytes.clone();
    for (seq, (f, data)) in parts.iter().enumerate() {
        let (mut time, mut at, mut begin) = (i64::try_from(f.time).ok()?, 0usize, None);
        let (mut table, mut bytes) = (Vec::new(), Vec::new());
        for &(duration, size) in &f.samples {
            let sample = data.get(at..at + size as usize)?;
            if time >= zero && time < last {
                begin.get_or_insert(time - zero);
                table.extend(duration.to_be_bytes());
                table.extend(size.to_be_bytes());
                bytes.extend_from_slice(sample);
            }
            time += i64::from(duration);
            at += size as usize;
        }
        let Some(begin) = begin else { continue };
        let moof = |offset: u32| boxed(b"moof", &[
            &boxed(b"mfhd", &[&[0; 4], &(seq as u32 + 1).to_be_bytes()]),
            &boxed(b"traf", &[
                &boxed(b"tfhd", &[&0x2_0000u32.to_be_bytes(), &init.track.to_be_bytes()]),
                &boxed(b"tfdt", &[&0x0100_0000u32.to_be_bytes(), &begin.to_be_bytes()]),
                &boxed(b"trun", &[&0x301u32.to_be_bytes(), &((table.len() / 8) as u32).to_be_bytes(), &offset.to_be_bytes(), &table]),
            ]),
        ]);
        let len = moof(0).len() as u32;
        out.extend(moof(len + 8));
        out.extend(boxed(b"mdat", &[&bytes]));
    }
    Some(out)
}

/// `#EXT-X-MAP` of a playlist with a single whole-file one.
pub fn init_url(playlist: &str, base: &str) -> Option<String> {
    let mut maps = playlist.lines().filter_map(|l| l.trim().strip_prefix("#EXT-X-MAP:"));
    let map = maps.next()?;
    if maps.next().is_some() || map.contains("BYTERANGE") { return None; }
    let uri = map.split_once("URI=\"")?.1.split_once('"')?.0;
    Some(reqwest::Url::parse(base).ok()?.join(uri).ok()?.to_string())
}

/// The lightest variant of a master whose audio is inside its variants (all
/// carry the same); `None`: a media playlist, or audio of its own.
pub(crate) fn audio_rendition(master: &str, base: &str, language: Option<&str>) -> Option<String> {
    use crate::services::subtitle_extract::hls_attrs;
    let text = master.trim_start_matches('\u{feff}').trim_start();
    if !text.starts_with("#EXTM3U") { return None; }
    let groups: Vec<_> = text.lines().filter_map(|l| l.trim().strip_prefix("#EXT-X-STREAM-INF:"))
        .filter_map(|s| hls_attrs(s).into_iter().find(|a| a.0 == "AUDIO").map(|a| a.1)).collect();
    let base = reqwest::Url::parse(base).ok()?;
    let language = language.filter(|l| !l.is_empty() && *l != "und");
    let mut options = Vec::new();
    for line in text.lines().filter_map(|l| l.trim().strip_prefix("#EXT-X-MEDIA:")) {
        let attrs = hls_attrs(line);
        let get = |key: &str| attrs.iter().find(|a| a.0 == key).map_or("", |a| a.1.as_str());
        if get("TYPE") != "AUDIO" || !groups.iter().any(|g| g == get("GROUP-ID"))
            || get("URI").is_empty() || get("CHARACTERISTICS").contains("describes-video") { continue; }
        let Ok(url) = base.join(get("URI")) else { continue };
        if !matches!(url.scheme(), "http" | "https") || (base.scheme() == "https" && url.scheme() != "https")
            || !url.username().is_empty() || url.password().is_some() { continue; }
        options.push((get("LANGUAGE").to_owned(), get("DEFAULT") == "YES", url.to_string()));
    }
    let single = options.len() == 1;
    options.into_iter().filter(|(lang, default, _)| match language {
        Some(wanted) => (single && lang.is_empty()) || crate::util::same_language(lang, wanted),
        None => single || *default,
    }).min_by_key(|(_, default, _)| !*default).map(|(_, _, url)| url)
}

pub fn lightest_variant(master: &str, base: &str) -> Option<String> {
    if master.contains("TYPE=AUDIO") { return None; }
    let (mut best, mut pending) = (None::<(u64, &str)>, None);
    for l in master.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(attrs) = l.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = attrs.split(',').find_map(|a| a.trim().strip_prefix("BANDWIDTH=")).and_then(|v| v.parse::<u64>().ok());
        } else if !l.starts_with('#') {
            if let Some(rate) = pending.take().filter(|r| best.is_none_or(|b| *r < b.0)) { best = Some((rate, l)); }
        }
    }
    Some(reqwest::Url::parse(base).ok()?.join(best?.1).ok()?.to_string())
}

/// The audio of `[a, b]` as one file. `read(url, runs)`: these byte runs of a
/// segment, joined.
pub async fn window<R, F>(init: &Init, timeline: &[HlsTimedSegment], a: f64, b: f64, origin: f64, read: R) -> Result<Vec<u8>, &'static str>
where
    R: Fn(String, Vec<(u64, usize)>) -> F,
    F: std::future::Future<Output = Option<Vec<u8>>>,
{
    // A little more on both sides: playlist durations are rounded.
    let picked = timeline.iter().filter(|s| s.start_s + s.dur_s > a - 0.5 && s.start_s < b + 0.5);
    let read = &read;
    let parts = super::smartskip::online::join_all(picked.map(|s| async move {
        let mut head = read(s.url.clone(), vec![(0, HEAD)]).await.ok_or("parça başı okunamadı")?;
        let need = moof_end(&head).filter(|n| *n <= MAX_MOOF).ok_or("parça dizini yok")?;
        if need > head.len() {
            head.extend(read(s.url.clone(), vec![(head.len() as u64, need - head.len())]).await.ok_or("parça dizini okunamadı")?);
        }
        let f = fragment(init, &head).ok_or("parça dizini çözülemedi")?;
        let held = f.samples.iter().map(|s| f64::from(s.0)).sum::<f64>() / f64::from(init.timescale);
        // Several fragments in one segment: the rest is not in this index.
        if held < s.dur_s * 0.9 - 0.1 { return Err("parça dizini eksik"); }
        let data = read(s.url.clone(), f.runs.clone()).await.ok_or("ses baytları okunamadı")?;
        Ok::<_, &'static str>((f, data))
    }).collect()).await.into_iter().collect::<Result<Vec<_>, _>>()?;
    let covers = |t: f64| parts.iter().any(|(f, _)| {
        let ts = f64::from(init.timescale);
        let from = f.time as f64 / ts - origin;
        from <= t + 0.05 && from + f.samples.iter().map(|s| f64::from(s.0)).sum::<f64>() / ts >= t - 0.05
    });
    if !covers(a) || !covers(b) { return Err("parça zamanları oynatma çizgisine uymuyor"); }
    assemble(init, &parts, a, b, origin).ok_or("ses parçası kurulamadı")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(name: &[u8; 4], flags: u32, words: &[u32]) -> Vec<u8> {
        let mut body = flags.to_be_bytes().to_vec();
        words.iter().for_each(|w| body.extend(w.to_be_bytes()));
        boxed(name, &[&body])
    }

    fn trak(id: u32, kind: &[u8; 4], ts: u32) -> Vec<u8> {
        let hdlr = boxed(b"hdlr", &[&[0; 8], kind, &[0; 12]]);
        boxed(b"trak", &[&full(b"tkhd", 0, &[0, 0, id]), &boxed(b"mdia", &[&full(b"mdhd", 0, &[0, 0, ts, 0]), &hdlr])])
    }

    fn init(audio: usize) -> Vec<u8> {
        let mut parts = vec![trak(1, b"vide", 90_000)];
        (0..audio).for_each(|i| parts.push(trak(2 + i as u32, b"soun", 1000)));
        boxed(b"moov", &parts.iter().map(Vec::as_slice).collect::<Vec<_>>())
    }

    /// Video and audio interleaved: 10 audio samples of 100 ms, in two runs.
    fn segment(time: u32, fill: u8) -> Vec<u8> {
        let table: Vec<u32> = (0..5).flat_map(|_| [100, 4]).collect();
        let traf = |id: u32, runs: Vec<Vec<u8>>| {
            let mut parts = vec![full(b"tfhd", 0x2_0000, &[id]), full(b"tfdt", 0, &[time])];
            parts.extend(runs);
            boxed(b"traf", &parts.iter().map(Vec::as_slice).collect::<Vec<_>>())
        };
        let run = |off: u32| full(b"trun", 0x301, &[&[5, off], table.as_slice()].concat());
        let moof = |n: u32| boxed(b"moof", &[
            &traf(1, vec![full(b"trun", 0x201, &[1, n + 28, 50])]),
            &traf(2, vec![run(n + 8), run(n + 78)]),
        ]);
        let mut out = moof(moof(0).len() as u32);
        let mut data = vec![fill; 20];
        data.extend([0xEE; 50]);
        data.extend(vec![fill + 1; 20]);
        out.extend(boxed(b"mdat", &[&data]));
        out
    }

    #[test]
    fn only_the_single_audio_track_is_taken() {
        let one = Init::parse(&init(1)).unwrap();
        assert_eq!((one.track, one.timescale), (2, 1000));
        assert!(!one.bytes.windows(4).any(|w| w == b"vide") || one.bytes.windows(4).any(|w| w == b"free"));
        assert!(Init::parse(&init(2)).is_none(), "which one plays is not known here");
        assert!(Init::parse(&init(0)).is_none());
        assert!(Init::parse(b"\0\0\0\x05moov").is_none());
    }

    #[tokio::test]
    async fn a_window_reads_audio_bytes_only_and_starts_at_its_own_zero() {
        let init = Init::parse(&init(1)).unwrap();
        let files: Vec<Vec<u8>> = (0..4u8).map(|i| segment(500 + 1000 * u32::from(i), i * 10)).collect();
        let timeline: Vec<_> = (0..4).map(|i| HlsTimedSegment { url: i.to_string(), start_s: f64::from(i), dur_s: 1.0 }).collect();
        let asked = std::sync::Mutex::new(Vec::new());
        let read = |url: String, runs: Vec<(u64, usize)>| {
            let f = &files[url.parse::<usize>().unwrap()];
            asked.lock().unwrap().push(runs.clone());
            let out = runs.iter().flat_map(|&(at, n)| f[at as usize..f.len().min(at as usize + n)].to_vec()).collect();
            std::future::ready(Some(out))
        };
        // The stream's clock is 0.5 s ahead of the player's.
        let out = window(&init, &timeline, 1.25, 2.5, 0.5, read).await.unwrap();
        let audio = asked.lock().unwrap().iter().filter(|r| r[0].0 != 0).map(|r| r.iter().map(|x| x.1).sum::<usize>()).max();
        assert_eq!(audio, Some(40), "the video's 50 bytes are never asked for");
        let tail = &out[init.bytes.len()..];
        let first = fragment(&init, tail).unwrap();
        assert_eq!((first.time, first.samples.len()), (50, 7), "1.3 s is the first whole sample");
        assert!(!tail.windows(2).any(|w| w == [0xEE; 2]), "no video byte");
        assert!(window(&init, &timeline, 1.25, 2.5, 9.0, read).await.is_err(), "a clock that does not fit is refused");
    }

    #[test]
    fn a_damaged_index_is_no_index() {
        let init = Init::parse(&init(1)).unwrap();
        let good = segment(0, 1);
        assert!(fragment(&init, &good).is_some());
        for cut in 0..moof_end(&good).unwrap() { assert!(fragment(&init, &good[..cut]).is_none()); }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] = 0xff;
            let _ = fragment(&init, &bad);
        }
    }

    #[test]
    fn separate_audio_follows_variant_group_and_reference_language() {
        let master = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="unused",URI="wrong.m3u8",LANGUAGE="en"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",URI="dub.m3u8",LANGUAGE="tr",DEFAULT=YES
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Main, stereo",LANGUAGE="en",URI="../en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=3000000,AUDIO="a"
video.m3u8"#;
        let base = "https://media.example/x/master.m3u8";
        assert_eq!(audio_rendition(master, base, Some("eng")).as_deref(), Some("https://media.example/en.m3u8"));
        assert_eq!(audio_rendition(master, base, None).as_deref(), Some("https://media.example/x/dub.m3u8"));
        assert!(audio_rendition(master, base, Some("ja")).is_none());
        assert!(audio_rendition(&master.replace("../en.m3u8", "file:///local"), base, Some("en")).is_none());
    }

    #[test]
    fn the_init_segment_comes_from_the_playlist() {
        let base = "https://a.example/x/p.m3u8";
        assert_eq!(init_url("#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\"\n", base).as_deref(), Some("https://a.example/x/i.mp4"));
        assert!(init_url("#EXTM3U\n#EXT-X-MAP:URI=\"i.mp4\",BYTERANGE=\"9@0\"\n", base).is_none());
        assert!(init_url("#EXTM3U\n", base).is_none());
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1,BANDWIDTH=900\nhi.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=300\nlo.m3u8\n";
        assert_eq!(lightest_variant(master, base).as_deref(), Some("https://a.example/x/lo.m3u8"));
        assert!(lightest_variant(&format!("{master}#EXT-X-MEDIA:TYPE=AUDIO,URI=\"a\"\n"), base).is_none());
        assert!(lightest_variant("#EXTM3U\n#EXTINF:6,\na.m4s\n", base).is_none());
    }
}
