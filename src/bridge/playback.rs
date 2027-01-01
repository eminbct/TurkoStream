//! Core playback: play/pause, seek, volume, speed, mute, A-B loop, screenshot,
//! chapters, and the sleep timer — plus the helpers the keyboard handler reuses.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::error::LogErr;
use crate::mpv::player::MpvPlayer;
use crate::services::playback::PlaybackService;
use crate::services::stream_caps::{self, Seek, Target};
use crate::state::{self, AppState, MpvState};
use crate::{ChapterRow, MainWindow, Shell};

/// Random-access ability of the open file (`stream_caps::Seek`): 0 full,
/// 2 buffer only. Set on every file load.
static SEEK_CAP: AtomicU8 = AtomicU8::new(0);

/// What is read ahead at most, restored before every load. With it a stream up
/// to 27 Mbit/s holds the whole [`READAHEAD_S`].
pub(crate) const FORWARD_BUFFER: u64 = 384 << 20;
const FORWARD_BUFFER_MAX: u64 = 1 << 30;
/// mpv `demuxer-readahead-secs`.
pub(crate) const READAHEAD_S: &str = "120";

/// Bytes to read ahead of a network file that plays `rate` bytes per second:
/// the same time as of a lighter one, as far as memory goes round (at most a
/// sixteenth of it, and a quarter of what is free). `ram`: total, free.
fn forward_buffer(rate: f64, ram: (u64, u64)) -> u64 {
    let want = (rate * READAHEAD_S.parse().unwrap_or(120.0)) as u64;
    want.min(FORWARD_BUFFER_MAX).min(ram.0 / 16).min(ram.1 / 4).max(FORWARD_BUFFER)
}

/// Total and free memory; nothing known: none.
fn memory() -> (u64, u64) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `m` is a valid MEMORYSTATUSEX with its length set.
    if unsafe { GlobalMemoryStatusEx(&raw mut m) }.is_err() { return (0, 0) }
    (m.ullTotalPhys, m.ullAvailPhys)
}

/// The file's own rate decides how much is read ahead and how fast its
/// connection has to be.
fn fit_to_rate(mpv: &MpvPlayer, path: &str, dur: f64) {
    let size = mpv.get::<i64>("file-size").unwrap_or(0);
    if size <= 0 || !dur.is_finite() || dur < 60.0 { return }
    let rate = size as f64 / dur;
    crate::services::fusion::loopback::boost::plays_at(path, rate);
    let bytes = forward_buffer(rate, memory());
    if bytes > FORWARD_BUFFER {
        tracing::info!(mbit = (rate * 8e-6) as u64, buffer_mb = bytes >> 20, "stream: more read ahead of a heavy file");
        let _ = mpv.set::<&str>("demuxer-max-bytes", &bytes.to_string());
    }
}

/// mpv's own default back buffer, restored before every load.
pub(crate) const BACK_BUFFER_DEFAULT: &str = "50MiB";
/// Back buffer for a stream the server serves only from the start: what has
/// been played stays reachable (about 55 min of a 2.5 GB 3 h film, 90 s of a
/// 4K remux). Memory, not disk: mpv's disk cache file only grows.
const BACK_BUFFER_CACHE_ONLY: &str = "768MiB";
/// The played part a subtitle sync listens to on a line without spare
/// bandwidth, only while it does.
const BACK_BUFFER_LISTEN: i64 = 160 << 20;

/// Keeps more of the played part while it lives, then puts the old limit back.
pub(crate) struct KeepPlayed(Arc<MpvPlayer>, Option<i64>);

impl KeepPlayed {
    pub(crate) fn start(mpv: &Arc<MpvPlayer>) -> Self {
        let old = mpv.get::<i64>("demuxer-max-back-bytes").ok().filter(|n| *n < BACK_BUFFER_LISTEN);
        if old.is_some() {
            let _ = mpv.set("demuxer-max-back-bytes", BACK_BUFFER_LISTEN);
        }
        Self(mpv.clone(), old)
    }
}

impl Drop for KeepPlayed {
    fn drop(&mut self) {
        let ours = self.0.get::<i64>("demuxer-max-back-bytes").is_ok_and(|n| n == BACK_BUFFER_LISTEN);
        if let Some(old) = self.1.filter(|_| ours) {
            let _ = self.0.set("demuxer-max-back-bytes", old);
        }
    }
}

pub(crate) fn seek_cap() -> Seek {
    match SEEK_CAP.load(Ordering::Relaxed) {
        0 => Seek::Full,
        _ => Seek::CacheOnly,
    }
}

/// A short message where the user is looking: the player's own toast while
/// a file is open (the shell, which owns `Shell.toast`, is hidden then).
pub(crate) fn notify(ui: &MainWindow, text: impl Into<slint::SharedString>) {
    let text = text.into();
    if ui.get_has_file() {
        ui.set_toast(text);
    } else {
        ui.global::<Shell>().set_toast(text);
    }
}

static LEARNED_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The open file's seek ability, re-read while it is still marked buffer-only:
/// at `FILE_LOADED` an HLS/demuxer may not yet report full seekability (or the
/// read failed), and a lock taken then refused every later skip (5.2). Only
/// ever upgrades, so a stream that served one range keeps its limit.
pub(crate) fn refresh_cap(mpv: &MpvPlayer) -> Seek {
    let cap = seek_cap();
    if cap == Seek::CacheOnly && cap_of(mpv) == Seek::Full {
        SEEK_CAP.store(0, Ordering::Relaxed);
        LEARNED_FULL.store(true, Ordering::Release);
        tracing::info!("stream seek ability: now full");
        return Seek::Full;
    }
    cap
}

/// What the loaded file can do, from mpv's own flags.
pub(crate) fn cap_of(mpv: &MpvPlayer) -> Seek {
    let yes = |p: &str| mpv.get::<bool>(p).unwrap_or(false);
    Seek::from_mpv(yes("seekable"), yes("partially-seekable"))
}

/// A resume asked for and what came of it, three facts kept apart:
/// `issued` is where the seek was planned to go (`None` = the stream could
/// not be sent there), `accepted` whether mpv took that command, `reached`
/// the position mpv reported once playback restarted. Requested is never
/// taken for reached, nor a sent command for an accepted one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Resume {
    pub entry: i64,
    pub requested: f64,
    pub issued: Option<f64>,
    pub accepted: bool,
    pub reached: Option<f64>,
}

static RESUME: std::sync::Mutex<Option<Resume>> = std::sync::Mutex::new(None);

fn resume_slot() -> std::sync::MutexGuard<'static, Option<Resume>> {
    RESUME.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How recent a terminal transport fault must be to override a near-end EOF
/// (e.g. a seek/resume rejection that snapped `time-pos` to `duration`).
pub(crate) const RECENT_FAULT_WINDOW: Duration = Duration::from_secs(20);
/// How long a seek/resume intent remains active for EOF snap classification.
const SEEK_INTENT_WINDOW: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq)]
struct SeekIntent {
    entry: i64,
    from: f64,
    target: f64,
    at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LastGood {
    entry: i64,
    pos: f64,
    dur: f64,
    at: Instant,
}

/// Verdict of an `eof-reached` signal for the open file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum EofOutcome {
    /// Playback legitimately reached the end of the file.
    Natural,
    /// Premature or transport/seek-induced EOF; recover or fail over at
    /// `recovery_pos` instead of marking the episode completed.
    Faulty { recovery_pos: f64, reason: &'static str },
}

#[derive(Default)]
struct PlayState {
    entry_dur: Option<(i64, f64)>,
    last_good: Option<LastGood>,
    last_seek: Option<SeekIntent>,
    /// Preserved recovery position once a faulty EOF has been diagnosed for an
    /// entry, so parked `time-pos == duration` never leaks into history or
    /// failover.
    faulty_eof: Option<(i64, f64)>,
}

static PLAY_STATE: std::sync::Mutex<PlayState> = std::sync::Mutex::new(PlayState {
    entry_dur: None,
    last_good: None,
    last_seek: None,
    faulty_eof: None,
});

fn play_state() -> std::sync::MutexGuard<'static, PlayState> {
    PLAY_STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl PlayState {
    fn purge_other(&mut self, entry: i64) {
        if self.entry_dur.is_some_and(|(e, _)| e != entry) {
            self.entry_dur = None;
        }
        if self.last_good.is_some_and(|g| g.entry != entry) {
            self.last_good = None;
        }
        if self.last_seek.is_some_and(|s| s.entry != entry) {
            self.last_seek = None;
        }
        if self.faulty_eof.is_some_and(|(e, _)| e != entry) {
            self.faulty_eof = None;
        }
    }

    fn note_duration(&mut self, entry: i64, dur: f64) {
        self.purge_other(entry);
        if dur.is_finite() && dur > 0.0 {
            self.entry_dur = Some((entry, dur));
        }
    }

    fn note_seek(&mut self, entry: i64, from: f64, target: f64, now: Instant) {
        self.purge_other(entry);
        if target.is_finite() && target >= 0.0 {
            self.last_seek = Some(SeekIntent { entry, from: from.max(0.0), target, at: now });
            self.faulty_eof = None;
        }
    }

    /// Records a `time-pos` update. Returns `false` when `t` looks like an
    /// unrequested snap straight to `duration` (e.g. a failed seek/resume that
    /// hit EOF), so neither `last_good` nor SmartSkip is poisoned by it.
    fn note_time(&mut self, entry: i64, t: f64, dur_hint: f64, now: Instant) -> bool {
        self.purge_other(entry);
        if !t.is_finite() || t < 0.0 {
            return true;
        }
        let dur = self.entry_dur.filter(|(e, _)| *e == entry).map(|(_, d)| d).filter(|d| *d > 0.0).unwrap_or_else(|| if dur_hint.is_finite() && dur_hint > 0.0 { dur_hint } else { 0.0 });
        if self.faulty_eof.is_some_and(|(e, _)| e == entry) {
            if dur > 0.0 && t < dur - 15.0 {
                self.faulty_eof = None;
            } else {
                return false;
            }
        }
        let near_end = dur > 0.0 && t >= dur - 1.0;
        if near_end {
            let recent_seek = self.last_seek.filter(|s| s.entry == entry && now.saturating_duration_since(s.at) <= SEEK_INTENT_WINDOW);
            let smooth = self.last_good.is_some_and(|g| g.entry == entry && t >= g.pos && t - g.pos <= 30.0);
            let intended_end = recent_seek.is_some_and(|s| s.target >= dur - 15.0);
            let short_clip = dur <= 30.0 && !recent_seek.is_some_and(|s| s.target < dur - 15.0);
            if !(smooth || intended_end || short_clip) {
                return false;
            }
        }
        self.last_good = Some(LastGood { entry, pos: t, dur, at: now });
        true
    }

    fn watched_pos(&self, entry: i64, raw_pos: f64, dur: f64, now: Instant) -> f64 {
        if let Some((fe, rec)) = self.faulty_eof.filter(|(e, _)| *e == entry) {
            let _ = fe;
            return rec;
        }
        if dur > 0.0 && raw_pos >= dur - 1.0 {
            let good = self.last_good.filter(|g| g.entry == entry);
            let seek = self.last_seek.filter(|s| s.entry == entry && now.saturating_duration_since(s.at) <= SEEK_INTENT_WINDOW);
            let intentional_end = seek.is_some_and(|s| s.target >= dur - 15.0);
            if !intentional_end {
                if let Some(g) = good.filter(|g| g.pos < dur - 30.0 && g.pos / dur < 0.9) {
                    return g.pos;
                }
                if let Some(s) = seek.filter(|s| s.target < dur - 15.0) {
                    if good.is_none_or(|g| g.pos < dur - 15.0) {
                        return s.target.clamp(0.0, (dur - 1.0).max(0.0));
                    }
                }
                if good.is_none() && dur > 30.0 {
                    return 0.0;
                }
            }
        }
        raw_pos
    }

    fn recovery_pos(&self, entry: i64, raw_pos: f64, dur: f64, resume: Option<Resume>, now: Instant) -> f64 {
        if let Some((_, rec)) = self.faulty_eof.filter(|(e, _)| *e == entry) {
            return rec;
        }
        let safe = self.watched_pos(entry, raw_pos, dur, now);
        if let Some(r) = resume.filter(|r| r.entry == entry) {
            if unreached_for(&r, dur) && (safe < r.requested || (dur > 0.0 && raw_pos >= dur - 1.0 && r.requested < dur - 15.0)) {
                return r.requested;
            }
        }
        if dur > 0.0 && raw_pos >= dur - 1.0 {
            if let Some(s) = self.last_seek.filter(|s| s.entry == entry && now.saturating_duration_since(s.at) <= SEEK_INTENT_WINDOW && s.target < dur - 15.0) {
                return s.target.clamp(0.0, (dur - 1.0).max(0.0));
            }
        }
        safe
    }

    fn classify_eof(
        &mut self,
        entry: i64,
        pos: f64,
        dur: f64,
        resume: Option<Resume>,
        recent_fault: Option<stream_caps::Fault>,
        any_fault: Option<stream_caps::Fault>,
        now: Instant,
    ) -> EofOutcome {
        self.purge_other(entry);
        if let Some((_, rec)) = self.faulty_eof.filter(|(e, _)| *e == entry) {
            return EofOutcome::Faulty { recovery_pos: rec, reason: "repeated_faulty_eof" };
        }
        let early = dur > 0.0 && pos < dur - 15.0 && pos / dur < 0.9;
        let res = resume.filter(|r| r.entry == entry);
        let seek = self.last_seek.filter(|s| s.entry == entry && now.saturating_duration_since(s.at) <= SEEK_INTENT_WINDOW);
        let good = self.last_good.filter(|g| g.entry == entry);
        let clamp_dur = |x: f64| if dur > 0.0 { x.clamp(0.0, (dur - 1.0).max(0.0)) } else { x.max(0.0) };
        let intentional_end_seek = dur > 0.0 && seek.is_some_and(|s| s.target >= dur - 15.0);
        let good_near_end = dur > 0.0 && good.is_some_and(|g| g.pos >= dur - 15.0);

        let best_interior = || -> f64 {
            if let Some(s) = seek.filter(|s| dur <= 0.0 || s.target < dur - 15.0) {
                return clamp_dur(s.target);
            }
            if let Some(r) = res.filter(|r| dur <= 0.0 || r.requested < dur - 15.0) {
                if unreached_for(&r, dur) || good.is_none_or(|g| (g.pos - r.requested).abs() <= 15.0) {
                    return clamp_dur(r.requested);
                }
            }
            if let Some(g) = good.filter(|g| dur <= 0.0 || g.pos < dur - 15.0) {
                return g.pos;
            }
            if dur > 30.0 && good.is_none() {
                return 0.0;
            }
            pos
        };

        let verdict = if early {
            let rec = res.filter(|r| unreached_for(r, dur) && pos < r.requested).map_or(pos, |r| r.requested);
            let reason = if any_fault.is_some() { "early_eof_fault" } else { "early_eof" };
            EofOutcome::Faulty { recovery_pos: rec, reason }
        } else if recent_fault.is_some() {
            EofOutcome::Faulty { recovery_pos: best_interior(), reason: "transport_fault" }
        } else if dur > 0.0 && !good_near_end && seek.is_some_and(|s| s.target < dur - 15.0) {
            EofOutcome::Faulty { recovery_pos: clamp_dur(seek.unwrap().target), reason: "seek_snapped_to_eof" }
        } else if dur > 0.0
            && !intentional_end_seek
            && (good.is_some_and(|g| g.pos < dur - 30.0 && g.pos / dur < 0.9) || (good.is_none() && dur > 30.0))
        {
            EofOutcome::Faulty { recovery_pos: best_interior(), reason: "jump_to_eof" }
        } else {
            EofOutcome::Natural
        };

        if let EofOutcome::Faulty { recovery_pos, .. } = verdict {
            self.faulty_eof = Some((entry, recovery_pos));
        }
        verdict
    }
}

pub(crate) fn note_duration(entry: i64, dur: f64) {
    play_state().note_duration(entry, dur);
}

pub(crate) fn note_time(entry: i64, t: f64, dur_hint: f64) -> bool {
    play_state().note_time(entry, t, dur_hint, Instant::now())
}

pub(crate) fn watched_pos(raw_pos: f64, dur: f64) -> f64 {
    play_state().watched_pos(crate::mpv::events::current_entry(), raw_pos, dur, Instant::now())
}

pub(crate) fn recovery_pos(raw_pos: f64, dur: f64) -> f64 {
    let r = *resume_slot();
    play_state().recovery_pos(crate::mpv::events::current_entry(), raw_pos, dur, r, Instant::now())
}

pub(crate) fn classify_eof(
    entry: i64,
    pos: f64,
    dur: f64,
    recent_fault: Option<stream_caps::Fault>,
    any_fault: Option<stream_caps::Fault>,
) -> EofOutcome {
    let r = *resume_slot();
    play_state().classify_eof(entry, pos, dur, r, recent_fault, any_fault, Instant::now())
}

/// Resume of a freshly loaded file (mpv-events thread, at `FILE_LOADED`):
/// the same decision as a user's seek (`stream_caps::plan`). A stream the
/// server serves only from the start is not sent anywhere — no seek mpv
/// would drop or read through, and never `force-seekable`.
pub(crate) fn resume(mpv: &MpvPlayer, entry: i64, requested: f64) {
    let cap = cap_of(mpv);
    let ranges = stream_caps::ranges(&mpv.get_property_string("demuxer-cache-state").unwrap_or_default());
    let issued = match stream_caps::plan(cap, requested, 0.0, &ranges) {
        Target::Go(t) => Some(t),
        Target::Clamped(_) | Target::No => None,
    };
    let accepted = issued.is_some_and(|t| match mpv.command(&["seek", &t.to_string(), "absolute"]) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %crate::bridge::health::redact(&e.to_string()), "resume seek");
            false
        }
    });
    tracing::info!(entry, requested, ?issued, accepted, ?cap, "resume");
    *resume_slot() = Some(Resume { entry, requested, issued, accepted, reached: None });
    if accepted {
        if let Some(t) = issued {
            play_state().note_seek(entry, 0.0, t, Instant::now());
        }
    }
}

/// Playback restarted for `entry`: the first restart after a resume is where
/// it landed.
pub(crate) fn on_restart(mpv: &MpvPlayer, entry: i64) {
    let mut g = resume_slot();
    let Some(r) = g.as_mut().filter(|r| r.entry == entry && r.reached.is_none()) else { return };
    let Ok(at) = mpv.get::<f64>("time-pos") else { return };
    r.reached = Some(at);
    tracing::info!(entry, requested = r.requested, issued = ?r.issued, reached = at, "resume: reached");
}

/// The position that is the user's: `pos`, unless a resume of this file was
/// not reached (refused by a server without ranges, or still on its way) and
/// the playhead is behind it — then the requested one stays, so neither the
/// history nor a failover forgets it. A seek of the user's own ends that.
#[cfg(test)]
fn unreached(r: &Resume) -> bool {
    unreached_for(r, 0.0)
}

fn unreached_for(r: &Resume, dur: f64) -> bool {
    match (r.issued, r.accepted, r.reached) {
        (None, _, _) | (_, false, _) | (Some(_), true, None) => true,
        (Some(_), true, Some(at)) => at < r.requested - 10.0 || (dur > 0.0 && r.requested < dur - 15.0 && at >= dur - 1.0),
    }
}

/// Seconds of buffer the playing stream keeps ahead before a helper (seek-bar
/// preview worker, Audio Fusion and Visual Sync reads) may open a network read
/// of its own. Measured (OP05H, one host capped at 1.1 Mbit/s, a 0.75 Mbit/s
/// stream): helpers reading freely stalled playback 10 times (29.9 s of 45 s,
/// start 2.4 s); held back by this rule, no stall and the same start (0.45 s).
/// The entry level of the highest-priority helper (`Helper::Fusion`); lower
/// priorities need more (`Helper::levels`).
const HELPER_MIN_BUFFER_S: f64 = 10.0;

/// Who wants a remote read, highest priority first: the playing stream
/// itself always comes before all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Helper {
    /// The user's own Audio Fusion search (probe, PCM, reference reads).
    Fusion = 0,
    /// The seek-bar preview under the pointer.
    Thumb = 1,
    /// A background check (remote verification after a local lock).
    Verify = 2,
    /// Next-episode preload.
    Preload = 3,
}

impl Helper {
    /// Seconds buffered ahead to start (`enter`) and to stay open (`exit`):
    /// the gap is the hysteresis, so a buffer hovering at one level does not
    /// start and stop reads every sample.
    const fn levels(self) -> (f64, f64) {
        match self {
            Self::Fusion => (HELPER_MIN_BUFFER_S, 6.0),
            Self::Thumb => (12.0, 8.0),
            Self::Verify => (20.0, 14.0),
            Self::Preload => (30.0, 22.0),
        }
    }
}

/// What mpv says of the playing stream, read when a helper asks (never
/// polled). `speed`: bytes/s arriving (`cache-speed`), `rate`: bytes/s the
/// media consumes (`video-bitrate` + `audio-bitrate`; 0 = not known).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NetSample {
    pub network: bool,
    pub paused_for_cache: bool,
    pub idle: bool,
    pub cache_s: f64,
    pub speed: f64,
    pub rate: f64,
    /// Seconds on a monotonic clock.
    pub t: f64,
}

/// The playing stream's share of the network, kept apart from what helpers
/// may take: one budget for every remote helper read. Not a governor: only
/// asked when a helper wants to start (or continue) a read.
#[derive(Debug, Default)]
pub(crate) struct NetBudget {
    epoch: u64,
    open: [bool; 4],
    last: Option<(f64, f64)>,
}

/// The buffer falls faster than this (seconds of media per second): playback
/// drains it, the network does not keep up.
const DRAINING: f64 = -0.5;
/// Buffered seconds the seek-bar preview needs (no slope or hysteresis rule).
const THUMB_MIN_BUFFER_S: f64 = 6.0;
/// Buffered seconds a small subtitle text read needs.
const TEXT_MIN_BUFFER_S: f64 = 3.0;
/// Arriving at less than this many times the media's own rate is no spare
/// capacity for background work.
const SPARE: f64 = 1.25;

impl NetBudget {
    fn admit_epoch(&mut self, epoch: u64, s: &NetSample, who: Helper) -> bool {
        if self.epoch != epoch {
            *self = Self { epoch, ..Self::default() };
        }
        self.admit(s, who)
    }

    /// Whether `who` may start (or keep) a remote read now.
    pub(crate) fn admit(&mut self, s: &NetSample, who: Helper) -> bool {
        if !s.network {
            return true;
        }
        let slope = self.slope(s);
        let i = who as usize;
        if s.paused_for_cache {
            self.open = [false; 4];
            return false;
        }
        // The demuxer is not reading (buffer full or at its end): a speed of
        // zero then is no shortage.
        if s.idle {
            self.open[i] = true;
            return true;
        }
        // The preview is one short ranged read per hover: a momentary slope dip
        // (HLS segment gaps, a fresh stream's first samples) must not block it.
        if who == Helper::Thumb {
            let open = s.cache_s >= THUMB_MIN_BUFFER_S;
            self.open[i] = open;
            return open;
        }
        let (enter, exit) = who.levels();
        let draining = slope < DRAINING && s.cache_s < 2.0 * enter;
        // No spare capacity: a known media rate the network barely covers,
        // or a demuxer reading with nothing arriving.
        let tight = s.speed <= 0.0 || (s.rate > 0.0 && s.speed < SPARE * s.rate);
        let background = who >= Helper::Verify;
        let open = if self.open[i] { s.cache_s >= exit && !draining } else { s.cache_s >= enter && slope >= -0.1 };
        let open = open && !(background && tight && s.cache_s < 60.0);
        self.open[i] = open;
        open
    }

    /// Whether reads already running must stop: the playing stream stalls or
    /// is about to (below the highest priority's own exit level). They
    /// resume once `admit` lets them in again.
    pub(crate) fn must_stop(s: &NetSample) -> bool {
        s.network && !s.idle && (s.paused_for_cache || s.cache_s < Helper::Fusion.levels().1)
    }

    /// Seconds of buffered media gained per second since the last sample
    /// (0 when the last one is too old or too recent to say).
    fn slope(&mut self, s: &NetSample) -> f64 {
        let out = match self.last {
            Some((t, c)) if s.t - t > 0.2 && s.t - t < 15.0 => (s.cache_s - c) / (s.t - t),
            _ => 0.0,
        };
        if self.last.is_none_or(|(t, _)| s.t - t > 0.2) {
            self.last = Some((s.t, s.cache_s));
        }
        out
    }
}

static BUDGET: std::sync::Mutex<NetBudget> = std::sync::Mutex::new(NetBudget { epoch: 0, open: [false; 4], last: None });

fn sample(mpv: &MpvPlayer, who: Option<Helper>) -> NetSample {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let yes = |p: &str| mpv.get::<bool>(p).unwrap_or(false);
    let num = |p: &str| mpv.get::<f64>(p).unwrap_or(0.0);
    if !yes("demuxer-via-network") {
        return NetSample::default();
    }
    // Only background admission uses bandwidth. Stall checks and immediate
    // interactions need no bitrate or speed round trips to the mpv core.
    let bandwidth = who.is_some_and(|h| h >= Helper::Verify);
    NetSample {
        network: true,
        paused_for_cache: yes("paused-for-cache"),
        idle: yes("demuxer-cache-idle"),
        cache_s: num("demuxer-cache-duration"),
        speed: if bandwidth { num("cache-speed") } else { 0.0 },
        rate: if bandwidth { (num("video-bitrate") + num("audio-bitrate")) / 8.0 } else { 0.0 },
        t: T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64(),
    }
}

/// Whether `who` may start a remote read now (`NetBudget::admit`).
pub(crate) fn may_read(mpv: &MpvPlayer, who: Helper) -> bool {
    if matches!(who, Helper::Preload) && crate::services::fusion::sync::analysis_active() { return false; }
    let epoch = crate::mpv::events::analysis_epoch();
    let s = sample(mpv, Some(who));
    let mut budget = BUDGET.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if epoch != crate::mpv::events::analysis_epoch() { return false; }
    budget.admit_epoch(epoch, &s, who)
}

/// Whether a few small text files (a stream's own subtitle segments) may be
/// read: from the first buffered seconds on, not while playback stalls.
pub(crate) fn may_read_text(mpv: &MpvPlayer) -> bool {
    text_allowed(&sample(mpv, None))
}

fn text_allowed(s: &NetSample) -> bool {
    !s.network || !s.paused_for_cache && (s.idle || s.cache_s >= TEXT_MIN_BUFFER_S)
}

/// Whether remote helper reads in flight must stop (`NetBudget::must_stop`).
pub(crate) fn helpers_must_stop(mpv: &MpvPlayer) -> bool {
    NetBudget::must_stop(&sample(mpv, None))
}

/// Reads what mpv found the new file can do, keeps more of the played part for
/// a stream that only serves from the start, and tells the user once why
/// seeking is limited there (the server, not the player).
pub(crate) fn on_file_loaded(ui: &MainWindow, mpv: &MpvPlayer) {
    let network = mpv.get::<bool>("demuxer-via-network").unwrap_or(false);
    let cap = cap_of(mpv);
    let dur = mpv.get::<f64>("duration").unwrap_or(0.0);
    play_state().note_duration(crate::mpv::events::current_entry(), dur);
    LEARNED_FULL.store(false, Ordering::Release);
    RANGE_AT.with(|c| c.set(-10.0));
    SEEK_CAP.store(match cap { Seek::Full => 0, Seek::CacheOnly => 2 }, Ordering::Relaxed);
    if network {
        let path = mpv.get_property_string("path").unwrap_or_default();
        let host = stream_caps::host_of(&path);
        stream_caps::remember(&host, cap != Seek::CacheOnly);
        tracing::info!(%host, ?cap, "stream seek ability");
        fit_to_rate(mpv, &path, dur);
    }
    if cap == Seek::CacheOnly {
        let _ = mpv.set::<&str>("demuxer-max-back-bytes", BACK_BUFFER_CACHE_ONLY);
        if network {
            if let Some(n) = stream_caps::note(cap) {
                notify(ui, n);
            }
        }
    }
}

/// Whether an absolute seek to `target` is served as asked now: always on a
/// stream served at any offset; on a buffer-only stream only inside what mpv
/// holds (no clamp to an edge).
pub(crate) fn reachable(mpv: &MpvPlayer, target: f64) -> bool {
    let cap = refresh_cap(mpv);
    if cap != Seek::CacheOnly {
        return true;
    }
    let ranges = stream_caps::ranges(&mpv.get_property_string("demuxer-cache-state").unwrap_or_default());
    matches!(stream_caps::plan(cap, target, 0.0, &ranges), Target::Go(_))
}

/// Absolute seek that respects what the stream can serve. On a buffer-only
/// stream a target outside the buffer goes to the nearest buffered edge with a
/// note, instead of a seek mpv would silently drop.
pub(crate) fn seek_to(ui: &MainWindow, mpv: &MpvPlayer, target: f64, exact: bool) {
    MOTION_SEEK.set(None);
    let cap = refresh_cap(mpv);
    let (pos, ranges) = if cap == Seek::CacheOnly {
        (mpv.get::<f64>("time-pos").unwrap_or(0.0), stream_caps::ranges(&mpv.get_property_string("demuxer-cache-state").unwrap_or_default()))
    } else {
        (0.0, Vec::new())
    };
    // A target this server cannot serve: the buffered part still seeks as
    // before; keeping the target on a compatible ranged source is offered,
    // never done unasked (no quality drop, no `force-seekable`).
    let t = match stream_caps::plan(cap, target, pos, &ranges) {
        Target::Go(t) => t,
        Target::Clamped(t) => {
            if !crate::bridge::catalog::offer_seekable(ui, target) {
                notify(ui, "Bu kaynak yalnızca yüklenen kısımda sarılabiliyor");
            }
            t
        }
        Target::No => {
            if !crate::bridge::catalog::offer_seekable(ui, target) {
                notify(ui, "Bu kaynak ileri/geri sarmayı desteklemiyor (sunucu)");
            }
            return;
        }
    };
    // The user chose where to be: a resume not reached no longer holds.
    *resume_slot() = None;
    play_state().note_seek(crate::mpv::events::current_entry(), f64::from(ui.get_current_time()), t, Instant::now());
    // RIFE: keyframe seek only; an exact GOP scan on release would cut the audio.
    let exact = exact && !crate::bridge::motion::rife_active();
    crate::bridge::motion::note_seek();
    PlaybackService::seek_absolute(mpv, t, exact).log_err("seek");
}

thread_local! {
    static RANGE_AT: Cell<f64> = const { Cell::new(-10.0) };
    static BANDS: std::cell::RefCell<Vec<(f64, f64)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn set_bands(ui: &MainWindow, bands: Vec<(f64, f64)>) {
    let same = BANDS.with(|b| *b.borrow() == bands);
    if same {
        return;
    }
    let rows: Vec<crate::SeekBand> = bands.iter().map(|(lo, hi)| crate::SeekBand { lo: *lo as f32, hi: *hi as f32 }).collect();
    ui.set_seek_bands(ModelRc::new(VecModel::from(rows)));
    BANDS.with(|b| *b.borrow_mut() = bands);
}

/// On a buffer-only stream, keeps the seek bar's "reachable" bands (every
/// range mpv holds, disjoint ones included) current: read on the existing time
/// updates, at most once a second, and only for such streams.
pub(crate) fn on_time(ui: &MainWindow, mpv_state: &Arc<MpvState>, t: f64) {
    // Still opening: the first video frame may arrive after playback restarted.
    if ui.global::<crate::Shell>().get_p_loading() {
        crate::bridge::catalog::on_playback_restart(ui, mpv_state, None);
    }
    if seek_cap() != Seek::CacheOnly {
        if LEARNED_FULL.swap(false, Ordering::AcqRel) { crate::bridge::catalog::learned_seek(ui); }
        set_bands(ui, Vec::new());
        return;
    }
    if (t - RANGE_AT.with(Cell::get)).abs() < 1.0 {
        return;
    }
    let Ok(mpv) = mpv_state.get() else { return };
    // Same once-a-second cadence: a stream that turned fully seekable after
    // load drops its buffer-only limit (and its bands).
    if refresh_cap(mpv) == Seek::Full {
        LEARNED_FULL.store(false, Ordering::Release);
        crate::bridge::catalog::learned_seek(ui);
        set_bands(ui, Vec::new());
        return;
    }
    RANGE_AT.with(|c| c.set(t));
    // Whole seconds: the band is a hint, not worth a model per frame of buffering.
    let bands = stream_caps::ranges(&mpv.get_property_string("demuxer-cache-state").unwrap_or_default())
        .into_iter()
        .map(|(a, b)| (a.floor(), b.floor()))
        .filter(|(a, b)| b > a)
        .collect();
    set_bands(ui, bands);
}

thread_local! {
    static MOTION_SEEK: Cell<Option<(i64, f64)>> = const { Cell::new(None) };
}

fn accumulate_seek(previous: Option<(i64, f64)>, entry: i64, delta: f64) -> (i64, f64) {
    (entry, previous.filter(|p| p.0 == entry).map_or(0., |p| p.1) + delta)
}

/// Repeated keys flush only once per short interval. A held key still moves
/// through the film, and opposite steps in one interval cancel each other.
pub(crate) fn seek_by(ui: &MainWindow, mpv: &Arc<MpvPlayer>, delta: f64) {
    if !crate::bridge::motion::rife_active() {
        MOTION_SEEK.set(None);
        return issue_relative(ui, mpv, delta);
    }
    let entry = crate::mpv::events::current_entry();
    let prev = MOTION_SEEK.get();
    MOTION_SEEK.set(Some(accumulate_seek(prev, entry, delta)));
    if prev.is_some() { return; }
    let (ui, mpv) = (ui.as_weak(), mpv.clone());
    slint::Timer::single_shot(Duration::from_millis(100), move || {
        let Some((id, step)) = MOTION_SEEK.take() else { return };
        if step != 0. && id == crate::mpv::events::current_entry() {
            if let Some(ui) = ui.upgrade() { issue_relative(&ui, &mpv, step); }
        }
    });
}

fn issue_relative(ui: &MainWindow, mpv: &MpvPlayer, delta: f64) {
    if crate::bridge::party::seek_by(ui, delta) { return; }
    if seek_cap() == Seek::CacheOnly {
        let pos = mpv.get::<f64>("time-pos").unwrap_or(0.0);
        seek_to(ui, mpv, (pos + delta).max(0.0), false);
    } else {
        *resume_slot() = None;
        let from = f64::from(ui.get_current_time());
        play_state().note_seek(crate::mpv::events::current_entry(), from, (from + delta).max(0.0), Instant::now());
        crate::bridge::motion::note_seek();
        let result = PlaybackService::seek_relative(mpv, delta);
        if result.is_ok() { ui.invoke_flash_seek(delta.round() as i32); }
        result.log_err("seek");
    }
}

/// Volume ceiling: 200 % when boost is on, else 100 %.
const fn volume_limit(enabled: bool) -> f32 {
    if enabled { 200.0 } else { 100.0 }
}

pub(crate) fn max_volume(app_state: &Arc<AppState>) -> f32 {
    volume_limit(app_state.with(|s, _| s.volume_boost).unwrap_or(false))
}

pub(crate) fn bounded_volume(volume: f64, enabled: bool) -> f64 {
    volume.clamp(0.0, f64::from(volume_limit(enabled)))
}

pub(crate) fn apply_volume_limit(mpv: &MpvPlayer, enabled: bool) {
    mpv.set("volume-max", f64::from(volume_limit(enabled))).log_err("set volume-max");
}

// Muting sends zero to mpv. Limit the restore level without writing it to
// the player until unmute, and never raise the level when enabling boost.
fn boost_level(current: f32, muted: bool, enabled: bool) -> (f32, Option<f64>) {
    let level = current.clamp(0.0, volume_limit(enabled));
    (level, (!muted && level.total_cmp(&current).is_ne()).then_some(f64::from(level)))
}

pub(crate) fn set_volume_boost(ui: &MainWindow, mpv: &MpvState, app: &AppState, enabled: bool) {
    let Ok(default) = app.with(|s, _| {
        let default = bounded_volume(s.volume, enabled);
        if s.volume_boost != enabled || s.volume.total_cmp(&default).is_ne() {
            s.volume_boost = enabled;
            s.volume = default;
            s.save().log_err("save volume boost");
        }
        default
    }) else { return };
    let (level, write) = boost_level(ui.get_volume(), ui.get_muted(), enabled);
    if let Ok(m) = mpv.get() {
        if let Some(value) = write {
            PlaybackService::set_volume(m, value).log_err("limit volume");
        }
        apply_volume_limit(m, enabled);
    }
    ui.set_volume(level);
    ui.set_def_volume(default as f32);
    ui.set_max_volume(volume_limit(enabled));
    ui.set_volume_boost(enabled);
}

fn set_volume(ui: &MainWindow, mpv_state: &Arc<MpvState>, vol: f32) {
    let vol = vol.clamp(0.0, ui.get_max_volume());
    ui.set_volume(vol);
    ui.set_muted(vol == 0.0);
    if let Ok(mpv) = mpv_state.get() {
        let _ = PlaybackService::set_volume(mpv, f64::from(vol));
    }
    ui.invoke_flash_volume_osd();
}

pub(crate) fn adjust_volume(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, delta: f32) {
    let vol = (ui.get_volume() + delta).clamp(0.0, max_volume(app_state));
    set_volume(ui, mpv_state, vol);
}

pub(crate) fn toggle_mute(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let muted = !ui.get_muted();
    ui.set_muted(muted);
    // Unmuting while the level sits at 0 would stay silent — restore an audible
    // default so the toggle always has an effect.
    if !muted && ui.get_volume() <= 0.0 {
        ui.set_volume(100.0);
    }
    if let Ok(mpv) = mpv_state.get() {
        let _ = PlaybackService::set_volume(mpv, if muted { 0.0 } else { f64::from(ui.get_volume()) });
    }
    ui.invoke_flash_volume_osd();
}

/// The user's choice of speed.
pub(crate) fn set_speed(ui: &MainWindow, mpv_state: &Arc<MpvState>, speed: f32) {
    let s = (speed * 100.0).round() / 100.0;
    if !crate::bridge::party::speed(ui, s) { apply_speed(ui, mpv_state, s); }
}

pub(crate) fn apply_speed(ui: &MainWindow, mpv_state: &Arc<MpvState>, s: f32) {
    ui.set_speed(s);
    if let Ok(mpv) = mpv_state.get() {
        PlaybackService::set_speed(mpv, f64::from(s)).log_err("set speed");
        crate::mpv::motion_trace::change("speed");
        crate::mpv::io::exec(mpv_state, crate::bridge::video::sync_interpolation);
    }
    crate::bridge::now_playing::changed(ui);
}

/// Where this grab is going, with the folder made and ready for it.
fn screenshot_path() -> Result<std::path::PathBuf, String> {
    let dir = dirs::picture_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default()).join(crate::brand::NAME);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create folder: {e}"))?;
    let name = chrono::Local::now().format("kasmayanstream_%Y%m%d_%H%M%S.png").to_string();
    Ok(dir.join(name))
}

/// Take a screenshot and surface the outcome in the UI toast — so a failed
/// grab (read-only Pictures folder, no video) isn't silently a no-op.
///
/// Which way the frame is obtained follows who owns the video output.
///
/// Where mpv owns a window it takes its own, and `subtitles` gets the picture
/// as it is being watched, at the video's full resolution rather than whatever
/// size the window happens to be.
///
/// Under the underlay there is no video output to ask: `vo=libmpv` answers
/// every mode of `screenshot-to-file` — `subtitles`, `video` and `window`
/// alike — with a bare "error running command", which is what this did before,
/// logging a failure and leaving the folder empty. There the frame is read back
/// out of the GL framebuffer instead, between mpv's render and the UI's.
pub(crate) fn screenshot_to_toast(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let toast = |ui: &MainWindow, r: Result<(), String>| match r {
        Ok(()) => ui.set_toast("Ekran görüntüsü kaydedildi".into()),
        Err(e) => {
            tracing::warn!(error = %e, "screenshot");
            ui.set_toast(format!("Ekran görüntüsü alınamadı: {e}").into());
        }
    };
    // Asked with nothing open, mpv answers "error running command", which
    // names neither the cause nor the cure. Said here, before a folder is
    // created for a picture that was never going to exist.
    if !ui.get_has_file() {
        return ui.set_toast("Yakalanacak görüntü yok — önce bir video açın".into());
    }
    let path = match screenshot_path() {
        Ok(p) => p,
        Err(e) => return toast(ui, Err(e)),
    };
    #[cfg(windows)]
    {
        let Ok(mpv) = mpv_state.get() else { return toast(ui, Err("mpv is not running".into())) };
        let path = path.to_string_lossy().into_owned();
        toast(ui, mpv.command(&["screenshot-to-file", &path, "subtitles"]).map_err(|e| e.to_string()));
    }
    #[cfg(unix)]
    {
        let _ = mpv_state;
        let ui_w = ui.as_weak();
        crate::video_render::request_screenshot(path, move |r| {
            if let Some(ui) = ui_w.upgrade() {
                toast(&ui, r);
            }
        });
        // Paused, nothing else would bring the notifier round and the grab
        // would never happen.
        ui.window().request_redraw();
    }
}

/// Read chapters from mpv and push them to the seek bar.
pub(crate) fn load_chapters(ui: &MainWindow, mpv: &MpvPlayer) {
    let rows: Vec<ChapterRow> = PlaybackService::get_chapters(mpv)
        .into_iter()
        .map(|c| ChapterRow { time: c.time as f32, title: c.title.into(), current: c.current })
        .collect();
    ui.set_chapters(ModelRc::new(VecModel::from(rows)));
}

/// Push the AB-loop endpoints (and enabled flag) to the UI.
pub(crate) fn push_ab(ui: &MainWindow) {
    let a = state::ab_loop::get_a();
    let b = state::ab_loop::get_b();
    ui.set_ab_a(a.map_or(-1.0, |v| v as f32));
    ui.set_ab_b(b.map_or(-1.0, |v| v as f32));
    ui.set_ab_enabled(a.is_some() || b.is_some());
}

fn fmt_clock(secs: i32) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

/// The user pauses or goes on, for the lobby too when there is one.
pub(crate) fn toggle_pause(ui: &MainWindow, mpv: &MpvPlayer) {
    if !crate::bridge::party::pause(ui, None) { PlaybackService::toggle_pause(mpv).log_err("toggle pause"); }
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    if let Ok(enabled) = app_state.with(|s, _| s.volume_boost) {
        set_volume_boost(ui, mpv_state, app_state, enabled);
    }
    ui.on_toggle_pause({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || { if let (Some(ui), Ok(m)) = (ui_w.upgrade(), mpv.get()) { toggle_pause(&ui, m); } }
    });
    ui.on_prev_file({
        let mpv = mpv_state.clone();
        move || { if let Ok(m) = mpv.get() { crate::services::playlist::PlaylistService::prev(m).log_err("previous file"); } }
    });
    ui.on_next_file({
        let mpv = mpv_state.clone();
        move || { if let Ok(m) = mpv.get() { crate::services::playlist::PlaylistService::next(m).log_err("next file"); } }
    });
    ui.on_seek_fraction({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |frac, exact| {
            // Slint already updates the cursor and preview on each move.
            // Flush RIFE just once, on pointer release.
            if !exact && crate::bridge::motion::rife_active() { return; }
            let Some(ui) = ui_w.upgrade() else { return };
            let t = f64::from(frac) * f64::from(ui.get_duration());
            // The others follow where the drag ends, not all the way.
            if !exact && crate::bridge::party::in_step() || exact && crate::bridge::party::seek(&ui, t) { return; }
            if let Ok(m) = mpv.get() { seek_to(&ui, m, t, exact); }
        }
    });
    ui.on_adjust_volume({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |delta| { if let Some(ui) = ui_w.upgrade() { adjust_volume(&ui, &mpv, &app, delta); } }
    });
    ui.on_set_volume({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |v| { if let Some(ui) = ui_w.upgrade() { set_volume(&ui, &mpv, v); } }
    });
    ui.on_toggle_mute({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { toggle_mute(&ui, &mpv); } }
    });
    ui.on_pick_speed({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |s| { if let Some(ui) = ui_w.upgrade() { set_speed(&ui, &mpv, s); } }
    });
    ui.on_ab_set_a({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if crate::bridge::party::alone_only(&ui) { return; }
            PlaybackService::set_ab_loop_a(Some(f64::from(ui.get_current_time())));
            if let Ok(m) = mpv.get() { m.wakeup(); }
            push_ab(&ui);
        }
    });
    ui.on_ab_set_b({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if crate::bridge::party::alone_only(&ui) { return; }
            PlaybackService::set_ab_loop_b(Some(f64::from(ui.get_current_time())));
            if let Ok(m) = mpv.get() { m.wakeup(); }
            push_ab(&ui);
        }
    });
    ui.on_ab_clear({
        let ui_w = ui.as_weak();
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            PlaybackService::clear_ab_loop();
            push_ab(&ui);
        }
    });
    ui.on_ab_toggle({
        let ui_w = ui.as_weak();
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if ui.get_ab_enabled() {
                PlaybackService::clear_ab_loop();
                ui.set_ab_enabled(false);
                push_ab(&ui);
            } else if !crate::bridge::party::alone_only(&ui) {
                ui.set_ab_enabled(true);
            }
        }
    });
    ui.on_screenshot({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { screenshot_to_toast(&ui, &mpv); } }
    });
    ui.on_seek_chapter({
        let (ui_w, mpv) = (ui.as_weak(), mpv_state.clone());
        move |idx| {
            play_state().faulty_eof = None;
            let (Some(ui), Ok(m)) = (ui_w.upgrade(), mpv.get()) else { return };
            if crate::bridge::party::in_step() {
                if let Ok(t) = m.get::<f64>(&format!("chapter-list/{idx}/time")) { crate::bridge::party::seek(&ui, t); }
            } else { PlaybackService::seek_chapter(m, i64::from(idx)).log_err("seek chapter"); }
        }
    });

    // Sleep timer: pause playback after N minutes, ticking the remaining time.
    let sleep_timer = Rc::new(slint::Timer::default());
    let sleep_left = Rc::new(Cell::new(0i32));
    ui.on_set_sleep({
        let (ui_w, mpv, timer, left) = (ui.as_weak(), mpv_state.clone(), sleep_timer.clone(), sleep_left.clone());
        move |min| {
            left.set(min * 60);
            if let Some(ui) = ui_w.upgrade() {
                ui.set_sleep_min(min);
                ui.set_sleep_remaining(fmt_clock(min * 60).into());
            }
            let (ui_w, mpv, timer2, left2) = (ui_w.clone(), mpv.clone(), timer.clone(), left.clone());
            timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
                let r = left2.get() - 1;
                if r <= 0 {
                    timer2.stop();
                    left2.set(0);
                    if let (Some(ui), Ok(m)) = (ui_w.upgrade(), mpv.get()) {
                        if !crate::bridge::party::sleep(&ui) { PlaybackService::pause(m).log_err("sleep-timer pause"); }
                    }
                    if let Some(ui) = ui_w.upgrade() { ui.set_sleep_min(0); ui.set_sleep_remaining(String::new().into()); }
                } else {
                    left2.set(r);
                    if let Some(ui) = ui_w.upgrade() { ui.set_sleep_remaining(fmt_clock(r).into()); }
                }
            });
        }
    });
    ui.on_cancel_sleep({
        let (ui_w, timer, left) = (ui.as_weak(), sleep_timer, sleep_left);
        move || {
            timer.stop();
            left.set(0);
            if let Some(ui) = ui_w.upgrade() { ui.set_sleep_min(0); ui.set_sleep_remaining(String::new().into()); }
        }
    });
}

#[cfg(test)]
mod volume_tests {
    use super::*;

    #[test]
    fn enabling_boost_preserves_the_level() {
        for v in [0.0, 36.5, 100.0, 175.0] {
            assert_eq!(bounded_volume(v, true), v);
        }
        assert_eq!(bounded_volume(205.0, true), 200.0);
        assert_eq!(boost_level(78.0, false, true), (78.0, None));
    }

    #[test]
    fn mute_stays_silent_while_the_restore_level_is_capped() {
        assert_eq!(boost_level(180.0, true, false), (100.0, None));
        assert_eq!(boost_level(180.0, false, false), (100.0, Some(100.0)));
        assert_eq!(boost_level(66.0, true, true), (66.0, None));
    }

    #[test]
    fn disabling_boost_caps_saved_and_live_levels() {
        for (v, expected) in [(-5.0, 0.0), (0.0, 0.0), (71.0, 71.0), (175.0, 100.0)] {
            assert_eq!(bounded_volume(v, false), expected);
        }
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;
    use std::io::{Read, Seek as _, SeekFrom, Write};

    #[test]
    fn a_heavy_file_is_read_further_ahead_as_memory_allows() {
        const GIB: u64 = 1 << 30;
        let mbit = |m: f64| m * 1e6 / 8.0;
        let roomy = (32 * GIB, 16 * GIB);
        assert_eq!(forward_buffer(mbit(8.0), roomy), FORWARD_BUFFER);
        assert_eq!(forward_buffer(mbit(26.0), roomy), FORWARD_BUFFER);
        assert_eq!(forward_buffer(mbit(44.0), roomy), 660_000_000);
        assert_eq!(forward_buffer(mbit(88.0), roomy), GIB);
        assert_eq!(forward_buffer(mbit(88.0), (8 * GIB, 6 * GIB)), GIB / 2);
        assert_eq!(forward_buffer(mbit(88.0), (32 * GIB, GIB)), FORWARD_BUFFER, "little is free");
        assert_eq!(forward_buffer(mbit(88.0), (0, 0)), FORWARD_BUFFER);
        let (total, free) = memory();
        assert!(total > GIB && free > 0 && free < total);
    }

    /// Serves `file` with ranges until `cut`, then nothing more comes.
    fn serve(file: std::path::PathBuf, cut: Arc<std::sync::atomic::AtomicBool>) -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || for c in l.incoming() {
            let (Ok(mut c), file, cut) = (c, file.clone(), cut.clone()) else { continue };
            std::thread::spawn(move || {
                let (mut head, mut b) = (Vec::new(), vec![0u8; 256 << 10]);
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut b) { Ok(n) if n > 0 => head.extend_from_slice(&b[..n]), _ => return }
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let from: u64 = head.split("range: bytes=").nth(1).and_then(|r| r.split('-').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
                let mut f = std::fs::File::open(file).unwrap();
                let size = f.metadata().unwrap().len();
                f.seek(SeekFrom::Start(from)).unwrap();
                let wait = || while cut.load(Ordering::Relaxed) { std::thread::sleep(Duration::from_millis(20)); };
                wait();
                let _ = write!(c, "HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{}/{size}\r\nConnection: close\r\n\r\n", size - from, size - 1);
                while let Ok(n @ 1..) = f.read(&mut b) {
                    wait();
                    if c.write_all(&b[..n]).is_err() { return }
                }
            });
        });
        port
    }

    /// How much of a heavy film a broken line leaves to play, before and after.
    #[test]
    #[ignore = "live: TURKOSTREAM_HEAVY_FILE, an mkv of 80 Mbit/s and 100 s"]
    fn an_outage_is_bridged_for_longer() {
        let file = std::path::PathBuf::from(std::env::var("TURKOSTREAM_HEAVY_FILE").unwrap());
        let mut held = Vec::new();
        for fitted in [false, true] {
            let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let url = format!("http://127.0.0.1:{}/film.mkv", serve(file.clone(), cut.clone()));
            let m = MpvPlayer::new(None).unwrap();
            for (k, v) in [("vo", "null"), ("ao", "null"), ("pause", "yes")] { m.set::<&str>(k, v).unwrap(); }
            m.command(&["loadfile", &url]).unwrap();
            let pump = |until: &dyn Fn() -> bool, secs: f64| {
                let t = Instant::now();
                while !until() && t.elapsed().as_secs_f64() < secs { m.wait_event(0.02); }
            };
            pump(&|| m.get::<f64>("duration").unwrap_or(0.0) > 0.0, 10.0);
            let t = Instant::now();
            if fitted { fit_to_rate(&m, &url, m.get::<f64>("duration").unwrap()); }
            pump(&|| m.get::<bool>("demuxer-cache-idle").unwrap_or(false), 20.0);
            let filled = t.elapsed();
            let state: serde_json::Value = serde_json::from_str(&m.get_property_string("demuxer-cache-state").unwrap()).unwrap();
            let ahead = m.get::<f64>("demuxer-cache-duration").unwrap();
            cut.store(true, Ordering::Relaxed);
            m.set::<f64>("speed", 8.0).unwrap();
            m.set::<bool>("pause", false).unwrap();
            pump(&|| m.get::<bool>("paused-for-cache").unwrap_or(false) || m.get::<bool>("eof-reached").unwrap_or(false), 25.0);
            let played = m.get::<f64>("time-pos").unwrap_or(0.0);
            println!("fitted {fitted}, limit {}: {} MiB ahead = {ahead:.0} s, full after {filled:.1?}, played on for {played:.0} s", m.get_property_string("demuxer-max-bytes").unwrap(), state["fw-bytes"].as_u64().unwrap() >> 20);
            held.push(played);
        }
        assert!(held[1] > held[0] * 1.8, "{held:?}");
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn subtitle_text_reads_start_early_but_never_in_a_stall() {
        assert!(!text_allowed(&net(1.0, 0.0)));
        assert!(text_allowed(&net(3.0, 0.0)));
        assert!(!NetBudget::default().admit(&net(3.0, 0.0), Helper::Fusion));
        assert!(!text_allowed(&NetSample { paused_for_cache: true, ..net(30.0, 0.0) }));
        assert!(text_allowed(&NetSample { idle: true, ..net(0.0, 0.0) }));
        assert!(text_allowed(&NetSample::default()));
    }

    fn net(cache_s: f64, t: f64) -> NetSample {
        // 4 MB/s arriving for a 1 MB/s stream: spare capacity.
        NetSample { network: true, cache_s, speed: 4e6, rate: 1e6, t, ..NetSample::default() }
    }

    #[test]
    fn motion_repeated_seek_accumulates_only_within_one_entry() {
        let first = accumulate_seek(None, 42, 5.);
        assert_eq!(accumulate_seek(Some(first), 42, 5.), (42, 10.));
        assert_eq!(accumulate_seek(Some(first), 42, -5.), (42, 0.));
        assert_eq!(accumulate_seek(Some(first), 43, -5.), (43, -5.));
    }

    #[test]
    fn op108_seek_resets_preload_hysteresis() {
        let mut b = NetBudget::default();
        assert!(b.admit_epoch(1, &net(32., 0.), Helper::Preload));
        assert!(b.admit_epoch(1, &net(24., 0.1), Helper::Preload));
        assert!(!b.admit_epoch(2, &net(24., 0.2), Helper::Preload));
        assert!(b.admit_epoch(3, &net(31., 1.), Helper::Preload));
    }

    #[test]
    fn helpers_wait_for_the_main_buffer() {
        let mut b = NetBudget::default();
        assert!(b.admit(&NetSample { paused_for_cache: true, ..NetSample::default() }, Helper::Preload), "local files: no network to share");
        let mut b2 = NetBudget::default();
        assert!(!b2.admit(&net(0.0, 0.0), Helper::Fusion), "opening");
        assert!(!b.admit(&net(9.9, 1.0), Helper::Fusion));
        assert!(b.admit(&net(10.0, 2.0), Helper::Fusion), "the measured OP05H level stays");
        assert!(!b.admit(&NetSample { paused_for_cache: true, idle: true, ..net(30.0, 3.0) }, Helper::Fusion), "stalled");
        let idle = NetSample { idle: true, speed: 0.0, ..net(2.0, 4.0) };
        assert!(b.admit(&idle, Helper::Preload), "demuxer idle: zero speed is no shortage");
    }

    #[test]
    fn the_budget_has_priorities_and_hysteresis() {
        let mut b = NetBudget::default();
        // 15 s buffered: the user's Fusion and the preview, not background work.
        assert!(b.admit(&net(15.0, 0.0), Helper::Fusion));
        assert!(b.admit(&net(15.0, 0.0), Helper::Thumb));
        assert!(!b.admit(&net(15.0, 0.0), Helper::Verify));
        assert!(!b.admit(&net(15.0, 0.0), Helper::Preload));
        // The preview needs only 6 s and ignores a momentary slope dip.
        let mut t = NetBudget::default();
        assert!(t.admit(&net(20.0, 0.0), Helper::Thumb));
        assert!(t.admit(&net(7.0, 1.0), Helper::Thumb), "falling, still >= 6 s");
        assert!(!t.admit(&net(5.0, 2.0), Helper::Thumb));
        assert!(!NetBudget::default().admit(&NetSample { paused_for_cache: true, ..net(30.0, 0.0) }, Helper::Thumb));
        assert!(NetBudget::default().admit(&NetSample { idle: true, ..net(1.0, 0.0) }, Helper::Thumb));
        // Falling to 8 s: open Fusion keeps going (exit 6), a new one would not start.
        assert!(b.admit(&net(8.0, 30.0), Helper::Fusion), "hysteresis keeps it");
        let mut fresh = NetBudget::default();
        assert!(!fresh.admit(&net(8.0, 30.0), Helper::Fusion), "below enter: no start");
        assert!(!b.admit(&net(5.0, 60.0), Helper::Fusion), "below exit: closed");
        assert!(!b.admit(&net(9.0, 90.0), Helper::Fusion), "closed until enter again");
        assert!(b.admit(&net(10.5, 120.0), Helper::Fusion));
    }

    #[test]
    fn a_draining_buffer_and_no_spare_capacity_hold_helpers() {
        let mut b = NetBudget::default();
        assert!(b.admit(&net(18.0, 0.0), Helper::Fusion));
        // 18 → 12 s in 4 s: draining at 1.5 s/s.
        assert!(!b.admit(&net(12.0, 4.0), Helper::Fusion), "the stream drains: stop");
        // Background work needs spare capacity, unless far ahead.
        let tight = |c, t| NetSample { speed: 1.1e6, ..net(c, t) };
        let mut b = NetBudget::default();
        assert!(!b.admit(&tight(40.0, 0.0), Helper::Verify));
        assert!(b.admit(&tight(40.0, 0.0), Helper::Fusion), "the user's own search is not background");
        assert!(b.admit(&tight(70.0, 20.0), Helper::Preload));
        assert!(NetBudget::must_stop(&NetSample { paused_for_cache: true, ..net(30.0, 0.0) }));
        assert!(NetBudget::must_stop(&net(4.0, 0.0)));
        assert!(!NetBudget::must_stop(&NetSample { idle: true, ..net(4.0, 0.0) }), "idle: not under pressure");
        assert!(!NetBudget::must_stop(&net(9.0, 0.0)));
    }

    #[test]
    fn requested_and_reached_are_kept_apart() {
        let r = |issued, reached| Resume { entry: 1, requested: 600.0, issued, accepted: issued.is_some(), reached };
        assert!(unreached(&r(None, None)), "refused (server without ranges)");
        assert!(unreached(&r(Some(600.0), None)), "sent, not landed yet");
        assert!(!unreached(&r(Some(600.0), Some(598.0))), "keyframe before the target is reached");
        assert!(unreached(&r(Some(600.0), Some(0.0))), "landed at the start: not reached");
        // mpv refused the command: a restart elsewhere is not the resume landing.
        let refused = Resume { accepted: false, ..r(Some(600.0), Some(600.0)) };
        assert!(unreached(&refused), "a refused command is never reached");
        // Overshooting straight to EOF (duration) is never a reached resume.
        let snapped = r(Some(2895.0), Some(10822.0));
        assert!(unreached_for(&snapped, 10822.0));
        assert!(!unreached_for(&r(Some(2895.0), Some(2895.0)), 10822.0));
    }

    #[test]
    fn faulty_eof_snaps_keep_position_and_block_completion() {
        let dur = 3320.385;
        let t0 = Instant::now();

        // 1) Resume 421.337 -> immediate EOF snap to duration (132516-seek / 132146-play).
        let mut s = PlayState::default();
        s.note_duration(2, dur);
        s.note_seek(2, 0.0, 421.337, t0);
        assert!(s.note_time(2, 421.337, dur, t0 + Duration::from_secs(1)));
        assert!(!s.note_time(2, dur, dur, t0 + Duration::from_secs(2)), "EOF snap must not poison last_good or SmartSkip");
        let res = Some(Resume { entry: 2, requested: 421.337, issued: Some(421.337), accepted: true, reached: Some(421.337) });
        assert_eq!(
            s.classify_eof(2, dur, dur, res, None, None, t0 + Duration::from_secs(2)),
            EofOutcome::Faulty { recovery_pos: 421.337, reason: "seek_snapped_to_eof" }
        );
        assert_eq!(s.watched_pos(2, dur, dur, t0 + Duration::from_secs(5)), 421.337);
        assert_eq!(s.recovery_pos(2, dur, dur, res, t0 + Duration::from_secs(5)), 421.337);
        // Repeated eof-reached on the same parked entry must stay faulty.
        assert_eq!(
            s.classify_eof(2, dur, dur, res, None, None, t0 + Duration::from_secs(5)),
            EofOutcome::Faulty { recovery_pos: 421.337, reason: "repeated_faulty_eof" }
        );

        // 2) Mid-playback seek +60s hits HTTP 403 and snaps to duration.
        let mut s = PlayState::default();
        s.note_duration(3, dur);
        assert!(s.note_time(3, 348.0, dur, t0));
        s.note_seek(3, 348.0, 408.0, t0 + Duration::from_secs(1));
        assert!(!s.note_time(3, dur, dur, t0 + Duration::from_secs(2)));
        assert_eq!(
            s.classify_eof(3, dur, dur, None, Some(stream_caps::Fault::Http(403)), Some(stream_caps::Fault::Http(403)), t0 + Duration::from_secs(2)),
            EofOutcome::Faulty { recovery_pos: 408.0, reason: "transport_fault" }
        );
        assert_eq!(s.watched_pos(3, dur, dur, t0 + Duration::from_secs(3)), 408.0);

        // 3) Direct mpv seek (no SeekIntent) from 348s snaps to duration without logged fault.
        let mut s = PlayState::default();
        s.note_duration(4, dur);
        assert!(s.note_time(4, 348.0, dur, t0));
        assert!(!s.note_time(4, dur, dur, t0 + Duration::from_secs(1)));
        assert_eq!(
            s.classify_eof(4, dur, dur, None, None, None, t0 + Duration::from_secs(1)),
            EofOutcome::Faulty { recovery_pos: 348.0, reason: "jump_to_eof" }
        );
        assert_eq!(s.watched_pos(4, dur, dur, t0 + Duration::from_secs(2)), 348.0);

        // 4) Sequential bounded stream drops at 3.6s (132336-play).
        let mut s = PlayState::default();
        s.note_duration(5, 3212.64);
        assert!(s.note_time(5, 3.6, 3212.64, t0));
        assert_eq!(
            s.classify_eof(5, 3.6, 3212.64, None, Some(stream_caps::Fault::Http(403)), Some(stream_caps::Fault::Http(403)), t0 + Duration::from_secs(1)),
            EofOutcome::Faulty { recovery_pos: 3.6, reason: "early_eof_fault" }
        );

        // 5) First-open resume overshoots directly to duration before any TimePos.
        let mut s = PlayState::default();
        s.note_duration(6, 10822.0);
        let res = Some(Resume { entry: 6, requested: 2895.0, issued: Some(2895.0), accepted: true, reached: Some(10822.0) });
        assert_eq!(s.recovery_pos(6, 10822.0, 10822.0, res, t0), 2895.0);
    }

    #[test]
    fn natural_end_and_intentional_end_seek_stay_natural() {
        let dur = 3320.0;
        let t0 = Instant::now();

        // Smooth progression to the end (even if an auxiliary track errored minutes earlier).
        let mut s = PlayState::default();
        s.note_duration(10, dur);
        assert!(s.note_time(10, 3305.0, dur, t0));
        assert!(s.note_time(10, 3319.5, dur, t0 + Duration::from_secs(14)));
        assert!(s.note_time(10, 3320.0, dur, t0 + Duration::from_secs(15)));
        assert_eq!(s.classify_eof(10, 3320.0, dur, None, None, Some(stream_caps::Fault::Http(403)), t0 + Duration::from_secs(15)), EofOutcome::Natural);

        // Intentional seek near the end (dur - 8s).
        let mut s = PlayState::default();
        s.note_duration(11, dur);
        assert!(s.note_time(11, 500.0, dur, t0));
        s.note_seek(11, 500.0, 3312.0, t0 + Duration::from_secs(1));
        assert!(s.note_time(11, 3319.8, dur, t0 + Duration::from_secs(2)));
        assert_eq!(s.classify_eof(11, 3320.0, dur, None, None, None, t0 + Duration::from_secs(3)), EofOutcome::Natural);

        // Short clip (< 30s) plays cleanly to EOF.
        let mut s = PlayState::default();
        s.note_duration(12, 12.0);
        assert!(s.note_time(12, 12.0, 12.0, t0));
        assert_eq!(s.classify_eof(12, 12.0, 12.0, None, None, None, t0 + Duration::from_secs(1)), EofOutcome::Natural);

        // Recovering away from a faulty EOF clears the sticky faulty flag.
        let mut s = PlayState::default();
        s.note_duration(13, dur);
        assert!(s.note_time(13, 300.0, dur, t0));
        assert!(matches!(s.classify_eof(13, dur, dur, None, None, None, t0 + Duration::from_secs(1)), EofOutcome::Faulty { .. }));
        s.note_seek(13, 300.0, 3310.0, t0 + Duration::from_secs(2));
        assert!(s.note_time(13, 3310.0, dur, t0 + Duration::from_secs(3)));
        assert!(s.note_time(13, 3320.0, dur, t0 + Duration::from_secs(13)));
        assert_eq!(s.classify_eof(13, 3320.0, dur, None, None, None, t0 + Duration::from_secs(13)), EofOutcome::Natural);
    }
}
