//! Resuming against a local server, and the finished file as `ffprobe` sees it.

use super::*;
use std::io::{Read, Write};
use std::sync::{atomic::{AtomicBool, AtomicU32, Ordering}, Arc, Mutex};

/// A new folder of this test's own.
fn dir(tag: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!("ts_dl_{tag}_{}_{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Answer {
    head: String,
    body: Vec<u8>,
}

/// Serves each request with `answer(path, range)`; the ranges asked for are kept.
/// A body shorter than its Content-Length is a cut connection.
fn serve(answer: impl Fn(&str, Option<&str>) -> Answer + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = asked.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            let (mut raw, mut b) = (Vec::new(), [0u8; 1024]);
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut b) { Ok(n) if n > 0 => raw.extend_from_slice(&b[..n]), _ => break }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            let path = text.split(' ').nth(1).unwrap_or_default().to_owned();
            let range = text.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("range: ").map(str::to_owned));
            log.lock().unwrap().push(format!("{path} {}", range.clone().unwrap_or_default()));
            let a = answer(&path, range.as_deref());
            let _ = c.write_all(a.head.as_bytes());
            let _ = c.write_all(&a.body);
        }
    });
    (base, asked)
}

fn from(range: Option<&str>) -> usize {
    range.and_then(|r| r.strip_prefix("bytes=")?.split('-').next()?.parse().ok()).unwrap_or(0)
}

fn partial(data: &[u8], at: usize, send: usize) -> Answer {
    let n = data.len();
    let end = (at + send).min(n);
    Answer { head: format!("HTTP/1.1 206 X\r\nContent-Type: video/x-matroska\r\nContent-Range: bytes {at}-{}/{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", n - 1, n - at), body: data[at..end].to_vec() }
}

fn status(code: u16) -> Answer {
    Answer { head: format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"), body: Vec::new() }
}

fn noise(n: usize) -> Vec<u8> {
    (0..n).map(|i| u8::try_from((i * 31 + i / 251) % 256).unwrap()).collect()
}

fn ctx(url: String) -> HttpCtx {
    HttpCtx { url, ..HttpCtx::default() }
}

const FREE: Control<'static> = Control { alive: &|| true, may: &|| true, progress: &|_| {} };

async fn never() -> Result<HttpCtx, String> {
    Err("yenileme beklenmiyordu".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_no_address_fails_at_once() {
    let d = dir("noaddr");
    let begun = Instant::now();
    assert_eq!(fetch(ctx("lazy:k1".into()), &d.join("video.part"), None, &FREE, never).await, Err(Fail::Other("kaynağın adresi geçersiz".into())));
    assert!(begun.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_download_goes_on_from_its_last_byte() {
    let data = noise(3_000_000);
    let cut = AtomicBool::new(true);
    let served = data.clone();
    let (base, asked) = serve(move |_, r| partial(&served, from(r), if cut.swap(false, Ordering::Relaxed) { 1_200_000 } else { usize::MAX / 2 }));
    let d = dir("cut");
    let part = d.join("video.part");
    // An earlier run left this much.
    std::fs::write(&part, &data[..500_000]).unwrap();
    assert_eq!(fetch(ctx(format!("{base}/f")), &part, Some(3_000_000), &FREE, never).await, Ok(3_000_000));
    assert!(holds(&part, &data));
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked, ["/f bytes=500000-", "/f bytes=1700000-"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_address_is_renewed_once_and_goes_on() {
    let data = noise(2_500_000);
    let served = data.clone();
    let (base, asked) = serve(move |p, r| if p == "/new" { partial(&served, from(r), usize::MAX / 2) } else { status(410) });
    let part = dir("renew").join("video.part");
    std::fs::write(&part, &data[..700_000]).unwrap();
    let count = AtomicU32::new(0);
    let fresh = format!("{base}/new");
    let got = fetch(ctx(format!("{base}/old?token=GIZLI")), &part, None, &FREE, || {
        count.fetch_add(1, Ordering::Relaxed);
        let c = ctx(fresh.clone());
        async { Ok(c) }
    }).await;
    assert_eq!(got, Ok(2_500_000));
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(holds(&part, &data));
    assert_eq!(asked.lock().unwrap().last().unwrap(), "/new bytes=700000-");

    // Still refused under the new address: the reason names the host only.
    let stale = format!("{base}/old?token=GIZLI");
    let part = dir("refused").join("video.part");
    let e = fetch(ctx(stale.clone()), &part, None, &FREE, || { let c = ctx(stale.clone()); async { Ok(c) } }).await.unwrap_err();
    assert!(matches!(e, Fail::Refused(410, _)), "{e:?}");
    assert!(!format!("{e} {e:?}").contains("GIZLI"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_ranges_or_another_file_starts_over() {
    let data = noise(400_000);
    let served = data.clone();
    let (base, _) = serve(move |p, r| match p {
        "/plain" => Answer { head: format!("HTTP/1.1 200 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", served.len()), body: served.clone() },
        "/list" => Answer { head: "HTTP/1.1 200 X\r\nConnection: close\r\n\r\n".into(), body: b"#EXTM3U\n#EXT-X-VERSION:3\n".to_vec() },
        "/page" => Answer { head: "HTTP/1.1 200 X\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n".into(), body: b"<html>".to_vec() },
        _ if from(r) >= served.len() => Answer { head: format!("HTTP/1.1 416 X\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", served.len()), body: Vec::new() },
        _ => partial(&served, from(r), usize::MAX / 2),
    });
    let part = dir("whole").join("video.part");
    std::fs::write(&part, vec![9u8; 1000]).unwrap();
    assert_eq!(fetch(ctx(format!("{base}/plain")), &part, None, &FREE, never).await, Ok(400_000));
    assert!(holds(&part, &data));
    // Finished before, size not remembered.
    assert_eq!(fetch(ctx(format!("{base}/f")), &part, None, &FREE, never).await, Ok(400_000));
    // The remembered size is not this file's.
    std::fs::write(&part, vec![9u8; 1000]).unwrap();
    assert_eq!(fetch(ctx(format!("{base}/f")), &part, Some(123_456), &FREE, never).await, Ok(400_000));
    assert!(holds(&part, &data));
    let part = dir("list").join("video.part");
    assert_eq!(fetch(ctx(format!("{base}/list")), &part, None, &FREE, never).await, Err(Fail::Playlist));
    assert!(matches!(fetch(ctx(format!("{base}/page")), &part, None, &FREE, never).await, Err(Fail::Other(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_keeps_what_arrived_and_a_watched_video_goes_first() {
    let data = noise(1_000_000);
    let served = data.clone();
    let (base, asked) = serve(move |_, r| partial(&served, from(r), usize::MAX / 2));
    let part = dir("pause").join("video.part");
    std::fs::write(&part, &data[..1000]).unwrap();
    let stopped = Control { alive: &|| false, may: &|| true, progress: &|_| {} };
    assert_eq!(fetch(ctx(format!("{base}/f")), &part, None, &stopped, never).await, Err(Fail::Stopped));
    assert_eq!(std::fs::metadata(&part).unwrap().len(), 1000);
    assert!(asked.lock().unwrap().is_empty());
    let calls = AtomicU32::new(0);
    let may = move || calls.fetch_add(1, Ordering::Relaxed) >= 1;
    let later = Control { alive: &|| true, may: &may, progress: &|_| {} };
    assert_eq!(fetch(ctx(format!("{base}/f")), &part, None, &later, never).await, Ok(1_000_000));
    assert!(holds(&part, &data));
}

fn quiet(program: &str) -> std::process::Command {
    std::process::Command::new(program)
}

fn run(program: &str, args: &[&str]) -> String {
    let out = quiet(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Compared without printing megabytes when it fails.
fn holds(file: &Path, data: &[u8]) -> bool {
    std::fs::read(file).is_ok_and(|b| b == data)
}

/// `ffprobe` is a developer's tool: it is not part of the app.
fn ffprobe(file: &Path, args: &[&str]) -> Option<String> {
    quiet("ffprobe").arg("-version").output().ok()?;
    let f = file.to_string_lossy().into_owned();
    Some(run("ffprobe", &[&["-v", "error"], args, &["-of", "csv=p=0", &f]].concat()))
}

/// When the clicks of the first audio track begin, in seconds.
fn clicks(file: &Path) -> Vec<f64> {
    let ff = find_ffmpeg_cached().unwrap();
    let out = quiet(&ff).args(["-hide_banner", "-i", &file.to_string_lossy(), "-map", "0:a:0", "-af", "silencedetect=n=-30dB:d=1", "-f", "null", "-"]).output().unwrap();
    String::from_utf8_lossy(&out.stderr).lines().filter_map(|l| l.split("silence_end: ").nth(1)?.split(' ').next()?.parse().ok()).collect()
}

struct Clips { d: PathBuf, video: PathBuf, dub: PathBuf, sub: PathBuf }

/// 20 s of picture with an English sound and its own subtitle, and a dub that
/// clicks every five seconds.
fn clips(tag: &str) -> Clips {
    let ff = find_ffmpeg_cached().expect("ffmpeg");
    let d = dir(tag);
    let p = |n: &str| d.join(n);
    let s = |n: &str| p(n).to_string_lossy().into_owned();
    std::fs::write(p("en.srt"), "1\n00:00:02,000 --> 00:00:04,000\nHello\n").unwrap();
    std::fs::write(p("tr.srt"), "1\n00:00:02,000 --> 00:00:04,000\nMerhaba dünya\n").unwrap();
    run(&ff, &["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=320x180:r=24:d=20", "-f", "lavfi", "-i", "sine=440:d=20", "-i", &s("en.srt"), "-map", "0", "-map", "1", "-map", "2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-c:s", "mov_text", "-metadata:s:a:0", "language=eng", "-metadata:s:s:0", "language=eng", "-f", "mp4", &s("video.part")]);
    run(&ff, &["-v", "error", "-y", "-f", "lavfi", "-i", "aevalsrc='if(lt(mod(t,5),0.05),sin(2*PI*1000*t),0)':d=20:s=48000", "-c:a", "aac", "-f", "matroska", &s("video.dub.mka")]);
    Clips { video: p("video.part"), dub: p("video.dub.mka"), sub: p("tr.srt"), d }
}

fn video_hash(file: &Path) -> String {
    run(&find_ffmpeg_cached().unwrap(), &["-v", "error", "-i", &file.to_string_lossy(), "-map", "0:V:0", "-c", "copy", "-bsf:v", "h264_mp4toannexb", "-f", "md5", "-"])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_finished_file_has_the_same_picture_and_the_turkish_tracks_in_place() {
    let c = clips("remux");
    let start = inspect(&c.dub).await.unwrap().start;
    for (i, offset) in [-1.25, 1.25].into_iter().enumerate() {
        let out = c.d.join(format!("out{i}.mkv"));
        let dub = Dub { file: c.dub.clone(), start, channels: 1, offset, tempo: None };
        let made = remux(&c.video, Some(&dub), Some(&c.sub), &out, &FREE).await.unwrap();
        assert_eq!(video_hash(&out), video_hash(&c.video), "the picture is copied, not encoded");
        // A click 5 s into the dub is heard when dub time = video time + offset.
        let heard = clicks(&out);
        let want: Vec<f64> = (1..5).map(|k| f64::from(k).mul_add(5., -offset)).filter(|t| *t > 0.5 && *t < 20.).collect();
        for t in &want {
            assert!(heard.iter().any(|h| (h - t).abs() < 0.03), "{t} is not in {heard:?} at offset {offset}");
        }
        assert_eq!(made.start, 0.);
        assert_eq!(made.turkish("audio").map(|s| s.title.as_str()), Some(DUB_TITLE));
        assert_eq!(made.turkish("subtitle").map(|s| s.title.as_str()), Some("Türkçe"));
        assert_eq!((made.of("audio").count(), made.of("subtitle").count()), (2, 2));
        if let Some(p) = ffprobe(&out, &["-show_entries", "stream=codec_type,codec_name:stream_tags=language:stream_disposition=default"]) {
            let rows: Vec<&str> = p.lines().map(str::trim).collect();
            assert_eq!(rows, ["h264,video,1", "aac,audio,1,tur", "aac,audio,0,eng", "subrip,subtitle,0,tur", "subrip,subtitle,0,eng"]);
        }
    }
    let _ = std::fs::remove_dir_all(&c.d);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dub_of_another_speed_is_the_only_thing_encoded() {
    let c = clips("tempo");
    let out = c.d.join("out.mkv");
    // Dub time = (video time + offset) * rate.
    let (offset, rate) = (1.25, 25. / 23.976);
    let dub = Dub { file: c.dub.clone(), start: 0., channels: 1, offset, tempo: Some(rate) };
    let args = remux_args(&c.video, &inspect(&c.video).await.unwrap(), Some(&dub), None, &out);
    assert_eq!(args.iter().filter(|a| a.starts_with("-filter")).count(), 1);
    remux(&c.video, Some(&dub), None, &out, &FREE).await.unwrap();
    assert_eq!(video_hash(&out), video_hash(&c.video));
    let heard = clicks(&out);
    for k in 1..4 {
        let t = f64::from(k) * 5. / rate - offset;
        assert!(heard.iter().any(|h| (h - t).abs() < 0.04), "{t} is not in {heard:?}");
    }
    let _ = std::fs::remove_dir_all(&c.d);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_dub_the_file_is_still_made() {
    let c = clips("nodub");
    let out = c.d.join("out.mkv");
    let made = remux(&c.video, None, Some(&c.sub), &out, &FREE).await.unwrap();
    assert!(made.turkish("audio").is_none());
    assert!(made.of("subtitle").next().is_some_and(|s| s.default && s.lang == "tur"));
    std::fs::write(c.d.join("bad.part"), noise(50_000)).unwrap();
    assert!(remux(&c.d.join("bad.part"), None, None, &out, &FREE).await.is_err());
    let _ = std::fs::remove_dir_all(&c.d);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_is_copied_from_a_local_playlist_server() {
    let c = clips("hls");
    let ff = find_ffmpeg_cached().unwrap();
    let hls = c.d.join("hls");
    std::fs::create_dir_all(&hls).unwrap();
    run(&ff, &["-v", "error", "-y", "-i", &c.video.to_string_lossy(), "-map", "0:v", "-map", "0:a", "-c", "copy", "-f", "hls", "-hls_time", "4", "-hls_playlist_type", "vod", &hls.join("i.m3u8").to_string_lossy()]);
    let gone = Arc::new(AtomicBool::new(false));
    let lose = gone.clone();
    let (base, _) = serve(move |p, _| match std::fs::read(hls.join(p.trim_start_matches('/'))) {
        Ok(b) if !(lose.load(Ordering::Relaxed) && p.contains("i1")) => Answer { head: format!("HTTP/1.1 200 X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", if p.ends_with("m3u8") { "application/vnd.apple.mpegurl" } else { "video/mp2t" }, b.len()), body: b },
        _ => status(404),
    });
    let out = c.d.join("video.part.mkv");
    let src = sync::Source { ctx: ctx(format!("{base}/i.m3u8")), stream: None };
    let secs = copy_stream(&src, false, &out, &FREE).await.unwrap();
    assert!((secs - 20.).abs() < 0.5, "{secs}");
    let made = remux(&out, None, None, &c.d.join("out.mkv"), &FREE).await.unwrap();
    assert!((made.duration.unwrap() - 20.).abs() < 0.5);
    let sound = c.d.join("s.mka");
    copy_stream(&src, true, &sound, &FREE).await.unwrap();
    assert_eq!(inspect(&sound).await.unwrap().of("video").count(), 0);
    // A lost piece is a failure, not a shorter film.
    gone.store(true, Ordering::Relaxed);
    assert!(copy_stream(&src, false, &out, &FREE).await.is_err());
    let _ = std::fs::remove_dir_all(&c.d);
}

#[test]
fn listing_names_and_places() {
    let i = parse_info("Input #0, matroska,webm, from 'x':\n  Duration: 01:02:03.50, start: 0.083000, bitrate: 1 kb/s\n  Stream #0:0[0x1](und): Video: hevc (Main 10), yuv420p10le(tv), 3840x2160 [SAR 1:1], 23.98 fps (default)\n  Stream #0:1(eng): Audio: eac3, 48000 Hz, 5.1(side), fltp, 640 kb/s (default)\n    Metadata:\n      title           : Atmos\n  Stream #0:2: Audio: aac (LC), 48000 Hz\n      title           : Türkçe Dublaj\n  Stream #0:3(eng): Subtitle: hdmv_pgs_subtitle\n  Stream #0:4: Video: mjpeg, 600x900 (attached pic)\n");
    assert_eq!((i.duration, i.start, i.matroska), (Some(3723.5), 0.083, true));
    assert_eq!(i.of("video").map(|s| (s.index, s.height)).collect::<Vec<_>>(), [(0, 2160)]);
    assert_eq!(i.turkish("audio").map(|s| s.index), Some(2));
    let hls = |lang: &str| parse_info(&format!("Input #0, hls, from 'x':\n  Stream #0:0: Video: h264, yuv420p, 640x360\n  Stream #0:1{lang}: Audio: aac\n  Stream #0:2: Video: h264, yuv420p, 1920x1080\n  Stream #0:3{lang}: Audio: aac\n"));
    assert_eq!(stream_maps(&hls("")), ["-map", "0:2", "-map", "0:3"]);
    assert_eq!(stream_maps(&hls("(tur)")), ["-map", "0:2", "-map", "0:1"]);

    assert_eq!(safe_name("Dune: Part Two?"), "Dune - Part Two");
    assert_eq!(safe_name("  a/b\\c. "), "a b c");
    assert_eq!(safe_name("???"), "Video");
    assert_eq!(safe_name("con"), "Video con");
    let root = Path::new("R");
    assert_eq!(target(root, "Dizi: X", None, Some((1, 2))), root.join("Dizi - X").join("Dizi - X S01E02.mkv"));
    assert_eq!(target(root, "Film", Some(2024), None), root.join("Film (2024).mkv"));
    assert_eq!(target(root, "Film (2024)", Some(2024), None), root.join("Film (2024).mkv"));
    let d = dir("place");
    for want in ["a.mkv", "a (2).mkv"] {
        std::fs::write(d.join("t"), b"x").unwrap();
        assert_eq!(place(&d.join("t"), &d.join("s").join("a.mkv")).unwrap(), d.join("s").join(want));
    }
    assert!(free_space(&d).is_some_and(|n| n > 0));
    assert_eq!(size_text(1_503_238_553), "1,4 GB");
}
