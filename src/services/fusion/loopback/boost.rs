//! The playing video over several connections.
//!
//! Connections to one file host differ by luck (measured on Cloudflare R2:
//! most give 40-100 MB/s from the first second, others start at 0.8 MB/s and
//! need 5-15 s to grow, at the same address in the same minute), and some
//! hosts limit each connection for good. mpv reads a file over one connection,
//! so a 4K remux starves on a bad one. mpv opens such a file through the
//! bridge: the body starts on one connection as ever. When that one proves
//! slow, the next parts are read side by side and handed on in order; the
//! first connection seen to be fast then takes over alone.
//!
//! - The bytes are the server's own, in order; nothing is re-encoded.
//! - No more is asked for than mpv takes: a part is requested only when an
//!   earlier one was handed over whole (at most [`CONNS`] x [`PART_MAX`] held).
//! - A server that answers a part with anything but that exact range, or
//!   gives no more side by side, is read over one connection for [`TTL`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::{fetch, Bridge, HttpCtx, Session};
use crate::services::stream_caps::{content_range, host_of, normalize_url};

/// At most this many connections; only as many as [`enough`] takes.
const CONNS: usize = 8;
const PART_MIN: u64 = 512 * 1024;
const PART_MAX: u64 = 2 * 1024 * 1024;
/// Bytes per second one connection must give to be left alone, while the
/// file's own rate is not known and for every file below 43 Mbit/s.
const ENOUGH: f64 = 8e6;
/// The same for a heavier file: this many times what it plays on average (a
/// remux stays above its average for minutes).
const HEADROOM: f64 = 1.5;
const ENOUGH_MAX: f64 = 32e6;
/// Time spent waiting for the server before one connection is judged: enough
/// bytes to be past the start of the transfer, or twice as long.
const JUDGE: Duration = Duration::from_millis(400);
/// The same on a host that was slow before.
const JUDGE_KNOWN: Duration = Duration::from_millis(200);
/// What one request reads before it is helped (an index read is over by then).
const JUDGE_BYTES: u64 = 128 * 1024;
/// Connections that took over and proved slow after all (a server that sends
/// only its first bytes fast): after so many, none takes over any more.
const MAX_FALSE_LEADS: u32 = 3;
/// A connection that carried this much was a good one.
const GOOD_LEAD: u64 = 64 * 1024 * 1024;
/// Smaller remainders are not worth more connections.
const MIN_LEFT: u64 = 3 * 1024 * 1024;
/// Files below this open as ever.
const MIN_FILE: u64 = 64 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(10 * 60);
/// A connection that sends nothing this long is replaced (before mpv's own
/// 15 s `network-timeout`).
const STALL: Duration = Duration::from_secs(5);
const MAX_CUTS: u32 = 4;
/// A connection that broke after fewer bytes than this gave nothing.
const PROGRESS: u64 = 64 * 1024;
/// Files kept open to mpv: this and the one before (tests run side by side).
const KEPT: usize = if cfg!(test) { 32 } else { 2 };

#[derive(Clone, Copy, Debug, PartialEq)]
enum Host {
    /// Gave a slow connection: the next one is judged sooner.
    Slow,
    /// More connections do not help or are refused.
    Single,
}

static HOSTS: Mutex<Option<HashMap<String, (Instant, Host)>>> = Mutex::new(None);

fn host(url: &str) -> Option<Host> {
    let key = super::super::origin(url)?;
    let g = HOSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.as_ref()?.get(&key).filter(|(at, _)| at.elapsed() < TTL).map(|(_, h)| *h)
}

fn note_host(url: &str, h: Host) {
    let Some(key) = super::super::origin(url) else { return };
    let mut g = HOSTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let m = g.get_or_insert_with(HashMap::new);
    m.retain(|_, (at, _)| at.elapsed() < TTL);
    // A slow host is measured anew once its time is over.
    if m.get(&key).is_some_and(|(_, old)| *old == Host::Slow && h == Host::Slow) { return }
    m.insert(key, (Instant::now(), h));
}

/// The playing file and the bytes per second it plays on average.
static PLAYS: Mutex<Option<(String, f64)>> = Mutex::new(None);

/// Told once mpv has opened the file; the running read goes by it at once.
pub fn plays_at(url: &str, rate: f64) {
    *PLAYS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((normalize_url(url).into_owned(), rate));
}

fn enough(url: &str) -> f64 {
    enough_for(PLAYS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref(), url)
}

fn enough_for(plays: Option<&(String, f64)>, url: &str) -> f64 {
    plays.filter(|(u, r)| u == url && r.is_finite()).map_or(ENOUGH, |(_, r)| (r * HEADROOM).clamp(ENOUGH, ENOUGH_MAX))
}

/// Connections for a host that gives `alone` bytes per second on each.
fn conns(alone: f64, enough: f64) -> usize {
    ((enough / alone.max(1.0)).ceil() as usize).clamp(2, CONNS)
}

/// Ends when mpv closes the connection: it does at every seek, and nothing
/// is written (so nothing would fail) while the server is waited for. mpv
/// sends nothing before the answer is over.
async fn left(s: &TcpStream) {
    let mut b = [0u8; 1];
    loop {
        if s.readable().await.is_err() { return }
        match s.try_read(&mut b) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            _ => return,
        }
    }
}

/// The stream being opened, with its own headers (`None`: a local file).
static OPENING: Mutex<Option<HttpCtx>> = Mutex::new(None);

pub fn opening(ctx: Option<HttpCtx>) {
    *OPENING.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = ctx;
}

/// Files whose server gave exact ranges, both near and far, to the bridge's
/// own HTTP client in this run: the only ones read through the bridge.
static RANGED: Mutex<VecDeque<(String, u64)>> = Mutex::new(VecDeque::new());

pub fn note_ranged(url: &str, size: u64) {
    if size < MIN_FILE { return }
    let url = normalize_url(url).into_owned();
    let mut g = RANGED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    g.retain(|(u, _)| *u != url);
    if g.len() >= 128 { g.pop_front(); }
    g.push_back((url, size));
}

/// The bridge address mpv should read `path` from, if it is the stream being
/// opened and may be read over several connections.
pub fn address(path: &str) -> Option<String> {
    if crate::services::video::ab("net.boost") == Some("off") { return None }
    let ctx = OPENING.lock().ok()?.clone().filter(|c| normalize_url(&c.url) == normalize_url(path))?;
    let url = normalize_url(path).into_owned();
    if !RANGED.lock().ok()?.iter().any(|(u, _)| *u == url) || crate::services::stream_caps::file_options(path).is_some() { return None }
    register(HttpCtx { url, headers: ctx.headers })
}

fn register(ctx: HttpCtx) -> Option<String> {
    let b = super::bridge()?;
    let origin = ctx.header("origin").map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let tok = super::token()?;
    let local = super::local_url(b.port, &tok, 0, &ctx.url);
    let mut s = Session { tempo: None, boost: true, origin, headers: ctx.headers, urls: Vec::new(), index: HashMap::new() };
    s.add(&ctx.url)?;
    let mut t = b.table.lock().ok()?;
    // The file being replaced may still be read for a moment; older ones not.
    t.boosted.push(tok.clone());
    while t.boosted.len() > KEPT {
        let old = t.boosted.remove(0);
        t.sessions.remove(&old);
    }
    t.sessions.insert(tok, s);
    Some(local)
}

/// Where the file is asked for: the address the first answer came from, so a
/// redirect is not walked for every part. Credentials stay with their origin.
struct Up<'a> {
    url: &'a str,
    headers: &'a BTreeMap<String, String>,
    landed: Option<(String, BTreeMap<String, String>)>,
}

impl Up<'_> {
    fn target(&self) -> (String, BTreeMap<String, String>) {
        self.landed.clone().unwrap_or_else(|| (self.url.to_owned(), self.headers.clone()))
    }
}

fn landed(url: &str, headers: &BTreeMap<String, String>, at: &str) -> Option<(String, BTreeMap<String, String>)> {
    if at == url { return None }
    let same = super::super::origin(at) == super::super::origin(url);
    Some((at.to_owned(), headers.iter().filter(|(k, _)| same || !super::super::sensitive(k)).map(|(k, v)| (k.clone(), v.clone())).collect()))
}

/// Whether `r` is exactly `from..end` of a file of `size` bytes.
fn exact(r: &reqwest::Response, from: u64, end: u64, size: u64) -> bool {
    r.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && r.content_length().is_none_or(|n| n == end - from)
        && r.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(content_range) == Some((from, end - 1, Some(size)))
}

enum Piece {
    Data(Vec<u8>),
    /// Not served as asked: never tried again side by side.
    Refused,
    /// The network gave up.
    Lost,
}

/// What the connections of one file read share.
struct Race {
    room: AtomicUsize,
    /// Handed to mpv up to here.
    pos: AtomicU64,
    /// A fast connection is taking over (or none may).
    led: AtomicBool,
    end: u64,
    size: u64,
    enough: f64,
    lead: UnboundedSender<(reqwest::Response, u64)>,
}

/// Reads `at..end` into `tx`, continuing where a connection broke. A
/// connection that was fast asks for all the rest at once, from what mpv has.
async fn part(b: &'static Bridge, race: Arc<Race>, target: (String, BTreeMap<String, String>), mut at: u64, end: u64, tx: UnboundedSender<Piece>) {
    let (mut cuts, size, from) = (0, race.size, at);
    let mut t0 = None;
    loop {
        let asked = at;
        match timeout(STALL, fetch(b, &target.0, &target.1, false, Some(&format!("bytes={at}-{}", end - 1)))).await {
            Ok(Ok(mut r)) if exact(&r, at, end, size) => {
                let t = Instant::now();
                t0 = (at == from).then_some(t);
                while let Ok(Ok(Some(c))) = timeout(STALL, r.chunk()).await {
                    let n = c.len().min((end - at) as usize);
                    if n == 0 { break }
                    at += n as u64;
                    if tx.send(Piece::Data(c[..n].to_vec())).is_err() { return }
                }
            }
            // Busy, not refused: fewer at once, and again in a moment.
            Ok(Ok(r)) if cuts + 1 < MAX_CUTS && (r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS || r.status().is_server_error()) => {
                let _ = race.room.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n > 2).then(|| n - 1));
            }
            Ok(Ok(_)) => {
                let _ = tx.send(Piece::Refused);
                return;
            }
            _ => {}
        }
        if at >= end { break }
        if at - asked >= PROGRESS { cuts = 0 }
        cuts += 1;
        if cuts >= MAX_CUTS {
            let _ = tx.send(Piece::Lost);
            return;
        }
        tokio::time::sleep(Duration::from_millis(250) * cuts).await;
    }
    let Some(t) = t0.map(|t| t.elapsed().as_secs_f64()) else { return };
    let rate = (end - from) as f64 / t.max(0.001);
    if end - from < PART_MIN || rate < race.enough || race.led.swap(true, Ordering::Relaxed) { return }
    drop(tx);
    // The pool hands out the connection it got back last: this one, once its
    // answer is put away.
    tokio::time::sleep(Duration::from_millis(1)).await;
    let at = race.pos.load(Ordering::Relaxed);
    if race.end.saturating_sub(at) < MIN_LEFT { return }
    match timeout(STALL, fetch(b, &target.0, &target.1, false, Some(&format!("bytes={at}-{}", race.end - 1)))).await {
        Ok(Ok(r)) if exact(&r, at, race.end, size) => {
            let _ = race.lead.send((r, at));
        }
        _ => race.led.store(false, Ordering::Relaxed),
    }
}

enum Stop {
    /// A fast connection takes over: its answer stands at this position.
    Lead(reqwest::Response, u64),
    Done,
    /// mpv closed the connection.
    Gone,
    Refused,
    Lost,
    /// All parts handed over, and they came no faster than one connection.
    NoGain,
}

/// Hands on `pos..end` with up to [`conns`] connections. A running one
/// (`resp`, standing exactly at `pos`) gives the first part.
#[allow(clippy::too_many_arguments)]
async fn side_by_side(b: &'static Bridge, s: &mut TcpStream, up: &Up<'_>, resp: Option<reqwest::Response>, pos: &mut u64, end: u64, size: u64, alone: f64, may_lead: bool) -> Stop {
    let mut jobs = JoinSet::new();
    let mut queue: VecDeque<(u64, UnboundedReceiver<Piece>)> = VecDeque::new();
    // `race` keeps a sender: the receiver never ends.
    let (lead, mut leads) = unbounded_channel();
    let enough = enough(up.url);
    let conns = conns(alone, enough);
    let race = Arc::new(Race { room: AtomicUsize::new(conns), pos: AtomicU64::new(*pos), led: AtomicBool::new(!may_lead), end, size, enough, lead });
    let ask = |jobs: &mut JoinSet<()>, from: u64, to: u64| {
        let (tx, rx) = unbounded_channel();
        jobs.spawn(part(b, race.clone(), up.target(), from, to, tx));
        (to, rx)
    };
    let (from, t0) = (*pos, Instant::now());
    let mut blocked = Duration::ZERO;
    let mut next = if resp.is_some() { (*pos + PART_MIN).min(end) } else { *pos };
    let mut len = PART_MIN;
    let mut judged = false;
    let mut more = true;
    let first = next;
    while queue.len() + 1 < conns && next < end {
        let to = (next + len).min(end);
        queue.push_back(ask(&mut jobs, next, to));
        next = to;
        len = (len * 5 / 4).min(PART_MAX);
    }
    let mut resp = resp;
    while let Some(resp) = resp.as_mut().filter(|_| *pos < first) {
        let c = tokio::select! {
            c = timeout(STALL, resp.chunk()) => c,
            Some((r, at)) = leads.recv() => return Stop::Lead(r, at),
            () = left(s) => return Stop::Gone,
        };
        let Ok(Ok(Some(c))) = c else { break };
        let n = c.len().min((first - *pos) as usize);
        let w = Instant::now();
        if s.write_all(&c[..n]).await.is_err() { return Stop::Gone }
        blocked += w.elapsed();
        *pos += n as u64;
        race.pos.store(*pos, Ordering::Relaxed);
    }
    drop(resp);
    if *pos < first {
        // Only the running connection broke; the parts behind it are fine.
        queue.push_front(ask(&mut jobs, *pos, first));
    }
    loop {
        while jobs.try_join_next().is_some() {}
        while more && queue.len() < race.room.load(Ordering::Relaxed) && next < end {
            let to = (next + len).min(end);
            queue.push_back(ask(&mut jobs, next, to));
            next = to;
            len = (len * 5 / 4).min(PART_MAX);
        }
        let Some((to, mut rx)) = queue.pop_front() else {
            return if next >= end { Stop::Done } else { Stop::NoGain };
        };
        loop {
            let p = tokio::select! {
                p = rx.recv() => p,
                Some((r, at)) = leads.recv() => return Stop::Lead(r, at),
                () = left(s) => return Stop::Gone,
            };
            let Some(p) = p else { break };
            match p {
                Piece::Data(c) => {
                    let w = Instant::now();
                    if s.write_all(&c).await.is_err() { return Stop::Gone }
                    blocked += w.elapsed();
                    *pos += c.len() as u64;
                    race.pos.store(*pos, Ordering::Relaxed);
                }
                Piece::Refused => return Stop::Refused,
                Piece::Lost => return Stop::Lost,
            }
        }
        if *pos != to { return Stop::Lost }
        let net = t0.elapsed().saturating_sub(blocked).as_secs_f64();
        if !judged && net >= 4.0 {
            judged = true;
            let rate = (*pos - from) as f64 / net;
            more = rate >= alone * 1.25;
            tracing::info!(host = %host_of(up.url), alone_kbps = alone as u64 / 1000, kbps = rate as u64 / 1000, kept = more, "boost: several connections measured");
        }
    }
}

/// `c` without the bytes still to be skipped.
fn unread<'a>(c: &'a [u8], skip: &mut u64) -> &'a [u8] {
    let n = c.len().min(usize::try_from(*skip).unwrap_or(usize::MAX));
    *skip -= n as u64;
    &c[n..]
}

/// Hands on the rest of a `200`/`206` body: `resp` stands at `pos`, the
/// answer ends before `end`, the file has `size` bytes. `true`: sent whole.
pub(super) async fn body(b: &'static Bridge, s: &mut TcpStream, url: &str, headers: &BTreeMap<String, String>, resp: reqwest::Response, mut pos: u64, end: u64, size: u64) -> bool {
    let mut up = Up { url, headers, landed: landed(url, headers, resp.url().as_str()) };
    let mut resp = Some(resp);
    let (mut cuts, mut cut_at) = (0u32, pos);
    let (mut busy, mut got) = (Duration::ZERO, 0u64);
    // Bytes of the running answer mpv already has; where the last fast
    // connection took over.
    let (mut skip, mut false_leads, mut led_at) = (0u64, 0u32, None::<u64>);
    // Side by side was refused: from the landed address, from the given one.
    let (mut refused, mut single) = (false, false);
    while pos < end {
        let Some(r) = resp.as_mut() else {
            // Continue on one new connection, from the address as given.
            if pos >= cut_at + PART_MIN { cuts = 0 }
            (cuts, cut_at) = (cuts + 1, pos);
            if cuts > MAX_CUTS {
                tracing::info!(host = %host_of(url), "boost: the server gave up");
                return false;
            }
            let range = format!("bytes={pos}-{}", end - 1);
            let again = async {
                if cuts > 1 { tokio::time::sleep(Duration::from_millis(400) * cuts).await; }
                timeout(STALL * 2, fetch(b, url, headers, false, Some(&range))).await
            };
            up.landed = None;
            let answer = tokio::select! {
                a = again => a,
                () = left(s) => return false,
            };
            if let Ok(Ok(r)) = answer {
                if exact(&r, pos, end, size) {
                    up.landed = landed(url, headers, r.url().as_str());
                    resp = Some(r);
                    // One connection is served where several were not.
                    if std::mem::take(&mut single) { note_host(url, Host::Single); }
                }
            }
            (busy, got, skip) = (Duration::ZERO, 0, 0);
            continue;
        };
        let t = Instant::now();
        let c = tokio::select! {
            c = timeout(STALL * 2, r.chunk()) => c,
            () = left(s) => return false,
        };
        busy += t.elapsed();
        let Ok(Ok(Some(c))) = c else {
            resp = None;
            continue;
        };
        got += c.len() as u64;
        let c = unread(&c, &mut skip);
        let n = c.len().min((end - pos) as usize);
        if s.write_all(&c[..n]).await.is_err() { return false }
        pos += n as u64;
        if end - pos < MIN_LEFT { continue }
        let rate = got as f64 / busy.as_secs_f64().max(0.001);
        let judge = match host(url) {
            Some(Host::Single) => continue,
            Some(Host::Slow) => JUDGE_KNOWN,
            None => JUDGE,
        };
        if busy < judge || (got < JUDGE_BYTES && busy < judge * 2) { continue }
        (busy, got) = (Duration::ZERO, 0);
        let enough = enough(url);
        if rate >= enough { continue }
        match led_at.take() {
            Some(at) if pos - at < GOOD_LEAD => false_leads += 1,
            Some(_) => false_leads = 0,
            None => {}
        }
        tracing::info!(host = %host_of(url), alone_kbps = rate as u64 / 1000, conns = conns(rate, enough), "boost: one connection is slow, reading side by side");
        note_host(url, Host::Slow);
        // A connection that took over may still be behind `pos`: what it
        // sends next is not what mpv needs next.
        let running = resp.take().filter(|_| skip == 0);
        skip = 0;
        let before = pos;
        let how = side_by_side(b, s, &up, running, &mut pos, end, size, rate, false_leads < MAX_FALSE_LEADS).await;
        // An address that served for a while has only run out.
        if pos - before > PART_MAX * CONNS as u64 { refused = false; }
        match how {
            Stop::Done => return pos == end,
            Stop::Gone => return false,
            Stop::Lead(r, at) => {
                tracing::info!(host = %host_of(url), handed_kb = (pos - before) / 1000, "boost: a fast connection takes over");
                (resp, skip, led_at) = (Some(r), pos - at, Some(pos));
            }
            // The landed address may have run out: once more from the given one.
            Stop::Refused if up.landed.is_some() && !refused => refused = true,
            Stop::Refused => {
                tracing::info!(host = %host_of(url), "boost: side-by-side requests refused, one connection again");
                single = true;
            }
            Stop::NoGain => note_host(url, Host::Single),
            Stop::Lost => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        /// So many bytes per second on each connection.
        PerConnection(u64),
        /// The same, kept to the byte: no rounding of short sleeps.
        Paced(u64),
        /// So many for all connections together.
        Line(u64),
        /// Per connection, and a second connection at once is refused.
        OneOnly(u64),
        /// Per connection, but every fifth connection is fast.
        Luck(u64),
        /// Answers start fast and go on slowly, a long one comes late: every
        /// connection that takes over proves slow, with bytes left to skip.
        Burst(u64),
        /// The first connection slow and whole, every other gives 32 KiB
        /// and hangs up.
        Crumbs,
        /// Every answer at random: how late, how fast, whether it slows down
        /// or breaks (seed).
        Wild(u32),
        /// Per connection, each closed after so many bytes of a body.
        Cut(u64, usize),
    }

    #[derive(Default)]
    struct Seen {
        open: AtomicUsize,
        most: AtomicUsize,
        requests: AtomicUsize,
    }

    fn bytes(n: usize) -> Arc<Vec<u8>> {
        let mut x = 0x9E37_79B9u32;
        Arc::new((0..n).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect())
    }

    async fn upstream(data: Arc<Vec<u8>>, kind: Kind) -> (String, Arc<Seen>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen: Arc<Seen> = Arc::default();
        let line = Arc::new(tokio::sync::Mutex::new(()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut nth = 0;
            while let Ok((mut c, _)) = l.accept().await {
                nth += 1;
                let (data, seen, line) = (data.clone(), log.clone(), line.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut b = [0u8; 2048];
                    loop {
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(n) = c.read(&mut b).await else { return };
                            if n == 0 { return }
                            buf.extend_from_slice(&b[..n]);
                        }
                        let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                        buf.clear();
                        assert!(head.contains("referer: https://site.example/"), "the stream's own headers: {head}");
                        let range = head.split("range: bytes=").nth(1).and_then(|r| r.split("\r\n").next()).unwrap_or("0-").to_owned();
                        let (a, z) = range.split_once('-').unwrap();
                        let a: usize = a.parse().unwrap();
                        let z = z.parse::<usize>().map_or(data.len(), |z| z + 1).min(data.len());
                        seen.requests.fetch_add(1, Ordering::SeqCst);
                        let now = seen.open.fetch_add(1, Ordering::SeqCst) + 1;
                        seen.most.fetch_max(now, Ordering::SeqCst);
                        let done = |s: &Seen| { s.open.fetch_sub(1, Ordering::SeqCst); };
                        if matches!(kind, Kind::OneOnly(_)) && now > 1 {
                            done(&seen);
                            if c.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n").await.is_err() { return }
                            continue;
                        }
                        if matches!(kind, Kind::Burst(_)) && z == data.len() { tokio::time::sleep(Duration::from_millis(800)).await; }
                        let kind = match kind {
                            Kind::Wild(seed) => {
                                let mut x = seed ^ (a as u32).wrapping_mul(0x9E37_79B9) ^ (seen.requests.load(Ordering::SeqCst) as u32) << 7;
                                let mut roll = |n: u32| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x % n };
                                tokio::time::sleep(Duration::from_millis(u64::from(roll(5) * 150))).await;
                                match roll(6) {
                                    0 => Kind::PerConnection(400_000_000),
                                    1 | 2 => Kind::Burst(1_500_000),
                                    3 => Kind::Cut(20_000_000, 100_000 + roll(900_000) as usize),
                                    _ => Kind::PerConnection(1_500_000),
                                }
                            }
                            Kind::Crumbs if nth == 1 => Kind::PerConnection(1_500_000),
                            Kind::Crumbs => Kind::Cut(20_000_000, 1),
                            k => k,
                        };
                        let h = format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{}/{}\r\nAccept-Ranges: bytes\r\n\r\n", z - a, z - 1, data.len());
                        if c.write_all(h.as_bytes()).await.is_err() { done(&seen); return }
                        let mut at = a;
                        let begun = Instant::now();
                        while at < z {
                            let n = (z - at).min(32 * 1024);
                            let rate = match kind { Kind::Luck(_) if nth % 5 == 0 => 400_000_000, Kind::Burst(_) if at - a < 640 * 1024 => 400_000_000, Kind::Burst(r) | Kind::Luck(r) | Kind::PerConnection(r) | Kind::Paced(r) | Kind::Line(r) | Kind::OneOnly(r) | Kind::Cut(r, _) => r, Kind::Wild(_) | Kind::Crumbs => unreachable!() };
                            let pause = Duration::from_secs_f64(n as f64 / rate as f64);
                            if let Kind::Line(_) = kind {
                                let _g = line.lock().await;
                                tokio::time::sleep(pause).await;
                            } else if let Kind::Paced(_) = kind {
                                tokio::time::sleep_until((begun + Duration::from_secs_f64((at - a + n) as f64 / rate as f64)).into()).await;
                            } else if rate < 100_000_000 {
                                tokio::time::sleep(pause).await;
                            }
                            if c.write_all(&data[at..at + n]).await.is_err() { done(&seen); return }
                            at += n;
                            if matches!(kind, Kind::Cut(_, max) if at - a >= max && at < z) { done(&seen); return }
                        }
                        done(&seen);
                    }
                });
            }
        });
        (format!("http://127.0.0.1:{port}/film.mkv"), seen)
    }

    fn local(url: &str) -> String {
        register(HttpCtx::from_pairs(url, [("Referer".to_owned(), "https://site.example/".to_owned())], None)).expect("bridge")
    }

    /// Reads `from..` through the bridge; stops after `upto` bytes.
    async fn read(local: &str, from: usize, upto: usize) -> Vec<u8> {
        let rest = local.strip_prefix("http://").unwrap();
        let (addr, path) = rest.split_once('/').unwrap();
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(format!("GET /{path} HTTP/1.1\r\nHost: {addr}\r\nRange: bytes={from}-\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let mut b = vec![0u8; 64 * 1024];
        let mut head = None;
        loop {
            let n = c.read(&mut b).await.unwrap_or(0);
            if n == 0 { break }
            out.extend_from_slice(&b[..n]);
            if head.is_none() {
                head = out.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
            }
            if head.is_some_and(|h| out.len() - h >= upto) { break }
        }
        let h = head.expect("an answer");
        assert!(out.starts_with(b"HTTP/1.1 206"), "{}", String::from_utf8_lossy(&out[..h]));
        out.split_off(h)
    }

    const MIB: usize = 1024 * 1024;

    /// The case it is for: every byte in order, several times faster.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_slow_per_connection_is_read_side_by_side() {
        let data = bytes(12 * MIB);
        let (url, seen) = upstream(data.clone(), Kind::PerConnection(1_000_000)).await;
        let l = local(&url);
        let t = Instant::now();
        let got = read(&l, 5, usize::MAX).await;
        let s = t.elapsed().as_secs_f64();
        assert!(got == data[5..], "the file's own bytes in order ({} of {})", got.len(), data.len() - 5);
        assert!(s < 7.0, "12 MiB at 1 MB/s per connection took {s:.1} s");
        // One more for the moment the server takes to see the first one closed.
        assert!((CONNS..=CONNS + 1).contains(&seen.most.load(Ordering::SeqCst)));
        assert_eq!(host(&url), Some(Host::Slow));
        // mpv drops the connection at a seek: nothing is asked for after it.
        drop(read(&l, 0, MIB).await);
        tokio::time::sleep(Duration::from_millis(900)).await;
        let after = seen.requests.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(seen.requests.load(Ordering::SeqCst), after, "requests went on after mpv left");
        assert_eq!(seen.open.load(Ordering::SeqCst), 0, "connections stayed busy after mpv left");
    }

    #[test]
    fn bytes_mpv_has_are_skipped_across_chunks() {
        let mut skip = 10;
        let out: Vec<u8> = (0..24u8).collect::<Vec<_>>().chunks(4).flat_map(|c| unread(c, &mut skip).to_vec()).collect();
        assert_eq!((out, skip), ((10..24).collect(), 0));
    }

    /// A bad connection to a fast host: a good one is found and keeps the
    /// file; what was read of the parts before is not handed over twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fast_connection_takes_over_from_a_slow_one() {
        let data = bytes(40 * MIB);
        let (url, seen) = upstream(data.clone(), Kind::Luck(800_000)).await;
        let t = Instant::now();
        let got = read(&local(&url), 3, usize::MAX).await;
        let s = t.elapsed().as_secs_f64();
        assert!(got == data[3..], "the file's own bytes in order ({} of {})", got.len(), data.len() - 3);
        assert!(s < 4.0, "40 MiB took {s:.1} s");
        assert!(seen.requests.load(Ordering::SeqCst) <= 2 * CONNS + 2, "{} requests", seen.requests.load(Ordering::SeqCst));
    }

    /// Connections that take over and prove slow at once: still the file's
    /// own bytes, and after a few of them the parts go on side by side.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_false_lead_never_shifts_the_file() {
        let data = bytes(40 * MIB);
        let (url, _) = upstream(data.clone(), Kind::Burst(900_000)).await;
        let got = read(&local(&url), 0, usize::MAX).await;
        let same = got.iter().zip(data.iter()).take_while(|(a, b)| a == b).count();
        assert_eq!((got.len(), same), (data.len(), data.len()), "bytes, and how many of them in place");
    }

    /// A server that gives a few bytes and hangs up is not asked for ever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_server_that_gives_crumbs_is_given_up() {
        let data = bytes(24 * MIB);
        let (url, seen) = upstream(data.clone(), Kind::Crumbs).await;
        let got = read(&local(&url), 0, usize::MAX).await;
        assert!(got.len() < data.len() && got[..] == data[..got.len()]);
        let n = seen.requests.load(Ordering::SeqCst);
        println!("{n} requests, {} bytes", got.len());
        assert!(n < 80, "{n} requests");
    }

    /// Whatever the server does, mpv gets the file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_erratic_server_still_gives_the_file() {
        let data = bytes(24 * MIB);
        let mut jobs = JoinSet::new();
        for seed in 1..=12u32 {
            let data = data.clone();
            jobs.spawn(async move {
                let (url, _) = upstream(data.clone(), Kind::Wild(seed * 7919)).await;
                let from = seed as usize * 65_537;
                let got = read(&local(&url), from, usize::MAX).await;
                let same = got.iter().zip(data[from..].iter()).take_while(|(a, b)| a == b).count();
                assert_eq!(same, got.len(), "seed {seed}: bytes in place");
                got.len() == data.len() - from
            });
        }
        let whole = jobs.join_all().await.into_iter().filter(|w| *w).count();
        assert!(whole >= 11, "{whole} of 12 files came whole");
    }

    /// A fast host is read as ever: one request, one connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fast_host_keeps_its_one_connection() {
        let data = bytes(24 * MIB);
        let (url, seen) = upstream(data.clone(), Kind::PerConnection(400_000_000)).await;
        assert!(read(&local(&url), 0, usize::MAX).await == data[..]);
        assert_eq!(seen.requests.load(Ordering::SeqCst), 1);
        assert_eq!(host(&url), None);
    }

    /// A connection good enough for most films starves an 88 Mbit/s remux: once
    /// the file's own rate is known, more of them are used.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_heavy_file_asks_more_of_its_connection() {
        const EACH: u64 = 9_000_000;
        const PLAYS: f64 = 11e6;
        let data = bytes(40 * MIB);
        let mut took = Vec::new();
        for known in [false, true] {
            let (url, seen) = upstream(data.clone(), Kind::Paced(EACH)).await;
            if known { plays_at(&url, PLAYS); }
            let t = Instant::now();
            assert!(read(&local(&url), 0, usize::MAX).await == data[..]);
            let rate = data.len() as f64 / t.elapsed().as_secs_f64();
            println!("known {known}: {:.1} MB/s, {} connections", rate / 1e6, seen.most.load(Ordering::SeqCst));
            assert_eq!(seen.most.load(Ordering::SeqCst) > 1, known);
            took.push(rate);
        }
        assert!(took[0] < PLAYS && took[1] > PLAYS * 1.2, "{took:?}");
    }

    #[test]
    fn only_a_heavy_file_raises_the_bar() {
        let url = "https://rate.example/a.mkv";
        for (mbit, want) in [(8.0, 8e6), (40.0, 8e6), (88.0, 16.5e6), (400.0, 32e6), (f64::NAN, 8e6)] {
            assert_eq!(super::enough_for(Some(&(url.to_owned(), mbit * 1e6 / 8.0)), url), want, "{mbit}");
        }
        assert_eq!(super::enough_for(Some(&("https://rate.example/b.mkv".to_owned(), 30e6)), url), 8e6, "another file's");
    }

    /// More connections on a slow line gain nothing: back to one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_line_goes_back_to_one_connection() {
        let data = bytes(14 * MIB);
        let (url, _) = upstream(data.clone(), Kind::Line(1_500_000)).await;
        assert!(read(&local(&url), 0, usize::MAX).await == data[..]);
        assert_eq!(host(&url), Some(Host::Single));
    }

    /// A host that allows one connection still gives the whole file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_that_refuses_more_connections_is_read_over_one() {
        let data = bytes(6 * MIB);
        let (url, _) = upstream(data.clone(), Kind::OneOnly(2_000_000)).await;
        assert!(read(&local(&url), 0, usize::MAX).await == data[..]);
        assert_eq!(host(&url), Some(Host::Single));
    }

    /// Connections that break in the middle are continued where they stopped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broken_connections_are_continued() {
        let data = bytes(8 * MIB);
        let (url, _) = upstream(data.clone(), Kind::Cut(1_500_000, 700_000)).await;
        assert!(read(&local(&url), 0, usize::MAX).await == data[..]);
        note_host(&url, Host::Single);
        assert!(read(&local(&url), 6 * MIB, usize::MAX).await == data[6 * MIB..], "over one connection too");
    }

    /// Only the stream being opened, seen to serve ranges, is redirected here;
    /// the player keeps at most this and the previous one.
    #[test]
    fn only_a_probed_open_stream_is_read_through_the_bridge() {
        let url = "https://boost.example/a film.mkv";
        opening(Some(HttpCtx::from_pairs(url, [], None)));
        assert_eq!(address(url), None, "never probed");
        note_ranged(url, 1 << 20);
        assert_eq!(address(url), None, "small");
        note_ranged(url, 8 << 30);
        let first = address("https://boost.example/a%20film.mkv").expect("as mpv names it");
        assert!(super::super::owns(&first));
        assert_eq!(address("https://boost.example/other.mkv"), None);
        opening(None);
        assert_eq!(address(url), None, "a local file is open");
    }
}
