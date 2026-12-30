//! SmartSkip in the player: one play session at a time, its sources, the
//! skip panel and the next-episode card.
//!
//! - A session starts at FILE_LOADED and is identified by `gen`; every async
//!   answer carries the `gen` it was asked for and is dropped if the user has
//!   moved on (another episode, another source, the player closed).
//! - Nothing is asked before the first time update with a known duration, so
//!   opening a video never waits on SmartSkip.
//! - Online lookups for catalog episodes: with the plugin's public ids, or
//!   with an IMDb id found from the title and year when it gives none.
//! - Local analysis, one worker at a time: local files after 10 s of
//!   playback; catalog streams from what mpv has already buffered
//!   (`smartskip::stream`), never a second download.
//! - The countdown runs on media time (`segment::Flow`), so pause and buffering
//!   hold it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, SharedString};

use crate::bridge::runtime;
use crate::error::LogErr;
use crate::services::playlist::PlaylistService;
use crate::services::smartskip::segment::{self, Cmd, Flow, FlowCfg, Kind, Manual, Segment, Source, View};
use crate::services::smartskip::{audio, fingerprint, local, online, refine, store, stream, subtitle, visual, vsig, SmartSkipSettings};
use crate::services::subtitle_extract::SubEntry;
use crate::services::tracks::TracksService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, Shell};

/// The catalog episode `catalog::play_episode` is about to hand to mpv.
#[derive(Clone, Debug, Default)]
pub(crate) struct CatalogCtx {
    pub url: String,
    /// provider|series|SxEy — what learned data and corrections are filed under.
    pub content: String,
    pub ids: online::Ids,
    /// For finding an IMDb id when `ids` is empty.
    pub title: String,
    pub year: Option<i32>,
    pub series: bool,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub anime: bool,
    pub first_of_season: bool,
    pub next_still: String,
    pub next_headers: Vec<(String, String)>,
}

#[derive(Default)]
struct Sess {
    gen: u64,
    cfg: SmartSkipSettings,
    pending_cat: Option<CatalogCtx>,
    cat: Option<CatalogCtx>,
    path: String,
    content: String,
    /// Show + season the user-approved template is filed under (`series_key`).
    series: Option<String>,
    version: String,
    started: bool,
    flow: Option<Flow>,
    /// Learned / online / fingerprint candidates (chapters kept apart).
    cands: Vec<Segment>,
    chapter_segs: Vec<Segment>,
    chapters_seen: Option<usize>,
    tasks: Vec<tokio::task::AbortHandle>,
    played: f64,
    last_t: Option<f64>,
    local_started: bool,
    first_of_season: bool,
    /// The last-seconds suggestion card (no outro known) was dismissed.
    fallback_dismissed: bool,
    shown: Option<View>,
    stream: StreamProg,
    diag: Diag,
    /// Audio around candidate intro ends (refine), and windows already tried.
    quiet: Vec<refine::Window>,
    refine_tried: Vec<(f64, f64)>,
    refine_look: Option<std::time::Instant>,
    /// Observed duration for this file (avoids per-tick mpv FFI reads).
    duration: f64,
    /// Cached local playlist next-item check (`None` until queried or invalidated).
    local_has_next: Option<bool>,
    /// Observed `paused-for-cache` state (avoids polling mpv FFI).
    paused_for_cache: bool,
    /// Loaded external ASS/SRT subtitle entries (for cue detection & dialogue veto).
    sub_entries: Vec<SubEntry>,
    sub_path_seen: String,
    sub_checked: bool,
    sub_revision: u64,
}

/// Settings → SmartSkip → Tanılama. Public ids, counts and reasons only:
/// never a URL, header, cookie or media.
#[derive(Default, Clone)]
struct Diag {
    ids: String,
    apis: Vec<(&'static str, String)>,
    local: String,
    evidence: String,
    reason: String,
}

/// Streams: which parts were taken from mpv's cache.
#[derive(Default)]
struct StreamProg {
    last_look: Option<std::time::Instant>,
    /// Cache end at the previous look (is it still growing?).
    prev_head: Option<f64>,
    /// Head stretches heard so far (loaded from the store on the first look).
    head_cov: Option<Vec<(f64, f64)>>,
    /// Stored audio exists: compare it once against the current season.
    recheck: bool,
    head_done: bool,
    tail_done: bool,
    /// End of the partial tail heard before the end of the stream was cached.
    tail_upto: f64,
    /// Cached audio track identity for stream fingerprinting.
    identity: Option<String>,
    /// Picture credits (`visual`): next slice start, frames so far, whether
    /// every second was looked at, last answer, finished.
    vis_next: Option<f64>,
    vis: Vec<visual::Facts>,
    /// Tail stretches never looked at (cache jumps, strided 4K slices,
    /// slices given up after failing): credits near them are not dense.
    vis_holes: Vec<(f64, f64)>,
    /// Consecutive failed picture slices at the current cursor.
    vis_fail: u8,
    /// Failed head/tail dumps this session (retried up to `STREAM_RETRIES`).
    fail: u8,
    vis_last: Option<visual::Credits>,
    vis_done: bool,
    /// Slices seen only at keyframes (4K scout without a hit): a short
    /// post-credits scene can hide between keyframes, so credits overlapping
    /// them never advance on their own.
    vis_scout: Vec<(f64, f64)>,
    /// Single-episode audio stats accumulated from already-dumped head/tail slices.
    head_audio: Vec<audio::FrameStats>,
    head_mel: Vec<[f32; 20]>,
    tail_audio: Vec<audio::FrameStats>,
    tail_mel: Vec<[f32; 20]>,
    /// Season references usable for the audio of this play (same audio,
    /// compatible cut), counted on the first look. 4K streams decode the head
    /// picture (`vsig`) only when the audio has none (first dub episode).
    audio_refs: usize,
    /// Head picture decode gave up (ffmpeg error): audio only from now on.
    vhead_off: bool,
}

/// Disk written per picture slice at most (the stream's own bytes).
const VIS_BUDGET: f64 = 16.0 * 1024.0 * 1024.0;
/// Tries per picture slice before it is left as a hole.
const VIS_RETRIES: u8 = 3;
/// Failed head/tail dumps re-planned per session before giving up.
const STREAM_RETRIES: u8 = 3;

/// The session a blocking dump belongs to; it stops when this moves on.
static CUR_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static S: RefCell<Sess> = RefCell::default();
}

/// One local analysis at a time, across sessions.
static LOCAL_BUSY: AtomicBool = AtomicBool::new(false);
struct BusyGuard;
impl Drop for BusyGuard {
    fn drop(&mut self) {
        LOCAL_BUSY.store(false, Ordering::SeqCst);
    }
}

/// Media seconds of playback before local analysis may start.
const LOCAL_AFTER: f64 = 10.0;
/// New sibling files fingerprinted per run (cached ones are free).
const NEW_SIBLINGS_PER_RUN: usize = 2;

fn track_task(s: &mut Sess, task: tokio::task::AbortHandle) {
    s.tasks.retain(|t| !t.is_finished());
    s.tasks.push(task);
}

fn abort_tasks(s: &mut Sess) {
    for t in s.tasks.drain(..) {
        t.abort();
    }
}

fn hide_all(ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    sh.set_sk_show(false);
    sh.set_sk_undo(false);
    if sh.get_autonext_sk() {
        sh.set_autonext_sk(false);
        sh.set_autonext_show(false);
    }
}

/// Settings changed (startup, settings page).
pub(crate) fn set_settings(ui: &MainWindow, cfg: SmartSkipSettings) {
    let off = !cfg.enabled;
    S.with(|s| {
        let mut s = s.borrow_mut();
        s.cfg = cfg;
        if off {
            // Fully off: nothing keeps running.
            abort_tasks(&mut s);
            s.flow = None;
            publish_known(&[]);
            s.started = false;
            s.sub_checked = false;
            s.sub_path_seen.clear();
            s.shown = None;
        }
    });
    if off {
        hide_all(ui);
    } else {
        refresh_cfg(ui);
    }
}

/// Called right before a catalog stream is opened.
pub(crate) fn set_catalog(ctx: CatalogCtx) {
    S.with(|s| s.borrow_mut().pending_cat = Some(ctx));
}

/// Observed `duration` from mpv (avoids FFI read on every `on_time` tick).
pub(crate) fn on_duration(d: f64) {
    if d.is_finite() && d > 0.0 {
        S.with(|s| s.borrow_mut().duration = d);
    }
}

/// Observed `paused-for-cache` state from mpv.
pub(crate) fn on_paused_for_cache(paused: bool) {
    S.with(|s| s.borrow_mut().paused_for_cache = paused);
}

/// Local playlist changed (add/remove/clear/shuffle): refresh `has_next` once.
pub(crate) fn invalidate_playlist() {
    S.with(|s| s.borrow_mut().local_has_next = None);
}

/// A new file: a new session. Everything of the previous one is cancelled.
/// Known intro/recap/credits spans of the playing file, for helpers off the
/// UI thread (subtitle alignment keeps its windows out of music). Set with
/// the flow's segments, cleared with a new file.
static KNOWN: Mutex<Vec<(f64, f64)>> = Mutex::new(Vec::new());

fn publish_known(segs: &[Segment]) {
    if let Ok(mut k) = KNOWN.lock() {
        *k = segs.iter().filter(|x| x.end > x.start).map(|x| (x.start, x.end)).collect();
    }
}

pub(crate) fn known_ranges() -> Vec<(f64, f64)> {
    KNOWN.lock().map(|k| k.clone()).unwrap_or_default()
}

pub(crate) fn on_end_file(ui: &MainWindow) {
    S.with_borrow_mut(|s| {
        abort_tasks(s);
        let gen = s.gen + 1;
        CUR_GEN.store(gen, Ordering::SeqCst);
        *s = Sess { gen, cfg: s.cfg.clone(), pending_cat: s.pending_cat.take(), ..Sess::default() };
    });
    publish_known(&[]);
    hide_all(ui);
}

pub(crate) fn on_file_loaded(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    publish_known(&[]);
    let path = mpv_state.get().ok().and_then(|m| m.get_property_string("path").ok()).unwrap_or_default();
    S.with(|s| {
        let mut s = s.borrow_mut();
        abort_tasks(&mut s);
        let cfg = s.cfg.clone();
        let pending = s.pending_cat.take();
        let gen = s.gen + 1;
        *s = Sess { gen, cfg, ..Sess::default() };
        CUR_GEN.store(gen, Ordering::SeqCst);
        s.cat = pending.filter(|c| c.url == path);
        s.content = match &s.cat {
            Some(c) => c.content.clone(),
            None => local::file_key(&path).map_or_else(|| format!("path|{path}"), |k| format!("local|{k}")),
        };
        s.first_of_season = match &s.cat {
            Some(c) => c.first_of_season,
            None => std::path::Path::new(&path).file_name().and_then(|n| local::parse_episode(&n.to_string_lossy())).is_some_and(|(_, _, e)| e == 1),
        };
        s.path = path;
    });
    hide_all(ui);
    let sh = ui.global::<Shell>();
    sh.set_p_next_image(slint::Image::default());
}

fn flow_cfg(ui: &MainWindow, s: &mut Sess, mpv_state: &Arc<MpvState>) -> FlowCfg {
    FlowCfg {
        auto_intro: s.cfg.auto_intro,
        auto_next: s.cfg.auto_next,
        countdown: f64::from(s.cfg.countdown()),
        outro_countdown: f64::from(s.cfg.outro_countdown()),
        first_of_season_watch: s.cfg.watch_first_intro && s.first_of_season,
        has_next: has_next(ui, s, mpv_state),
    }
}

fn has_next(ui: &MainWindow, s: &mut Sess, mpv_state: &Arc<MpvState>) -> bool {
    if s.cat.is_some() {
        return ui.global::<Shell>().get_p_has_next();
    }
    if let Some(cached) = s.local_has_next {
        return cached;
    }
    let next = mpv_state.get().is_ok_and(|m| {
        let pos = m.get::<i64>("playlist-pos").unwrap_or(-1);
        let n = m.get::<i64>("playlist-count").unwrap_or(0);
        pos >= 0 && pos + 1 < n
    });
    s.local_has_next = Some(next);
    next
}

fn refresh_cfg(ui: &MainWindow) {
    let Some(mpv_state) = MPV.with(|m| m.borrow().clone()) else { return };
    S.with(|s| {
        let mut s = s.borrow_mut();
        let c = flow_cfg(ui, &mut s, &mpv_state);
        if let Some(f) = s.flow.as_mut() {
            f.set_cfg(c);
        }
    });
}

thread_local! {
    static MPV: RefCell<Option<Arc<MpvState>>> = const { RefCell::new(None) };
    static UI: RefCell<Option<slint::Weak<MainWindow>>> = const { RefCell::new(None) };
}

/// What is playing, as far as an opening or a recap is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
    Episode,
    Film,
    /// A file whose name does not say.
    Unknown,
}

impl Show {
    fn of(cat: Option<&CatalogCtx>, path: &str) -> Self {
        match cat {
            Some(c) if c.series => Self::Episode,
            Some(_) => Self::Film,
            None if local::season_key(path).is_some() => Self::Episode,
            None => Self::Unknown,
        }
    }

    /// Films have no opening or recap to skip, only credits. A file of unknown
    /// kind has one when its own chapters or the user say so.
    fn allows(self, s: &Segment) -> bool {
        match self {
            _ if !s.kind.is_skip() => true,
            Self::Episode => true,
            Self::Film => false,
            Self::Unknown => matches!(s.source, Source::User | Source::Learned | Source::Chapter),
        }
    }
}

fn merged(s: &Sess, duration: f64) -> Vec<Segment> {
    let (cands, _) = refine::apply(&s.cands, &s.quiet);
    // Online segments against this file's own boundaries (cut shift).
    let (cands, _) = refine::align(&cands, &s.quiet);
    let mut all: Vec<Segment> = cands.into_iter().chain(s.chapter_segs.iter().cloned()).collect();
    store::apply_corrections(&mut all);
    let show = Show::of(s.cat.as_ref(), &s.path);
    all.retain(|x| show.allows(x));
    segment::merge(&all, duration)
}

/// Chapters titled as intro/opening or credits. Only titles, never positions.
fn chapter_segments(ui: &MainWindow, duration: f64, content: &str, version: &str) -> Vec<Segment> {
    let ch: Vec<(f64, String)> = ui.get_chapters().iter().map(|c| (f64::from(c.time), c.title.to_string())).collect();
    let mk = |kind, start: f64, end: f64| Segment {
        kind,
        start,
        end,
        source: Source::Chapter,
        confidence: segment::Confidence::High,
        content: content.to_owned(),
        version: version.to_owned(),
        duration,
        audio: String::new(),
        duration_checked: true,
        explicit_end: true,
    };
    let mut out = Vec::new();
    for (i, (t, title)) in ch.iter().enumerate() {
        let end = ch.get(i + 1).map_or(duration, |c| c.0);
        let l = title.to_lowercase();
        let words: Vec<&str> = l.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let intro = l.contains("intro") || l.contains("opening") || l.contains("jenerik başı") || words.iter().any(|w| matches!(*w, "op" | "oped" | "açılış"));
        let recap = l.contains("recap") || l.contains("previously") || l.contains("önceki bölüm");
        if intro && *t < duration * 0.5 {
            out.push(mk(Kind::Intro, *t, end));
        } else if recap && *t < duration * 0.5 {
            out.push(mk(Kind::Recap, *t, end));
        }
    }
    if let Some(m) = crate::bridge::credits::from_chapters(&ch, duration) {
        out.push(mk(Kind::Outro, m.start, m.end));
        if m.end < duration - 1.0 {
            // Distinguish an authored Preview chapter from a PostCredits scene.
            if let Some((ps, pe)) = crate::bridge::credits::preview_from_chapters(&ch, m.end, duration) {
                out.push(mk(Kind::Preview, ps, pe));
                if ps > m.end + 3.0 {
                    out.push(mk(Kind::PostCredits, m.end, ps));
                }
                if pe < duration - 3.0 {
                    out.push(mk(Kind::PostCredits, pe, duration));
                }
            } else {
                out.push(mk(Kind::PostCredits, m.end, duration));
            }
        }
    }
    out
}

/// Time update from mpv (UI thread, ~15 Hz).
pub(crate) fn on_time(ui: &MainWindow, mpv_state: &Arc<MpvState>, t: f64) {
    MPV.with(|m| {
        if m.borrow().is_none() {
            *m.borrow_mut() = Some(mpv_state.clone());
        }
    });
    let enabled = S.with(|s| s.borrow().cfg.enabled);
    if !enabled {
        // SmartSkip off: the plain chapter-based card, as before.
        crate::bridge::credits::on_time(ui, t);
        return;
    }
    // Prefer the observed duration for this file; query mpv only until it arrives.
    let dur = S.with(|s| s.borrow().duration);
    let dur = if dur > 0.0 && dur.is_finite() {
        dur
    } else {
        let d = mpv_state.get().ok().and_then(|m| m.get::<f64>("duration").ok()).unwrap_or(0.0);
        if d > 0.0 && d.is_finite() {
            S.with(|s| s.borrow_mut().duration = d);
        }
        d
    };
    if dur <= 0.0 || !dur.is_finite() || !t.is_finite() {
        return;
    }
    if !S.with(|s| s.borrow().started) {
        start(ui, mpv_state, dur);
    }
    // Chapters arrive with the file and may change (a later-loaded list).
    let n = ui.get_chapters().row_count();
    S.with(|s| {
        let mut s = s.borrow_mut();
        if s.chapters_seen != Some(n) {
            s.chapters_seen = Some(n);
            s.chapter_segs = chapter_segments(ui, dur, &s.content.clone(), &s.version.clone());
            let segs = merged(&s, dur);
            publish_known(&segs);
            if let Some(f) = s.flow.as_mut() {
                f.set_segments(segs, dur);
            }
        }
        if let Some(l) = s.last_t {
            let dt = t - l;
            if dt > 0.0 && dt < 1.5 {
                s.played += dt;
            }
        }
        s.last_t = Some(t);
    });
    maybe_start_subtitle(ui, mpv_state);
    // The heavy analyses (`dump-cache`, ffmpeg decodes, disk reads) wait
    // while Audio Fusion searches: both compete for mpv's core lock, the
    // network buffer and the cores, and a dub search is what the user waits
    // on now. Nothing is lost: each resumes from its own state at the next tick.
    if !crate::bridge::fusion::analysing() && !crate::services::fusion::sync::analysis_active()
        && !crate::bridge::catalog::dub_next::preparing()
        && !S.with(|s| s.borrow().paused_for_cache) {
        maybe_start_local(ui, mpv_state);
        maybe_start_stream(ui, mpv_state, t);
        maybe_start_refine(ui, mpv_state);
    }

    let out = S.with(|s| {
        let mut s = s.borrow_mut();
        let c = flow_cfg(ui, &mut s, mpv_state);
        let f = s.flow.as_mut()?;
        f.set_cfg(c);
        let (mut view, cmd) = f.on_time_reach(t, &|x| mpv_state.get().is_ok_and(|m| crate::bridge::playback::reachable(m, x)));
        let has_outro = f.segments().iter().any(|x| x.kind == Kind::Outro);
        let advanced = f.advanced();
        // Why the panel is (not) counting down, kept after the segment ends.
        let reason = match (&view, cmd) {
            (_, Cmd::NextEpisode) => Some("jenerikte geri sayım bitti: sonraki bölüme geçildi".to_owned()),
            (_, Cmd::Seek(_)) => Some("geri sayım bitti: atlandı".to_owned()),
            (View::Skip { secs: Some(_), .. } | View::Next { secs: Some(_), .. }, _) => Some("geri sayım çalışıyor".to_owned()),
            (View::Skip { secs: None, .. } | View::Next { secs: None, .. }, _) => f.manual_reason(t).map(|r| format!("yalnızca düğme — {r}")),
            _ => None,
        };
        let diag_changed = reason.as_ref().is_some_and(|r| *r != s.diag.reason);
        if let Some(r) = reason.filter(|_| diag_changed) {
            tracing::info!(t, reason = %r, "smartskip: action");
            s.diag.reason = r;
        }
        // No credits known: in the last min(60 s, 15 %) a suggestion only —
        // never a countdown, never an automatic advance.
        if view == View::Hidden && !has_outro && !advanced && !s.fallback_dismissed && c.has_next && ui.global::<Shell>().get_credits_card() {
            if crate::bridge::credits::decide(None, t, dur, false) == crate::bridge::credits::Action::Manual {
                view = View::Next { secs: None, frac: 0.0 };
            }
        }
        Some((view, cmd, diag_changed))
    });
    let Some((view, cmd, diag_changed)) = out else { return };
    if diag_changed {
        push_diag(ui);
    }
    render(ui, &view);
    // In a lobby the host's skip takes everyone along; a member's own would
    // only be undone.
    if !matches!(cmd, Cmd::None) && !crate::bridge::party::may_skip() {
        S.with(|s| if let Some(f) = s.borrow_mut().flow.as_mut() { f.refused(); });
        return;
    }
    exec(ui, mpv_state, cmd);
}

/// Catalog: `provider|series` + season (one season when the provider gives
/// none); local files: folder + parsed show + season. Films have none.
fn series_key(cat: Option<&CatalogCtx>, path: &str) -> Option<String> {
    match cat {
        Some(c) if c.series => {
            let show = c.content.rsplit_once('|').map_or(c.content.as_str(), |(p, _)| p);
            Some(format!("cat|{show}|s{}", c.season.unwrap_or(1)))
        }
        Some(_) => None,
        None => local::season_key(path).map(|k| format!("local|{k}")),
    }
}

fn start(ui: &MainWindow, mpv_state: &Arc<MpvState>, dur: f64) {
    let w = ui.as_weak();
    UI.with(|u| *u.borrow_mut() = Some(w.clone()));
    S.with(|s| {
        let mut s = s.borrow_mut();
        s.started = true;
        s.version = format!("{dur:.1}");
        s.cands = store::learned_for(&s.content, &s.version);
        s.series = series_key(s.cat.as_ref(), &s.path);
        if let Some(k) = s.series.clone() {
            let tpl = store::template_for(&k, &s.content, &s.version, dur);
            if !tpl.is_empty() {
                tracing::info!(n = tpl.len(), "smartskip: series template (scan hint only)");
            }
            s.cands.extend(tpl);
        }
        let c = flow_cfg(ui, &mut s, mpv_state);
        let segs = merged(&s, dur);
        publish_known(&segs);
        s.flow = Some(Flow::new(segs, dur, c));
        let gen = s.gen;
        if !s.cands.is_empty() {
            tracing::info!(n = s.cands.len(), "smartskip: learned segments for this episode");
        }
        match &s.cat {
            Some(c) => tracing::info!(
                season = ?c.season,
                episode = ?c.episode,
                duration = dur,
                ids = ?c.ids,
                title = %c.title,
                year = ?c.year,
                anime = c.anime,
                stream = !fingerprint::is_local(&s.path),
                "smartskip: catalog episode"
            ),
            None => tracing::info!(duration = dur, local = fingerprint::is_local(&s.path), "smartskip: file (not from the catalog)"),
        }
        s.diag = Diag::default();
        // Local files named like an episode are looked up by their show name.
        let local_ep = if s.cat.is_none() && fingerprint::is_local(&s.path) {
            std::path::Path::new(&s.path).file_name().map(|n| n.to_string_lossy().into_owned()).and_then(|n| local::parse_episode(&n).map(|e| (n.starts_with('['), e)))
        } else {
            None
        };
        s.diag.ids = match (&s.cat, &local_ep) {
            _ if !s.cfg.online => "çevrim içi veritabanları kapalı".to_owned(),
            (None, None) => "yerel dosya: bölüm adı çözülemedi, yalnızca bölüm işaretleri ve yerel analiz".to_owned(),
            (None, Some(_)) => "yerel dosya: dizi adından aranıyor…".to_owned(),
            (Some(c), _) if !c.ids.is_empty() && (!c.anime || c.ids.mal.is_some()) => format!("{} (eklentiden)", c.ids.describe()),
            (Some(c), _) if c.title.trim().is_empty() && c.ids.is_empty() => "eklenti kimlik ve başlık vermedi".to_owned(),
            (Some(_), _) => "başlıktan aranıyor…".to_owned(),
        };
        // Online: catalog episodes with the plugin's ids or ones found from
        // the title, and local files from their show name, when allowed.
        // Only ids/title, season/episode and the duration leave this computer.
        let lookup = match (&s.cat, &local_ep) {
            (Some(c), _) => Some((c.ids.clone(), c.season, c.episode, c.anime, c.title.clone(), c.year, c.series)),
            (None, Some((anime, (show, season, ep)))) => Some((online::Ids::default(), Some(*season), Some(*ep), *anime, show.clone(), None, true)),
            (None, None) => None,
        };
        if let Some((ids, season, episode, anime, title, year, series)) = lookup.filter(|_| s.cfg.online) {
            let has_title = !title.trim().is_empty();
            let by_title = ids.is_empty() && has_title;
            let by_mal = anime && ids.mal.is_none() && has_title;
            if !ids.is_empty() || by_title || by_mal {
                let mut q = online::Query { ids, season, episode, duration: dur, anime, content: s.content.clone(), version: s.version.clone(), audio: String::new() };
                let w2 = w.clone();
                let h = runtime().spawn(async move {
                    let _analysis = crate::mpv::motion_trace::task("smartskip lookup");
                    let t = std::time::Instant::now();
                    let mut lines: Vec<String> = Vec::new();
                    if by_title {
                        let (id, src) = online::resolve_title(&title, year, series).await;
                        q.ids.imdb = id;
                        tracing::info!(imdb = ?q.ids.imdb, src = %src, ms = t.elapsed().as_millis() as u64, "smartskip: IMDb id from the title");
                        lines.push(match &q.ids.imdb {
                            Some(i) => format!("IMDb {i} (başlıktan: {src})"),
                            None => format!("IMDb yok — başlıktan bulunamadı: {src}"),
                        });
                    }
                    if by_mal {
                        let (id, src) = online::resolve_mal(&title, year).await;
                        q.ids.mal = id;
                        tracing::info!(mal = ?q.ids.mal, src = %src, "smartskip: MAL id from the title");
                        lines.push(match &q.ids.mal {
                            Some(i) => format!("MAL {i} (başlıktan: {src})"),
                            None => format!("MAL yok — {src}"),
                        });
                    }
                    let none = q.ids.is_empty();
                    if !lines.is_empty() {
                        let ids = q.ids.describe();
                        diag(&w2, gen, move |d| {
                            d.ids = format!("{ids} · {}", lines.join(" · "));
                            if none {
                                d.apis = vec![("Tümü", "sorgulanmadı (kimlik yok; yalnızca yerel analiz)".to_owned())];
                            }
                        });
                    }
                    if none {
                        return;
                    }
                    let (segs, states) = online::fetch(&q).await;
                    tracing::info!(n = segs.len(), ms = t.elapsed().as_millis() as u64, states = ?states, "smartskip: online lookup");
                    diag(&w2, gen, move |d| d.apis = states.iter().map(|(n, st)| (*n, st.label())).collect());
                    deliver(&w2, gen, segs, false);
                });
                track_task(&mut s, h.abort_handle());
            }
        }
        if let Some(cat) = s.cat.clone() {
            // Next-episode still for the card: metadata only, no video.
            if !cat.next_still.is_empty() {
                let width = (112.0 * ui.window().scale_factor()).ceil() as u32;
                let (w2, url, headers) = (w.clone(), cat.next_still.clone(), cat.next_headers.clone());
                let h = runtime().spawn(async move {
                    let _analysis = crate::mpv::motion_trace::task("smartskip lookup");
                    if let Ok(px) = crate::bridge::images::load(url, headers, crate::bridge::images::Kind::Fit(width)).await {
                        let _ = slint::invoke_from_event_loop(move || {
                            if S.with(|s| s.borrow().gen) == gen {
                                if let Some(ui) = w2.upgrade() {
                                    ui.global::<Shell>().set_p_next_image(slint::Image::from_rgba8(px));
                                }
                            }
                        });
                    }
                });
                track_task(&mut s, h.abort_handle());
            }
        }
    });
    push_diag(ui);
}

pub(crate) fn tracks_changed() {
    S.with_borrow_mut(|s| {
        s.sub_checked = false;
        s.sub_revision = s.sub_revision.wrapping_add(1);
    });
}

// Coalesce notifications until the next time update. Reading and parsing
// mpv's JSON track list belongs on mpv-io, never on the UI thread.
fn maybe_start_subtitle(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let pick = S.with_borrow_mut(|s| {
        if !s.started || !s.cfg.local || s.sub_checked || s.duration < 60.0 {
            return None;
        }
        s.sub_checked = true;
        Some((s.gen, s.sub_revision))
    });
    let Some((gen, revision)) = pick else { return };
    let w = ui.as_weak();
    crate::mpv::io::call(mpv_state, |m| {
        TracksService::get_all(m).into_iter()
            .filter(|t| t.track_type == "sub" && t.external && !t.external_filename.is_empty())
            .max_by_key(|t| i32::from(t.selected))
            .map(|t| t.external_filename)
    }, move |path| {
        let Some(sub_path) = path else { return };
        let pick = S.with_borrow_mut(|s| {
            if s.gen != gen || s.sub_revision != revision || !s.started || !s.cfg.local || s.sub_path_seen == sub_path {
                return None;
            }
            s.sub_path_seen = sub_path.clone();
            Some((s.duration, s.content.clone(), s.version.clone()))
        });
        if let Some((dur, content, version)) = pick {
            analyse_subtitle(w, gen, dur, content, version, sub_path);
        }
    });
}

fn analyse_subtitle(w: slint::Weak<MainWindow>, gen: u64, dur: f64, content: String, version: String, sub_path: String) {
    let h = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("smartskip subtitle");
        let source = sub_path.clone();
        let parsed = tokio::task::spawn_blocking(move || subtitle::load_external(&source)).await.ok().flatten();
        let Some(entries) = parsed else { return };
        let segs = subtitle::detect(&entries, dur, &content, &version);
        tracing::info!(cues = entries.len(), found = segs.len(), "smartskip: subtitle analysis");
        let w2 = w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if !S.with_borrow_mut(|s| {
                if s.gen != gen || s.sub_path_seen != sub_path { return false; }
                s.sub_entries = entries;
                true
            }) { return; }
            if !segs.is_empty() {
                deliver(&w2, gen, segs, false);
            }
        });
    });
    S.with(|s| track_task(&mut s.borrow_mut(), h.abort_handle()));
}

/// The latest end of a user-approved series template intro/recap: a hint
/// for how far the head scan must reach, never a segment by itself.
/// Where this play's fingerprints are filed: season file, entry key and audio
/// identity (`None` for films, local files, or before the audio is known).
fn store_keys(s: &Sess) -> Option<(String, String, String)> {
    let cat = s.cat.as_ref().filter(|c| c.series)?;
    if fingerprint::is_local(&s.path) {
        return None;
    }
    let season = cat.season.unwrap_or(1);
    let season_key = format!("{}|s{season}", s.content.rsplit_once('|').map_or(s.content.as_str(), |(p, _)| p));
    Some((season_key, format!("stream|{}", s.content), s.stream.identity.clone()?))
}

fn template_hint(cands: &[Segment]) -> Option<f64> {
    cands.iter().filter(|c| c.source == Source::Template).map(|c| c.end).reduce(f64::max)
}

/// An intro this episode itself vouches for, so the head scan may stop at
/// the base window. Online answers that did not check this cut, other
/// episodes' templates and unverified guesses do not count: a wrong or
/// another cut's intro at 0:30 must not hide a real one at 8:00.
fn intro_proven(cands: &[Segment]) -> bool {
    cands.iter().any(|c| {
        c.kind == Kind::Intro
            && c.confidence >= segment::Confidence::Medium
            && (matches!(c.source, Source::User | Source::Chapter | Source::Learned | Source::Fingerprint | Source::VisualFingerprint) || (c.duration_checked && c.confidence == segment::Confidence::High && c.source != Source::Template))
    })
}

fn maybe_start_local(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let ready = S.with(|s| {
        let s = s.borrow();
        s.started && !s.local_started && s.cfg.local && s.cat.is_none() && s.played >= LOCAL_AFTER
    });
    if !ready {
        return;
    }
    let (path, content, version, gen, dur, have_both, hint) = S.with(|s| {
        let mut s = s.borrow_mut();
        s.local_started = true;
        let have_both = s.cands.iter().filter(|c| c.source == Source::Learned && c.confidence == segment::Confidence::High).map(|c| c.kind).collect::<std::collections::HashSet<_>>().len() >= 2;
        (s.path.clone(), s.content.clone(), s.version.clone(), s.gen, s.duration, have_both, template_hint(&s.cands))
    });
    if have_both || !fingerprint::is_local(&path) {
        return;
    }
    if LOCAL_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let season = local::season_key(&path);
    let ff_index = mpv_state.get().ok().and_then(|m| m.get::<i64>("current-tracks/audio/ff-index").ok());
    let hdr = is_hdr(mpv_state);
    let w = ui.as_weak();
    let busy = BusyGuard; // Release even if cancelled before the first poll.
    let h = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("smartskip local");
        let _busy = busy;
        let t = std::time::Instant::now();
        let mut all_segs = Vec::new();
        // Not named like an episode: no opening is looked for.
        let episode = season.is_some();
        if let Some(season) = season {
            match analyse(&path, &season, ff_index, &content, &version).await {
                Ok((segs, new_files)) => {
                    tracing::info!(n = segs.len(), new_files, ms = t.elapsed().as_millis() as u64, "smartskip: local sibling analysis");
                    all_segs.extend(segs);
                }
                Err(e) => tracing::info!("smartskip: local sibling analysis skipped: {e}"),
            }
        }
        // Single-episode local analysis (works for movies, first episode, or no siblings).
        let has_outro = all_segs.iter().any(|s| s.kind == Kind::Outro && s.confidence == segment::Confidence::High);
        let has_intro = all_segs.iter().any(|s| s.kind == Kind::Intro && s.confidence == segment::Confidence::High);
        let want_head = episode && !has_intro;
        if dur >= 120.0 && (!has_outro || want_head) {
            let map = ff_index.and_then(|i| u32::try_from(i).ok()).map(|i| format!("0:{i}"));
            let single = analyse_single_local(&path, dur, map.as_deref(), want_head, !has_outro, hint, &content, &version, hdr).await;
            if !single.is_empty() {
                tracing::info!(n = single.len(), ms = t.elapsed().as_millis() as u64, "smartskip: local single-episode analysis");
                all_segs.extend(single);
            }
        }
        if !all_segs.is_empty() {
            let learnable: Vec<Segment> = all_segs.iter().filter(|s| s.confidence == segment::Confidence::High).cloned().collect();
            if !learnable.is_empty() {
                store::learn(&content, &learnable);
            }
            deliver(&w, gen, all_segs, true);
        }
    });
    S.with(|s| track_task(&mut s.borrow_mut(), h.abort_handle()));
}

/// The playing video is HDR (PQ/HLG): picture analysis tone-maps it.
fn is_hdr(mpv_state: &Arc<MpvState>) -> bool {
    mpv_state.get().is_ok_and(|m| matches!(m.get_property_string("video-params/gamma").as_deref(), Ok("pq" | "hlg")))
}

/// Local single-episode analysis (no siblings required): tail visual+audio
/// credits/post-credits and head audio intro/novelty.
#[allow(clippy::too_many_arguments)]
async fn analyse_single_local(path: &str, dur: f64, audio_map: Option<&str>, want_head: bool, want_tail: bool, hint: Option<f64>, content: &str, version: &str, hdr: bool) -> Vec<Segment> {
    let mut out = Vec::new();
    if want_tail {
        let (ts, tl) = local::tail_window(dur);
        let te = (ts + tl).min(dur - 0.25);
        // Fast keyframe scout for long tails (> 300 s), else 2 fps direct.
        let dense = te - ts <= 300.0;
        if let Ok(raw) = visual::decode_local(path, ts, te, !dense, hdr).await {
            let mut prev = None;
            let mut facts: Vec<visual::Facts> = raw
                .into_iter()
                .map(|(t, rgb)| {
                    let (fa, p) = visual::facts(t, &rgb, prev.as_ref());
                    prev = Some(p);
                    fa
                })
                .collect();
            // If scout saw credits on a long tail, confirm at 2 fps from the first hit onward.
            let mut is_dense = dense;
            if !dense && visual::scout_hit(&facts) {
                let first_hit = facts.iter().find(|f| f.credit() || f.pblack > 0.75).map_or(ts, |f| (f.t - 8.0).max(ts));
                if let Ok(confirm) = visual::decode_local(path, first_hit, te, false, hdr).await {
                    let mut p2 = None;
                    facts = confirm
                        .into_iter()
                        .map(|(t, rgb)| {
                            let (fa, p) = visual::facts(t, &rgb, p2.as_ref());
                            p2 = Some(p);
                            fa
                        })
                        .collect();
                    is_dense = true;
                }
            }
            let audio_post = match audio::decode_stereo(path, Some(ts), te - ts, false, audio_map).await {
                Ok((mid, side)) => {
                    let (stats, mel) = audio::analyse_window(path, audio_map.unwrap_or("0:a:0"), &mid, &side, ts);
                    let nov = audio::novelty_curve(&mel, ts, 10);
                    let peaks = audio::boundary_peaks(&stats, &nov);
                    let aud_segs = audio::detect_outro(&stats, &peaks, false, dur, content, version);
                    out.extend(aud_segs);
                    Some(stats)
                }
                Err(_) => None,
            };
            if let Some(mut c) = visual::find_credits(&facts, te, dur) {
                if let (visual::After::Nothing, Some(ref stats)) = (c.after, &audio_post) {
                    if let Some(post_t) = audio::dialogue_after(stats, c.end + 1.0) {
                        c.after = visual::After::Scene(post_t);
                    }
                }
                out.extend(visual::to_segments(&c, is_dense, content, version, dur));
            }
        }
    }
    if want_head {
        // No intro known yet (`want_head`): late cold opens need a wider window.
        let (_, hl) = local::head_window_ext(dur, false, hint);
        if let Ok((mid, side)) = audio::decode_stereo(path, Some(0.0), hl, false, audio_map).await {
            let (stats, mel) = audio::analyse_window(path, audio_map.unwrap_or("0:a:0"), &mid, &side, 0.0);
            let nov = audio::novelty_runs(&stats, &mel, 10);
            let peaks = audio::boundary_peaks(&stats, &nov);
            if let Some(intro) = audio::detect_intro(&stats, &peaks, false, dur, content, version) {
                out.push(intro);
            }
        }
        // Lightweight visual recap montage check in the first 3 min (local files).
        let recap_len = hl.min(180.0);
        if recap_len >= 30.0 {
            if let Ok(raw) = visual::decode_local(path, 0.0, recap_len, false, hdr).await {
                let mut prev = None;
                let facts: Vec<visual::Facts> = raw
                    .into_iter()
                    .map(|(t, rgb)| {
                        let (fa, p) = visual::facts(t, &rgb, prev.as_ref());
                        prev = Some(p);
                        fa
                    })
                    .collect();
                if let Some(recap) = visual::detect_recap_montage(&facts, dur, content, version) {
                    out.push(recap);
                }
            }
        }
    }
    out
}

/// Catalog streams: fingerprint the head of the episode piece by piece as
/// mpv's cache receives it during normal playback (late intros, resumes), and
/// near the end the tail, and compare with the season's earlier episodes.
/// Coverage is stored, so no piece is read twice, even in a later session.
/// Looks at the cache state every 2 s; one low-priority job at a time.
/// Cadence for checking `demuxer-cache-state` during stream fingerprinting:
/// 2 s while actively collecting the head or near the tail, slowed to 15 s
/// across the middle of an episode so JSON cache parsing does not run every
/// 2 s for 40 minutes while waiting for the credits.
fn stream_poll_secs(head_done: bool, t: f64, tail_start: f64) -> f64 {
    if !head_done || t >= tail_start - 180.0 { 2.0 } else { 15.0 }
}

fn maybe_start_stream(ui: &MainWindow, mpv_state: &Arc<MpvState>, t: f64) {
    let pick = S.with(|s| {
        let mut s = s.borrow_mut();
        let st = &s.stream;
        if !s.started || !s.cfg.local || s.paused_for_cache || (st.head_done && st.tail_done && st.vis_done) {
            return None;
        }
        let dur = s.flow.as_ref().map(Flow::duration)?;
        let poll = stream_poll_secs(st.head_done, t, local::tail_window(dur).0);
        if st.last_look.is_some_and(|at| at.elapsed().as_secs_f64() < poll) {
            return None;
        }
        let cat = s.cat.as_ref()?;
        if fingerprint::is_local(&s.path) {
            return None;
        }
        // Films: no season to compare against, picture credits only.
        // Series without a season number (many anime) are one season.
        let season = cat.series.then(|| cat.season.unwrap_or(1));
        if season.is_none() {
            (s.stream.head_done, s.stream.tail_done) = (true, true);
        }
        s.stream.last_look = Some(std::time::Instant::now());
        let intro_known = intro_proven(&s.cands);
        Some((season, dur, s.stream.identity.clone(), intro_known, template_hint(&s.cands)))
    });
    let Some((season, dur, cached_id, intro_known, hint)) = pick else { return };
    if LOCAL_BUSY.load(Ordering::SeqCst) {
        return;
    }
    let Ok(m) = mpv_state.get() else { return };
    let Some(cs) = m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(stream::parse_cache_state) else { return };
    // The selected audio: `dump-cache` writes only selected tracks. Cached
    // once per session instead of re-reading from mpv on every poll.
    let identity = match cached_id {
        Some(id) => id,
        None => {
            let id = match m.get_property_string("current-tracks/audio/lang").ok().as_deref().and_then(fingerprint::known_lang) {
                Some(l) => format!("lang={l}"),
                None => format!("a{}", m.get::<i64>("current-tracks/audio/id").unwrap_or(1).max(1) - 1),
            };
            S.with(|s| s.borrow_mut().stream.identity = Some(id.clone()));
            id
        }
    };
    // Wider head while no intro is known (late cold opens), up to a
    // user-approved template's end: never past half the episode.
    let head_end = local::head_window_ext(dur, intro_known, hint).1;
    let Some(season) = season else {
        let _ = maybe_start_visual(ui, mpv_state, &cs, dur);
        return;
    };
    // Claim the worker before marking anything as heard: a busy worker must
    // not leave a piece marked that no job ever read.
    if LOCAL_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let (gen, season_key, key, cold) = S.with_borrow(|s| {
        let series = s.content.rsplit_once('|').map_or(s.content.as_str(), |(p, _)| p);
        (s.gen, format!("{series}|s{season}"), format!("stream|{}", s.content), s.stream.head_cov.is_none())
    });
    if cold {
        // Gzip + JSON can expand to 16 MiB. Only return coverage metadata to Slint.
        let busy = BusyGuard;
        let h = runtime().spawn_blocking(move || {
            let _busy = busy;
            let all = store::season_fps(&season_key);
            let stub = local::EpisodeFp { key, identity, duration: dur, ..local::EpisodeFp::default() };
            let refs = local::usable_refs(&all, &stub).1.usable;
            let stored = all.iter().find(|e| e.key == stub.key && e.identity == stub.identity && (e.duration - dur).abs() <= 1.5);
            let coverage = stored.map(local::EpisodeFp::head_coverage).unwrap_or_default();
            let tail = stored.is_some_and(local::EpisodeFp::tail_complete);
            let recheck = stored.is_some();
            let _ = slint::invoke_from_event_loop(move || S.with_borrow_mut(|s| {
                if s.gen == gen && s.cfg.enabled {
                    s.stream.audio_refs = refs;
                    s.stream.head_cov = Some(coverage);
                    s.stream.tail_done = tail;
                    s.stream.recheck = recheck;
                    s.stream.last_look = None;
                }
            }));
        });
        S.with_borrow_mut(|s| track_task(s, h.abort_handle()));
        return;
    }
    let job = S.with(|s| {
        let mut s = s.borrow_mut();
        let done = s.stream.head_cov.clone().unwrap_or_default();
        s.stream.head_done = local::gaps(0.0, head_end, &done).iter().all(|g| g.1 - g.0 < 2.0);
        let mut job = None;
        if s.stream.recheck {
            // Stored audio only: the season may have more references now.
            s.stream.recheck = false;
            job = Some(("cached", (0.0, 0.0)));
        }
        if job.is_none() && !s.stream.head_done {
            let (w, seen) = stream::plan_head_piece(&cs, &done, head_end, s.stream.prev_head);
            s.stream.prev_head = seen;
            job = w.map(|w| ("head", w));
        }
        if job.is_none() && !s.stream.tail_done {
            // A partial tail (end not cached yet) only when it reaches a
            // minute further than the last one: no repeated dumps.
            let upto = s.stream.tail_upto;
            job = stream::plan_tail(&cs, local::tail_window(dur).0, dur).filter(|w| w.1 >= dur - 1.5 || w.1 >= upto + 60.0).map(|w| ("tail", w));
        }
        match job {
            Some(("head", w)) => s.stream.head_cov = Some(local::join(done.iter().copied().chain([w]).collect())),
            // Done only once the credits to the very end were heard.
            Some(("tail", (_, b))) => {
                s.stream.tail_upto = b;
                s.stream.tail_done = b >= dur - 1.5;
            }
            _ => {}
        }
        // Head picture: cheap on SD/HD; on 4K only while the audio has no
        // reference of its own (measured cost, see `vsig`).
        let want_vis = !s.stream.vhead_off && (cs.byte_rate < visual::HI_RATE_BPS || s.stream.audio_refs == 0);
        job.map(|j| (j, s.gen, s.path.clone(), s.content.clone(), s.version.clone(), season_key, key, done, want_vis))
    });
    let Some(((part, (a, b)), gen, path, content, version, season_key, key, prev_cov, want_vis)) = job else {
        LOCAL_BUSY.store(false, Ordering::SeqCst);
        let _ = maybe_start_visual(ui, mpv_state, &cs, dur);
        return;
    };
    let (w, mpv) = (ui.as_weak(), mpv_state.clone());
    let anime = S.with(|s| s.borrow().cat.as_ref().is_some_and(|c| c.anime));
    tracing::info!(part, from = a, to = b, "smartskip: stream analysis");
    let busy = BusyGuard; // Release even if cancelled before the first poll.
    let h = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("smartskip audio");
        let _busy = busy;
        let t = std::time::Instant::now();
        let (fp, head_audio_chunk, vis) = if part == "cached" {
            (Ok(Vec::new()), None, None)
        } else {
            stream_part_with_audio(mpv, gen, path, part, a, b, want_vis && part == "head").await
        };
        let vis_failed = matches!(vis, Some(Err(_)));
        if let Some(Err(e)) = &vis {
            tracing::info!(from = a, to = b, "smartskip: head picture skipped: {e}");
        }
        let segs = fp.map(|pts| {
            let mut refs = store::season_fps(&season_key);
            let mut cur = refs.iter().position(|e| e.key == key && e.identity == identity && (e.duration - dur).abs() <= 1.5)
                .map(|i| refs.remove(i))
                .unwrap_or_else(|| local::EpisodeFp { key, identity, duration: dur, ..local::EpisodeFp::default() });
            match part {
                "head" => cur.splice_head(a, b, &pts),
                "tail" => (cur.tail_start, cur.tail) = (a, pts),
                _ => {}
            }
            if let Some(Ok(frames)) = &vis {
                cur.splice_vhead(a, b, frames);
            }
            if part != "cached" {
                refs = store::put_in_season(&season_key, refs, cur);
            } else {
                refs.push(cur);
            }
            let cur = refs.last().expect("current episode appended");
            let (r, st) = local::usable_refs(&refs, cur);
            let vr = local::visual_refs(&refs, cur);
            let heard: f64 = cur.head_coverage().iter().map(|c| c.1.min(head_end) - c.0).sum();
            let seen: f64 = cur.vhead_cov.iter().map(|c| c.1.min(head_end) - c.0).sum();
            let mut segs = local::detect(&cur, &r, &content, &version);
            let vsegs = local::detect_visual(&cur, &vr, &content, &version);
            tracing::info!(refs = vr.len(), n = vsegs.len(), seen, "smartskip: picture signature");
            segs.extend(vsegs);
            (segs, st, heard, !cur.tail.is_empty(), vr.len(), seen)
        });
        // Single-episode head audio intro analysis from the already-dumped piece
        // (zero extra dump-cache, zero extra network): runs even when refs == 0!
        if let Some((stats_chunk, mel_chunk)) = head_audio_chunk {
            let (w_av, content_av, version_av) = (w.clone(), content.clone(), version.clone());
            let _ = slint::invoke_from_event_loop(move || {
                let av = S.with(|s| {
                    let mut s = s.borrow_mut();
                    if s.gen != gen {
                        return None;
                    }
                    let st = &mut s.stream;
                    audio::merge_frames(&mut st.head_audio, &mut st.head_mel, stats_chunk, mel_chunk);
                    let nov = audio::novelty_runs(&s.stream.head_audio, &s.stream.head_mel, 10);
                    let peaks = audio::boundary_peaks(&s.stream.head_audio, &nov);
                    let intro = audio::detect_intro(&s.stream.head_audio, &peaks, anime, dur, &content_av, &version_av)?;
                    // Dialogue veto from loaded subtitles if available.
                    if subtitle::dialogue_ratio(&s.sub_entries, intro.start, intro.end) >= 0.35 {
                        return None;
                    }
                    Some(vec![intro])
                });
                if let Some(av) = av {
                    deliver(&w_av, gen, av, false);
                }
            });
        }
        if vis_failed {
            let _ = slint::invoke_from_event_loop(move || {
                S.with(|s| {
                    let mut s = s.borrow_mut();
                    if s.gen == gen {
                        s.stream.vhead_off = true;
                    }
                });
            });
        }
        match segs {
            Ok((segs, refs, heard, tail, vrefs, seen)) => {
                tracing::info!(part, n = segs.len(), refs = %refs.label(), ms = t.elapsed().as_millis() as u64, "smartskip: stream analysis done");
                let found: Vec<&str> = segs.iter().map(|x| x.kind.label()).collect();
                let text = format!(
                    "baş {:.0}/{:.0} sn dinlendi, {:.0} sn görüldü · son {} · sezonda {} · görüntü {vrefs} kayıt{}",
                    heard.max(0.0),
                    head_end,
                    seen.max(0.0),
                    if tail { "dinlendi" } else { "bekleniyor" },
                    refs.label(),
                    if refs.usable == 0 {
                        " (ilk kayıt: intro için ikinci bölüm bekleniyor)".to_owned()
                    } else if found.is_empty() {
                        " · ortak bölüm yok".to_owned()
                    } else {
                        format!(" · bulunan: {}", found.join(", "))
                    }
                );
                diag(&w, gen, move |d| d.local = text);
                if !segs.is_empty() {
                    store::learn(&content, &segs);
                }
                deliver(&w, gen, segs, true);
            }
            Err(e) => {
                tracing::info!(part, "smartskip: stream analysis skipped: {e}");
                // Not heard: unmark the piece so a later look reads it again.
                // A short TrueHD piece stays short, and more than 3 failures
                // give up (no endless dump loop).
                let permanent = e.starts_with(stream::SHORT_PIECE);
                let _ = slint::invoke_from_event_loop(move || {
                    S.with(|s| {
                        let mut s = s.borrow_mut();
                        if s.gen != gen {
                            return;
                        }
                        let st = &mut s.stream;
                        st.fail = st.fail.saturating_add(1);
                        if permanent || st.fail > STREAM_RETRIES {
                            return;
                        }
                        match part {
                            "head" => (st.head_cov, st.head_done) = (Some(prev_cov), false),
                            "tail" => (st.tail_done, st.tail_upto) = (false, 0.0),
                            _ => {}
                        }
                    });
                });
            }
        }
    });
    S.with(|s| track_task(&mut s.borrow_mut(), h.abort_handle()));
}

/// Credits and post-credits from picture + audio, one slice of mpv's cache per
/// look, from the tail window on (never a seek or an extra download).
/// Uses `visual::next_slice` so 4K remuxes / seeks never stall on evicted cache
/// ranges, and two-tier keyframe scouting (`-skip_frame nokey`) on high-bitrate
/// 4K streams before 2 fps confirmation. Also extracts stereo PCM from the same
/// dumped slice for music-outro and post-credits dialogue protection.
fn maybe_start_visual(ui: &MainWindow, mpv_state: &Arc<MpvState>, cs: &stream::CacheState, dur: f64) -> Option<()> {
    let hi_rate = cs.byte_rate >= visual::HI_RATE_BPS;
    let job = S.with(|s| {
        let mut s = s.borrow_mut();
        if s.stream.vis_done {
            return None;
        }
        let cursor = *s.stream.vis_next.get_or_insert(local::tail_window(dur).0);
        let Some((from, to, next_cursor, skipped)) = visual::next_slice(cs, cursor, dur, VIS_BUDGET) else {
            if cursor >= dur - 1.25 {
                s.stream.vis_done = true;
            }
            return None;
        };
        if skipped {
            if from > cursor + 0.5 {
                s.stream.vis_holes.push((cursor, from));
            }
            if next_cursor > to + 0.5 {
                s.stream.vis_holes.push((to, next_cursor));
            }
        }
        s.stream.vis_next = Some(next_cursor);
        let anime = s.cat.as_ref().is_some_and(|c| c.anime);
        Some((from, to, cursor, anime, s.gen, s.path.clone(), s.content.clone(), s.version.clone(), store_keys(&s)))
    })?;
    let (a, b, prev_cursor, anime, gen, path, content, version, keys) = job;
    if LOCAL_BUSY.swap(true, Ordering::SeqCst) {
        S.with(|s| s.borrow_mut().stream.vis_next = Some(prev_cursor));
        return None;
    }
    let (w, mpv) = (ui.as_weak(), mpv_state.clone());
    let hdr = is_hdr(mpv_state);
    let busy = BusyGuard; // Release even if cancelled before the first poll.
    let h = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("smartskip visual");
        let _busy = busy;
        let t = std::time::Instant::now();
        let outcome = async {
            crate::services::fusion::sync::wait_for_analysis().await;
            let dir = stream::TempDir::new("visual").map_err(|e| e.to_string())?;
            let d = dir.0.clone();
            let media = path.clone();
            let epoch = crate::mpv::events::analysis_epoch();
            let (f, aud) = tokio::task::spawn_blocking(move || {
                let m = mpv.get().map_err(|e| e.to_string())?;
                let alive = || epoch == crate::mpv::events::analysis_epoch() && CUR_GEN.load(Ordering::SeqCst) == gen && m.get_property_string("path").is_ok_and(|p| p == path);
                let f = stream::dump_slice(m, &d, a, b, &alive)?;
                // The dump starts at the keyframe before `a` and its audio ends
                // at `b`: the audio end anchors the file's clock to the episode's.
                let aud = std::fs::read(&f).ok().as_deref().and_then(stream::mkv_audio);
                Ok::<_, String>((f, aud))
            })
            .await
            .map_err(|e| e.to_string())??;
            let fstr = f.to_string_lossy().into_owned();
            let audio_end = aud.map(|x| x.0).filter(|e| *e > 0.0);
            // Two-tier 4K decode: fast I-frame scout first on high-bitrate streams;
            // only spend 2 fps CPU if scout sees credit/overlay/black hints.
            let (raw, scout_only) = if hi_rate {
                let scout_raw = visual::decode_keyframes(&fstr, a, b, audio_end, hdr).await?;
                let mut sp = None;
                let scout_facts: Vec<visual::Facts> = scout_raw
                    .iter()
                    .map(|(ts, rgb)| {
                        let (fa, p) = visual::facts(*ts, rgb, sp.as_ref());
                        sp = Some(p);
                        fa
                    })
                    .collect();
                if visual::scout_hit(&scout_facts) {
                    (visual::decode(&fstr, a, b, audio_end, hdr).await?, false)
                } else {
                    (scout_raw, true)
                }
            } else {
                (visual::decode(&fstr, a, b, audio_end, hdr).await?, false)
            };
            // Reuse the exact same dumped file for stereo audio analysis (zero extra dump/net):
            // the track that carries packets, timed from where its audio ends (`b`).
            let audio_chunk = match aud {
                Some((ae, idx)) if ae > 1.0 => {
                    let map = format!("0:a:{idx}");
                    audio::decode_stereo(&fstr, None, ae, false, Some(&map))
                        .await
                        .ok()
                        .map(|(mid, side)| audio::analyse_window(&media, &map, &mid, &side, b - ae))
                        .map(|(st, mel)| {
                            // Pre-roll before `a` belongs to the previous slice.
                            let keep: Vec<bool> = st.iter().map(|x| x.t >= a - audio::STEP * 0.5).collect();
                            let mut k = keep.iter();
                            let mut k2 = keep.iter();
                            let st: Vec<_> = st.into_iter().filter(|_| *k.next().unwrap_or(&false)).collect();
                            let mel: Vec<_> = mel.into_iter().filter(|_| *k2.next().unwrap_or(&false)).collect();
                            (st, mel)
                        })
                }
                _ => None,
            };
            drop(dir);
            // Tail picture signature from the same frames (dense slices
            // only: keyframe scouts are too sparse to align).
            let sig: Vec<(f64, u64)> = if scout_only { Vec::new() } else { raw.iter().map(|(ts, rgb)| (*ts, vsig::hash_rgb(rgb, visual::W, visual::H))).collect() };
            let mut prev = None;
            let facts: Vec<visual::Facts> = raw
                .into_iter()
                .map(|(ts, rgb)| {
                    let (fa, p) = visual::facts(ts, &rgb, prev.as_ref());
                    prev = Some(p);
                    fa
                })
                .collect();
            Ok::<_, String>((facts, scout_only, audio_chunk, sig))
        }
        .await;
        let (facts, scout_only, audio_chunk, sig) = match outcome {
            Ok(v) => v,
            Err(e) => {
                tracing::info!(from = a, to = b, "smartskip: picture slice skipped: {e}");
                // Retry the same slice on a later look (cache churn, busy
                // mpv); after 3 failures leave it as a hole and move on.
                let _ = slint::invoke_from_event_loop(move || {
                    S.with(|s| {
                        let mut s = s.borrow_mut();
                        if s.gen != gen {
                            return;
                        }
                        let st = &mut s.stream;
                        st.vis_fail = st.vis_fail.saturating_add(1);
                        if st.vis_fail < VIS_RETRIES {
                            st.vis_next = Some(prev_cursor);
                        } else {
                            st.vis_fail = 0;
                            st.vis_holes.push((a, b));
                        }
                    });
                });
                return;
            }
        };
        tracing::info!(from = a, to = b, n = facts.len(), scout_only, ms = t.elapsed().as_millis() as u64, "smartskip: picture slice");
        // Series: file the tail signature and compare it with the season
        // (any dub). Same worker, so no race with the head job's write.
        let vsegs = match (&keys, sig.is_empty()) {
            (Some((season_key, key, identity)), false) => {
                let refs = store::season_fps(season_key);
                let mut cur = refs.iter().find(|e| &e.key == key && &e.identity == identity && (e.duration - dur).abs() <= 1.5).cloned().unwrap_or_else(|| local::EpisodeFp { key: key.clone(), identity: identity.clone(), duration: dur, ..local::EpisodeFp::default() });
                cur.splice_vtail(local::tail_window(dur).0, a, b, &sig);
                let vr = local::visual_refs(&refs, &cur);
                let segs: Vec<Segment> = local::detect_visual(&cur, &vr, &content, &version).into_iter().filter(|x| x.kind == Kind::Outro).collect();
                tracing::info!(refs = vr.len(), n = segs.len(), "smartskip: tail picture signature");
                store::put_in_season(season_key, refs, cur);
                segs
            }
            _ => Vec::new(),
        };
        if !vsegs.is_empty() {
            deliver(&w, gen, vsegs, true);
        }
        let w2 = w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let (vis_segs, av_segs) = S.with(|s| {
                let mut s = s.borrow_mut();
                if s.gen != gen {
                    return (None, None);
                }
                let s = &mut *s;
                if let Some((stats_chunk, mel_chunk)) = audio_chunk {
                    audio::merge_frames(&mut s.stream.tail_audio, &mut s.stream.tail_mel, stats_chunk, mel_chunk);
                }
                let st = &mut s.stream;
                let sub_entries = &s.sub_entries;
                st.vis_fail = 0;
                st.vis.extend(facts);
                st.vis.sort_by(|x, y| x.t.total_cmp(&y.t));
                if scout_only {
                    st.vis_scout.push((a, b));
                }
                if b >= dur - 3.0 {
                    st.vis_done = true;
                }
                // Visual credits + dialogue/post-credits veto from audio & subtitles.
                let vis_segs = visual::find_credits(&st.vis, b, dur).and_then(|mut c| {
                    let weak = matches!(c.style, visual::Style::Pip | visual::Style::Overlay);
                    // A PiP/overlay block over steady dialogue is a scene with
                    // on-screen text, not credits: drop it and keep looking.
                    if weak && audio::dialogue_share(&st.tail_audio, c.start, c.end).is_some_and(|d| d >= 0.5) {
                        tracing::info!(credits = ?c, "smartskip: picture credits dropped (dialogue under overlay)");
                        return None;
                    }
                    // A weak style followed by a scene may be a false block
                    // before the real roll: keep scanning to the end.
                    if (c.after != visual::After::Unknown && !weak) || b >= dur - 3.0 {
                        st.vis_done = true;
                    }
                    // Audio/subtitle post-credits dialogue shield.
                    if c.after == visual::After::Nothing {
                        let post_aud = audio::dialogue_after(&st.tail_audio, c.end + 1.0);
                        let post_sub = subtitle::dialogue_after(sub_entries, c.end + 1.0);
                        if let Some(pt) = post_aud.or(post_sub) {
                            c.after = visual::After::Scene(pt);
                        }
                    }
                    // Spoken-dialogue veto inside candidate credits (prevents false credits on dialogue scenes).
                    let dlg_veto = subtitle::dialogue_ratio(sub_entries, c.start, c.end) >= 0.35;
                    if st.vis_last == Some(c) && !dlg_veto {
                        return None;
                    }
                    st.vis_last = Some(c);
                    let holed = st.vis_holes.iter().any(|h| h.1 > c.start - 20.0);
                    tracing::info!(credits = ?c, holed, dlg_veto, "smartskip: picture credits");
                    let coarse = st.vis_scout.iter().any(|r| r.1 > c.start);
                    let mut segs = visual::to_segments(&c, !holed && !coarse && !dlg_veto, &content, &version, dur);
                    if dlg_veto {
                        for seg in &mut segs {
                            seg.confidence = segment::Confidence::Medium;
                        }
                    }
                    Some(segs)
                });
                // Independent music-based outro (anime EDs / styled outros without visual roll).
                let av_segs = if st.tail_audio.len() >= 40 {
                    let nov = audio::novelty_runs(&st.tail_audio, &st.tail_mel, 10);
                    let peaks = audio::boundary_peaks(&st.tail_audio, &nov);
                    let segs = audio::detect_outro(&st.tail_audio, &peaks, anime, dur, &content, &version);
                    (!segs.is_empty()).then_some(segs)
                } else {
                    None
                };
                (vis_segs, av_segs)
            });
            if let Some(segs) = vis_segs {
                deliver(&w2, gen, segs, true);
            }
            if let Some(segs) = av_segs {
                deliver(&w2, gen, segs, false);
            }
        });
    });
    S.with(|s| track_task(&mut s.borrow_mut(), h.abort_handle()));
    Some(())
}

/// Dump `[a, b]` from mpv's cache (blocking thread) into a temporary folder
/// that is deleted when the returned guard drops.
async fn dump(mpv: Arc<MpvState>, gen: u64, path: String, part: &'static str, a: f64, b: f64) -> Result<(stream::TempDir, String, usize), String> {
    let dir = stream::TempDir::new(part).map_err(|e| e.to_string())?;
    let d = dir.0.clone();
    let epoch = crate::mpv::events::analysis_epoch();
    let (list, audio) = tokio::task::spawn_blocking(move || {
        let m = mpv.get().map_err(|e| e.to_string())?;
        let alive = || epoch == crate::mpv::events::analysis_epoch() && CUR_GEN.load(Ordering::SeqCst) == gen && m.get_property_string("path").is_ok_and(|p| p == path);
        stream::dump_window(m, &d, a, b, &alive)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok((dir, list.to_string_lossy().into_owned(), audio))
}

/// Fingerprint `[a, b]` of mpv's cache and (for `"head"`) also extract stereo
/// 8 kHz audio stats from the same dumped pieces for single-episode intro detection.
/// With `picture`, also the head's picture signature (`vsig`) from the same
/// pieces: no second dump, no network, CPU only.
#[allow(clippy::type_complexity)]
async fn stream_part_with_audio(mpv: Arc<MpvState>, gen: u64, path: String, part: &'static str, a: f64, b: f64, picture: bool) -> (Result<Vec<u32>, String>, Option<(Vec<audio::FrameStats>, Vec<[f32; 20]>)>, Option<Result<Vec<(f64, u64)>, String>>) {
    let (_dir, list, audio_idx) = match dump(mpv, gen, path.clone(), part, a, b).await {
        Ok(v) => v,
        Err(e) => return (Err(e), None, None),
    };
    let fp = fingerprint::extract_concat(&list, audio_idx, b - a).await;
    let extra = if part == "head" {
        let map = format!("0:a:{audio_idx}");
        audio::decode_stereo(&list, None, b - a, true, Some(&map))
            .await
            .ok()
            .map(|(mid, side)| audio::analyse_window(&path, &map, &mid, &side, a))
    } else {
        None
    };
    // Foreground analysis may have started during the audio passes.
    if picture {
        crate::services::fusion::sync::wait_for_analysis().await;
    }
    let pic = if picture {
        let t = std::time::Instant::now();
        let r = vsig::sample(vsig::Input::Concat(&list), a, b - a, Some(vsig::STEP)).await.map(|v| v.into_iter().map(|(t, h, _)| (t, h)).collect::<Vec<_>>());
        if let Ok(v) = &r {
            tracing::info!(from = a, to = b, n = v.len(), flat = v.iter().filter(|x| x.1 == vsig::NONE).count(), ms = t.elapsed().as_millis() as u64, "smartskip: head picture decoded");
        }
        Some(r)
    } else {
        None
    };
    (fp, extra, pic)
}

/// Boundary evidence: the silences and black pictures in `[end - 5, end + 2]` around each
/// candidate intro/recap end (intro-skipper's window). Streams: only once mpv
/// already holds that window (never a seek or an extra download); local
/// files: read from disk. One window per look, one job at a time, each window
/// once per session.
/// Extra seconds dumped on both sides of a stream's refine window.
const PAD: f64 = 5.0;

fn maybe_start_refine(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let pick = S.with(|s| {
        let mut s = s.borrow_mut();
        if !s.started || !s.cfg.local || s.paused_for_cache || s.refine_look.is_some_and(|t| t.elapsed().as_secs_f64() < 2.0) {
            return None;
        }
        let todo: Vec<(f64, f64)> = refine::join(refine::wanted(&s.cands).into_iter().chain(refine::verify_windows(&s.cands)).collect()).into_iter().filter(|w| !s.refine_tried.iter().any(|t| t.0 <= w.0 + 0.05 && t.1 >= w.1 - 0.05)).collect();
        if todo.is_empty() {
            return None;
        }
        s.refine_look = Some(std::time::Instant::now());
        Some((todo, s.gen, s.path.clone(), s.duration))
    });
    let Some((todo, gen, path, dur)) = pick else { return };
    // Never past the end of the stream (the cache cannot hold that).
    let hi = move |b: f64| if dur > 0.0 { (b + PAD).min(dur) } else { b + PAD };
    if LOCAL_BUSY.load(Ordering::SeqCst) {
        return;
    }
    let Ok(m) = mpv_state.get() else { return };
    let local = fingerprint::is_local(&path);
    let win = if local {
        todo.first().copied()
    } else {
        let Some(cs) = m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(stream::parse_cache_state) else { return };
        // The dump carries `PAD` more on both sides (novelty is blind there).
        todo.iter().copied().find(|&(a, b)| cs.covers((a - PAD).max(0.0), hi(b)))
    };
    let Some((a, b)) = win else {
        S.with(|s| s.borrow_mut().diag.evidence = format!("{} pencere önbelleğe gelince dinlenecek", todo.len()));
        return;
    };
    if LOCAL_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    S.with(|s| s.borrow_mut().refine_tried.push((a, b)));
    let map = m.get::<i64>("current-tracks/audio/ff-index").ok().and_then(|i| u32::try_from(i).ok()).map_or_else(|| "0:a:0".to_owned(), |i| format!("0:{i}"));
    let (w, mpv) = (ui.as_weak(), mpv_state.clone());
    let busy = BusyGuard; // Release even if cancelled before the first poll.
    let h = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("smartskip refine");
        let _busy = busy;
        let t = std::time::Instant::now();
        let r = if local {
            let bnd = fingerprint::boundary(&path, &map, a, b - a).await;
            let nov = match audio::decode_stereo(&path, Some((a - 5.0).max(0.0)), (b - a) + 10.0, false, Some(&map)).await {
                Ok((mid, side)) => {
                    let base = (a - 5.0).max(0.0);
                    let (st, mel) = audio::analyse_window(&path, &map, &mid, &side, base);
                    audio::boundary_peaks(&st, &audio::novelty_curve(&mel, base, 6))
                }
                Err(_) => Vec::new(),
            };
            match bnd {
                // Picture cuts only where neither silence nor black decides.
                Ok((q, k)) if refine::needs_cuts(0.0, b - a, &q, &k) => {
                    let cuts = vsig::sample(vsig::Input::Local(&path), a, b - a, None).await.map(|f| vsig::cuts(&f)).unwrap_or_default();
                    Ok((q, k, nov, cuts))
                }
                r => r.map(|(q, k)| (q, k, nov, Vec::new())),
            }
        } else {
            // Padded like the local read: the novelty curve is blind for
            // `half` steps at each edge of what it is given.
            let (pa, pb) = ((a - PAD).max(0.0), hi(b));
            match dump(mpv, gen, path.clone(), "refine", pa, pb).await {
                Ok((_dir, list, audio_idx)) => {
                    let bnd = fingerprint::boundary_concat(&list, audio_idx, pb - pa).await;
                    let amap = format!("0:a:{audio_idx}");
                    let nov = match audio::decode_stereo(&list, None, pb - pa, true, Some(&amap)).await {
                        Ok((mid, side)) => {
                            let (st, mel) = audio::analyse_window(&path, &amap, &mid, &side, pa);
                            audio::boundary_peaks(&st, &audio::novelty_curve(&mel, pa, 6))
                        }
                        Err(_) => Vec::new(),
                    };
                    // Silences/blacks are relative to the dump start: move them to `a`'s frame.
                    let r = bnd.map(|(q, k)| {
                        let back = |v: Vec<(f64, f64)>| v.into_iter().map(|(x, y)| (x + pa - a, y + pa - a)).collect::<Vec<_>>();
                        (back(q), back(k), nov)
                    });
                    match r {
                        // Picture cuts from the same pieces, only where
                        // neither silence nor black decides.
                        Ok((q, k, nov)) if refine::needs_cuts(0.0, b - a, &q, &k) => {
                            let cuts = vsig::sample(vsig::Input::Concat(&list), pa, pb - pa, None).await.map(|f| vsig::cuts(&f)).unwrap_or_default();
                            Ok((q, k, nov, cuts))
                        }
                        r => r.map(|(q, k, nov)| (q, k, nov, Vec::new())),
                    }
                }
                Err(e) => Err(e),
            }
        };
        match r {
            Ok((q, k, novelty, cuts)) => {
                let shift = |v: Vec<(f64, f64)>| -> Vec<(f64, f64)> { v.into_iter().map(|(x, y)| (x + a, y + a)).collect() };
                let (quiet, dark) = (shift(q), shift(k));
                tracing::info!(from = a, to = b, silences = quiet.len(), blacks = dark.len(), novelty = novelty.len(), cuts = cuts.len(), ms = t.elapsed().as_millis() as u64, "smartskip: boundary evidence");
                deliver_quiet(&w, gen, refine::Window { a, b, quiet, dark, novelty, cuts });
            }
            Err(e) => {
                tracing::info!("smartskip: boundary audio skipped: {e}");
                diag(&w, gen, move |d| d.evidence = format!("ses okunamadı: {e}"));
            }
        }
    });
    S.with(|s| track_task(&mut s.borrow_mut(), h.abort_handle()));
}

/// Silences of one analysed window arrive: re-merge with them.
fn deliver_quiet(w: &slint::Weak<MainWindow>, gen: u64, win: refine::Window) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = w.upgrade() else { return };
        S.with(|s| {
            let mut s = s.borrow_mut();
            if s.gen != gen {
                return;
            }
            s.quiet.push(win);
            s.diag.evidence = format!("{} pencere dinlendi", s.quiet.len());
            let Some(dur) = s.flow.as_ref().map(Flow::duration) else { return };
            let m = merged(&s, dur);
            tracing::info!(segments = ?m.iter().map(|x| (x.kind, x.start.round(), x.end.round(), x.source.label(), x.confidence)).collect::<Vec<_>>(), "smartskip: segments (boundary audio)");
            publish_known(&m);
            if let Some(f) = s.flow.as_mut() {
                f.set_segments(m, dur);
            }
        });
        push_diag(&ui);
    });
}

/// Fingerprint this file (or take it from the cache) and its season siblings,
/// then look for what they share.
async fn analyse(path: &str, season: &str, ff_index: Option<i64>, content: &str, version: &str) -> Result<(Vec<Segment>, usize), String> {
    let probe = fingerprint::probe(path).await?;
    let index = ff_index.and_then(|i| u32::try_from(i).ok()).filter(|i| probe.audio.iter().any(|a| a.index == *i)).or_else(|| probe.audio.first().map(|a| a.index)).ok_or("ses izi yok")?;
    let identity = fingerprint::audio_identity(&probe.audio, index);
    let key = local::file_key(path).ok_or("dosya okunamadı")?;
    let cached = store::season_fps(season);
    let mut new_files = 0;
    let cur = match cached.iter().find(|e| e.key == key && e.identity == identity) {
        Some(c) => c.clone(),
        None => {
            let c = local::fingerprint_file(path, &identity).await?;
            store::put_fp(season, c.clone());
            new_files += 1;
            c
        }
    };
    let mut refs: Vec<local::EpisodeFp> = cached.into_iter().filter(|e| e.key != key && e.identity == identity && std::path::Path::new(e.key.split('|').next().unwrap_or("")).exists()).collect();
    let mut fresh = 0;
    for sib in local::siblings(path, 4) {
        let sp = sib.to_string_lossy().to_string();
        let Some(sk) = local::file_key(&sp) else { continue };
        if refs.iter().any(|r| r.key == sk) {
            continue;
        }
        if fresh >= NEW_SIBLINGS_PER_RUN || refs.len() >= 4 {
            break;
        }
        match local::fingerprint_file(&sp, &identity).await {
            Ok(fp) => {
                store::put_fp(season, fp.clone());
                refs.push(fp);
                fresh += 1;
                new_files += 1;
            }
            Err(e) => tracing::debug!("smartskip: sibling skipped: {e}"),
        }
    }
    let r: Vec<&local::EpisodeFp> = refs.iter().collect();
    Ok((local::detect(&cur, &r, content, version), new_files))
}

/// Update the diagnostics of session `gen` from a worker.
fn diag(w: &slint::Weak<MainWindow>, gen: u64, f: impl FnOnce(&mut Diag) + Send + 'static) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = w.upgrade() else { return };
        let live = S.with(|s| {
            let mut s = s.borrow_mut();
            if s.gen != gen {
                return false;
            }
            f(&mut s.diag);
            true
        });
        if live {
            push_diag(&ui);
        }
    });
}

fn diag_text(s: &Sess) -> String {
    use std::fmt::Write as _;
    if !s.started {
        return "Oynatılan bölüm yok.".to_owned();
    }
    let d = &s.diag;
    let mut t = String::new();
    let _ = writeln!(t, "Kimlik: {}", if d.ids.is_empty() { "—" } else { &d.ids });
    if !d.apis.is_empty() {
        let v: Vec<String> = d.apis.iter().map(|(n, st)| format!("{n}: {st}")).collect();
        let _ = writeln!(t, "Veritabanları: {}", v.join(" · "));
    }
    let mut all: Vec<Segment> = s.cands.clone();
    all.extend(s.chapter_segs.iter().cloned());
    if !all.is_empty() {
        let v: Vec<String> = all.iter().map(|c| format!("{} {}–{} {} ({})", c.kind.label(), segment::clock(c.start), segment::clock(c.end), c.source.label(), c.confidence.label())).collect();
        let _ = writeln!(t, "Adaylar: {}", v.join(" · "));
    }
    if let Some(f) = s.flow.as_ref() {
        for m in f.segments() {
            let _ = writeln!(t, "Seçilen {} {}–{} ({}, güven {}) — {}", m.kind.label(), segment::clock(m.start), segment::clock(m.end), m.source.label(), m.confidence.label(), segment::bounds_note(&all, m));
        }
        if f.segments().is_empty() {
            let _ = writeln!(t, "Seçilen: yok");
        }
    }
    if !d.local.is_empty() {
        let _ = writeln!(t, "Yerel analiz: {}", d.local);
    }
    let notes = refine::apply(&s.cands, &s.quiet).1;
    if !d.evidence.is_empty() || !notes.is_empty() {
        let mut v = notes;
        if !d.evidence.is_empty() {
            v.push(d.evidence.clone());
        }
        let _ = writeln!(t, "Sınır kanıtı: {}", v.join(" · "));
    }
    if !d.reason.is_empty() {
        let _ = write!(t, "Otomatik eylem: {}", d.reason);
    }
    t.trim_end().to_owned()
}

fn push_diag(ui: &MainWindow) {
    let t = S.with(|s| diag_text(&s.borrow()));
    ui.global::<Shell>().set_sk_diag(t.into());
}

/// An async answer arrives on the UI thread; a stale one is dropped.
/// Head (intro/recap) or tail (outro/preview/post-credits) answer.
fn head_family(k: Kind) -> bool {
    matches!(k, Kind::Intro | Kind::Recap)
}

/// The same source answering again for the same end of the episode
/// replaces its earlier answer there; a tail answer never deletes an intro
/// the same source found at the head (and the other way round).
fn replace_answer(cands: &mut Vec<Segment>, segs: Vec<Segment>) {
    let keys: Vec<(Source, bool)> = segs.iter().map(|x| (x.source, head_family(x.kind))).collect();
    cands.retain(|c| !keys.contains(&(c.source, head_family(c.kind))));
    cands.extend(segs);
}

fn deliver(w: &slint::Weak<MainWindow>, gen: u64, segs: Vec<Segment>, local: bool) {
    let w = w.clone();
    if local {
        refresh_usage(&w);
    }
    let _ = slint::invoke_from_event_loop(move || {
        let Some(_ui) = w.upgrade() else { return };
        S.with(|s| {
            let mut s = s.borrow_mut();
            if s.gen != gen {
                tracing::debug!("smartskip: stale answer dropped");
                return;
            }
            replace_answer(&mut s.cands, segs);
            let Some(dur) = s.flow.as_ref().map(Flow::duration) else { return };
            let m = merged(&s, dur);
            tracing::info!(segments = ?m.iter().map(|x| (x.kind, x.start.round(), x.end.round(), x.source.label(), x.confidence)).collect::<Vec<_>>(), "smartskip: segments");
            publish_known(&m);
            if let Some(f) = s.flow.as_mut() {
                f.set_segments(m, dur);
            }
        });
        push_diag(&_ui);
    });
}

fn render(ui: &MainWindow, view: &View) {
    let changed = S.with(|s| {
        let mut s = s.borrow_mut();
        if s.shown.as_ref() == Some(view) {
            return false;
        }
        s.shown = Some(view.clone());
        true
    });
    if !changed {
        return;
    }
    let sh = ui.global::<Shell>();
    match view {
        View::Hidden => hide_all(ui),
        View::Skip { kind, secs, frac } => {
            let (label, watch) = match kind {
                Kind::Recap => ("Özeti Atla", "Özeti İzle"),
                _ => ("İntroyu Atla", "İntroyu İzle"),
            };
            if sh.get_autonext_sk() {
                sh.set_autonext_sk(false);
                sh.set_autonext_show(false);
            }
            sh.set_sk_undo(false);
            sh.set_sk_label(label.into());
            sh.set_sk_watch_label(watch.into());
            sh.set_sk_count(secs.is_some());
            sh.set_sk_secs(secs.map_or(0, |v| v as i32));
            sh.set_sk_frac(*frac);
            sh.set_sk_show(true);
        }
        View::Undo => {
            sh.set_sk_show(false);
            sh.set_sk_undo(true);
        }
        View::Next { secs, frac } => {
            sh.set_sk_show(false);
            if S.with(|s| s.borrow().cat.is_none()) {
                set_local_next_label(ui);
            }
            sh.set_sk_undo(false);
            sh.set_autonext_sk(true);
            sh.set_autonext_count(secs.is_some());
            sh.set_autonext_secs(secs.map_or(0, |v| v as i32));
            sh.set_autonext_frac(*frac);
            sh.set_autonext_show(true);
        }
    }
}

/// Local playlist: the next file's name on the card (the catalog sets its own).
fn set_local_next_label(ui: &MainWindow) {
    let Some(m) = MPV.with(|m| m.borrow().clone()) else { return };
    let Ok(m) = m.get() else { return };
    let pos = m.get::<i64>("playlist-pos").unwrap_or(-1);
    let Ok(next) = m.get_property_string(&format!("playlist/{}/filename", pos + 1)) else { return };
    let name = std::path::Path::new(&next).file_stem().map_or(next.clone(), |n| n.to_string_lossy().to_string());
    ui.global::<Shell>().set_p_next_label(name.into());
}

fn exec(ui: &MainWindow, mpv_state: &Arc<MpvState>, cmd: Cmd) {
    match cmd {
        Cmd::None => {}
        Cmd::Seek(t) => {
            let Ok(m) = mpv_state.get() else { return };
            // A skip target this stream cannot serve now (buffer-only, not
            // buffered yet): no jump to the buffer's edge (a half skip) and no
            // source-switch banner; a short note, the button stays.
            if !crate::bridge::playback::reachable(m, t) {
                S.with(|s| {
                    if let Some(f) = s.borrow_mut().flow.as_mut() {
                        f.refused();
                    }
                });
                // Rare race (the flow already waits for a reachable target):
                // the button stays, playback goes on; nothing to tell.
                tracing::info!(to = t, "smartskip: skip target not buffered yet");
                return;
            }
            if !crate::bridge::party::seek(ui, t) { crate::bridge::playback::seek_to(ui, m, t, true); }
        }
        Cmd::NextEpisode => go_next(ui, mpv_state),
    }
}

/// Into the next episode: the catalog's next (crossing into the next season
/// where the list continues), or the next file of the local playlist.
fn go_next(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    hide_all(ui);
    let catalog = S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(f) = s.flow.as_mut() {
            f.mark_advanced();
        }
        s.cat.is_some()
    });
    if catalog {
        ui.global::<Shell>().invoke_next_episode();
    } else if let Ok(m) = mpv_state.get() {
        PlaylistService::next(m).log_err("smartskip next file");
    }
}

/// SmartSkip already started the next episode (the EOF handler stays quiet).
pub(crate) fn advanced() -> bool {
    S.with(|s| s.borrow().flow.as_ref().is_some_and(Flow::advanced))
}

fn now(ui: &MainWindow) -> f64 {
    f64::from(ui.get_current_time())
}

/// Enter: the panel's primary action, if a panel is up. Returns whether the
/// key was used.
pub(crate) fn primary(ui: &MainWindow, mpv_state: &Arc<MpvState>) -> bool {
    let sh = ui.global::<Shell>();
    if sh.get_sk_show() {
        skip_now(ui, mpv_state);
        return true;
    }
    if sh.get_sk_undo() {
        undo(ui, mpv_state);
        return true;
    }
    if sh.get_autonext_show() && sh.get_autonext_sk() {
        go_next(ui, mpv_state);
        return true;
    }
    false
}

/// Media time at full precision: mpv's own clock when it answers (the UI's is
/// `f32` and throttled), else the UI's.
fn now_precise(ui: &MainWindow, mpv_state: &Arc<MpvState>) -> f64 {
    mpv_state.get().ok().and_then(|m| m.get::<f64>("time-pos").ok()).unwrap_or_else(|| now(ui))
}

/// A manual skip the stream cannot serve now: say so where the user looks and
/// offer a compatible source that can, keeping the position. Never a seek.
fn tell_unreachable(ui: &MainWindow, target: f64) {
    tracing::info!(to = target, "smartskip: manual skip target not reachable on this source");
    if !crate::bridge::catalog::offer_seekable(ui, target) {
        crate::bridge::playback::notify(ui, "Atlanacak yer henüz yüklenmedi; bu kaynak yalnızca yüklenen kısımda sarılabiliyor");
    }
}

fn skip_now(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let t = now_precise(ui, mpv_state);
    let reach = |x: f64| mpv_state.get().is_ok_and(|m| crate::bridge::playback::reachable(m, x));
    let (r, pressed, series, content) = S.with(|s| {
        let mut s = s.borrow_mut();
        let pressed = s.flow.as_ref().and_then(|f| f.pressed(t));
        let r = s.flow.as_mut().map_or(Manual::Nothing, |f| f.skip_now(t, &reach));
        (r, pressed, s.series.clone(), s.content.clone())
    });
    tracing::info!(t, result = ?r, "smartskip: manual skip");
    match r {
        Manual::Go(cmd) => {
            // The user chose to skip this intro/recap: one approval for the
            // series template (a later button, never an automatic skip).
            if let (Some(seg), Some(series), Cmd::Seek(_)) = (pressed, series, cmd) {
                if matches!(seg.kind, Kind::Intro | Kind::Recap) {
                    store::approve(&series, &content, seg.kind, seg.start, seg.end, seg.duration);
                }
            }
            S.with(|s| s.borrow_mut().shown = None);
            exec(ui, mpv_state, cmd);
            // Paused, mpv may send no further time update: move the clock now
            // so the panel and the seek bar follow the jump.
            if let Cmd::Seek(to) = cmd {
                ui.set_current_time(to as f32);
                on_time(ui, mpv_state, to);
            }
        }
        Manual::Unreachable(to) => tell_unreachable(ui, to),
        Manual::Nothing => {}
    }
}

fn watch(ui: &MainWindow) {
    let t = now(ui);
    S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(f) = s.flow.as_mut() {
            f.watch(t);
        }
        s.fallback_dismissed = true;
        s.shown = Some(View::Hidden);
        let r = "kullanıcı izlemeyi seçti: bu bölümde otomatik eylem iptal".to_owned();
        tracing::info!(t, reason = %r, "smartskip: action");
        s.diag.reason = r;
    });
    hide_all(ui);
    push_diag(ui);
}

fn undo(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    // Back must be servable before anything is recorded: a refused undo must
    // not mark the segment wrong for this episode (5.4).
    let back = S.with(|s| s.borrow().flow.as_ref().and_then(Flow::undo_target));
    if let Some(b) = back {
        if !mpv_state.get().is_ok_and(|m| crate::bridge::playback::reachable(m, b)) {
            tell_unreachable(ui, b);
            return;
        }
    }
    let (cmd, seg) = S.with(|s| {
        let mut s = s.borrow_mut();
        let Some(f) = s.flow.as_mut() else { return (Cmd::None, None) };
        let (cmd, key) = f.undo();
        let seg = key.and_then(|k| f.segments().iter().find(|x| x.key() == k).cloned());
        s.shown = Some(View::Hidden);
        (cmd, seg)
    });
    // Remembered: this segment never auto-skips again for this episode version.
    if let Some(seg) = seg.as_ref().filter(|x| x.source != Source::User) {
        store::mark_wrong(seg);
    }
    // Undone: the series template forgets that shape too.
    if let (Some(seg), Some(series)) = (seg.as_ref(), S.with(|s| s.borrow().series.clone())) {
        if matches!(seg.kind, Kind::Intro | Kind::Recap) {
            store::disapprove(&series, seg.kind, seg.start);
        }
    }
    hide_all(ui);
    exec(ui, mpv_state, cmd);
}

/// Settings page: push the stored values to the UI and the session.
pub(crate) fn apply_settings(ui: &MainWindow, app_state: &AppState) {
    let cfg = app_state.with(|s, _| s.smartskip.clone()).unwrap_or_default();
    let sh = ui.global::<Shell>();
    sh.set_sk_enabled(cfg.enabled);
    sh.set_sk_auto_intro(cfg.auto_intro);
    sh.set_sk_countdown(cfg.countdown() as i32);
    sh.set_sk_outro_countdown(cfg.outro_countdown() as i32);
    sh.set_sk_first_watch(cfg.watch_first_intro);
    sh.set_sk_online(cfg.online);
    sh.set_sk_local(cfg.local);
    // One switch: the SmartSkip flow, the plain credits card (SmartSkip off)
    // and the end-of-file card all read it. The old top-level `auto_next`
    // stays in the config file but no longer decides anything.
    sh.set_auto_next(cfg.auto_next);
    set_settings(ui, cfg);
}

fn refresh_usage(w: &slint::Weak<MainWindow>) {
    let w = w.clone();
    runtime().spawn_blocking(move || {
        let n = store::disk_usage();
        let txt = if n >= 1024 * 1024 { format!("{:.1} MB", n as f64 / 1_048_576.0) } else { format!("{} KB", n / 1024) };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_sk_usage(txt.into());
            }
        });
    });
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let sh = ui.global::<Shell>();
    apply_settings(ui, app_state);
    refresh_usage(&ui.as_weak());
    sh.on_sk_skip({
        let (w, m) = (ui.as_weak(), mpv_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                skip_now(&ui, &m);
            }
        }
    });
    sh.on_sk_watch({
        let w = ui.as_weak();
        move || {
            if let Some(ui) = w.upgrade() {
                watch(&ui);
            }
        }
    });
    sh.on_sk_undo_press({
        let (w, m) = (ui.as_weak(), mpv_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                undo(&ui, &m);
            }
        }
    });
    sh.on_sk_next({
        let (w, m) = (ui.as_weak(), mpv_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                go_next(&ui, &m);
            }
        }
    });
    sh.on_next_dismiss({
        let w = ui.as_weak();
        move || {
            crate::bridge::credits::dismiss();
            if let Some(ui) = w.upgrade() {
                watch(&ui);
            }
        }
    });
    sh.on_sk_set({
        let (w, app) = (ui.as_weak(), app_state.clone());
        move |name, v| {
            let Some(ui) = w.upgrade() else { return };
            let _ = app.with(|s, _| {
                let c = &mut s.smartskip;
                match name.as_str() {
                    "enabled" => c.enabled = v,
                    "auto-intro" => c.auto_intro = v,
                    "first-watch" => c.watch_first_intro = v,
                    "online" => c.online = v,
                    "local" => c.local = v,
                    "auto-next" => c.auto_next = v,
                    _ => {}
                }
            });
            apply_settings(&ui, &app);
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_sk_set_countdown({
        let (w, app) = (ui.as_weak(), app_state.clone());
        move |secs| {
            let Some(ui) = w.upgrade() else { return };
            let _ = app.with(|s, _| s.smartskip.countdown_secs = secs.clamp(3, 10) as u32);
            apply_settings(&ui, &app);
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_sk_set_outro_countdown({
        let (w, app) = (ui.as_weak(), app_state.clone());
        move |secs| {
            let Some(ui) = w.upgrade() else { return };
            let _ = app.with(|s, _| s.smartskip.outro_countdown_secs = secs.clamp(3, 10) as u32);
            apply_settings(&ui, &app);
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_sk_clear({
        let w = ui.as_weak();
        move || {
            runtime().spawn_blocking(store::clear_all);
            S.with(|s| {
                let mut s = s.borrow_mut();
                s.cands.retain(|c| !matches!(c.source, Source::Learned | Source::Fingerprint | Source::VisualFingerprint));
            });
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_sk_usage(SharedString::from("0 KB"));
                ui.global::<Shell>().set_toast("SmartSkip öğrenilen verileri silindi".into());
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{intro_proven, replace_answer, stream_poll_secs, template_hint, CatalogCtx, Show};
    use crate::services::smartskip::local::head_window_ext;
    use crate::services::smartskip::segment::{Confidence, Kind, Segment, Source};

    #[tokio::test]
    #[ignore = "requires ffmpeg on PATH or beside the test binary"]
    async fn op108_abort_releases_ffmpeg_pipes() {
        use crate::services::subtitle_extract::{cmd, find_ffmpeg_cached};
        use std::{process::Stdio, time::Duration};
        use tokio::io::AsyncReadExt;
        let mut child = cmd(&find_ffmpeg_cached().expect("ffmpeg"))
            .kill_on_drop(true)
            .args(["-nostdin", "-loglevel", "quiet", "-i", "pipe:0", "-f", "null", "-"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        // Hold stdin outside the worker. EOF on stdout must come from
        // terminating the blocked child, not from closing its input.
        let input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        let mut byte = [0u8; 1];
        assert!(tokio::time::timeout(Duration::from_millis(150), output.read(&mut byte)).await.is_err());
        assert!(child.try_wait().unwrap().is_none());
        let task = tokio::spawn(async move { child.wait().await });
        let mut session = super::Sess::default();
        super::track_task(&mut session, task.abort_handle());
        super::abort_tasks(&mut session);
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(session.tasks.is_empty());
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), output.read(&mut byte)).await.unwrap().unwrap(), 0);
        drop(input);
    }

    #[test]
    fn op108_track_changes_invalidate_pending_subtitle_read() {
        super::S.with_borrow_mut(|s| s.sub_checked = true);
        let revision = super::S.with_borrow(|s| s.sub_revision);
        super::tracks_changed();
        super::S.with_borrow(|s| {
            assert!(!s.sub_checked);
            assert_ne!(s.sub_revision, revision);
        });
    }

    fn seg(kind: Kind, start: f64, end: f64, source: Source) -> Segment {
        Segment { kind, start, end, source, confidence: Confidence::High, content: "c".into(), version: "v".into(), duration: 2700.0, audio: String::new(), duration_checked: true, explicit_end: true }
    }

    /// E2: a template or an unverified online intro at 0:30 must not shrink
    /// the head scan, or a late intro at 8:00+ is never heard.
    #[test]
    fn head_scan_is_not_locked_to_other_episodes_or_unchecked_answers() {
        let d = 2700.0;
        let tpl = seg(Kind::Intro, 10.0, 100.0, Source::Template);
        let mut online = seg(Kind::Intro, 30.0, 120.0, Source::IntroDb);
        (online.confidence, online.duration_checked) = (Confidence::Medium, false);
        let c = vec![tpl.clone(), online.clone()];
        assert!(!intro_proven(&c));
        let (_, wide) = head_window_ext(d, intro_proven(&c), template_hint(&c));
        assert!(wide >= 900.0, "late intros still heard: {wide}");
        // The template never narrows the window either way.
        assert_eq!(head_window_ext(d, false, template_hint(&c)), head_window_ext(d, false, None));
        // This file's own match ends the wide scan.
        assert!(intro_proven(&[seg(Kind::Intro, 480.0, 570.0, Source::Fingerprint)]));
        assert!(intro_proven(&[seg(Kind::Intro, 60.0, 150.0, Source::SkipDb)]), "High + duration checked");
        let mut theirs = seg(Kind::Intro, 60.0, 150.0, Source::Template);
        theirs.duration_checked = true;
        assert!(!intro_proven(&[theirs]));
    }

    #[test]
    fn films_have_no_intro_button() {
        let film = Show::of(Some(&CatalogCtx::default()), "https://example.test/film");
        let episode = Show::of(Some(&CatalogCtx { series: true, ..CatalogCtx::default() }), "https://example.test/ep");
        assert_eq!((film, episode), (Show::Film, Show::Episode));
        assert_eq!(Show::of(None, "D:/v/Show/Show.S01E02.mkv"), Show::Episode);
        let file = Show::of(None, "D:/v/Some Film (2019).mkv");
        assert_eq!(file, Show::Unknown);
        for source in [Source::Chapter, Source::User, Source::Learned, Source::Fingerprint, Source::SkipDb, Source::AudioVisual, Source::Subtitle] {
            let own = matches!(source, Source::Chapter | Source::User | Source::Learned);
            for kind in [Kind::Intro, Kind::Recap] {
                let s = seg(kind, 60.0, 150.0, source);
                assert!(!film.allows(&s) && episode.allows(&s), "{source:?}");
                assert_eq!(file.allows(&s), own, "{source:?}");
            }
            for kind in [Kind::Outro, Kind::PostCredits] {
                assert!(film.allows(&seg(kind, 2500.0, 2600.0, source)), "credits still work: {source:?}");
            }
        }
    }

    #[test]
    fn tail_answer_keeps_same_source_intro() {
        let mut c = vec![seg(Kind::Intro, 60.0, 150.0, Source::Fingerprint), seg(Kind::Outro, 2500.0, 2600.0, Source::Fingerprint), seg(Kind::Intro, 61.0, 150.0, Source::Chapter)];
        replace_answer(&mut c, vec![seg(Kind::Outro, 2510.0, 2650.0, Source::Fingerprint)]);
        assert!(c.iter().any(|x| x.kind == Kind::Intro && x.source == Source::Fingerprint), "intro survives a tail answer");
        assert_eq!(c.iter().filter(|x| x.kind == Kind::Outro).map(|x| x.start).collect::<Vec<_>>(), vec![2510.0], "outro replaced");
        replace_answer(&mut c, vec![seg(Kind::Recap, 0.0, 40.0, Source::Fingerprint)]);
        assert!(!c.iter().any(|x| x.kind == Kind::Intro && x.source == Source::Fingerprint), "head answer replaces head answer");
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn stream_poll_slows_down_in_mid_episode() {
        assert_eq!(stream_poll_secs(false, 120.0, 2100.0), 2.0);
        assert_eq!(stream_poll_secs(true, 600.0, 2100.0), 15.0);
        assert_eq!(stream_poll_secs(true, 1920.0, 2100.0), 2.0);
        assert_eq!(stream_poll_secs(true, 2200.0, 2100.0), 2.0);
    }
}
