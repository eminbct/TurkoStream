//! Offline downloads: the parts that touch bytes. A file is fetched into a
//! `.part` that goes on from its last byte, an HLS stream or a dub's sound is
//! copied by ffmpeg, and everything ends up in one `.mkv` without the picture
//! being encoded again.
//!
//! What to download and when is `bridge::catalog::downloads`' business.
//! No message made here carries an address: only a host name.

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::fusion::{sync, HttpCtx};
use super::stream_caps::{bounded_only, content_range, host_of, normalize_url, REQUEST_SIZE};
use super::subtitle_extract::{cmd, find_ffmpeg_cached};

/// Title of the dub's track in the finished file.
pub(crate) const DUB_TITLE: &str = "Türkçe Dublaj (Audio Fusion)";
/// Left free on the disk besides what a download needs.
const SPARE: u64 = 512 * 1024 * 1024;
/// Written to the disk in pieces of this size.
const BLOCK: usize = 1024 * 1024;
/// Failures in a row, with not a byte gained, before a download gives up.
const TRIES: u32 = 6;
/// A stream copy that brings nothing for this long has stalled.
const STALL: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fail {
    /// Paused or cancelled by the user. What arrived stays in the `.part`.
    Stopped,
    /// The server refuses the file, also under a renewed address.
    Refused(u16, String),
    /// The address answers with an HLS playlist, not with a file.
    Playlist,
    NoSpace { need: u64, free: u64 },
    Other(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => f.write_str("durduruldu"),
            Self::Refused(code, host) => write!(f, "sunucu dosyayı vermedi: HTTP {code} ({host})"),
            Self::Playlist => f.write_str("dosya yerine yayın listesi geldi"),
            Self::NoSpace { need, free } => write!(f, "diskte yer yok: {} gerekli, {} boş", size_text(*need), size_text(*free)),
            Self::Other(why) => f.write_str(why),
        }
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Self::Other(if e.kind() == std::io::ErrorKind::StorageFull { "diskte yer kalmadı".into() } else { format!("dosyaya yazılamadı ({})", e.kind()) })
    }
}

/// `1,4 GB`, `820 MB`.
pub(crate) fn size_text(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let mb = bytes as f64 / (1024. * 1024.);
    if mb >= 1000. { format!("{:.1} GB", mb / 1024.).replace('.', ",") } else { format!("{mb:.0} MB") }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Progress {
    pub done: u64,
    pub total: Option<u64>,
    /// 0..1 where bytes do not tell it (a stream of unknown size).
    pub part: Option<f64>,
}

/// What the owner of a download decides while it runs.
pub(crate) struct Control<'a> {
    /// `false` ends the work: paused or cancelled.
    pub alive: &'a (dyn Fn() -> bool + Send + Sync),
    /// `false` holds the network back: a video being watched needs it.
    pub may: &'a (dyn Fn() -> bool + Send + Sync),
    pub progress: &'a (dyn Fn(Progress) + Send + Sync),
}

impl Control<'_> {
    /// Waits until the network may be used. `Ok(true)` when it had to wait.
    async fn hold(&self) -> Result<bool, Fail> {
        let mut waited = false;
        loop {
            if !(self.alive)() {
                return Err(Fail::Stopped);
            }
            if (self.may)() {
                return Ok(waited);
            }
            waited = true;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn sleep(&self, d: Duration) -> Result<(), Fail> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if !(self.alive)() {
                return Err(Fail::Stopped);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(())
    }
}

/// No total time limit, unlike `util::http::client`: a film takes as long as it takes.
static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5))
        .referer(false)
        // Stored as sent: offsets count the bytes of the file itself.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()
        .ok()
});

/// Space for the rest of the `.part` and for the finished file beside it.
fn check_space(dir: &Path, total: u64, done: u64) -> Result<(), Fail> {
    let need = total.saturating_sub(done).saturating_add(total).saturating_add(SPARE);
    match free_space(dir) {
        Some(free) if free < need => Err(Fail::NoSpace { need, free }),
        _ => Ok(()),
    }
}

/// Bytes this user may still write in `dir`. `None`: unknown.
#[cfg(windows)]
pub(crate) fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    let path = windows::core::HSTRING::from(dir.as_os_str());
    unsafe { windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(&path, Some(&raw mut free), None, None) }.ok()?;
    Some(free)
}

#[cfg(not(windows))]
pub(crate) fn free_space(_: &Path) -> Option<u64> {
    None
}

/// Downloads `ctx` into `part`, from the byte after its last one. `known` is the
/// file's size if an earlier run learnt it: a file of another size starts over.
/// `renew` gives a fresh address when the server no longer honours this one; it
/// is asked again only after the renewed address has brought something.
/// Returns the file's size.
pub(crate) async fn fetch<R, F>(mut ctx: HttpCtx, part: &Path, known: Option<u64>, ctl: &Control<'_>, mut renew: R) -> Result<u64, Fail>
where
    R: FnMut() -> F,
    F: Future<Output = Result<HttpCtx, String>>,
{
    let client = CLIENT.as_ref().ok_or_else(|| Fail::Other("ağ istemcisi açılamadı".into()))?;
    let dir = part.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(dir).await?;
    let mut file = tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(part).await?;
    let mut done = file.seek(std::io::SeekFrom::End(0)).await?;
    let mut total = known.filter(|t| *t > 0);
    let (mut renewed, mut bounded, mut tries, mut restarts) = (false, bounded_only(&ctx.url), 0u32, 0u32);
    let mut spaced = false;
    (ctl.progress)(Progress { done, total, part: None });
    'ask: loop {
        ctl.hold().await?;
        if total.is_some_and(|t| done == t) {
            break;
        }
        let host = host_of(&ctx.url);
        // Starting over is for a file that turned out to be another one, not a habit.
        macro_rules! restart {
            () => {{
                restarts += 1;
                if restarts > 3 {
                    return Err(Fail::Other(format!("sunucu her seferinde başka dosya veriyor ({host})")));
                }
                file.set_len(0).await?;
                file.seek(std::io::SeekFrom::Start(0)).await?;
                done = 0;
            }};
        }
        if total.is_some_and(|t| done > t) {
            restart!();
        }
        let range = if bounded { format!("bytes={done}-{}", done + REQUEST_SIZE - 1) } else { format!("bytes={done}-") };
        let mut rq = client.get(normalize_url(&ctx.url).as_ref()).header("Range", range);
        for (k, v) in ctx.headers.iter().filter(|(k, v)| !k.eq_ignore_ascii_case("range") && !v.contains(['\r', '\n'])) {
            rq = rq.header(k, v);
        }
        if ctx.header("user-agent").is_none() {
            rq = rq.header("User-Agent", crate::mpv::player::DEFAULT_USER_AGENT);
        }
        macro_rules! again {
            ($why:expr) => {{
                tries += 1;
                if tries >= TRIES {
                    return Err(Fail::Other(format!("{} ({host})", $why)));
                }
                ctl.sleep(Duration::from_secs(1 << tries.min(5))).await?;
                continue 'ask;
            }};
        }
        let mut resp = match rq.send().await {
            Ok(r) => r,
            // Not an address at all: asking again changes nothing.
            Err(e) if e.is_builder() => return Err(Fail::Other("kaynağın adresi geçersiz".into())),
            Err(_) => again!("bağlanılamadı"),
        };
        let status = resp.status().as_u16();
        let head = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let crange = head("content-range");
        let ctype = head("content-type").unwrap_or_default().to_ascii_lowercase();
        match status {
            206 => {
                let Some((from, _, size)) = crange.as_deref().and_then(content_range).filter(|r| r.0 == done) else {
                    return Err(Fail::Other(format!("sunucu istenen yerden vermedi ({host})")));
                };
                debug_assert_eq!(from, done);
                if done > 0 && size.is_some() && total.is_some() && size != total {
                    restart!();
                    total = size;
                    continue;
                }
                total = size.or(total);
            }
            200 => {
                if done > 0 {
                    restart!();
                }
                total = resp.content_length();
            }
            416 => {
                // The end was reached before, or this is another file.
                let size = crange.as_deref().and_then(|v| v.rsplit('/').next()?.trim().parse::<u64>().ok());
                if done > 0 && size == Some(done) {
                    break;
                }
                restart!();
                total = None;
                continue;
            }
            // Some servers refuse only the open-ended question.
            400 | 403 if !bounded => {
                bounded = true;
                continue;
            }
            401 | 403 | 410 if !renewed => {
                renewed = true;
                ctx = renew().await.map_err(Fail::Other)?;
                bounded = bounded_only(&ctx.url);
                tracing::info!(host = %host_of(&ctx.url), done, status, "download: address renewed");
                continue;
            }
            408 | 425 | 429 | 500..=599 => again!(format!("HTTP {status}")),
            _ => return Err(Fail::Refused(status, host)),
        }
        if ctype.starts_with("text/html") {
            return Err(Fail::Other(format!("dosya yerine web sayfası geldi ({host})")));
        }
        if let (Some(t), false) = (total, spaced) {
            check_space(dir, t, done)?;
            spaced = true;
        }
        let start = done;
        let mut buf: Vec<u8> = Vec::with_capacity(BLOCK + 64 * 1024);
        let mut last = Instant::now();
        let mut looked = Instant::now();
        let mut paused = false;
        let mut broken = false;
        loop {
            match resp.chunk().await {
                Ok(Some(b)) => buf.extend_from_slice(&b),
                Ok(None) => break,
                Err(_) => {
                    broken = true;
                    break;
                }
            }
            if done == 0 && buf.len() >= 7 && buf.trim_ascii_start().starts_with(b"#EXTM3U") {
                return Err(Fail::Playlist);
            }
            if buf.len() >= BLOCK {
                file.write_all(&buf).await?;
                done += buf.len() as u64;
                buf.clear();
            }
            if looked.elapsed() >= Duration::from_millis(400) {
                looked = Instant::now();
                if !(ctl.alive)() || !(ctl.may)() {
                    paused = true;
                    break;
                }
            }
            if last.elapsed() >= Duration::from_millis(500) {
                last = Instant::now();
                (ctl.progress)(Progress { done: done + buf.len() as u64, total, part: None });
            }
        }
        // Closed before anything waits: a held download costs the line nothing.
        drop(resp);
        if done == 0 && buf.trim_ascii_start().starts_with(b"#EXTM3U") {
            return Err(Fail::Playlist);
        }
        file.write_all(&buf).await?;
        file.flush().await?;
        done += buf.len() as u64;
        (ctl.progress)(Progress { done, total, part: None });
        if done - start >= BLOCK as u64 {
            renewed = false;
        }
        if done > start {
            tries = 0;
        }
        if paused {
            continue;
        }
        match total {
            Some(t) if done >= t => {}
            // Whole bounded answers follow each other without a pause.
            Some(_) if done > start && (bounded && !broken) => {}
            Some(_) => again!("bağlantı kesiliyor"),
            None if broken => again!("bağlantı kesiliyor"),
            None if bounded && done > start && (done - start) == REQUEST_SIZE => {}
            None => {
                total = Some(done);
            }
        }
    }
    file.sync_all().await?;
    if done == 0 {
        return Err(Fail::Other("sunucu boş dosya verdi".into()));
    }
    Ok(done)
}

/// A stream of a media file, as ffmpeg lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stream {
    pub index: u32,
    /// `video`, `audio`, `subtitle`…
    pub kind: String,
    pub codec: String,
    pub lang: String,
    pub title: String,
    pub height: u32,
    pub default: bool,
    pub cover: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Info {
    pub duration: Option<f64>,
    pub start: f64,
    pub matroska: bool,
    pub streams: Vec<Stream>,
}

impl Info {
    pub fn of<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Stream> + 'a {
        self.streams.iter().filter(move |s| s.kind == kind && !s.cover)
    }

    pub fn turkish(&self, kind: &str) -> Option<&Stream> {
        self.streams.iter().filter(|s| s.kind == kind && !s.cover).find(|s| is_turkish(&s.lang, &s.title))
    }
}

fn is_turkish(lang: &str, title: &str) -> bool {
    let title = title.to_lowercase();
    matches!(lang.to_ascii_lowercase().as_str(), "tr" | "tur" | "tr-tr") || ((lang.is_empty() || lang == "und") && ["türkçe", "turkce", "turkish"].iter().any(|w| title.contains(w)))
}

/// `00:21:07.45` → seconds.
fn clock(v: &str) -> Option<f64> {
    let mut it = v.trim().splitn(3, ':').map(|p| p.parse::<f64>().ok());
    let (h, m, s) = (it.next()??, it.next()??, it.next()??);
    Some(h.mul_add(3600., m.mul_add(60., s)))
}

/// Reads the listing ffmpeg prints about its first input.
fn parse_info(stderr: &str) -> Info {
    let mut out = Info::default();
    for l in stderr.lines() {
        let t = l.trim();
        if t.starts_with("Input #1") || t.starts_with("Output #0") {
            break;
        }
        if let Some(rest) = t.strip_prefix("Input #0, ") {
            out.matroska = rest.starts_with("matroska");
        } else if let Some(rest) = t.strip_prefix("Duration: ") {
            out.duration = rest.split(',').next().and_then(clock).filter(|d| *d > 0.);
            out.start = rest.split("start: ").nth(1).and_then(|s| s.split(',').next()?.trim().parse().ok()).unwrap_or(0.);
        } else if let Some(rest) = t.strip_prefix("Stream #0:") {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let Ok(index) = digits.parse() else { continue };
            let Some((id, body)) = rest.split_once(": ") else { continue };
            let Some((kind, what)) = body.split_once(": ") else { continue };
            let lang = id.rsplit_once('(').and_then(|(_, l)| l.strip_suffix(')')).unwrap_or_default();
            let height = what.split([' ', ',']).filter_map(|w| w.split_once('x')).find_map(|(w, h)| (w.len() >= 2 && w.parse::<u32>().is_ok()).then(|| h.parse().ok()).flatten());
            out.streams.push(Stream {
                index,
                kind: kind.to_ascii_lowercase(),
                codec: what.split([' ', ',']).next().unwrap_or_default().to_owned(),
                lang: lang.to_owned(),
                title: String::new(),
                height: height.unwrap_or(0),
                default: what.contains("(default)"),
                cover: what.contains("(attached pic)"),
            });
        } else if let Some((k, v)) = t.split_once(':') {
            if k.trim() == "title" {
                if let Some(s) = out.streams.last_mut().filter(|s| s.title.is_empty()) {
                    v.trim().clone_into(&mut s.title);
                }
            }
        }
    }
    out
}

async fn ffmpeg() -> Result<String, Fail> {
    tokio::task::spawn_blocking(find_ffmpeg_cached).await.ok().flatten().ok_or_else(|| Fail::Other("ffmpeg bulunamadı".into()))
}

/// Lists what `input` (everything up to and with `-i <x>`) holds.
async fn inspect_args(input: &[String]) -> Result<(Info, String), Fail> {
    let mut c = cmd(&ffmpeg().await?);
    c.args(["-hide_banner", "-nostdin"]).args(input).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), c.output()).await.map_err(|_| Fail::Other("kaynak zamanında açılmadı".into()))??;
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((parse_info(&text), text))
}

pub(crate) async fn inspect(file: &Path) -> Result<Info, Fail> {
    let (info, _) = inspect_args(&["-i".into(), file.to_string_lossy().into_owned()]).await?;
    if info.streams.is_empty() {
        return Err(Fail::Other("dosya bir video değil ya da bozuk".into()));
    }
    Ok(info)
}

/// Which streams of an HLS master to keep: the tallest picture, and either every
/// audio language or the sound next to that picture (each rate has its own).
fn stream_maps(info: &Info) -> Vec<String> {
    let mut maps = Vec::new();
    let video = info.of("video").rev_max();
    if let Some(v) = video {
        maps.extend(["-map".to_owned(), format!("0:{}", v.index)]);
    }
    let mut seen: Vec<(&str, &str)> = Vec::new();
    let audio: Vec<&Stream> = info.of("audio").collect();
    if audio.iter().any(|a| !a.lang.is_empty() && a.lang != "und") {
        for a in &audio {
            let key = (a.lang.as_str(), a.title.as_str());
            if !seen.contains(&key) {
                seen.push(key);
                maps.extend(["-map".to_owned(), format!("0:{}", a.index)]);
            }
        }
    } else {
        let near = |a: &&&Stream| video.is_none_or(|v| a.index > v.index);
        if let Some(a) = audio.iter().find(near).or_else(|| audio.last()) {
            maps.extend(["-map".to_owned(), format!("0:{}", a.index)]);
        }
    }
    maps
}

trait Tallest<'a> {
    /// The first of the tallest ones.
    fn rev_max(self) -> Option<&'a Stream>;
}

impl<'a, I: Iterator<Item = &'a Stream>> Tallest<'a> for I {
    fn rev_max(self) -> Option<&'a Stream> {
        self.fold(None, |best: Option<&Stream>, s| if best.is_none_or(|b| s.height > b.height) { Some(s) } else { best })
    }
}

/// Copies a stream (HLS, or only the sound of any source) into a Matroska file
/// without encoding it. ffmpeg writes to a pipe: not reading it is what holds
/// the network back while a video plays. Always starts from the beginning.
/// Returns the copied length in seconds.
pub(crate) async fn copy_stream(src: &sync::Source, audio_only: bool, out: &Path, ctl: &Control<'_>) -> Result<f64, Fail> {
    ctl.hold().await?;
    if let Some(dir) = out.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let (mut lifted, mut format) = (false, "matroska");
    loop {
        let input = sync::input_args(src, 0.0, None, audio_only);
        let (maps, expected) = if audio_only {
            (vec!["-map".to_owned(), src.stream.map_or_else(|| "0:a:0".into(), |i| format!("0:{i}"))], None)
        } else {
            let (info, text) = inspect_args(&input).await?;
            if !lifted && sync::lift(src, &input, &text) {
                lifted = true;
                continue;
            }
            if info.of("video").next().is_none() {
                return Err(Fail::Other(format!("yayın açılamadı ({})", host_of(&src.ctx.url))));
            }
            (stream_maps(&info), info.duration)
        };
        let run = run_copy(&input, &maps, format, out, expected, ctl).await;
        match run {
            Ok(secs) => return Ok(secs),
            Err((Fail::Other(_), text)) if !lifted && sync::lift(src, &input, &text) => lifted = true,
            // Matroska on a pipe needs an AAC header up front, which MPEG-TS
            // segments do not have. NUT does not, and `remux` turns it into MKV.
            Err((Fail::Other(_), text)) if format == "matroska" && text.contains("AAC extradata") => format = "nut",
            Err((f, _)) => return Err(f),
        }
    }
}

async fn run_copy(input: &[String], maps: &[String], format: &str, out: &Path, expected: Option<f64>, ctl: &Control<'_>) -> Result<f64, (Fail, String)> {
    let plain = |f: Fail| (f, String::new());
    let mut c = cmd(&ffmpeg().await.map_err(plain)?);
    c.args(["-hide_banner", "-nostdin", "-nostats", "-progress", "pipe:2"]).args(input).args(maps).args(["-c", "copy", "-f", format, "pipe:1"]);
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = c.spawn().map_err(|_| plain(Fail::Other("ffmpeg başlatılamadı".into())))?;
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else { return Err(plain(Fail::Other("ffmpeg başlatılamadı".into()))) };
    // Microseconds copied, and the length the listing names, both in ms.
    let at = std::sync::Arc::new((std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)));
    let seen = at.clone();
    let reader = tokio::spawn(async move {
        use std::sync::atomic::Ordering::Relaxed;
        let mut lines = tokio::io::BufReader::new(stderr).split(b'\n');
        let mut text = String::new();
        let mut lost = 0u32;
        while let Ok(Some(l)) = lines.next_segment().await {
            let l = String::from_utf8_lossy(&l);
            if let Some(us) = l.strip_prefix("out_time_us=") {
                if let Ok(us) = us.trim().parse::<u64>() { seen.0.fetch_max(us / 1000, Relaxed); }
                continue;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            if let Some(d) = l.trim().strip_prefix("Duration: ").and_then(|r| clock(r.split(',').next()?)) {
                let _ = seen.1.compare_exchange(0, (d * 1000.) as u64, Relaxed, Relaxed);
            }
            if l.contains("failed too many times, skipping") { lost += 1; }
            if text.len() < 64 * 1024 { text.push_str(&l); text.push('\n'); }
        }
        (text, lost)
    });
    let copied = async {
        use std::sync::atomic::Ordering::Relaxed;
        let mut file = tokio::fs::File::create(out).await?;
        let mut buf = vec![0u8; BLOCK];
        let (mut have, mut done, mut last) = (0usize, 0u64, Instant::now());
        loop {
            ctl.hold().await?;
            let n = tokio::time::timeout(STALL, stdout.read(&mut buf[have..])).await.map_err(|_| Fail::Other("yayın durdu, veri gelmiyor".into()))??;
            have += n;
            if have == buf.len() || n == 0 {
                file.write_all(&buf[..have]).await?;
                done += have as u64;
                have = 0;
            }
            if n == 0 { break; }
            if last.elapsed() >= Duration::from_millis(500) {
                last = Instant::now();
                #[allow(clippy::cast_precision_loss)]
                let part = expected.or_else(|| Some(at.1.load(Relaxed) as f64 / 1000.)).filter(|d| *d > 0.).map(|d| (at.0.load(Relaxed) as f64 / 1000. / d).clamp(0., 1.));
                (ctl.progress)(Progress { done, total: None, part });
            }
        }
        file.sync_all().await?;
        Ok::<u64, Fail>(done)
    };
    let copied = copied.await;
    if copied.is_err() {
        let _ = child.kill().await;
    }
    let status = child.wait().await;
    let (text, lost) = reader.await.unwrap_or_default();
    let done = copied.map_err(|f| (f, text.clone()))?;
    if !status.is_ok_and(|s| s.success()) || done == 0 {
        return Err((Fail::Other("yayın kopyalanamadı".into()), text));
    }
    if lost > 0 {
        return Err((Fail::Other(format!("yayının {lost} parçası alınamadı")), text));
    }
    #[allow(clippy::cast_precision_loss)]
    let secs = |v: &std::sync::atomic::AtomicU64| v.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1000.;
    let (got, want) = (secs(&at.0), expected.unwrap_or_else(|| secs(&at.1)));
    if want > 0. && got < want.mul_add(0.97, -5.) {
        return Err((Fail::Other("yayın yarıda kesildi".into()), text));
    }
    Ok(got)
}

/// A dub laid under the picture: its time is the video's plus `offset`, and
/// with `tempo` that clock runs `tempo` times as fast.
#[derive(Clone, Debug)]
pub(crate) struct Dub {
    pub file: PathBuf,
    /// Where the copied track starts in its own file ([`Info::start`]).
    pub start: f64,
    pub channels: u32,
    pub offset: f64,
    pub tempo: Option<f64>,
}

/// Arguments that put everything in one file. The dub and the Turkish subtitle
/// come first among their kind, so their places need no counting.
pub(crate) fn remux_args(video: &Path, info: &Info, dub: Option<&Dub>, sub: Option<&Path>, out: &Path) -> Vec<String> {
    let path = |p: &Path| p.to_string_lossy().into_owned();
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-nostats", "-progress", "pipe:1", "-y", "-i"].map(String::from).to_vec();
    a.push(path(video));
    let mut maps: Vec<String> = vec!["-map".into(), "0:V:0".into()];
    let mut codecs: Vec<String> = ["-c", "copy"].map(String::from).to_vec();
    let mut tags: Vec<String> = Vec::new();
    let mut inputs = 0;
    let tempo = dub.and_then(|d| d.tempo).filter(|r| (r - 1.).abs() > 1e-6);
    if let Some(d) = dub {
        inputs += 1;
        // ffmpeg moves a file's own start to zero; that lead is put back.
        let shift = d.start / tempo.unwrap_or(1.) - d.offset;
        a.extend(["-itsoffset".into(), format!("{shift:.3}"), "-i".into(), path(&d.file)]);
        maps.extend(["-map".into(), format!("{inputs}:a:0")]);
        if let Some(rate) = tempo {
            // Only the dub is encoded again, and only because its speed changes.
            codecs.extend(["-filter:a:0".into(), format!("atempo={rate:.6},aresample=async=1:first_pts=0"), "-c:a:0".into(), "aac".into(), "-b:a:0".into(), if d.channels > 2 { "512k" } else { "256k" }.into()]);
        } else if shift < 0. {
            // Sound from before the first picture would push the whole file later.
            codecs.extend(["-bsf:a:0".into(), "noise=drop=lt(pts\\,0)".into()]);
        }
        tags.extend(["-metadata:s:a:0".into(), "language=tur".into(), "-metadata:s:a:0".into(), format!("title={DUB_TITLE}"), "-disposition:a:0".into(), "default".into()]);
    }
    let first = usize::from(dub.is_some());
    for (i, s) in info.of("audio").enumerate() {
        maps.extend(["-map".into(), format!("0:{}", s.index)]);
        if dub.is_some() {
            tags.extend([format!("-disposition:a:{}", first + i), "0".into()]);
        }
    }
    let mut n = usize::from(sub.is_some());
    if let Some(s) = sub {
        inputs += 1;
        a.extend(["-i".into(), path(s)]);
        maps.extend(["-map".into(), format!("{inputs}:s:0")]);
        // Few players read WebVTT inside Matroska.
        if s.extension().is_some_and(|e| e.eq_ignore_ascii_case("vtt")) {
            codecs.extend(["-c:s:0".into(), "srt".into()]);
        }
        tags.extend(["-metadata:s:s:0".into(), "language=tur".into(), "-metadata:s:s:0".into(), "title=Türkçe".into()]);
        // With a Turkish dub the subtitle is there, but does not come up by itself.
        let shown = dub.is_none() && info.turkish("audio").is_none();
        tags.extend(["-disposition:s:0".into(), if shown { "default" } else { "0" }.into()]);
    }
    for s in info.of("subtitle") {
        let as_srt = match s.codec.as_str() {
            "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" => false,
            "mov_text" => true,
            // Matroska has no place for the others.
            _ => continue,
        };
        maps.extend(["-map".into(), format!("0:{}", s.index)]);
        if as_srt {
            codecs.extend([format!("-c:s:{n}"), "srt".into()]);
        }
        if sub.is_some() {
            tags.extend([format!("-disposition:s:{n}"), "0".into()]);
        }
        n += 1;
    }
    // Fonts of styled subtitles.
    if info.matroska {
        maps.extend(["-map".into(), "0:t?".into()]);
    }
    a.extend(maps);
    a.extend(codecs);
    a.extend(tags);
    a.extend(["-strict", "unofficial", "-f", "matroska"].map(String::from));
    a.push(path(out));
    a
}

/// Runs [`remux_args`] and looks at the result before anything may be deleted.
pub(crate) async fn remux(video: &Path, dub: Option<&Dub>, sub: Option<&Path>, out: &Path, ctl: &Control<'_>) -> Result<Info, Fail> {
    let info = inspect(video).await?;
    let size = tokio::fs::metadata(video).await?.len();
    if let Some(dir) = out.parent() {
        tokio::fs::create_dir_all(dir).await?;
        match free_space(dir) {
            Some(free) if free < size + SPARE / 4 => return Err(Fail::NoSpace { need: size + SPARE / 4, free }),
            _ => {}
        }
    }
    let args = remux_args(video, &info, dub, sub, out);
    let mut c = cmd(&ffmpeg().await?);
    c.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = c.spawn().map_err(|_| Fail::Other("ffmpeg başlatılamadı".into()))?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else { return Err(Fail::Other("ffmpeg başlatılamadı".into())) };
    let errors = tokio::spawn(async move {
        let mut v = Vec::new();
        let _ = stderr.read_to_end(&mut v).await;
        String::from_utf8_lossy(&v).into_owned()
    });
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    loop {
        if !(ctl.alive)() {
            let _ = child.kill().await;
            return Err(Fail::Stopped);
        }
        let Ok(line) = tokio::time::timeout(Duration::from_millis(500), lines.next_line()).await else { continue };
        let Ok(Some(l)) = line else { break };
        if let (Some(us), Some(d)) = (l.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()), info.duration) {
            (ctl.progress)(Progress { done: 0, total: None, part: Some((us / 1e6 / d).clamp(0., 1.)) });
        }
    }
    let ok = child.wait().await.is_ok_and(|s| s.success());
    let text = errors.await.unwrap_or_default();
    if !ok {
        // All inputs are local files here, but their folder is the user's.
        let why = text.lines().rev().find(|l| l.contains("Error") || l.contains("Invalid")).map_or("", |l| if l.contains(['\\', '/']) { "" } else { l.trim() });
        tracing::warn!(why, "download: remux failed");
        return Err(Fail::Other("dosya paketlenemedi".into()));
    }
    let made = inspect(out).await?;
    let same = |a: Option<f64>, b: Option<f64>| match (a, b) { (Some(a), Some(b)) => b >= a.mul_add(0.98, -2.), _ => true };
    let bytes = tokio::fs::metadata(out).await?.len();
    if made.of("video").next().is_none() || !same(info.duration, made.duration) || bytes < size / 2 || (dub.is_some() && made.turkish("audio").is_none()) {
        return Err(Fail::Other("paketlenen dosya eksik çıktı".into()));
    }
    Ok(made)
}

/// A name Windows takes, from a title. Never empty.
pub(crate) fn safe_name(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        match c {
            ':' => out.push_str(" -"),
            '<' | '>' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let mut out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.chars().count() > 100 {
        out = out.chars().take(100).collect();
    }
    let out = out.trim_matches(['.', ' ']).to_owned();
    let stem = out.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit()));
    if out.is_empty() || reserved { format!("Video {out}").trim().to_owned() } else { out }
}

/// `Dizi\Dizi S01E02.mkv` or `Film (2024).mkv`, below `root`.
pub(crate) fn target(root: &Path, title: &str, year: Option<i32>, episode: Option<(i32, i32)>) -> PathBuf {
    let name = safe_name(title);
    match episode {
        Some((s, e)) => {
            let mut file = name.clone();
            let _ = write!(file, " S{s:02}E{e:02}.mkv");
            root.join(name).join(file)
        }
        None => root.join(match year.filter(|y| !name.contains(&y.to_string())) {
            Some(y) => format!("{name} ({y}).mkv"),
            None => format!("{name}.mkv"),
        }),
    }
}

/// Moves the finished file to its place in one step, beside a file that already
/// has that name rather than over it.
pub(crate) fn place(made: &Path, wanted: &Path) -> std::io::Result<PathBuf> {
    if let Some(dir) = wanted.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let stem = wanted.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut to = wanted.to_path_buf();
    let mut n = 2;
    while to.exists() {
        to = wanted.with_file_name(format!("{stem} ({n}).mkv"));
        n += 1;
    }
    std::fs::rename(made, &to)?;
    Ok(to)
}

#[cfg(test)]
#[path = "downloader_tests.rs"]
mod tests;
