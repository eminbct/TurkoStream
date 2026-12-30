//! Operation 05 live checks on controlled media (test-only, `#[ignore]`d):
//! generated episode + dub variants, a local HTTP server that records which
//! headers each request carried and how many bytes it got, the real
//! `sync::analyse` over ffmpeg, and headless libmpv for the playback path.
//!
//! Run: `cargo test --bin TurkoStream fusion::live -- --ignored --nocapture --test-threads 1`
//! (the mpv check needs `libmpv-2.dll` on PATH, e.g. `target/fast`).
//!
//! Media (150 s, 48 kHz stereo): a music/effects bed that is wide in stereo
//! (so L−R keeps it) plus centre-panned "dialogue" (cancelled in L−R). Dub
//! variants are built from the same bed through a known time map, so every
//! anchor has an exact truth to compare against.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::sync::{analyse, Budget, Mode, Reads, Source, Window};
use super::{HttpCtx, Plan};

const SR: u32 = 48_000;
pub(crate) const D: f64 = 150.0;
const OFF: f64 = 2.505;
const PAL: f64 = 23.976 / 25.0;
const PAL_OFF: f64 = 1.2;
const CUT_AT: f64 = 60.0;
const CUT_LEN: f64 = 7.0;

// ───────────────────────────── media ─────────────────────────────

fn notes(seconds: f64, seed: u64, base: f32, octaves: f32, len: (f32, f32), gap: (f32, f32), amp: (f32, f32)) -> Vec<f32> {
    let n = (seconds * f64::from(SR)) as usize;
    let mut x = vec![0f32; n];
    let mut s = seed.max(1);
    let mut rnd = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s % 1_000_000) as f32 / 1_000_000.0
    };
    let mut t = 0usize;
    while t < n {
        let f = base * 2f32.powf(rnd() * octaves);
        let l = (len.0 + rnd() * (len.1 - len.0)) * SR as f32;
        let a = amp.0 + rnd() * (amp.1 - amp.0);
        for i in 0..l as usize {
            if t + i >= n {
                break;
            }
            let env = (-(i as f32) / (l * 0.3)).exp();
            let ph = std::f32::consts::TAU * f * i as f32 / SR as f32;
            x[t + i] += a * env * (ph.sin() + 0.3 * (2.0 * ph).sin());
        }
        t += ((gap.0 + rnd() * (gap.1 - gap.0)) * SR as f32) as usize;
    }
    x
}

/// Stereo music/effects bed: two decorrelated voices, cross-mixed.
fn bed(seconds: f64, seed: u64) -> (Vec<f32>, Vec<f32>) {
    let a = notes(seconds, seed, 110.0, 4.0, (0.08, 0.35), (0.05, 0.3), (0.06, 0.16));
    let b = notes(seconds, seed ^ 0x9e37, 90.0, 4.0, (0.1, 0.4), (0.07, 0.35), (0.06, 0.16));
    let l = a.iter().zip(&b).map(|(x, y)| x + 0.35 * y).collect();
    let r = a.iter().zip(&b).map(|(x, y)| y + 0.35 * x).collect();
    (l, r)
}

/// Centre "dialogue": short, dense, louder than the bed in the mid signal.
fn dialogue(seconds: f64, seed: u64) -> Vec<f32> {
    notes(seconds, seed, 220.0, 2.5, (0.04, 0.14), (0.03, 0.16), (0.18, 0.32))
}

fn at(x: &[f32], t: f64) -> f32 {
    let p = t * f64::from(SR);
    if p < 0.0 {
        return 0.0;
    }
    let i = p as usize;
    let fr = (p - i as f64) as f32;
    match (x.get(i), x.get(i + 1)) {
        (Some(a), Some(b)) => a + (b - a) * fr,
        (Some(a), None) => *a,
        _ => 0.0,
    }
}

/// `dub time → video time` (None: material the episode does not have).
type Map = fn(f64) -> Option<f64>;

fn m_offset(t: f64) -> Option<f64> {
    Some(t - OFF)
}
fn m_pal(t: f64) -> Option<f64> {
    Some((t - PAL_OFF) / PAL)
}
fn m_cut(t: f64) -> Option<f64> {
    let v = t - OFF;
    Some(if v < CUT_AT { v } else { v + CUT_LEN })
}

/// Truth: video time → dub time.
fn truth(case: &str, v: f64) -> Option<f64> {
    match case {
        "dub_offset" | "dub_same" => Some(v + OFF),
        "dub_pal" => Some(v * PAL + PAL_OFF),
        "dub_cut" if v < CUT_AT => Some(v + OFF),
        "dub_cut" if v >= CUT_AT + CUT_LEN => Some(v - CUT_LEN + OFF),
        _ => None,
    }
}

fn write_wav(path: &Path, l: &[f32], r: &[f32]) {
    let n = l.len().min(r.len());
    let mut b = Vec::with_capacity(44 + n * 4);
    let data = (n * 4) as u32;
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&SR.to_le_bytes());
    b.extend_from_slice(&(SR * 4).to_le_bytes());
    b.extend_from_slice(&4u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data.to_le_bytes());
    for i in 0..n {
        for v in [l[i], r[i]] {
            b.extend_from_slice(&((v.clamp(-1.0, 1.0) * 32000.0) as i16).to_le_bytes());
        }
    }
    std::fs::write(path, b).unwrap();
}

fn ffmpeg(args: &[&str]) {
    let ff = crate::services::subtitle_extract::find_ffmpeg_cached().expect("ffmpeg");
    let st = std::process::Command::new(ff).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status().unwrap();
    assert!(st.success(), "ffmpeg {args:?}");
}

/// Generated once per run into the temp folder.
pub(crate) fn media() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join("kasmayanstream_fusion_live");
        let _ = std::fs::create_dir_all(&dir);
        let s = |p: &str| dir.join(p).to_string_lossy().into_owned();
        if dir.join("ready4").exists() {
            return dir;
        }
        let (bl, br) = bed(D, 1);
        let en = dialogue(D, 2);
        let (ml, mr): (Vec<f32>, Vec<f32>) = (bl.iter().zip(&en).map(|(a, b)| a + b).collect(), br.iter().zip(&en).map(|(a, b)| a + b).collect());
        write_wav(&dir.join("main.wav"), &ml, &mr);
        ffmpeg(&["-f", "lavfi", "-i", "testsrc2=s=320x180:r=24000/1001", "-i", &s("main.wav"), "-t", &format!("{D}"), "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "48", "-c:a", "aac", "-b:a", "160k", "-metadata:s:a:0", "language=eng", &s("main.mkv")]);
        // Lead-in material the episode does not have (logo/recap).
        let (fl, fr) = bed(20.0, 77);
        let tr = dialogue(D + 10.0, 3);
        let build = |name: &str, map: Map, len: f64, dlg: &dyn Fn(f64) -> f32, lang: &str| {
            let n = (len * f64::from(SR)) as usize;
            let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
            for j in 0..n {
                let td = j as f64 / f64::from(SR);
                let (a, b) = match map(td).filter(|v| (0.0..D).contains(v)) {
                    Some(v) => (at(&bl, v), at(&br, v)),
                    None => (at(&fl, td % 19.0), at(&fr, td % 19.0)),
                };
                let d = dlg(td);
                l[j] = a + d;
                r[j] = b + d;
            }
            write_wav(&dir.join(format!("{name}.wav")), &l, &r);
            ffmpeg(&["-i", &s(&format!("{name}.wav")), "-c:a", "aac", "-b:a", "128k", "-metadata:s:a:0", &format!("language={lang}"), &s(&format!("{name}.m4a"))]);
        };
        let tr_d = |t: f64| at(&tr, t);
        // Same dialogue as the episode (another release in the same language).
        let en_d = |t: f64| m_offset(t).map_or(0.0, |v| at(&en, v));
        build("dub_offset", m_offset, D + OFF, &tr_d, "tur");
        build("dub_same", m_offset, D + OFF, &en_d, "eng");
        build("dub_pal", m_pal, D * PAL + PAL_OFF, &tr_d, "tur");
        build("dub_cut", m_cut, D + OFF - CUT_LEN, &tr_d, "tur");
        // Another episode: other bed, other dialogue, same "series" feel.
        let (wl, wr) = bed(D, 41);
        let wd = dialogue(D, 42);
        write_wav(&dir.join("dub_wrong.wav"), &wl.iter().zip(&wd).map(|(a, b)| a + b).collect::<Vec<_>>(), &wr.iter().zip(&wd).map(|(a, b)| a + b).collect::<Vec<_>>());
        ffmpeg(&["-i", &s("dub_wrong.wav"), "-c:a", "aac", "-b:a", "128k", "-metadata:s:a:0", "language=tur", &s("dub_wrong.m4a")]);
        // Operation 05B fixtures.
        let m = |a: &[&str]| ffmpeg(a);
        // An unlabelled dub, a mono one (no side channel) and one whose
        // container reports no duration.
        m(&["-i", &s("dub_offset.wav"), "-c:a", "aac", "-b:a", "128k", &s("dub_untagged.m4a")]);
        // Operation 05 final: one untagged stream whose title is neutral
        // ("Dublaj"), and one whose title names another language.
        m(&["-i", &s("dub_offset.wav"), "-c:a", "aac", "-b:a", "128k", "-metadata:s:a:0", "title=Dublaj", &s("dub_titled.mka")]);
        m(&["-i", &s("dub_offset.wav"), "-c:a", "aac", "-b:a", "128k", "-metadata:s:a:0", "title=English", &s("dub_titled_en.mka")]);
        m(&["-i", &s("dub_offset.wav"), "-ac", "1", "-c:a", "aac", "-b:a", "96k", &s("dub_mono.m4a")]);
        m(&["-i", &s("dub_offset.m4a"), "-c", "copy", "-live", "1", "-f", "matroska", &s("dub_live.mka")]);
        // English (the video's own dialogue) first, the Turkish dub second.
        m(&["-i", &s("dub_same.m4a"), "-i", &s("dub_offset.m4a"), "-map", "0:a", "-map", "1:a", "-c", "copy", "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=tur", &s("dub_multi.mkv")]);
        // Two unlabelled streams: another episode first, the dub second.
        m(&["-i", &s("dub_wrong.wav"), "-i", &s("dub_offset.wav"), "-map", "0:a", "-map", "1:a", "-c:a", "aac", "-b:a", "128k", &s("dub_multi_untagged.mkv")]);
        // English audio with Turkish subtitles ("Türkçe Altyazılı").
        std::fs::write(dir.join("sub_tr.srt"), "1\n00:00:01,000 --> 00:00:03,000\nMerhaba\n").unwrap();
        m(&["-i", &s("dub_same.m4a"), "-i", &s("sub_tr.srt"), "-map", "0:a", "-map", "1:s", "-c:a", "copy", "-c:s", "srt", "-metadata:s:a:0", "language=eng", "-metadata:s:s:0", "language=tur", &s("sub_tr.mkv")]);
        // HLS whose segments are named .jpg (seen in the wild).
        let _ = std::fs::create_dir_all(dir.join("hlsdub"));
        m(&["-i", &s("dub_offset.m4a"), "-c", "copy", "-f", "hls", "-hls_time", "6", "-hls_playlist_type", "vod", "-hls_segment_filename", &s("hlsdub/seg%03d.jpg"), &s("hlsdub/dub.m3u8")]);
        // Shared music: no dialogue in the first two analysis windows
        // (41.9 s, 65.6 s), in the episode and in the dub alike.
        let gate = |v: f64| if (30.0..80.0).contains(&v) { 0.0 } else { 1.0 };
        let (gl, gr): (Vec<f32>, Vec<f32>) = (0..bl.len()).map(|j| {
            let e = en[j] * gate(j as f64 / f64::from(SR));
            (bl[j] + e, br[j] + e)
        }).unzip();
        write_wav(&dir.join("main_music.wav"), &gl, &gr);
        m(&["-f", "lavfi", "-i", "testsrc2=s=320x180:r=24000/1001", "-i", &s("main_music.wav"), "-t", &format!("{D}"), "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "48", "-c:a", "aac", "-b:a", "160k", "-metadata:s:a:0", "language=eng", &s("main_music.mkv")]);
        let music_d = |t: f64| m_offset(t).map_or(0.0, |v| at(&tr, t) * gate(v));
        build("dub_music", m_offset, D + OFF, &music_d, "tur");
        for e in std::fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
            if e.path().extension().is_some_and(|x| x == "wav") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        std::fs::write(dir.join("ready4"), b"1").unwrap();
        dir
    })
}

// ───────────────────────────── HTTP ─────────────────────────────

#[derive(Clone, Debug)]
pub(crate) struct Req {
    pub path: String,
    /// Lower-case header name → value, as received.
    pub headers: BTreeMap<String, String>,
    pub bytes: u64,
}

/// Static files with byte ranges; every request is recorded.
pub(crate) struct Server {
    pub port: u16,
    pub log: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    pub fn start(root: PathBuf) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let log: Arc<Mutex<Vec<Req>>> = Arc::default();
        let lg = log.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (root, lg) = (root.clone(), lg.clone());
                std::thread::spawn(move || serve(c, &root, &lg));
            }
        });
        Self { port, log }
    }
    pub fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }
    pub fn take(&self) -> Vec<Req> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

fn serve(c: TcpStream, root: &Path, log: &Mutex<Vec<Req>>) {
    let _ = c.set_read_timeout(Some(Duration::from_secs(10)));
    let mut rd = BufReader::new(c.try_clone().unwrap());
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() {
        return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.trim_end().split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let mut w = c;
    let file = (!path.contains("..")).then(|| std::fs::File::open(root.join(&path)).ok()).flatten();
    let Some(mut f) = file else {
        let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        log.lock().unwrap().push(Req { path, headers, bytes: 0 });
        return;
    };
    let len = f.metadata().unwrap().len();
    let range = headers.get("range").and_then(|r| r.strip_prefix("bytes=")).and_then(|r| {
        let (a, b) = r.split_once('-')?;
        let a: u64 = a.parse().ok()?;
        let b: u64 = if b.is_empty() { len - 1 } else { b.parse().ok()? };
        (a < len).then_some((a, b.min(len - 1)))
    });
    // Reproduce a streaming-only main source with a seekable dub.
    let sequential = path.starts_with('m') && matches!(std::env::var("KS_EP_CASE").as_deref(), Ok("U" | "N"));
    let range = range.filter(|_| !sequential);
    let accepts = if sequential { "none" } else { "bytes" };
    let (a, b) = range.unwrap_or((0, len - 1));
    let ctype = if path.ends_with(".mkv") { "video/x-matroska" } else { "audio/mp4" };
    let head = match range {
        Some(_) => format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}\r\n"),
        None => "HTTP/1.1 200 OK\r\n".to_owned(),
    };
    let _ = w.write_all(format!("{head}Content-Type: {ctype}\r\nAccept-Ranges: {accepts}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b - a + 1).as_bytes());
    let _ = f.seek(SeekFrom::Start(a));
    let mut left = b - a + 1;
    let mut sent = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    // A slow host for FFmpeg's own reads (probe, PCM) only; libmpv's picture
    // reads keep full speed: `TURKOSTREAM_TEST_LAVF_KBPS` (tests only).
    let kbps = headers.get("user-agent").filter(|u| u.starts_with("Lavf")).and_then(|_| std::env::var("TURKOSTREAM_TEST_LAVF_KBPS").ok()?.parse::<f64>().ok());
    let t0 = std::time::Instant::now();
    let host = host_kbps();
    while left > 0 {
        let cap = if host.is_some() { 16 * 1024 } else { buf.len() }.min(left as usize);
        let n = f.read(&mut buf[..cap]).unwrap_or(0);
        if n == 0 || w.write_all(&buf[..n]).is_err() {
            break;
        }
        sent += n as u64;
        left -= n as u64;
        if let Some(k) = kbps {
            let due = Duration::from_secs_f64(sent as f64 * 8.0 / (k * 1000.0));
            if let Some(wait) = due.checked_sub(t0.elapsed()) { std::thread::sleep(wait); }
        }
        if let Some(k) = host {
            host_wait(n as u64, k);
        }
    }
    log.lock().unwrap().push(Req { path, headers, bytes: sent });
}

/// One limit for every connection to this server, as a host that caps a
/// client's bandwidth (per IP) does: `TURKOSTREAM_TEST_HOST_KBPS` (tests only).
fn host_kbps() -> Option<f64> {
    static K: OnceLock<Option<f64>> = OnceLock::new();
    *K.get_or_init(|| std::env::var("TURKOSTREAM_TEST_HOST_KBPS").ok()?.parse().ok())
}

/// Shared pacing: each chunk takes its turn on the one link (FIFO by when
/// it was sent); idle time earns no burst.
fn host_wait(bytes: u64, kbps: f64) {
    static NEXT: Mutex<Option<Instant>> = Mutex::new(None);
    let at = {
        let mut g = NEXT.lock().unwrap();
        let start = g.map_or_else(Instant::now, |n| n.max(Instant::now()));
        let at = start + Duration::from_secs_f64(bytes as f64 * 8.0 / (kbps * 1000.0));
        *g = Some(at);
        at
    };
    if let Some(w) = at.checked_duration_since(Instant::now()) {
        std::thread::sleep(w);
    }
}

pub(crate) fn server() -> &'static Server {
    static S: OnceLock<Server> = OnceLock::new();
    S.get_or_init(|| Server::start(media().clone()))
}

// ───────────────────────────── analysis ─────────────────────────────

pub(crate) const MAIN_COOKIE: &str = "main=secret-token";
const CAND_REFERER: &str = "https://cand.example/";

pub(crate) fn src(name: &str, headers: &[(&str, &str)]) -> Source {
    Source { ctx: HttpCtx::from_pairs(&server().url(name), headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())), None), stream: None }
}

#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_analysis() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let main = src("main.mkv", &[("Cookie", MAIN_COOKIE)]);
    let mut worst_ms = 0f64;
    for (case, mode) in [
        ("dub_offset", Mode::Side),
        ("dub_same", Mode::Mid),
        ("dub_same", Mode::Side),
        ("dub_pal", Mode::Side),
        ("dub_cut", Mode::Side),
        ("dub_wrong", Mode::Side),
        ("dub_wrong", Mode::Mid),
    ] {
        let file = format!("{case}.m4a");
        let cand = src(&file, &[("Referer", CAND_REFERER)]);
        server().take();
        let reads = Reads::default();
        let a = rt.block_on(analyse(&main, &cand, D, mode, Budget::default(), &reads, Instant::now() + Duration::from_secs(120)));
        let reqs = server().take();
        let bytes = |p: &str| reqs.iter().filter(|r| r.path == p).map(|r| r.bytes).sum::<u64>();
        // Header contexts never cross.
        for r in &reqs {
            if r.path == file {
                assert!(!r.headers.contains_key("cookie"), "{case}: main cookie reached the candidate");
                assert_eq!(r.headers.get("referer").map(String::as_str), Some(CAND_REFERER));
            } else {
                assert_eq!(r.path, "main.mkv");
                assert!(r.headers.get("cookie").is_some_and(|c| c == MAIN_COOKIE));
                assert!(!r.headers.contains_key("referer"));
            }
        }
        let mut errs = Vec::new();
        for (v, w) in &a.windows {
            let info = match w {
                Window::Matched { anchor, peak, margin, rate, mid } => {
                    let e = truth(case, anchor.source).map(|t| (anchor.target - t) * 1000.0);
                    if let Some(e) = e {
                        errs.push(e);
                    }
                    format!("anchor {:.3}->{:.3} rate {rate:.4} peak {peak:.2} mid {mid:.2} margin {margin:.2} err {}", anchor.source, anchor.target, e.map_or("—".into(), |e| format!("{e:+.1} ms")))
                }
                other => format!("{other:?}"),
            };
            println!("  {case}/{mode:?} @{v:.1}: {info}");
        }
        println!(
            "{case}/{mode:?}: {:?} | same_audio {} | read cand {:.0} s main {:.0} s | bytes cand {} KiB main {} KiB | {:?}",
            a.plan,
            a.same_audio(),
            a.read_cand,
            a.read_main,
            bytes(&file) / 1024,
            bytes("main.mkv") / 1024,
            a.elapsed
        );
        let max = errs.iter().fold(0f64, |m, e| m.max(e.abs()));
        match (case, mode) {
            ("dub_offset", _) | ("dub_same", Mode::Mid) => {
                let Plan::Offset { offset, max_error, .. } = a.plan else { panic!("{case}: {:?}", a.plan) };
                assert!((offset - OFF).abs() < 0.020, "{case}: offset {offset}");
                assert!(max_error < super::TOLERANCE);
                assert!(max < 40.0, "{case}: anchor error {max} ms");
                assert!(!a.same_audio());
                worst_ms = worst_ms.max(max).max((offset - OFF).abs() * 1000.0);
            }
            ("dub_same", Mode::Side) => assert!(a.same_audio(), "same dialogue must be recognised"),
            ("dub_pal", _) => {
                let Plan::Tempo { rate, offset } = a.plan else { panic!("{case}: {:?}", a.plan) };
                assert!((rate - PAL).abs() < 0.002 && (offset - PAL_OFF).abs() < 0.1, "{rate} {offset}");
                assert!(max < 40.0, "{case}: anchor error {max} ms");
            }
            ("dub_cut", _) => assert!(!matches!(a.plan, Plan::Offset { .. } | Plan::Tempo { .. }), "a cut must not be auto-accepted: {:?}", a.plan),
            ("dub_wrong", _) => {
                assert!(a.anchors().is_empty(), "wrong episode matched: {:?}", a.windows);
                assert_eq!(a.plan, Plan::Insufficient);
            }
            _ => unreachable!(),
        }
    }
    println!("worst verified-anchor / offset error: {worst_ms:.1} ms");
}

/// One side of a window times out (a server that never answers): the other
/// side's samples are kept and not read again.
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_one_side_timeout_keeps_the_other() {
    let stall = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/main.mkv", stall.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for c in stall.incoming().flatten() {
            held.push(c); // accepted, never answered
        }
    });
    let main = Source { ctx: HttpCtx::from_pairs(&url, std::iter::empty(), None), stream: None };
    let cand = src("dub_offset.m4a", &[]);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let r = Reads::default();
    let t = Instant::now();
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_secs(8)));
    println!("{:?} | {:?} | ffmpeg {}", a.windows, t.elapsed(), r.spawns.load(std::sync::atomic::Ordering::Relaxed));
    assert!(t.elapsed() < Duration::from_secs(12));
    assert!(matches!(&a.windows[0].1, Window::Failed(e) if e.starts_with("ana:")), "{:?}", a.windows);
    assert!(r.held() >= 1, "the candidate's window is kept");
    let spawns = r.spawns.load(std::sync::atomic::Ordering::Relaxed);
    let (t_start, t_len) = (a.windows[0].0 - Budget::default().radius, Budget::default().window + 2.0 * Budget::default().radius);
    let again = rt.block_on(r.pcm(&cand, t_start.max(0.0), t_len - (t_start.max(0.0) - t_start), Instant::now() + Duration::from_secs(20)));
    assert!(again.is_ok());
    assert_eq!(r.spawns.load(std::sync::atomic::Ordering::Relaxed), spawns, "not read again");
}

/// A dub on HLS whose host fails some segments: ffmpeg's HLS demuxer skips
/// a segment it cannot open and joins the next one on, so the window's
/// audio jumps by a segment with no error. Such a window is no evidence of
/// another cut: it must fail, never match at a shifted time nor count as
/// unmatched (live: Pilavyer, slow host, `OtherEdit` after a picture lock).
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_hls_rendition_is_probed_once_without_video() {
    let dir = media();
    std::fs::copy(dir.join("hlsdub/dub.m3u8"), dir.join("hlsdub/opaque")).unwrap();
    std::fs::write(dir.join("master.m3u8"), concat!(
        "#EXTM3U\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"en\",DEFAULT=YES,NAME=\"English\",URI=\"wrong.m3u8\"\n",
        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",LANGUAGE=\"tr-TR\",DEFAULT=NO,NAME=\"Türkçe\",CHANNELS=\"2\",URI=\"hlsdub/opaque\"\n",
        "#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"a\"\nvideo.m3u8\n"
    )).unwrap();
    let ctx = src("master.m3u8", &[]).ctx;
    let reads = Reads::default();
    server().take();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let end = Instant::now() + Duration::from_secs(20);
        let child = reads.light_src(&ctx, end).await.expect("audio-only rendition");
        let n = reads.spawns.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(n, 1, "disguised segment must not trigger a failed FFmpeg open");
        let p = reads.probe(&Source { ctx: child, stream: None }, end).await.unwrap();
        assert_eq!(reads.spawns.load(std::sync::atomic::Ordering::Relaxed), n);
        assert_eq!(p.audio.len(), 1);
        assert!(!p.video);
    });
    let reqs = server().take();
    assert_eq!(reqs.iter().filter(|r| r.path == "master.m3u8").count(), 1);
    assert!(!reqs.iter().any(|r| matches!(r.path.as_str(), "video.m3u8" | "wrong.m3u8")));
    println!("requests={} bytes={}", reqs.len(), reqs.iter().map(|r| r.bytes).sum::<u64>());
}

#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_hls_missing_segments_are_not_another_cut() {
    let dir = media().join("hlsgap");
    let _ = std::fs::create_dir_all(&dir);
    for e in std::fs::read_dir(media().join("hlsdub")).unwrap().filter_map(Result::ok) {
        std::fs::copy(e.path(), dir.join(e.file_name())).unwrap();
    }
    // Candidate time 49.4 s and 73.1 s: inside the first two windows.
    for seg in ["seg008.jpg", "seg012.jpg"] {
        let _ = std::fs::remove_file(dir.join(seg));
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let main = src("main.mkv", &[("Cookie", MAIN_COOKIE)]);
    let cand = src("hlsgap/dub.m3u8", &[]);
    // The probe lifts the .jpg extension check, as in the app.
    let reads = Reads::default();
    assert_eq!(rt.block_on(reads.probe(&cand, Instant::now() + Duration::from_secs(30))).expect("probe").audio.len(), 1);
    // One read across the hole: refused, not returned short and joined.
    let r = rt.block_on(reads.pcm(&cand, 30.0, 30.0, Instant::now() + Duration::from_secs(60)));
    println!("read 30..60 across seg008: {:?}", r.as_ref().map(|p| p.mid.len() as f64 / 8000.0));
    let short_read_ok = r.is_ok();
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &reads, Instant::now() + Duration::from_secs(120)));
    for (v, w) in &a.windows {
        println!("  @{v:.1}: {w:?}");
    }
    let (v, _) = a.verdict(D);
    println!("hlsgap: {:?} -> {v:?}", a.plan);
    for (_, w) in &a.windows {
        if let Window::Matched { anchor, .. } | Window::SameAudio { anchor } = w {
            let e = (anchor.target - anchor.source - OFF).abs();
            assert!(e < 0.040, "anchor at a shifted time: {anchor:?} ({e:.3} s off)");
        }
    }
    assert!(!a.windows.iter().any(|(_, w)| matches!(w, Window::NoMatch)), "a damaged read counted as unmatched: {:?}", a.windows);
    assert_ne!(v, super::Verdict::OtherEdit, "missing segments read as another cut");
    assert!(!short_read_ok, "a read with a skipped segment came back as audio");
}

/// Adaptive cache-first: a remote video that never answers, its buffer
/// stubbed (a precise cut of the same file stands in for mpv's dump). The
/// windows near the playback position come from the buffer and match; the
/// far one stalls, is kept as failed, and the result is provisional. With
/// no buffer, the spread windows are read as before.
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_buffer_first() {
    use super::sync::{Dump, Ranges};
    use super::Verdict;
    use std::sync::atomic::Ordering::Relaxed;
    let stall = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/main.mkv", stall.local_addr().unwrap());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let requests = hits.clone();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for c in stall.incoming().flatten() {
            requests.fetch_add(1, Relaxed);
            held.push(c);
        }
    });
    let main = Source { ctx: HttpCtx::from_pairs(&url, std::iter::empty(), None), stream: None };
    let cand = src("dub_offset.m4a", &[]);
    let file = media().join("main.mkv").to_string_lossy().replace('\\', "/");
    let dumps = Arc::new(Mutex::new(Vec::new()));
    let seen = dumps.clone();
    let dump: Dump = Arc::new(move |a: f64, b: f64| {
        let (file, seen) = (file.clone(), seen.clone());
        Box::pin(async move {
            seen.lock().unwrap().push(a);
            if !(100.0..=148.0).contains(&a) || b > 148.0 {
                return Err("pencere önbellekte değil".to_owned());
            }
            let dir = crate::services::smartskip::stream::TempDir::new("fusiontest").map_err(|e| e.to_string())?;
            let piece = dir.0.join("p.wav").to_string_lossy().replace('\\', "/");
            ffmpeg(&["-ss", &format!("{a}"), "-i", &file, "-t", &format!("{}", b - a), "-map", "0:a:0", "-c:a", "pcm_f32le", &piece]);
            let list = dir.0.join("l.ffconcat");
            std::fs::write(&list, format!("ffconcat version 1.0\nfile '{piece}'\n")).map_err(|e| e.to_string())?;
            Ok((Box::new(dir) as Box<dyn Send>, list.to_string_lossy().into_owned(), 0))
        })
    });
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    let r = Reads::default();
    let buffered: Ranges = Arc::new(|| Some((vec![(100.0, 148.0)], 140.0)));
    r.use_cache(&main, dump.clone(), buffered);
    let t = Instant::now();
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_secs(30)));
    println!("{:?} | near {:?} | {:?} | cache hits {} | {:?}", a.windows, a.near, a.verdict(D), r.cache_hits.load(Relaxed), t.elapsed());
    assert_eq!(a.near, [137.0, 127.0, 117.0]);
    assert_eq!(r.cache_hits.load(Relaxed), 3);
    for (v, w) in a.windows.iter().filter(|(v, _)| a.near.contains(v)) {
        let Window::Matched { anchor, .. } = w else { panic!("@{v}: {w:?}") };
        let e = (anchor.target - truth("dub_offset", anchor.source).unwrap()).abs();
        assert!(e < 0.040, "@{v}: {:.1} ms", e * 1000.0);
    }
    let (far, w) = a.windows.iter().find(|(v, _)| !a.near.contains(v)).expect("a spread window was tried");
    assert!(matches!(w, Window::Failed(e) if e.starts_with("ana:")), "{w:?}");
    let (v, provisional) = a.verdict(D);
    assert!(provisional && matches!(v, Verdict::Weak { offset, .. } if (offset - OFF).abs() < 0.040), "{v:?}");
    // The stalled far window is not waited on again (the next candidate).
    let spawns = r.spawns.load(Relaxed);
    let t = Instant::now();
    assert!(rt.block_on(r.pcm(&main, *far, Budget::default().window, Instant::now() + Duration::from_secs(20))).is_err());
    assert!(t.elapsed() < Duration::from_secs(1));
    assert_eq!(r.spawns.load(Relaxed), spawns);

    // No buffer: no near windows, the spread ones are read (and stall).
    let r = Reads::default();
    let none: Ranges = Arc::new(|| None);
    r.use_cache(&main, dump, none);
    dumps.lock().unwrap().clear();
    let before = hits.load(Relaxed);
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_secs(8)));
    println!("no buffer: {:?}", a.windows);
    assert!(a.near.is_empty());
    // The 8 s deadline can beat the socket timeout. Verify an actual
    // remote request either way and never count a deadline as evidence.
    assert!(hits.load(Relaxed) > before);
    assert!(a.windows.iter().all(|(_, w)| matches!(w, Window::Failed(e) if e.starts_with("ana:"))));
    assert!(!a.verdict(D).0.verified());
    assert_eq!(r.cache_hits.load(Relaxed), 0);
}

/// The live failure (GoT S1E2, UHDmovies + RecTV/Pilavyer): buffered
/// windows where the dub's dialogue differs give nothing, a slow candidate
/// host spends the whole time on them and the spread windows are never read
/// (`read_deadline`, `todo=3`). With one deadline (A) that still happens; with
/// the spread windows' own time (B) one is read and matches the truth.
/// The buffer stub serves another episode's audio for the near windows.
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_slow_near_leaves_far_budget() {
    use super::sync::{Deadline, Dump, Ranges};
    std::env::set_var("TURKOSTREAM_TEST_LAVF_KBPS", "1000");
    let main = src("main.mkv", &[]);
    let cand = src("dub_offset.m4a", &[]);
    let wrong = media().join("dub_wrong.m4a").to_string_lossy().replace('\\', "/");
    let dump: Dump = Arc::new(move |a: f64, b: f64| {
        let wrong = wrong.clone();
        Box::pin(async move {
            if !(100.0..=148.0).contains(&a) || b > 148.0 {
                return Err("pencere önbellekte değil".to_owned());
            }
            let dir = crate::services::smartskip::stream::TempDir::new("fusiontest").map_err(|e| e.to_string())?;
            let piece = dir.0.join("p.wav").to_string_lossy().replace('\\', "/");
            ffmpeg(&["-ss", &format!("{a}"), "-i", &wrong, "-t", &format!("{}", b - a), "-map", "0:a:0", "-c:a", "pcm_f32le", &piece]);
            let list = dir.0.join("l.ffconcat");
            std::fs::write(&list, format!("ffconcat version 1.0\nfile '{piece}'\n")).map_err(|e| e.to_string())?;
            Ok((Box::new(dir) as Box<dyn Send>, list.to_string_lossy().into_owned(), 0))
        })
    });
    let buffered: Ranges = Arc::new(|| Some((vec![(100.0, 148.0)], 140.0)));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let far_match = |a: &super::sync::Analysis| {
        a.windows.iter().filter(|(v, _)| !a.near.contains(v)).find_map(|(v, w)| match w {
            Window::Matched { anchor, .. } => Some((*v, (anchor.target - truth("dub_offset", anchor.source).unwrap()).abs())),
            _ => None,
        })
    };

    // A: one deadline, the near windows' time.
    let r = Reads::default();
    r.use_cache(&main, dump.clone(), buffered.clone());
    let t = Instant::now();
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_secs(20)));
    println!("A {:?}: near {:?} | {:?}", t.elapsed(), a.near, a.windows);
    assert!(!a.near.is_empty());
    assert!(far_match(&a).is_none(), "A read a spread window: {:?}", a.windows);

    // B: the same near time, then the spread windows' own.
    let r = Reads::default();
    r.use_cache(&main, dump, buffered);
    let t = Instant::now();
    let d = Deadline { near: t + Duration::from_secs(20), end: t + Duration::from_secs(50) };
    let a = rt.block_on(analyse(&main, &cand, D, Mode::Side, Budget::default(), &r, d));
    println!("B {:?}: near {:?} | {:?} | {:?}", t.elapsed(), a.near, a.windows, a.verdict(D));
    assert!(!a.near.is_empty());
    assert!(a.windows.iter().filter(|(v, _)| a.near.contains(v)).all(|(_, w)| !matches!(w, Window::Matched { .. })), "near windows are another episode");
    let (v, e) = far_match(&a).expect("a spread window read and matched");
    assert!(e < 0.040, "@{v}: {:.1} ms", e * 1000.0);
    assert!(t.elapsed() < Duration::from_secs(52));
    // A matching spread window is never "no match" (another episode).
    assert_ne!(a.verdict(D).0, super::Verdict::NotFound);
    std::env::remove_var("TURKOSTREAM_TEST_LAVF_KBPS");
}

/// A slow line: the player fills its buffer for 13 s, then the source answers
/// at 700 kbit/s. The wait is not the source's time (it was: every candidate
/// then failed unread at 12 s, as with the short deadline here).
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_slow_line_probe() {
    std::env::set_var("TURKOSTREAM_TEST_LAVF_KBPS", "700");
    let cand = src("dub_multi.mkv", &[]);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let run = |limit: u64| {
        let (r, t) = (Reads::default(), Instant::now());
        r.defer_while(Arc::new(move || t.elapsed() < Duration::from_secs(13)));
        let out = rt.block_on(r.probe(&cand, t + Duration::from_secs(limit)));
        println!("limit {limit} s: {:?} after {:?}", out.as_ref().map(|p| p.audio.len()), t.elapsed());
        (out.is_ok(), r.paced(Duration::from_secs(12)))
    };
    let ((short, _), (long, paced)) = std::thread::scope(|s| {
        let a = s.spawn(|| run(12));
        let b = s.spawn(|| run(30));
        (a.join().unwrap(), b.join().unwrap())
    });
    std::env::remove_var("TURKOSTREAM_TEST_LAVF_KBPS");
    assert!(!short && long);
    assert!(paced > Duration::from_secs(12), "{paced:?}");
}

/// Operation 05B: shared music, mono fallback without a second read, an
/// unknown duration, disguised HLS segments and the deadline.
#[test]
#[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
fn fusion_live_fixtures() {
    use super::Verdict;
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let later = || Instant::now() + Duration::from_secs(120);
    let verdict = |a: &super::sync::Analysis| {
        let counted = a.windows.iter().filter(|(_, w)| !matches!(w, Window::Silent | Window::Failed(_))).count();
        Verdict::of(&a.plan, (a.same(), a.differs()), a.anchors().len(), counted, D)
    };
    let show = |name: &str, a: &super::sync::Analysis, r: &Reads| {
        let c = r.cost();
        println!("{name}: {:?} same {} differs {} | {:?} | ffmpeg {} net {} KiB probe {} ms pcm {} ms corr {} ms", a.plan, a.same(), a.differs(), a.elapsed, c.spawns, c.bytes / 1024, c.probe_ms, c.pcm_ms, c.corr_ms);
        for (v, w) in &a.windows {
            println!("  @{v:.1}: {w:?}");
        }
    };

    // The deadline ends reads and correlation alike.
    let r = Reads::default();
    let t = Instant::now();
    let a = rt.block_on(analyse(&src("main.mkv", &[]), &src("dub_offset.m4a", &[]), D, Mode::Side, Budget::default(), &r, Instant::now() + Duration::from_millis(300)));
    show("deadline", &a, &r);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(a.anchors().is_empty());

    // Shared music beside differing dialogue: a dub, not "same audio".
    let r = Reads::default();
    let a = rt.block_on(analyse(&src("main_music.mkv", &[]), &src("dub_music.m4a", &[]), D, Mode::Side, Budget::default(), &r, later()));
    show("music", &a, &r);
    assert!(a.same() >= 1 && a.differs() >= 2, "music windows identical, dialogue windows differ");
    assert!(!a.same_audio());
    assert!(verdict(&a).verified(), "{:?}", verdict(&a));

    // The video's own audio is still recognised.
    let r = Reads::default();
    let a = rt.block_on(analyse(&src("main.mkv", &[]), &src("dub_same.m4a", &[]), D, Mode::Side, Budget::default(), &r, later()));
    show("same", &a, &r);
    assert_eq!(verdict(&a), Verdict::SameAudio);

    // Mono: B hears silence, A reuses B's windows (no second read of them).
    let r = Reads::default();
    let (main, mono) = (src("main.mkv", &[]), src("dub_mono.m4a", &[]));
    let b = rt.block_on(analyse(&main, &mono, D, Mode::Side, Budget::default(), &r, later()));
    show("mono/B", &b, &r);
    assert!(b.windows.iter().all(|(_, w)| matches!(w, Window::Silent)));
    let after_b = r.cost().spawns;
    let a = rt.block_on(analyse(&main, &mono, D, Mode::Mid, Budget::default(), &r, later()));
    show("mono/A", &a, &r);
    // Mode A hears the differing dialogue too: fewer windows match, the offset holds.
    let Plan::Offset { offset, .. } = a.plan else { panic!("{:?}", a.plan) };
    assert!((offset - OFF).abs() < 0.020);
    assert!(r.cost().spawns as usize <= r.held(), "an ffmpeg read repeated");
    assert!(r.cost().spawns as usize - after_b as usize <= 2 * a.windows.len() - 2 * b.windows.len(), "A re-read B's windows");
    assert!(r.cost().bytes > 0);

    // A second candidate reuses the video's windows.
    let main_reads = r.cost().spawns;
    let a2 = rt.block_on(analyse(&main, &src("dub_untagged.m4a", &[]), D, Mode::Side, Budget::default(), &r, later()));
    show("untagged", &a2, &r);
    assert!(verdict(&a2).verified());
    assert!((r.cost().spawns - main_reads) as usize <= a2.windows.len(), "video windows read again");

    // Duration N/A: audio found, not a failure; the analysis still works.
    let r = Reads::default();
    let live = src("dub_live.mka", &[]);
    let p = rt.block_on(r.probe(&live, later())).expect("probe");
    println!("live probe: duration {} audio {:?}", p.duration, p.audio);
    assert_eq!(p.audio.len(), 1);
    let a = rt.block_on(analyse(&main, &live, D, Mode::Side, Budget::default(), &r, later()));
    show("live", &a, &r);
    assert!(verdict(&a).verified());

    // HLS with .jpg segments: the probe lifts the extension check once.
    let r = Reads::default();
    let hls = src("hlsdub/dub.m3u8", &[]);
    let p = rt.block_on(r.probe(&hls, later())).expect("hls probe");
    assert_eq!(p.audio.len(), 1);
    let a = rt.block_on(analyse(&main, &hls, D, Mode::Side, Budget::default(), &r, later()));
    show("hls-jpg", &a, &r);
    assert!(verdict(&a).verified());

}

// ───────────────────────────── playback ─────────────────────────────

use crate::mpv::player::MpvPlayer;

fn pump(m: &MpvPlayer, secs: f64) {
    let t = Instant::now();
    while t.elapsed().as_secs_f64() < secs {
        let _ = m.wait_event(0.02);
    }
}

fn track_ids(m: &MpvPlayer) -> Vec<(i64, String, bool)> {
    let n = m.get_num::<usize>("track-list/count", 0);
    (0..n)
        .map(|i| {
            let p = |k: &str| m.get_property_string(&format!("track-list/{i}/{k}")).unwrap_or_default();
            (p("id").parse().unwrap_or(-1), p("type"), p("external") == "yes")
        })
        .collect()
}

/// mean(audio-pts − time-pos) over ~1 s, and its spread.
fn diff(m: &MpvPlayer) -> (f64, f64) {
    let mut v = Vec::new();
    for _ in 0..40 {
        let _ = m.wait_event(0.025);
        if let (Ok(a), Ok(t)) = (m.get::<f64>("audio-pts"), m.get::<f64>("time-pos")) {
            v.push(a - t);
        }
    }
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len().max(1) as f64).sqrt();
    (mean, sd)
}

/// `diff` once the sync has settled (sd < 15 ms), at most ~6 s; the time it took.
fn settled(m: &MpvPlayer) -> (f64, f64, Duration) {
    let t = Instant::now();
    loop {
        let (x, sd) = diff(m);
        if sd < 0.015 || t.elapsed() > Duration::from_secs(6) {
            return (x, sd, t.elapsed());
        }
    }
}

/// Lowest RMS level (dB) of ~210 ms blocks (astats reset=10 AAC frames)
/// over `secs` of playback. #18369-style silence lasts seconds.
fn quietest(m: &MpvPlayer, secs: f64) -> f64 {
    let t = Instant::now();
    let mut lo = f64::INFINITY;
    while t.elapsed().as_secs_f64() < secs {
        let _ = m.wait_event(0.05);
        let s = m.get_property_string("af-metadata/fx").unwrap_or_default();
        let v = s.split("Overall.RMS_level").nth(1).map(|r| r.trim_start_matches(|c: char| c == '"' || c == ':' || c == '=')).map(|r| r.chars().take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | 'i' | 'n' | 'f')).collect::<String>());
        let db = match v.as_deref() {
            Some("-inf") => -200.0,
            Some(x) => x.parse().unwrap_or(f64::NAN),
            None => f64::NAN,
        };
        if db.is_finite() || db == -200.0 {
            lo = lo.min(db);
        }
    }
    lo
}

/// From a seek command on, for `secs`: when audio first progressed (a valid
/// `audio-pts` past the seek, not `seeking`, moving forward) and the lowest
/// RMS level (dB) seen from that moment on. Covers the first 400 ms, which a
/// wait before `quietest` would skip.
fn after_seek(m: &MpvPlayer, secs: f64) -> (Option<Duration>, f64) {
    let t = Instant::now();
    let (mut first, mut last, mut lo) = (None, None::<f64>, f64::INFINITY);
    while t.elapsed().as_secs_f64() < secs {
        let _ = m.wait_event(0.01);
        let seeking = m.get_property_string("seeking").is_ok_and(|v| v == "yes");
        let pts = m.get::<f64>("audio-pts").ok().filter(|_| !seeking);
        if first.is_none() {
            if let (Some(p), Some(l)) = (pts, last) {
                if p > l + 0.005 {
                    first = Some(t.elapsed());
                }
            }
            last = pts.or(last).filter(|_| pts.is_some());
            continue;
        }
        let s = m.get_property_string("af-metadata/fx").unwrap_or_default();
        let v = s.split("Overall.RMS_level").nth(1).map(|r| r.trim_start_matches(|c: char| c == '"' || c == ':' || c == '=')).map(|r| r.chars().take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | 'i' | 'n' | 'f')).collect::<String>());
        match v.as_deref() {
            Some("-inf") => lo = lo.min(-200.0),
            Some(x) => if let Ok(db) = x.parse::<f64>() { lo = lo.min(db) },
            None => {}
        }
    }
    (first, lo)
}

fn wait_playing(m: &MpvPlayer) {
    let t = Instant::now();
    while m.get::<f64>("duration").unwrap_or(0.0) <= 0.0 || m.get::<f64>("time-pos").unwrap_or(0.0) <= 0.3 {
        let _ = m.wait_event(0.05);
        assert!(t.elapsed() < Duration::from_secs(20), "main did not start");
    }
}

/// The stream that was analysed is the one mpv plays: a two-stream file
/// added whole, matched by index and metadata, never "the first new track".
#[test]
#[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
fn fusion_live_mpv_track_identity() {
    use crate::services::tracks::TracksService;
    let srv = server();
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    m.command(&["loadfile", &srv.url("main.mkv")]).unwrap();
    wait_playing(&m);
    let before: Vec<i64> = TracksService::get_all(&m).iter().map(|t| t.id).collect();
    let r = Reads::default();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let p = rt.block_on(r.probe(&src("dub_multi.mkv", &[]), Instant::now() + Duration::from_secs(20))).unwrap();
    println!("probe: {:?}", p.audio);
    m.command(&["audio-add", &srv.url("dub_multi.mkv"), "auto"]).unwrap();
    pump(&m, 0.3);
    let new: Vec<_> = TracksService::get_all(&m).into_iter().filter(|t| t.track_type == "audio" && t.external && !before.contains(&t.id)).collect();
    for t in &new {
        println!("added: id {} ff-index {:?} lang {} codec {} ch {}", t.id, t.ff_index, t.lang, t.codec, t.channel_count);
    }
    assert_eq!(new.len(), 2, "both streams of the file are added");
    let tur = p.audio.iter().find(|a| a.lang.as_deref() == Some("tur")).unwrap();
    let eng = p.audio.iter().find(|a| a.lang.as_deref() == Some("eng")).unwrap();
    let id = super::match_track(&new, Some(tur), p.audio.len()).expect("tur matched");
    let t = new.iter().find(|t| t.id == id).unwrap();
    // mpv does not carry the language of an external track: ff-index is
    // the bond between the analysed stream and the played one.
    assert_eq!(t.ff_index, Some(i64::from(tur.index)));
    assert_ne!(Some(id), new.first().map(|t| t.id), "the first new track is English here");
    let e = super::match_track(&new, Some(eng), p.audio.len()).unwrap();
    assert_ne!(e, id);
    // The extra stream goes; the analysed one plays.
    m.command(&["audio-remove", &e.to_string()]).unwrap();
    m.set::<&str>("aid", &id.to_string()).unwrap();
    pump(&m, 0.8);
    assert_eq!(m.get::<i64>("aid").ok(), Some(id));
    assert!(m.get_property_string("audio-params/format").is_ok_and(|f| !f.is_empty()));
    assert_eq!(TracksService::get_all(&m).iter().filter(|t| t.track_type == "audio" && t.external).count(), 1);
}

#[test]
#[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
fn fusion_live_mpv_external_audio() {
    let srv = server();
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    m.set::<&str>("af", "@fx:lavfi=[astats=metadata=1:reset=10]").unwrap();
    // As apply_stream_opts does for a plugin stream.
    m.command(&["change-list", "http-header-fields", "clr", ""]).unwrap();
    m.command(&["change-list", "http-header-fields", "append", &format!("Cookie: {MAIN_COOKIE}")]).unwrap();
    srv.take();
    m.command(&["loadfile", &srv.url("main.mkv")]).unwrap();
    wait_playing(&m);
    m.command(&["seek", "20", "absolute"]).unwrap();
    pump(&m, 1.5);
    let (base, base_sd) = diff(&m);
    println!("original track: audio-pts − time-pos = {:.1} ms (sd {:.1})", base * 1000.0, base_sd * 1000.0);
    let orig_aid = m.get_property_string("aid").unwrap();

    // Failure first: a dead source must leave the original playing.
    let bad = m.command(&["audio-add", &srv.url("missing.m4a"), "auto", "Dublaj", "tur"]);
    println!("audio-add on 404: {}", if bad.is_err() { "error (as expected)" } else { "accepted?!" });
    assert!(bad.is_err());
    assert_eq!(m.get_property_string("aid").unwrap(), orig_aid);
    assert!(quietest(&m, 1.0) > -60.0, "original audio must keep playing");

    let t = Instant::now();
    m.command(&["audio-add", &srv.url("dub_offset.m4a"), "auto", "Dublaj", "tur"]).unwrap();
    println!("audio-add took {:?}", t.elapsed());
    let ext = track_ids(&m).into_iter().find(|(_, ty, e)| ty == "audio" && *e).expect("external track listed").0;
    assert_eq!(m.get_property_string("aid").unwrap(), orig_aid, "`auto` must not switch by itself");
    // Order matters (trace test): delay first, then the switch, which
    // resyncs. A large live jump after the switch did not settle in 6 s.
    m.set::<f64>("audio-delay", -OFF).unwrap();
    m.set::<&str>("aid", &ext.to_string()).unwrap();
    pump(&m, 0.3);
    let (x, sd, took) = settled(&m);
    let err0 = (x - base - OFF) * 1000.0;
    println!("delay −offset ({:+.3}) then aid: dub clock − video = {:+.1} ms, error {err0:+.1} ms (sd {:.1}, settled in {took:?})", -OFF, (x - base) * 1000.0, sd * 1000.0);
    assert!(err0.abs() < 40.0, "delay = −offset puts the dub at t+offset: error {err0:.1} ms");
    // Sign check the other way round, through a resync seek.
    m.set::<f64>("audio-delay", OFF).unwrap();
    m.command(&["seek", "0", "relative", "exact"]).unwrap();
    pump(&m, 0.3);
    let (y, _, _) = settled(&m);
    println!("delay +offset: dub clock − video = {:+.1} ms (the dub would lag by 2×offset)", (y - base) * 1000.0);
    assert!(((y - base) + OFF).abs() < 0.040);
    m.set::<f64>("audio-delay", -OFF).unwrap();
    m.command(&["seek", "0", "relative", "exact"]).unwrap();
    pump(&m, 0.3);
    let err0 = err0.abs();

    let mut worst = err0;
    for (label, cmd) in [
        ("seek forward 100", vec!["seek", "100", "absolute"]),
        ("seek back 30", vec!["seek", "30", "absolute"]),
        ("seek back 5", vec!["seek", "5", "absolute"]),
        ("seek back 1 (into lead-in)", vec!["seek", "1", "absolute"]),
        ("relative −10", vec!["seek", "-10", "relative"]),
        ("relative +40", vec!["seek", "40", "relative"]),
        ("seek back 12 exact", vec!["seek", "12", "absolute", "exact"]),
    ] {
        m.command(&cmd).unwrap();
        // Measured from the seek itself: the first 400 ms are covered.
        let (first, q) = after_seek(&m, 2.0);
        let (x, sd, _) = settled(&m);
        let e = (x - base - OFF) * 1000.0;
        worst = worst.max(e.abs());
        println!("{label}: t={:.2} first audio {:?} ms err {e:+.1} ms (sd {:.1}) quietest frame {q:.1} dB", m.get::<f64>("time-pos").unwrap_or(-1.0), first.map(|d| d.as_millis()), sd * 1000.0);
        let first = first.unwrap_or_else(|| panic!("{label}: no audio progress within 2 s"));
        assert!(first < Duration::from_millis(1500), "{label}: first audio after {first:?}");
        assert!(q > -60.0, "{label}: silence after seek (mpv #18369?)");
        assert!(e.abs() < 40.0, "{label}: sync error {e:.1} ms");
    }
    m.set::<bool>("pause", true).unwrap();
    pump(&m, 1.0);
    m.set::<bool>("pause", false).unwrap();
    pump(&m, 0.6);
    let (x, _) = diff(&m);
    let e = (x - base - OFF) * 1000.0;
    worst = worst.max(e.abs());
    println!("pause/resume: err {e:+.1} ms");
    assert!(e.abs() < 40.0);

    // Header context of the external track: mpv has only the global one.
    let reqs = srv.take();
    let dub_reqs: Vec<&Req> = reqs.iter().filter(|r| r.path == "dub_offset.m4a").collect();
    let leaked = dub_reqs.iter().any(|r| r.headers.contains_key("cookie"));
    println!("dub requests: {} ({} KiB); main headers sent along by mpv: {leaked}", dub_reqs.len(), dub_reqs.iter().map(|r| r.bytes).sum::<u64>() / 1024);
    // …which is why a remote dub needs `isolation()` to pass first.
    let main_ctx = HttpCtx::from_pairs(&srv.url("main.mkv"), [("Cookie".to_owned(), MAIN_COOKIE.to_owned())], None);
    let other = HttpCtx::from_pairs("https://other.example/a.m4a", [], None);
    assert_eq!(super::isolation(&main_ctx, &other), Err(super::Refusal::CredentialLeak));
    let same = HttpCtx::from_pairs(&srv.url("dub_offset.m4a"), [], None);
    assert!(super::isolation(&main_ctx, &same).is_ok());

    // Back to the original, then drop the external track.
    // Same order as entering: delay, then the switch (which resyncs).
    m.set::<f64>("audio-delay", 0.0).unwrap();
    m.set::<&str>("aid", &orig_aid).unwrap();
    m.command(&["audio-remove", &ext.to_string()]).unwrap();
    pump(&m, 0.5);
    assert!(!track_ids(&m).iter().any(|(_, _, e)| *e), "external track removed");
    assert_eq!(m.get_property_string("aid").unwrap(), orig_aid);
    let q = quietest(&m, 1.2);
    let (x, _, _) = settled(&m);
    println!("restored original: drift {:+.1} ms, quietest {q:.1} dB", (x - base) * 1000.0);
    assert!(q > -60.0 && ((x - base) * 1000.0).abs() < 40.0);

    // A new file drops every external track of the old one.
    m.command(&["audio-add", &srv.url("dub_offset.m4a"), "select", "Dublaj", "tur"]).unwrap();
    m.command(&["loadfile", &srv.url("main.mkv")]).unwrap();
    wait_playing(&m);
    assert!(!track_ids(&m).iter().any(|(_, _, e)| *e), "external track must not survive a file change");
    println!("worst playback sync error: {worst:.1} ms");
}

/// OP05H.2: a candidate is probed and played with one context, exactly the
/// video's headers mpv sends for `audio-add`, and the video's credentials
/// never reach another origin (`127.0.0.1` and `localhost` are two origins
/// of the same fixture server here).
#[test]
#[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
fn fusion_live_one_context_two_origins() {
    let srv = server();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let other = |name: &str| srv.url(name).replace("127.0.0.1", "localhost");
    let dub = other("dub_offset.m4a");
    srv.take();
    // Refused before any request: the video's cookie would go to another
    // origin; a credential of the candidate's own mpv cannot send.
    let cred = HttpCtx::from_pairs(&srv.url("main.mkv"), [("Cookie".to_owned(), MAIN_COOKIE.to_owned())], None);
    assert_eq!(super::playback_ctx(&cred, &HttpCtx::from_pairs(&dub, [], None)), Err(super::Refusal::CredentialLeak));
    let main = HttpCtx::from_pairs(&srv.url("main.mkv"), [("X-Main".to_owned(), "v".to_owned())], Some("https://site.example/"));
    assert_eq!(super::playback_ctx(&main, &HttpCtx::from_pairs(&dub, [("X-Auth-Token".to_owned(), "k".to_owned())], None)), Err(super::Refusal::NeedsOwnContext));
    assert!(srv.take().is_empty(), "a refused candidate is never requested");
    // Accepted: the analysis probe (ffmpeg) and audio-add (libmpv) send the same.
    // The video's own external track: the one case another origin gets its set.
    let ctx = super::playback_ctx(&main, &super::companion_ctx(&main, HttpCtx::from_pairs(&dub, [], None))).unwrap();
    let reads = Reads::default();
    rt.block_on(reads.probe(&Source { ctx: ctx.clone(), stream: None }, Instant::now() + Duration::from_secs(60))).expect("probe");
    let probe: Vec<Req> = srv.take().into_iter().filter(|r| r.path == "dub_offset.m4a").collect();
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    // As apply_stream_opts does for the video's context.
    m.command(&["change-list", "http-header-fields", "clr", ""]).unwrap();
    m.command(&["change-list", "http-header-fields", "append", "X-Main: v"]).unwrap();
    m.set::<&str>("referrer", "https://site.example/").unwrap();
    m.command(&["loadfile", &main.url]).unwrap();
    wait_playing(&m);
    srv.take();
    m.command(&["audio-add", &ctx.url, "auto"]).unwrap();
    pump(&m, 0.5);
    let added: Vec<Req> = srv.take().into_iter().filter(|r| r.path == "dub_offset.m4a").collect();
    let view = |r: &Req| (r.headers.get("referer").cloned(), r.headers.get("x-main").cloned(), r.headers.contains_key("cookie"));
    let want = (Some("https://site.example/".to_owned()), Some("v".to_owned()), false);
    println!("probe requests {}, audio-add requests {}: {:?} / {:?}", probe.len(), added.len(), probe.iter().map(view).collect::<Vec<_>>(), added.iter().map(view).collect::<Vec<_>>());
    assert!(!probe.is_empty() && !added.is_empty());
    assert!(probe.iter().chain(&added).all(|r| view(r) == want), "probe and playback contexts differ");
    m.command(&["stop"]).ok();
}

/// Hata 1 (BigBullApp Premium): the video's context has `Origin` and
/// `Cookie`, so a dub on another origin is played through the loopback
/// bridge, and mpv sends the video's `Origin` there with `audio-add`. The
/// add must open, the analysed stream must be the one matched among the
/// new tracks (as `apply` does), and the cookie must stay with the video.
#[test]
#[ignore = "needs libmpv on PATH and ffmpeg; local HTTP"]
fn fusion_live_loopback_audio_add_with_the_videos_origin() {
    use crate::services::tracks::TracksService;
    let srv = server();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    const ORIGIN: &str = "https://bigbull.example";
    let main = HttpCtx::from_pairs(&srv.url("main.mkv"), [("Cookie".to_owned(), MAIN_COOKIE.to_owned()), ("Origin".to_owned(), ORIGIN.to_owned())], None);
    let dub = HttpCtx::from_pairs(&srv.url("dub_multi.mkv").replace("127.0.0.1", "localhost"), [], None);
    assert_eq!(super::isolation(&main, &dub), Err(super::Refusal::CredentialLeak));
    assert!(super::loopback::wanted(&main, &dub));
    let local = super::loopback::register(&main, &dub).expect("bridge");
    let p = rt.block_on(Reads::default().probe(&Source { ctx: dub.clone(), stream: None }, Instant::now() + Duration::from_secs(20))).expect("probe");
    let tur = p.audio.iter().find(|a| a.lang.as_deref() == Some("tur")).expect("tur stream").clone();
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    // As apply_stream_opts does for the video's context.
    m.command(&["change-list", "http-header-fields", "clr", ""]).unwrap();
    m.command(&["change-list", "http-header-fields", "append", &format!("Cookie: {MAIN_COOKIE}")]).unwrap();
    m.command(&["change-list", "http-header-fields", "append", &format!("Origin: {ORIGIN}")]).unwrap();
    m.command(&["loadfile", &main.url]).unwrap();
    wait_playing(&m);
    let before = TracksService::get_all(&m);
    srv.take();
    m.command(&["audio-add", &local.url, "auto"]).expect("audio-add through the bridge with the video's Origin");
    pump(&m, 0.3);
    let new: Vec<_> = TracksService::get_all(&m).into_iter()
        .filter(|t| t.track_type == "audio" && t.external && local.matches_path(&t.external_filename) && !before.iter().any(|b| b.id == t.id && b.track_type == t.track_type))
        .collect();
    assert_eq!(new.len(), p.audio.len(), "every stream of the file is added");
    let id = super::match_track(&new, Some(&tur), p.audio.len()).expect("the analysed stream is matched");
    assert_eq!(new.iter().find(|t| t.id == id).and_then(|t| t.ff_index), Some(i64::from(tur.index)));
    m.set::<&str>("aid", &id.to_string()).unwrap();
    pump(&m, 0.8);
    assert_eq!(m.get::<i64>("aid").ok(), Some(id));
    assert!(m.get_property_string("audio-params/format").is_ok_and(|f| !f.is_empty()), "the dub plays");
    let up: Vec<Req> = srv.take().into_iter().filter(|r| r.path == "dub_multi.mkv").collect();
    assert!(!up.is_empty() && up.iter().all(|r| !r.headers.contains_key("cookie")), "the video's cookie never reaches the dub's origin");
    m.command(&["stop"]).ok();
}

/// Exploration: how audio-pts − time-pos evolves after a delay change, with
/// and without a resync seek, and with the delay set before the switch.
#[test]
#[ignore = "exploration; needs libmpv on PATH"]
fn fusion_live_mpv_delay_trace() {
    let srv = server();
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    m.command(&["loadfile", &srv.url("main.mkv")]).unwrap();
    wait_playing(&m);
    m.command(&["seek", "20", "absolute"]).unwrap();
    pump(&m, 1.5);
    let (base, _) = diff(&m);
    let trace = |m: &MpvPlayer, label: &str| {
        let mut out = Vec::new();
        for _ in 0..8 {
            let (x, sd) = diff(m);
            out.push(format!("{:+.0}±{:.0}", (x - base) * 1000.0, sd * 1000.0));
        }
        println!("{label}: {}", out.join(" "));
    };
    m.command(&["audio-add", &srv.url("dub_offset.m4a"), "auto", "Dublaj", "tur"]).unwrap();
    let ext = track_ids(&m).into_iter().find(|(_, ty, e)| ty == "audio" && *e).unwrap().0;
    m.set::<f64>("audio-delay", -OFF).unwrap();
    m.set::<&str>("aid", &ext.to_string()).unwrap();
    trace(&m, "delay then aid");
    m.command(&["seek", "0", "relative", "exact"]).unwrap();
    trace(&m, "after resync seek");
    m.set::<f64>("audio-delay", -1.0).unwrap();
    trace(&m, "delay -1.0 live");
    m.command(&["seek", "0", "relative", "exact"]).unwrap();
    trace(&m, "-1.0 after resync");
    m.set::<f64>("audio-delay", 1.0).unwrap();
    trace(&m, "delay +1.0 live");
    println!("video-sync={} hr-seek={} framedrop={} avsync={}", m.get_property_string("video-sync").unwrap_or_default(), m.get_property_string("hr-seek").unwrap_or_default(), m.get_property_string("framedrop").unwrap_or_default(), m.get_property_string("avsync").unwrap_or_default());
}

/// A/B of the dub switch: dropped frames while the delay and the track change
/// (current order: delay then aid, playing) against the same two steps with
/// playback held for them. `vo=null` + `video-sync=audio`, 4 runs each.
#[test]
#[ignore = "exploration; needs libmpv on PATH and ffmpeg; local HTTP"]
fn fusion_live_apply_frame_drops_ab() {
    let srv = server();
    let drops = |m: &MpvPlayer| m.get::<i64>("frame-drop-count").unwrap_or(0) + m.get::<i64>("decoder-frame-drop-count").unwrap_or(0);
    for hold in [false, true, false, true, false, true] {
        let m = MpvPlayer::new(None).expect("libmpv");
        m.set::<&str>("vo", "null").unwrap();
        m.set::<&str>("ao", "null").unwrap();
        m.set::<&str>("video-sync", "audio").unwrap();
        m.command(&["loadfile", &srv.url("main.mkv")]).unwrap();
        wait_playing(&m);
        m.command(&["seek", "20", "absolute"]).unwrap();
        pump(&m, 2.0);
        let d0 = drops(&m);
        m.command(&["audio-add", &srv.url("dub_offset.m4a"), "auto", "Dublaj", "tur"]).unwrap();
        let ext = track_ids(&m).into_iter().find(|(_, ty, e)| ty == "audio" && *e).unwrap().0;
        pump(&m, 0.5);
        let d1 = drops(&m);
        if hold {
            m.set::<bool>("pause", true).unwrap();
        }
        m.set::<f64>("audio-delay", -OFF).unwrap();
        m.set::<&str>("aid", &ext.to_string()).unwrap();
        if hold {
            pump(&m, 0.3);
            m.set::<bool>("pause", false).unwrap();
        }
        pump(&m, 3.0);
        println!("hold={hold}: drops before add {} add {} switch {}", d0, d1 - d0, drops(&m) - d1);
    }
}

// ─────────────────────── source playback reliability ───────────────────────

/// What the main stream went through in one run.
#[derive(Debug, Default)]
struct MainRun {
    first_play_ms: u64,
    stalls: u32,
    stall_ms: u64,
    min_cache_s: f64,
    mean_cache_s: f64,
    mean_speed_kbps: f64,
    main_kb: u64,
    helper_kb: u64,
    helper_reads: u32,
}

/// OP05H A/B: the playing stream and the helper reads (seek-bar preview
/// worker = second libmpv with keyframe seeks, Fusion/Visual-Sync reference
/// read = ffmpeg decoding a window) on one capped host. `gate`: helpers read
/// only while the main buffer holds `GATE_S` and is not stalled.
fn contention_run(helpers: bool, gate: bool, finish_in_flight: bool, secs: f64) -> MainRun {
    let srv = server();
    // The previous run's connections finish (and are logged) first.
    std::thread::sleep(Duration::from_secs(3));
    let _ = srv.take();
    let url = srv.url("main.mkv");
    let m = MpvPlayer::new(None).expect("libmpv");
    m.set::<&str>("vo", "null").unwrap();
    m.set::<&str>("ao", "null").unwrap();
    m.command(&["change-list", "http-header-fields", "append", "X-Role: main"]).unwrap();
    let t0 = Instant::now();
    m.command(&["loadfile", &url]).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Helper permission, from the main buffer (what a gate would read).
    let allow = Arc::new(std::sync::atomic::AtomicBool::new(!gate));
    // Reads in flight are cut only while the player is about to stall
    // (`NetBudget::must_stop`, the app since OP07.1).
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut hs = Vec::new();
    if helpers {
        let (u, stop2, allow2, reads2) = (url.clone(), stop.clone(), allow.clone(), reads.clone());
        hs.push(std::thread::spawn(move || {
            let w = MpvPlayer::new_thumbnailer().expect("thumbnailer");
            w.command(&["change-list", "http-header-fields", "append", "X-Role: helper"]).unwrap();
            // Opened at the first preview, as the app's worker is.
            let mut open = false;
            let mut i = 0u32;
            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                if allow2.load(std::sync::atomic::Ordering::SeqCst) {
                    if !open {
                        w.command(&["loadfile", &u]).unwrap();
                        open = true;
                    }
                    i += 1;
                    let at = (f64::from(i * 37 % 140)).max(1.0);
                    let _ = w.command(&["seek", &format!("{at}"), "absolute+keyframes"]);
                    reads2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(700) {
                    let _ = w.wait_event(0.05);
                }
            }
        }));
        let (u, stop2, allow2, reads2, cut2) = (url, stop.clone(), allow.clone(), reads.clone(), cut.clone());
        hs.push(std::thread::spawn(move || {
            let mut i = 0u32;
            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                if !allow2.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                i += 1;
                let at = f64::from(20 + i * 23 % 110);
                reads2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut c = std::process::Command::new("ffmpeg");
                c.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-headers", "X-Role: helper\r\n", "-ss", &format!("{at}"), "-t", "8", "-i", &u, "-map", "0:v", "-f", "null", "-"]);
                let mut ch = c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().expect("ffmpeg");
                // Like the app's readers: stopped when told (the gate closing).
                loop {
                    if ch.try_wait().ok().flatten().is_some() {
                        break;
                    }
                    if stop2.load(std::sync::atomic::Ordering::SeqCst) || (!finish_in_flight && cut2.load(std::sync::atomic::Ordering::SeqCst)) {
                        let _ = ch.kill();
                        let _ = ch.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }));
    }
    let mut r = MainRun { min_cache_s: f64::INFINITY, ..MainRun::default() };
    let (mut started, mut stalled, mut stall_at) = (false, false, Instant::now());
    let (mut n, mut cache_sum, mut speed_sum) = (0u32, 0.0, 0.0);
    let mut budget = crate::bridge::playback::NetBudget::default();
    let run = Duration::from_secs_f64(secs);
    while t0.elapsed() < run {
        let _ = m.wait_event(0.1);
        let pos = m.get::<f64>("time-pos").unwrap_or(0.0);
        if !started && pos > 0.2 {
            started = true;
            r.first_play_ms = t0.elapsed().as_millis() as u64;
        }
        let cache = m.get::<f64>("demuxer-cache-duration").unwrap_or(0.0);
        let pfc = m.get::<bool>("paused-for-cache").unwrap_or(false);
        if gate {
            use crate::bridge::playback::{Helper, NetSample};
            let idle = m.get_property_string("demuxer-cache-idle").is_ok_and(|v| v == "yes");
            let num = |p: &str| m.get::<f64>(p).unwrap_or(0.0);
            let s = NetSample { network: true, paused_for_cache: pfc, idle, cache_s: cache, speed: num("cache-speed"), rate: (num("video-bitrate") + num("audio-bitrate")) / 8.0, t: t0.elapsed().as_secs_f64() };
            allow.store(started && budget.admit(&s, Helper::Fusion), std::sync::atomic::Ordering::SeqCst);
            cut.store(crate::bridge::playback::NetBudget::must_stop(&s), std::sync::atomic::Ordering::SeqCst);
        }
        if pfc && !stalled {
            r.stalls += 1;
            stall_at = Instant::now();
        }
        if !pfc && stalled {
            r.stall_ms += stall_at.elapsed().as_millis() as u64;
        }
        stalled = pfc;
        if started && t0.elapsed().as_secs_f64() > 5.0 {
            r.min_cache_s = r.min_cache_s.min(cache);
            cache_sum += cache;
            speed_sum += m.get::<f64>("cache-speed").unwrap_or(0.0) * 8.0 / 1000.0;
            n += 1;
        }
    }
    if stalled {
        r.stall_ms += stall_at.elapsed().as_millis() as u64;
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    for h in hs {
        let _ = h.join();
    }
    drop(m);
    std::thread::sleep(Duration::from_secs(3));
    for q in srv.take() {
        if q.headers.get("x-role").map(String::as_str) == Some("main") {
            r.main_kb += q.bytes / 1024;
        } else if q.headers.get("x-role").map(String::as_str) == Some("helper") {
            r.helper_kb += q.bytes / 1024;
        }
    }
    r.mean_cache_s = cache_sum / f64::from(n.max(1));
    r.mean_speed_kbps = speed_sum / f64::from(n.max(1));
    r.helper_reads = reads.load(std::sync::atomic::Ordering::SeqCst);
    r
}

/// Run: `TURKOSTREAM_TEST_HOST_KBPS=1100 cargo test --bin TurkoStream
/// source_contention -- --ignored --nocapture --test-threads 1`
/// (main.mkv ≈ 750 kbit/s; libmpv-2.dll and ffmpeg on PATH).
#[test]
#[ignore = "needs libmpv on PATH and ffmpeg; local capped HTTP, ~3 min"]
fn source_contention_ab() {
    let _ = media();
    let secs: f64 = std::env::var("TURKOSTREAM_TEST_RUN_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(45.0);
    println!("host cap {:?} kbit/s, {secs} s per run", host_kbps());
    for (name, helpers, gate, finish) in [
        ("A main only", false, false, false),
        ("B helpers on", true, false, false),
        ("C helpers budgeted, in-flight cut near a stall (app, OP07.1)", true, true, false),
        ("D helpers gated, in-flight reads finish (before OP07.1)", true, true, true),
    ] {
        let r = contention_run(helpers, gate, finish, secs);
        println!("{name}: {r:?}");
    }
}

#[test]
#[ignore = "local FFmpeg HTTP fixture"]
fn op102_subtitle_then_fusion() {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let server = Server::start(media().clone());
    let src = Source { ctx: HttpCtx::from_pairs(&server.url("main.mkv"), [], None), stream: Some(1) };
    let at = super::windows(D, 4, 10.0)[0];
    let deadline = || Instant::now() + Duration::from_secs(12);
    let mut costs = vec![];
    for shared in [false, true] {
        super::sync::new_media();
        let reader = || if shared { Reads::playing() } else { Reads::default() };
        let (sub, fusion) = (reader(), reader());
        let start = Instant::now();
        let p = rt.block_on(sub.pcm(&src, 20.0, 45.0, deadline())).unwrap();
        let sub_reqs = server.take();
        let t = Instant::now();
        let q = rt.block_on(fusion.pcm_batch(&src, &[(at, 10.0)], deadline())).unwrap();
        let requests = server.take();
        let sum = |r: &[Req]| r.iter().map(|v|v.bytes).sum::<u64>();
        eprintln!("shared={shared} sub={} / {} fusion={} / {} read_ms={} fusion_us={} pcm_bytes={}",sub_reqs.len(),sum(&sub_reqs),requests.len(),sum(&requests),start.elapsed().as_millis(),t.elapsed().as_micros(),8*(p.mid.len()+q.mid.len()));
        assert!(q.mid.len().abs_diff(80000)<800);
        costs.push((fusion.cost().spawns, requests.len(), sum(&requests)));
    }
    assert!(costs[0].0 == 1 && costs[0].1 > 0 && costs[0].2 > 0);
    assert_eq!(costs[1], (0,0,0));
    super::sync::new_media();
    let (first, second) = (Reads::playing(), Reads::playing());
    let (a, b) = rt.block_on(async {
        tokio::join!(first.pcm(&src, at, 10.0, deadline()), second.pcm(&src, at, 10.0, deadline()))
    });
    assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
    assert_eq!(first.cost().spawns + second.cost().spawns, 1);
    super::sync::new_media();
}
