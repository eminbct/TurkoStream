use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::Arc;
use std::time::{Duration, Instant};


use super::player::MpvPlayer;
use super::types::{MPV_EVENT_PROPERTY_CHANGE, MPV_EVENT_FILE_LOADED, MPV_EVENT_PLAYBACK_RESTART, MPV_EVENT_END_FILE, MPV_EVENT_START_FILE, MpvEventStartFile, MPV_EVENT_SHUTDOWN, MPV_EVENT_LOG_MESSAGE, MpvEvent, MpvEventLogMessage, MpvEventEndFile, MPV_END_FILE_REASON_ERROR, MpvEventProperty, MPV_FORMAT_DOUBLE, MPV_FORMAT_FLAG, MPV_FORMAT_STRING};
use crate::error::LogErr;
use crate::state::{self, take_pending_resume_for, AppState};

/// A typed player event, forwarded to the UI thread by the sink. Mirrors the
/// `mpv:*` Tauri events the WebView build emitted.
pub enum PlayerEvent {
    TimePos(f64),
    Duration(f64),
    Pause(bool),
    Volume(f64),
    SubtitleSelected(bool),
    TracksChanged,
    MediaTitle(String),
    /// The file of playlist entry `entry` is loaded.
    FileLoaded { entry: i64 },
    /// Playback (re)started for `entry`. Not proof of a picture: audio alone
    /// restarts playback too (`stream_caps::startup` decides).
    PlaybackRestart { entry: i64 },
    /// The file of `entry` played to its natural end. mpv runs with
    /// `keep-open=yes`, which makes it pause on the last frame and *not* send
    /// END_FILE until the file is replaced, so `eof-reached` is the only
    /// signal of a natural ending.
    Eof { entry: i64 },
    /// The file stopped for a reason other than the natural end: `true` when it
    /// failed (open/network/decoder error), `false` when it was stopped or
    /// replaced by us.
    EndFile { failed: bool, entry: i64 },
    /// The video size, its transfer, the area it is drawn into or the decoded
    /// audio format changed (`VISION_WATCHED`): Vision re-plans. Fires in
    /// bursts while a window is dragged; debounced there.
    VisionInputsChanged,
    /// libplacebo refused or disabled a user shader (it keeps playing without it).
    VisionShaderError(String),
    /// Motion's `kmotion` filter failed and disabled itself (it keeps playing
    /// without it).
    MotionFailed(String),
    /// Buffering state changed (`paused-for-cache`).
    PausedForCache(bool),
    /// Decoder/surface/fps metadata relevant to Motion changed (`MOTION_WATCHED`).
    MotionInputsChanged,
    DisplayChanged,
}

/// Observed as strings so mpv compares the values and reports only real
/// changes. Not the whole `video-params`/`osd-dimensions` maps with
/// `MPV_FORMAT_NONE`: those are notified without comparison, many times a
/// second during playback, and starved the debounce (measured: a fullscreen
/// switch never re-planned).
pub const VISION_WATCHED: [&str; 7] = [
    "video-params/dw",
    "video-params/dh",
    "video-params/gamma",
    "osd-dimensions/w",
    "osd-dimensions/h",
    "audio-params/channels",
    "audio-params/samplerate",
];

/// Scalar properties Motion depends on when deciding activation (`hwdec`,
/// surface format, demuxer fps); observed as strings so mpv notifies only on
/// actual value changes.
pub const MOTION_WATCHED: [&str; 5] = [
    "hwdec-current",
    "video-params/hw-pixelformat",
    "video-params/pixelformat",
    "container-fps",
    // Monitor switch: the FRC target may no longer fit, and interpolation
    // must be re-decided for the new refresh rate.
    "display-fps",
];

/// The libplacebo lines that mark a user shader failing — one per failure, not
/// the source dump and backtrace that follow it. Measured on the shipped libmpv
/// with `d3d11-feature-level=10_0`: "Failed to parse user shader:" (an unknown
/// storage format) and "Failed executing hook, disabling" (a compute dispatch).
fn shader_failure(evt: &MpvEvent) -> Option<String> {
    if evt.data.is_null() {
        return None;
    }
    let m = unsafe { &*(evt.data as *const MpvEventLogMessage) };
    if m.prefix.is_null() || m.text.is_null() {
        return None;
    }
    let prefix = unsafe { CStr::from_ptr(m.prefix) }.to_string_lossy();
    let text = unsafe { CStr::from_ptr(m.text) }.to_string_lossy();
    let failed = text.starts_with("Failed to parse user shader")
        || text.starts_with("Failed executing hook")
        || text.starts_with("Failed to open")
        || text.starts_with("Unable to open");
    (prefix.starts_with("vo/") && failed).then(|| text.trim().to_owned())
}

/// mpv's chain reports a terminal failure. Motion's `kmotion` filter can also
/// log transient errors during recovery; only `vf` disabling our owned filter
/// is terminal.
fn motion_failure(evt: &MpvEvent) -> Option<String> {
    if evt.data.is_null() {
        return None;
    }
    let m = unsafe { &*(evt.data as *const MpvEventLogMessage) };
    if m.prefix.is_null() || m.text.is_null() || m.level.is_null() {
        return None;
    }
    let level = unsafe { CStr::from_ptr(m.level) }.to_string_lossy();
    if level != "error" && level != "fatal" {
        return None;
    }
    let prefix = unsafe { CStr::from_ptr(m.prefix) }.to_string_lossy();
    let text = unsafe { CStr::from_ptr(m.text) }.to_string_lossy();
    let text = text.trim();
    (prefix == "vf" && matches!(text, "Disabling filter kmotion because it has failed." |
        "Disabling filter kmotionup because it has failed." |
        "Disabling filter kmotiondv because it has failed.")).then(|| text.to_owned())
}

/// Last error of the RIFE filter mpv logged, so the generic
/// "Disabling filter kmotion" line can carry the real cause.
static LAST_RIFE_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// error/fatal lines of the RIFE filter, by its name or our label (redacted,
/// one line, bounded).
fn rife_error_text(prefix: &str, level: &str, text: &str) -> Option<String> {
    if level != "error" && level != "fatal" {
        return None;
    }
    if !(matches!(prefix.rsplit('/').next(), Some("rife" | "kmotion"))) {
        return None;
    }
    let one_line = crate::bridge::health::redact(text.trim()).replace(['\r', '\n'], " ");
    Some(one_line.chars().take(200).collect())
}

fn rife_error(evt: &MpvEvent) -> Option<String> {
    if evt.data.is_null() {
        return None;
    }
    let m = unsafe { &*(evt.data as *const MpvEventLogMessage) };
    if m.prefix.is_null() || m.text.is_null() || m.level.is_null() {
        return None;
    }
    let prefix = unsafe { CStr::from_ptr(m.prefix) }.to_string_lossy();
    let level = unsafe { CStr::from_ptr(m.level) }.to_string_lossy();
    let text = unsafe { CStr::from_ptr(m.text) }.to_string_lossy();
    rife_error_text(&prefix, &level, &text)
}

/// The failure text for `MotionFailed`: the remembered cause when
/// there is one, otherwise mpv's own line.
fn with_rife_cause(base: String) -> String {
    let cause = LAST_RIFE_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    match cause {
        Some(c) => format!("{base} ({c})"),
        None => base,
    }
}

/// The open in progress: its playlist entry (an END_FILE of any other entry
/// is a replaced file, never this one failing), how far it got, and the last
/// error mpv logged for it (URLs reduced to their host).
static ANALYSIS_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn analysis_epoch() -> u64 {
    ANALYSIS_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// Like `ANALYSIS_EPOCH`, but a seek leaves it alone: for work on the whole
/// file, which the playing position does not concern.
static MEDIA_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn media_epoch() -> u64 {
    MEDIA_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

static ENTRY: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static STAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static LAST_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Terminal transport fault recorded for the current playlist entry. During
/// `STAGE_OPENING` the first fault wins (later lines are its consequences);
/// once the file has loaded, each post-load terminal transport fault updates
/// the record so `on_eof` can tell a stream/seek failure apart from a natural
/// ending.
#[derive(Clone, Debug)]
struct FaultRecord {
    entry: i64,
    fault: crate::services::stream_caps::Fault,
    at: Instant,
    detail: String,
}

static FAULT: std::sync::Mutex<Option<FaultRecord>> = std::sync::Mutex::new(None);
/// The current entry's host (no path, query or credentials), for a failure
/// line written after mpv has let go of the file.
static HOST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The current entry's recorded transport fault, if any.
pub(crate) fn fault() -> Option<crate::services::stream_caps::Fault> {
    let entry = current_entry();
    FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().filter(|r| r.entry == entry).map(|r| r.fault)
}

/// The current entry's last transport fault and redacted detail line, if any.
pub(crate) fn last_fault(entry: i64) -> Option<(crate::services::stream_caps::Fault, String)> {
    FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|r| r.entry == entry)
        .map(|r| (r.fault, r.detail.clone()))
}

/// A terminal transport fault logged for `entry` within `within` (used by
/// `on_eof` so a stale error from an auxiliary track minutes earlier never
/// turns a genuine ending into a failure, while a seek/chunk failure that just
/// caused `eof-reached` always does).
pub(crate) fn recent_fault(entry: i64, within: Duration) -> Option<(crate::services::stream_caps::Fault, String)> {
    FAULT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|r| r.entry == entry && r.at.elapsed() <= within)
        .map(|r| (r.fault, r.detail.clone()))
}

fn record_error_line(line: String, now: Instant) {
    let parsed = crate::services::stream_caps::fault_of(&line);
    if let Some(fault) = parsed {
        let entry = current_entry();
        let stage = STAGE.load(std::sync::atomic::Ordering::SeqCst);
        let mut f = FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let update = stage >= STAGE_LOADED || f.as_ref().is_none_or(|r| r.entry != entry);
        if update {
            *f = Some(FaultRecord { entry, fault, at: now, detail: line.clone() });
        }
        drop(f);
        if stage >= STAGE_LOADED {
            let host = HOST.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            tracing::warn!(entry, ?fault, %host, detail = %line, "playback transport fault");
        }
    }
    *LAST_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = line;
}

/// The playlist entry mpv last started (`START_FILE`): events of any other
/// entry belong to a file already replaced.
pub(crate) fn current_entry() -> i64 {
    ENTRY.load(std::sync::atomic::Ordering::SeqCst)
}

/// The first playlist entry of the latest open (`app::open_media`). mpv
/// numbers entries upward, so an event of a lower entry belongs to a file
/// that open replaced, however late it arrives (the UI thread runs queued
/// events after the open).
static LIVE_FROM: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// An open replaced the playlist: entries below `first` are gone.
pub(crate) fn supersede_below(first: i64) {
    LIVE_FROM.fetch_max(first, std::sync::atomic::Ordering::SeqCst);
}

/// Whether an event of `entry` belongs to a file a newer open replaced
/// (`-1`, not known: never).
pub(crate) fn stale(entry: i64) -> bool {
    entry >= 0 && entry < LIVE_FROM.load(std::sync::atomic::Ordering::SeqCst)
}

/// The open's generation, made before its `loadfile`: the lowest entry id
/// the command can create. mpv allocates entry ids upward and never reuses
/// one, so every entry it holds (`held`), the one it last started and any
/// already superseded lie below it. Superseding from here, before the
/// command, leaves no window in which a late event of the replaced file is
/// taken for the new one.
pub(crate) fn begin_open(held: impl IntoIterator<Item = i64>) -> i64 {
    let live = LIVE_FROM.load(std::sync::atomic::Ordering::SeqCst);
    let floor = held.into_iter().chain([current_entry(), live - 1]).max().unwrap_or(0).max(-1) + 1;
    supersede_below(floor);
    floor
}

/// Whether a player event belongs to the file playing when it was sent
/// (position, duration, title, a filter's failure), not to the player as a
/// whole (pause, volume, window-driven Vision inputs).
pub(crate) fn file_scoped(ev: &PlayerEvent) -> bool {
    matches!(ev, PlayerEvent::TimePos(_) | PlayerEvent::Duration(_) | PlayerEvent::MediaTitle(_) | PlayerEvent::VisionShaderError(_) | PlayerEvent::MotionFailed(_))
}

impl PlayerEvent {
    /// The playlist entry a lifecycle event is about.
    pub(crate) fn entry(&self) -> Option<i64> {
        match self {
            Self::FileLoaded { entry } | Self::PlaybackRestart { entry } | Self::Eof { entry } | Self::EndFile { entry, .. } => Some(*entry),
            _ => None,
        }
    }
}
const STAGE_OPENING: u8 = 0;
const STAGE_LOADED: u8 = 1;
const STAGE_PLAYING: u8 = 2;

/// Where a failed open stopped, from mpv's error code and the last event seen.
pub(crate) fn failure_stage(stage: u8, code: i32) -> &'static str {
    match (stage, code) {
        // mpv's client API: -16 nothing to play, -17 unknown format.
        (STAGE_OPENING, -16) => "tracks: nothing to play",
        (STAGE_OPENING, -17) => "demuxer: format not recognised",
        (STAGE_OPENING, -18) => "unsupported",
        (STAGE_OPENING, _) => "http/stream open",
        (STAGE_LOADED, _) => "decoder / first frame",
        _ => "playback (stream dropped or decoder error)",
    }
}

/// An mpv error line worth keeping for a failed open: not the renderer's.
fn open_error(evt: &MpvEvent) -> Option<String> {
    if evt.data.is_null() {
        return None;
    }
    let m = unsafe { &*(evt.data as *const MpvEventLogMessage) };
    if m.prefix.is_null() || m.text.is_null() {
        return None;
    }
    let prefix = unsafe { CStr::from_ptr(m.prefix) }.to_string_lossy();
    if prefix.starts_with("vo") {
        return None;
    }
    let text = unsafe { CStr::from_ptr(m.text) }.to_string_lossy();
    let line = format!("[{prefix}] {}", crate::bridge::health::redact(text.trim()));
    Some(line.chars().take(200).collect())
}

/// Receives player events on the mpv-events thread. The implementation
/// (in `main`) marshals them onto the Slint UI thread.
pub type EventSink = Arc<dyn Fn(PlayerEvent) + Send + Sync>;

/// How often the decode sample below is taken while a file plays.
const DECODE_SAMPLE_EVERY: Duration = Duration::from_secs(5);

/// How long after a file loads the first sample is taken. `hwdec-current` is
/// not resolved yet at `FILE_LOADED` — asked there it answers nothing, and the
/// first line of every report read as a failure.
const FIRST_SAMPLE_AFTER: Duration = Duration::from_secs(1);

/// What the GPU is actually doing, for `tools/bench-linux.sh` and for anyone
/// diagnosing a machine by hand. Debug level only, and gated by
/// `tracing::enabled!` so a normal run reads no properties at all.
///
/// `hwdec-current` is the authoritative answer, not mpv's own log: the log says
/// the same thing, but only at verbose level, buried in everything else it
/// prints, and worded differently between releases. `no` here means the CPU is
/// decoding — on AMD that usually means the VA display never opened, which is a
/// silent failure otherwise.
fn log_decode_sample(mpv: &MpvPlayer) {
    let prop = |name: &str| mpv.get_property_string(name).unwrap_or_else(|_| "?".into());
    tracing::debug!(
        "decoder in use: {} | vo={} codec={} {}x{} fps={} dropped={} delayed={} mistimed={} sync={} ratio={} jitter={} interp={} display={}",
        prop("hwdec-current"),
        prop("current-vo"),
        prop("video-format"),
        mpv.get_num::<u32>("video-params/w", 0),
        mpv.get_num::<u32>("video-params/h", 0),
        prop("estimated-vf-fps"),
        prop("frame-drop-count"),
        prop("vo-delayed-frame-count"),
        prop("mistimed-frame-count"),
        prop("display-sync-active"),
        prop("vsync-ratio"),
        prop("vsync-jitter"),
        prop("interpolation"),
        prop("display-fps"),
    );
    if crate::services::video::ab("sample") == Some("yes") {
        tracing::debug!(
            "motion sample: pts={} source={} mode={} av={} decoder_drop={} seeking={} cache={} pause={} speed={} audio={} fmt={} transfer={}",
            prop("time-pos"), prop("container-fps"), prop("video-sync"), prop("avsync"),
            prop("decoder-frame-drop-count"), prop("seeking"), prop("paused-for-cache"),
            prop("pause"), prop("speed"), prop("audio-codec-name"), prop("video-out-params/hw-pixelformat"),
            prop("video-out-params/gamma"),
        );
    }
}

/// Spawn a named background thread that polls mpv events and forwards them to
/// the sink as typed `PlayerEvent`s.
static LOADED_PATH: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The path of the file the latest `FileLoaded` announced, read on the event
/// thread before the event was sent.
pub fn loaded_path() -> Option<String> {
    LOADED_PATH.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

pub fn start_event_loop(mpv: Arc<MpvPlayer>, app: Arc<AppState>, sink: EventSink) {
    std::thread::Builder::new()
        .name("mpv-events".into())
        .spawn(move || {
            run_loop(&mpv, &app, &sink);
        })
        .expect("Failed to spawn mpv event loop thread");
}

/// Whether the UI needs high-frequency (~15 Hz) `time-pos` updates (controls
/// visible, skip/autonext card up, or still opening). While hidden during
/// steady playback, `time-pos` is throttled to 4 Hz (250 ms) to cut UI thread
/// wakeups by ~73 % while keeping SmartSkip and keyboard seeks accurate.
static FAST_TIMEPOS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn set_fast_timepos(fast: bool) {
    FAST_TIMEPOS.store(fast, std::sync::atomic::Ordering::Relaxed);
}

const TIMEPOS_FAST: Duration = Duration::from_millis(66);
const TIMEPOS_QUIET: Duration = Duration::from_millis(250);
const PERIODIC_SAVE_EVERY: Duration = Duration::from_secs(30);

/// Next `mpv_wait_event` timeout in seconds. Blocks indefinitely (`-1.0`) when
/// idle or paused (zero wakeups), wakes at 20 Hz only while AB-loop is armed
/// and actively playing, and otherwise sleeps until the next periodic save or
/// debug decode sample.
fn wait_timeout(
    has_file: bool,
    paused: bool,
    ab_armed: bool,
    next_sample: Option<Instant>,
    last_save: Instant,
    now: Instant,
) -> f64 {
    if ab_armed && has_file && !paused {
        return 0.05;
    }
    if !has_file || paused {
        return next_sample
            .filter(|_| has_file)
            .map_or(-1.0, |due| due.saturating_duration_since(now).as_secs_f64().clamp(0.05, 5.0));
    }
    let until_save = PERIODIC_SAVE_EVERY.saturating_sub(now.saturating_duration_since(last_save)).as_secs_f64().max(0.1);
    match next_sample {
        Some(due) => until_save.min(due.saturating_duration_since(now).as_secs_f64().max(0.05)),
        None => until_save,
    }
}

fn run_loop(mpv: &MpvPlayer, app: &AppState, sink: &EventSink) {
    let mut last_save = Instant::now();
    let mut last_saved: Option<(i64, f64)> = None;
    let mut has_file = false;
    let mut paused = false;
    // Throttle high-frequency time-pos updates (~60Hz from mpv) to ~15Hz while
    // HUD/cards are visible and ~4Hz when hidden. Other events pass instantly.
    let mut last_timepos = Instant::now();
    // The latest throttled-away `time-pos`, delivered once its gap has passed:
    // paused, a seek sends one update and nothing follows, so dropping it
    // left the UI (and SmartSkip's clock) at the pre-seek time.
    let mut pending_timepos: Option<PlayerEvent> = None;
    let timepos_gap = || if FAST_TIMEPOS.load(std::sync::atomic::Ordering::Relaxed) { TIMEPOS_FAST } else { TIMEPOS_QUIET };
    // Whether anyone is listening, decided once: the decode sample costs a
    // handful of property reads and is worth nothing at the default level.
    let sampling = tracing::enabled!(tracing::Level::DEBUG) || super::motion_trace::enabled();
    // When the next decode sample is due, or `None` — no file yet, or nobody
    // watching at debug level, which is every ordinary run.
    let mut next_sample: Option<Instant> = None;

    // Error lines name why an open failed (and which shader libplacebo refused).
    mpv.request_log_messages("error").log_err("log level");
    mpv.hook_add("on_preloaded").log_err("preloaded hook");
    mpv.hook_add("on_load").log_err("load hook");
    loop {
        let mut timeout = wait_timeout(has_file, paused, state::ab_loop::is_armed(), next_sample, last_save, Instant::now());
        if pending_timepos.is_some() {
            let rem = timepos_gap().saturating_sub(last_timepos.elapsed()).as_secs_f64().max(0.005);
            timeout = if timeout < 0.0 { rem } else { timeout.min(rem) };
        }
        let evt = mpv.wait_event(timeout);
        if pending_timepos.is_some() && last_timepos.elapsed() >= timepos_gap() {
            if let Some(pe) = pending_timepos.take() {
                last_timepos = Instant::now();
                sink(pe);
            }
        }

        match evt.event_id {
            MPV_EVENT_PROPERTY_CHANGE => {
                if evt.data.is_null() {
                    continue;
                }
                if let Some(mut pe) = read_property_change(evt) {
                    if let PlayerEvent::PausedForCache(p) = pe {
                        super::motion_trace::discontinuity(if p { "buffer start" } else { "buffer end" });
                    }
                    if let PlayerEvent::Pause(p) = pe {
                        super::motion_trace::discontinuity(if p { "pause" } else { "resume" });
                        paused = p;
                        if p {
                            set_fast_timepos(true);
                        }
                    }
                    if let PlayerEvent::Eof { entry } = &mut pe {
                        *entry = current_entry();
                        if stale(*entry) {
                            continue;
                        }
                    }
                    if matches!(pe, PlayerEvent::TimePos(_)) {
                        if last_timepos.elapsed() >= timepos_gap() {
                            last_timepos = Instant::now();
                            pending_timepos = None;
                            sink(pe);
                        } else {
                            pending_timepos = Some(pe);
                        }
                    } else {
                        sink(pe);
                    }
                }
            }

            MPV_EVENT_FILE_LOADED => {
                STAGE.store(STAGE_LOADED, std::sync::atomic::Ordering::SeqCst);
                let entry = current_entry();
                // Replaced already: no resume, no track restore, no event.
                if stale(entry) {
                    tracing::debug!(entry, "file-loaded of a replaced entry dropped");
                    continue;
                }
                has_file = true;
                last_save = Instant::now();
                last_saved = None;
                set_fast_timepos(true);
                // Opening succeeded: clear any non-fatal pre-load fault before
                // issuing resume so post-load transport faults belong strictly
                // to playback/seek of this loaded entry.
                *FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                state::ab_loop::clear();
                if let Some(pos) = take_pending_resume_for(entry) {
                    crate::bridge::playback::resume(mpv, entry, pos);
                }
                restore_saved_tracks(mpv, app);
                if sampling {
                    next_sample = Some(Instant::now() + FIRST_SAMPLE_AFTER);
                }
                // Read here, off the UI thread: there the first file's read
                // of `path` waited ~262 ms on mpv's core (STATUS).
                *LOADED_PATH.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = mpv.get_property_string("path").ok();
                sink(PlayerEvent::FileLoaded { entry });
            }

            MPV_EVENT_PLAYBACK_RESTART => {
                super::motion_trace::discontinuity("restart");
                crate::bridge::motion::note_shown();
                tracing::debug!("player: playback restart");
                STAGE.store(STAGE_PLAYING, std::sync::atomic::Ordering::SeqCst);
                if !stale(current_entry()) {
                    sink(PlayerEvent::PlaybackRestart { entry: current_entry() });
                }
            }

            MPV_EVENT_LOG_MESSAGE => {
                if let Some(text) = shader_failure(evt) {
                    sink(PlayerEvent::VisionShaderError(text));
                } else if let Some(text) = rife_error(evt) {
                    tracing::warn!(error = %text, "motion: RIFE error");
                    super::motion_trace::event("rife error");
                    *LAST_RIFE_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
                } else if let Some(text) = motion_failure(evt) {
                    sink(PlayerEvent::MotionFailed(with_rife_cause(text)));
                } else if let Some(line) = open_error(evt) {
                    record_error_line(line, Instant::now());
                }
            }

            // `on_load`: nothing was asked for yet. `on_preloaded`: the file is
            // open and no decoder exists yet.
            super::types::MPV_EVENT_HOOK => {
                if !evt.data.is_null() {
                    // SAFETY: MPV_EVENT_HOOK carries an mpv_event_hook, valid until the next wait.
                    let hook = unsafe { &*evt.data.cast::<super::types::MpvEventHook>() };
                    // SAFETY: mpv names every hook event.
                    let loading = !hook.name.is_null() && unsafe { std::ffi::CStr::from_ptr(hook.name) } == c"on_load";
                    let id = hook.id;
                    if loading {
                        // Only where the bytes come from changes: `path` stays the file's own address.
                        let local = mpv.get_property_string("path").ok().and_then(|p| crate::services::fusion::loopback::boost::address(&p));
                        if let Some(local) = local {
                            mpv.set::<&str>("stream-open-filename", &local).log_err("read through the bridge");
                        }
                    } else {
                        crate::bridge::motion::before_decoder(mpv, app);
                    }
                    mpv.hook_continue(id);
                }
            }
            super::types::MPV_EVENT_SEEK => {
                super::motion_trace::discontinuity("seek");
                crate::bridge::motion::note_seek();
                ANALYSIS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            MPV_EVENT_START_FILE => {
                super::motion_trace::discontinuity("open");
                ANALYSIS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                MEDIA_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::services::fusion::sync::new_media();
                pending_timepos = None;
                if !evt.data.is_null() {
                    ENTRY.store(unsafe { (*(evt.data as *const MpvEventStartFile)).playlist_entry_id }, std::sync::atomic::Ordering::SeqCst);
                }
                STAGE.store(STAGE_OPENING, std::sync::atomic::Ordering::SeqCst);
                *HOST.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = mpv.get_property_string("path").ok().filter(|p| p.contains("://")).map_or_else(|| "local".to_owned(), |p| crate::services::stream_caps::host_of(&p));
                LAST_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                *FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }

            MPV_EVENT_END_FILE => {
                super::motion_trace::discontinuity("end");
                let entry = if evt.data.is_null() { -1 } else { unsafe { (*(evt.data as *const MpvEventEndFile)).playlist_entry_id } };
                // A file a newer open replaced: its position was saved by that
                // open, and `current_file` may already name the new one.
                if stale(entry) {
                    tracing::debug!(entry, "end-file of a replaced entry dropped");
                    continue;
                }
                ANALYSIS_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                MEDIA_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::services::fusion::sync::new_media();
                has_file = false;
                next_sample = None;
                save_position(mpv, app);
                let failed = !evt.data.is_null() && {
                    let e = unsafe { &*(evt.data as *const MpvEventEndFile) };
                    // An entry other than the one now opening: a file we
                    // replaced, whose end says nothing about the new one.
                    let current = e.playlist_entry_id == ENTRY.load(std::sync::atomic::Ordering::SeqCst);
                    if e.reason == MPV_END_FILE_REASON_ERROR && current {
                        let stage = failure_stage(STAGE.load(std::sync::atomic::Ordering::SeqCst), e.error);
                        let detail = LAST_ERROR.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        let fault = fault().or_else(|| {
                            // The end code alone names the fault (an HTML body):
                            // kept so the failover sees it (`last_fault`).
                            let f = crate::services::stream_caps::fault_of_end(e.error)?;
                            *FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FaultRecord { entry: e.playlist_entry_id, fault: f, at: Instant::now(), detail: detail.clone() });
                            Some(f)
                        });
                        let host = HOST.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        tracing::warn!(stage, code = e.error, ?fault, %host, detail = %detail, "open/playback failed");
                    }
                    e.reason == MPV_END_FILE_REASON_ERROR && current
                };
                sink(PlayerEvent::EndFile { failed, entry });
            }

            MPV_EVENT_SHUTDOWN => {
                save_position(mpv, app);
                break;
            }

            _ => {}
        }

        // AB loop enforcement runs at ~20 Hz only while armed and playing.
        enforce_ab_loop(mpv);

        if has_file && next_sample.is_some_and(|due| Instant::now() >= due) {
            super::motion_trace::sample(mpv);
            if tracing::enabled!(tracing::Level::DEBUG) { log_decode_sample(mpv); }
            let interval = if super::motion_trace::enabled() || crate::services::video::ab("sample") == Some("yes") {
                Duration::from_secs(1)
            } else {
                DECODE_SAMPLE_EVERY
            };
            next_sample = Some(Instant::now() + interval);
        }

        // Periodic position save every 30 seconds while actively playing and
        // only when the playhead actually moved (never rewrite config.json
        // while paused or idle).
        if has_file && !paused && last_save.elapsed() >= PERIODIC_SAVE_EVERY {
            last_save = Instant::now();
            let entry = current_entry();
            let raw = mpv.get::<f64>("time-pos").unwrap_or(0.0);
            let moved = last_saved.is_none_or(|(e, p)| e != entry || (raw - p).abs() >= 2.0);
            if moved {
                save_position(mpv, app);
                last_saved = Some((entry, raw));
            }
        }
    }
}

/// Manual A-B loop enforcement. Cheap when not armed (2 atomic loads). When
/// armed, polls time-pos directly from mpv and seeks if past B.
fn enforce_ab_loop(mpv: &MpvPlayer) {
    if !state::ab_loop::is_armed() { return; }
    let Ok(pos) = mpv.get::<f64>("time-pos") else { return };
    if let Some(target) = state::ab_loop::check(pos) {
        mpv.command(&["seek", &target.to_string(), "absolute+exact"]).log_err("ab-loop seek");
    }
}

fn restore_saved_tracks(mpv: &MpvPlayer, app: &AppState) {
    let _ = app.with(|settings, current_file| {
        if !settings.remember_selections { return; }
        let Some(path) = current_file.as_ref() else { return };
        let (audio, sub) = settings.get_saved_tracks(path);
        if let Some(id) = audio {
            mpv.set::<&str>("aid", &id.to_string()).log_err("restore audio track");
        }
        if let Some(id) = sub {
            mpv.set::<&str>("sid", &id.to_string()).log_err("restore subtitle track");
            mpv.set::<&str>("sub-visibility", "yes").log_err("restore subtitle visibility");
        }
    });
}

/// Persist the playhead for the file being played, so reopening resumes there.
///
/// Called on END_FILE, on SHUTDOWN and every 30s from the loop below — and from
/// `main` on quit, which is the one exit none of those cover.
pub(crate) fn save_position(mpv: &MpvPlayer, app: &AppState) {
    let raw = mpv.get::<f64>("time-pos").unwrap_or(0.0);
    let dur = mpv.get::<f64>("duration").unwrap_or(0.0);
    let pos = crate::bridge::playback::watched_pos(raw, dur);
    if pos <= 1.0 { return; }
    let _ = app.with(|settings, current_file| {
        if let Some(path) = current_file.as_ref() {
            let title = mpv.get_property_string("filename").unwrap_or_default();
            settings.touch_recent(path, &title, pos);
            settings.save().log_err("save position");
        }
    });
}

fn read_property_change(evt: &MpvEvent) -> Option<PlayerEvent> {
    let prop = unsafe { &*(evt.data as *const MpvEventProperty) };
    if !prop.name.is_null() {
        let name = unsafe { CStr::from_ptr(prop.name) }.to_bytes();
        if name == b"track-list" {
            return Some(PlayerEvent::TracksChanged);
        }
        if VISION_WATCHED.iter().any(|w| w.as_bytes() == name) {
            return Some(PlayerEvent::VisionInputsChanged);
        }
        if name == b"display-fps" { return Some(PlayerEvent::DisplayChanged); }
        if MOTION_WATCHED.iter().any(|w| w.as_bytes() == name) {
            return Some(PlayerEvent::MotionInputsChanged);
        }
    }
    if prop.name.is_null() || prop.data.is_null() {
        return None; // Property value unavailable (e.g. during init).
    }
    let name = unsafe { CStr::from_ptr(prop.name).to_str().ok()? };
    unsafe {
        match (name, prop.format) {
            ("time-pos", MPV_FORMAT_DOUBLE) => Some(PlayerEvent::TimePos(*(prop.data as *const f64))),
            ("duration", MPV_FORMAT_DOUBLE) => Some(PlayerEvent::Duration(*(prop.data as *const f64))),
            // Only the rising edge: the property goes back to false on every load.
            ("eof-reached", MPV_FORMAT_FLAG) => (*(prop.data as *const i32) != 0).then_some(PlayerEvent::Eof { entry: -1 }),
            ("pause", MPV_FORMAT_FLAG) => Some(PlayerEvent::Pause(*(prop.data as *const i32) != 0)),
            ("paused-for-cache", MPV_FORMAT_FLAG) => Some(PlayerEvent::PausedForCache(*(prop.data as *const i32) != 0)),
            ("volume", MPV_FORMAT_DOUBLE) => Some(PlayerEvent::Volume(*(prop.data as *const f64))),
            ("sid", MPV_FORMAT_STRING) => {
                let ptr = *(prop.data as *const *const c_char);
                let selected = !ptr.is_null() && CStr::from_ptr(ptr).to_str().ok()
                    .and_then(|s| s.parse::<i64>().ok()).is_some_and(|id| id > 0);
                Some(PlayerEvent::SubtitleSelected(selected))
            }
            ("filename", MPV_FORMAT_STRING) => {
                let ptr = *(prop.data as *const *const c_char);
                if ptr.is_null() {
                    return None;
                }
                CStr::from_ptr(ptr).to_str().ok().map(|s| PlayerEvent::MediaTitle(s.to_owned()))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::VISION_WATCHED;

    #[test]
    fn rife_error_lines_are_captured() {
        use super::{rife_error_text as rife, with_rife_cause, LAST_RIFE_ERROR};
        assert!(rife("rife", "error", "rife.dll has no rife_open:\nboom").is_some_and(|t| !t.contains('\n') && t.contains("boom")));
        assert!(rife("kmotion", "fatal", "x").is_some());
        assert!(rife("rife", "info", "x").is_none());
        assert!(rife("vf", "error", "x").is_none() && rife("kmotionup", "error", "x").is_none());
        *LAST_RIFE_ERROR.lock().unwrap() = Some("cause".into());
        assert_eq!(with_rife_cause("base".into()), "base (cause)");
        assert_eq!(with_rife_cause("base".into()), "base");
    }

    #[test]
    fn motion_failure_requires_a_disabled_owned_filter() {
        use super::{motion_failure, MpvEvent, MpvEventLogMessage, MPV_EVENT_LOG_MESSAGE};
        for (prefix, text, failed) in [
            (c"kmotion", c"kmotion transient error, reinitializing...\n", false),
            (c"vf", c"Disabling filter other because it has failed.\n", false),
            (c"vf", c"Disabling filter kmotion because it has failed.\n", true),
            (c"vf", c"Disabling filter kmotionup because it has failed.\n", true),
        ] {
            let mut log = MpvEventLogMessage { prefix: prefix.as_ptr(), level: c"error".as_ptr(), text: text.as_ptr(), log_level: 0 };
            let event = MpvEvent { event_id: MPV_EVENT_LOG_MESSAGE, error: 0, reply_userdata: 0, data: (&raw mut log).cast() };
            assert_eq!(motion_failure(&event).is_some(), failed);
        }
    }

    /// Whole node maps are notified without value comparison and flood the
    /// debounce; only scalar sub-properties may be watched.
    #[test]
    fn vision_watches_only_scalar_subproperties() {
        for name in VISION_WATCHED {
            assert!(name.contains('/'), "{name} is a whole map");
        }
        assert!(VISION_WATCHED.contains(&"osd-dimensions/w") && VISION_WATCHED.contains(&"video-params/dw"));
    }

    #[test]
    fn replaced_entries_are_stale_whatever_arrives_late() {
        use super::{stale, supersede_below, PlayerEvent};
        // Ids only grow; an open of B (first id 7) after A (id 5).
        supersede_below(7);
        assert!(stale(5) && stale(6), "A's late events");
        assert!(!stale(7) && !stale(8), "B and what follows it");
        assert!(!stale(-1), "entry unknown: never dropped");
        supersede_below(3);
        assert!(stale(6), "an older open never brings A back");
        // The generation is made before the command: above all held entries.
        let floor = super::begin_open([7, 9]);
        assert!(floor >= 10, "above every held entry");
        assert!(stale(9) && !stale(floor), "the replaced file's late events never pass");
        assert!(super::begin_open([]) >= floor, "never below an earlier open");
        for e in [PlayerEvent::FileLoaded { entry: 5 }, PlayerEvent::PlaybackRestart { entry: 5 }, PlayerEvent::Eof { entry: 5 }, PlayerEvent::EndFile { failed: true, entry: 5 }] {
            assert_eq!(e.entry(), Some(5));
        }
        assert_eq!(PlayerEvent::Volume(1.0).entry(), None, "not a lifecycle event: never gated");
    }

    #[test]
    fn open_failure_codes_name_their_stage() {
        // mpv client API: -16 nothing to play, -17 unknown format (an HTML
        // page answered for a video, checked live in stream_caps).
        assert_eq!(super::failure_stage(super::STAGE_OPENING, -16), "tracks: nothing to play");
        assert_eq!(super::failure_stage(super::STAGE_OPENING, -17), "demuxer: format not recognised");
        assert_eq!(super::failure_stage(super::STAGE_OPENING, -13), "http/stream open");
    }

    #[test]
    fn motion_metadata_and_cache_pause_emit_events() {
        use super::{read_property_change, MpvEvent, MpvEventProperty, MPV_EVENT_PROPERTY_CHANGE, MPV_FORMAT_FLAG};
        for name in [c"hwdec-current", c"video-params/hw-pixelformat", c"video-params/pixelformat", c"container-fps"] {
            let mut prop = MpvEventProperty { name: name.as_ptr(), format: 0, data: std::ptr::null_mut() };
            let ev = MpvEvent { event_id: MPV_EVENT_PROPERTY_CHANGE, error: 0, reply_userdata: 0, data: (&raw mut prop).cast() };
            assert!(read_property_change(&ev).is_some(), "missed property {name:?}");
        }
        let mut display = MpvEventProperty { name: c"display-fps".as_ptr(), format: 0, data: std::ptr::null_mut() };
        let ev = MpvEvent { event_id: MPV_EVENT_PROPERTY_CHANGE, error: 0, reply_userdata: 0, data: (&raw mut display).cast() };
        assert!(matches!(read_property_change(&ev), Some(super::PlayerEvent::DisplayChanged)));
        let mut flag: i32 = 1;
        let mut prop = MpvEventProperty { name: c"paused-for-cache".as_ptr(), format: MPV_FORMAT_FLAG, data: (&raw mut flag).cast() };
        let ev = MpvEvent { event_id: MPV_EVENT_PROPERTY_CHANGE, error: 0, reply_userdata: 0, data: (&raw mut prop).cast() };
        assert!(read_property_change(&ev).is_some(), "missed paused-for-cache");
    }

    #[test]
    fn post_load_transport_faults_record_and_expire() {
        use super::{fault, last_fault, recent_fault, record_error_line, ENTRY, FAULT, STAGE, STAGE_LOADED, STAGE_OPENING};
        use crate::services::stream_caps::Fault;
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};

        let entry = 9991;
        ENTRY.store(entry, Ordering::SeqCst);
        STAGE.store(STAGE_OPENING, Ordering::SeqCst);
        *FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        // During opening, first transport fault wins over later consequences.
        let now = Instant::now();
        record_error_line("[curl] HTTP error 403".into(), now);
        record_error_line("[curl] transfer failed: Timeout was reached".into(), now);
        assert_eq!(fault(), Some(Fault::Http(403)));

        // After load, each terminal transport fault updates detail & recency.
        STAGE.store(STAGE_LOADED, Ordering::SeqCst);
        record_error_line("[curl] Server sent back no data at offset 4194304".into(), now);
        assert_eq!(fault(), Some(Fault::EarlyEof));
        assert_eq!(last_fault(entry).map(|(f, _)| f), Some(Fault::EarlyEof));
        assert!(recent_fault(entry, Duration::from_secs(20)).is_some());
        assert!(recent_fault(entry + 1, Duration::from_secs(20)).is_none(), "entry scoped");

        // Stale fault outside window does not fire recent_fault, while last_fault keeps detail.
        if let Some(old) = now.checked_sub(Duration::from_secs(30)) {
            record_error_line("[curl] HTTP error 403".into(), old);
            assert!(recent_fault(entry, Duration::from_secs(20)).is_none());
            assert_eq!(last_fault(entry).map(|(f, _)| f), Some(Fault::Http(403)));
        }

        *FAULT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    #[test]
    fn event_loop_blocks_when_idle_or_paused_and_polls_only_for_ab_loop() {
        use super::wait_timeout;
        use std::time::{Duration, Instant};

        let now = Instant::now();
        assert_eq!(wait_timeout(false, false, false, None, now, now), -1.0, "idle blocks forever");
        assert_eq!(wait_timeout(false, false, true, None, now, now), -1.0, "idle with stale ab flag still blocks");
        assert_eq!(wait_timeout(true, true, false, None, now, now), -1.0, "paused without sampling blocks forever");
        assert_eq!(wait_timeout(true, true, true, None, now, now), -1.0, "paused with ab-loop blocks forever");
        assert!((wait_timeout(true, false, true, None, now, now) - 0.05).abs() < 1e-9, "playing with ab-loop polls at 20 Hz");
        let t_play = wait_timeout(true, false, false, None, now, now);
        assert!(t_play >= 29.0 && t_play <= 30.0, "playing waits until periodic save: {t_play}");
        let due = now + Duration::from_secs(2);
        let t_dbg = wait_timeout(true, false, false, Some(due), now, now);
        assert!(t_dbg >= 1.9 && t_dbg <= 2.1, "debug sample shortens wait: {t_dbg}");
    }
}
