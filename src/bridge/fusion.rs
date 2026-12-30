//! Audio Fusion in the player (Operation 05): find a Turkish dub of the playing
//! episode, verify it against the video's own audio and play it as an external
//! mpv track. The picture is never touched.
//!
//! - Nothing runs until the user asks ("Türkçe dublaj bul"): no request, no
//!   worker, no preload while Fusion is idle.
//! - A session is one file (`gen`); every async answer carries the `gen` it was
//!   asked for and is dropped once the file changed. One job at a time; it is
//!   aborted (ffmpeg children killed on drop) by cancel and by a new file.
//! - A remote track goes to mpv only when `fusion::isolation` allows it: mpv
//!   has one global header set, which is never changed while playing.
//! - Delay first, then `aid` (measured in `fusion::live`): a large delay set
//!   after the switch did not settle.
//! - Messages name hosts at most; never a URL, header or token.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel, Weak};

pub(crate) mod headless;
mod prefix;
mod watch;
pub(crate) mod episode;
use crate::bridge::catalog::dub_next;
use crate::bridge::app::StreamSpec;
use crate::bridge::fusion_visual as fv;
use crate::bridge::runtime;
use crate::error::LogErr;
use crate::mpv::player::MpvPlayer;
use crate::services::fusion::sync::{self, Budget, Mode, Source, Window};
use crate::services::fusion::visual::{self, Capture};
use crate::services::fusion::{self as fu, Candidate, HttpCtx, Lang, Origin, Verdict};
use crate::services::tracks::TracksService;
use crate::state::{AppState, MpvState};
use crate::{FusionItem, MainWindow, Shell};

/// `Shell.fu-state`.
const IDLE: i32 = 0;
const PREPARING: i32 = 1;
const VERIFIED: i32 = 2;
const MANUAL: i32 = 3;
const NOT_FOUND: i32 = 4;

/// Candidates analysed per search (Operation 05: at most three).
const MAX_CANDS: usize = 3;
/// The external track's title in mpv's track list.
const TRACK_TITLE: &str = "Türkçe Dublaj · Fusion";
/// A matched stream without a language tag: the user chose it, nothing proved Turkish.
const UNTAGGED_TITLE: &str = "Dublaj · Fusion (dil etiketi yok)";
/// After the switch: time for mpv to open the track and settle the delay.
const VERIFY_AFTER: Duration = Duration::from_millis(1200);

/// Another link of the playing episode (from the catalog).
pub(crate) struct LinkInfo {
    pub index: usize,
    pub ctx: HttpCtx,
    pub title: String,
    /// What the provider's name or the user's label says ("Dublaj"…): a hint, not a language.
    pub label: Option<String>,
    pub failed: bool,
    pub seek_ok: Option<bool>,
}

struct Row {
    tempo: Option<f64>,
    cache_key: Option<u64>,
    cand: Candidate,
    /// The analysed audio stream: the one `apply` must play.
    pick: Option<sync::AudioInfo>,
    n_audio: usize,
    /// May be applied without the user (see `Outcome::auto`).
    auto: bool,
    verdict: Option<Verdict>,
    note: String,
    /// Its verdict is provisional and a check still runs for it.
    pending: bool,
    /// See `Outcome::speed_ready`.
    speed_ready: bool,
}

impl Row {
    fn new(cand: Candidate, note: impl Into<String>) -> Self {
        Self { cand, tempo: None, cache_key: None, pick: None, n_audio: 0, auto: false, verdict: None, note: note.into(), pending: false, speed_ready: false }
    }

    /// The user may play it: the probe found the stream, its context may be
    /// sent, and another speed only with its rate and offset measured (the
    /// bridge then corrects the speed).
    fn can_apply(&self) -> bool {
        self.cand.isolation.is_ok() && self.pick.is_some() && match self.verdict {
            Some(Verdict::Tempo { offset, .. }) => offset.is_some() && self.tempo.is_some(),
            _ => true,
        }
    }

    /// The map to play it with; `None`: no match, the user's own try (0 s).
    fn offset(&self) -> Option<f64> {
        match self.verdict {
            Some(Verdict::Verified { offset, .. } | Verdict::Weak { offset, .. } | Verdict::Visual { offset, .. }) => Some(offset),
            Some(Verdict::Tempo { offset, .. }) if self.tempo.is_some() => offset,
            _ => None,
        }
    }

    /// May play by itself at a corrected speed when no same-speed dub does.
    fn speed_fallback(&self) -> bool {
        self.speed_ready && self.can_apply()
            && matches!(self.verdict, Some(Verdict::Tempo { rate, offset: Some(_) }) if fu::standard_speed(rate) && self.tempo == Some(rate))
    }
}

/// The row to play speed-corrected once the search is over: the first ready
/// one not tried yet. Never beside a dub that plays (`playing`).
fn speed_fallback(rows: &[Row], playing: bool, tried: &[usize]) -> Option<usize> {
    if playing { return None; }
    rows.iter().enumerate().position(|(i, r)| r.speed_fallback() && !tried.contains(&i))
}

/// The dub mpv is playing (or holds, after a return to the original).
struct Applied {
    row: usize,
    aid: i64,
    /// The audio track to return to.
    orig: Option<i64>,
    ticket: u64,
    /// `t_dub = t_video + offset` (map + the user's nudges).
    offset: f64,
    /// Whether the dub is the selected track (its delay is in `audio-delay`).
    on: bool,
    /// Played on the user's word without a match (offset 0 or theirs):
    /// never cached, never shown as verified.
    manual: bool,
}

#[derive(Default)]
struct Sess {
    file: u64,
    /// Set by `on_stream_opts`, taken by the FILE_LOADED of that url.
    pending: Option<(HttpCtx, Vec<HttpCtx>)>,
    main: Option<HttpCtx>,
    tracks: Vec<HttpCtx>,
    rows: Vec<Row>,
    task: Option<tokio::task::AbortHandle>,
    timing: Option<(Instant, Arc<Stages>)>,
    ui: Option<Weak<MainWindow>>,
    applied: Option<Applied>,
}

thread_local! {
    static S: RefCell<Sess> = RefCell::default();
    static APP: RefCell<Option<Arc<AppState>>> = const { RefCell::new(None) };
}

/// The open audio panel lists tracks: it follows `aid` changes made here.
fn refresh_panel(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    if ui.get_active_panel().as_str() != "audio" {
        return;
    }
    if let Some(app) = APP.with(|a| a.borrow().clone()) {
        crate::bridge::panels::refresh_panel(ui, mpv_state, &app, "audio");
    }
}

/// After the user picked an audio track (panel, keys): rows and status follow.
pub(crate) fn sync_ui(ui: &MainWindow) {
    let on = S.with(|s| s.borrow().applied.as_ref().map(|a| a.on));
    match on {
        Some(false) => show(ui, IDLE, "Özgün ses seçili · dublaj iz listesinde hazır".into()),
        Some(true) if ui.global::<Shell>().get_fu_state() != PREPARING => playing_status(ui),
        _ => {}
    }
}

/// The applied dub plays: verified, provisional or the user's own try.
fn playing_status(ui: &MainWindow) {
    let (manual, offset, verdict, auto) = S.with(|s| {
        let s = s.borrow();
        let a = s.applied.as_ref()?;
        let row = s.rows.get(a.row)?;
        Some((a.manual, a.offset, row.verdict.clone(), row.auto))
    }).unwrap_or((true, 0.0, None, false));
    if manual {
        show(ui, MANUAL, format!("Elle uygulandı · oynatılan ofset {offset:+.3} s"));
    } else if !auto && verdict.as_ref().is_some_and(Verdict::verified) {
        show(ui, MANUAL, format!("İz elle seçildi · senkron doğrulandı · ofset {offset:+.3} s"));
    } else if matches!(verdict, Some(Verdict::Weak { .. })) {
        show(ui, MANUAL, format!("Elle uygulandı · zayıf eşleşme · ofset {offset:+.3} s"));
    } else if let Some(Verdict::Tempo { rate, .. }) = verdict {
        show(ui, MANUAL, format!("Türkçe dublaj etkin · ses hızı uyarlandı (×{rate:.3}) · ofset {offset:+.3} s"));
    } else if let Some(v) = verdict {
        let pending = if !v.verified() && S.with(|s| s.borrow().task.is_some()) { " · ses analizi arka planda sürüyor" } else { "" };
        show(ui, if v.verified() { VERIFIED } else { MANUAL }, format!("Türkçe dublaj etkin · {}{pending}", v.text()));
    }
}

/// Serialize external imports until their tracks have been identified.
static ADDING: AtomicBool = AtomicBool::new(false);
static APPLY_TICKET: AtomicU64 = AtomicU64::new(0);

/// The track the playing dub replaced (`Applied::orig`), for helpers off the
/// UI thread; -1 while no dub plays. Subtitle alignment reads this stream:
/// it is on the video's clock, the dub is not until Fusion's map is applied.
static ORIG_AID: AtomicI64 = AtomicI64::new(-1);

pub(crate) fn original_aid() -> Option<i64> {
    Some(ORIG_AID.load(Ordering::SeqCst)).filter(|&a| a >= 0)
}

static CUR_GEN: AtomicU64 = AtomicU64::new(0);

/// A candidate's context and verdict: the one its probe, analysis and
/// reference reads use; refused, its own (shown, never requested). Those
/// readers (ffmpeg, the fingerprint mpv) are processes and instances of their
/// own and send this context only, so a candidate with a context of its own
/// is read directly with it; only the playing mpv's `audio-add`, which sends
/// the video's one header set, goes through the loopback bridge (`play_ctx`).
pub(in crate::bridge) fn checked(main: &HttpCtx, ctx: HttpCtx) -> (HttpCtx, Result<(), fu::Refusal>) {
    // Its own Referer/UA/Origin/Cookie, or credentials the video's set must
    // not carry elsewhere: the bridge's own upstream set (the video's
    // credentials only to its own origin), sent by the reader itself.
    if fu::loopback::wanted(main, &ctx) {
        tracing::info!(host = %host_of(&ctx), "fusion: candidate read with its own context (loopback only for playback)");
        let headers = fu::loopback::upstream_headers(main, &ctx);
        return (HttpCtx { url: ctx.url, headers }, Ok(()));
    }
    match fu::playback_ctx(main, &ctx) {
        Ok(c) => (c, Ok(())),
        Err(e) => {
            // Header names only: no value, cookie or token reaches the log.
            let names: Vec<&str> = ctx.headers.iter().filter(|(k, v)| main.headers.get(*k) != Some(*v)).map(|(k, _)| k.as_str()).collect();
            tracing::info!(host = %host_of(&ctx), refusal = ?e, ?names, "fusion: candidate refused before any request");
            (ctx, Err(e))
        }
    }
}

/// What the playing mpv opens for `audio-add`: a candidate with a context
/// of its own through the loopback bridge (mpv sends the video's headers with
/// every request), any other as read. `None`: the bridge is unavailable.
pub(in crate::bridge) fn play_ctx(main: &HttpCtx, ctx: HttpCtx) -> Option<HttpCtx> {
    if !fu::loopback::wanted(main, &ctx) {
        return Some(ctx);
    }
    let local = fu::loopback::register(main, &ctx)?;
    tracing::info!(host = %host_of(&ctx), "fusion: dub played through the loopback bridge (own context)");
    Some(local)
}

/// Verified matches per media version (hashes only; nothing is written to disk).
static CACHE: Mutex<Option<HashMap<u64, Verdict>>> = Mutex::new(None);

/// A media version: both whole urls (a query may name another rendition;
/// hashed, in memory only) and the runtime to 0.1 s.
fn cache_key(main: &HttpCtx, cand: &HttpCtx, duration: f64) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for ctx in [main, cand] {
        (ctx.media_name(), &ctx.headers).hash(&mut h);
        if !ctx.is_http() {
            let meta = std::fs::metadata(&ctx.url).ok();
            (meta.as_ref().map(|m| m.len()), meta.and_then(|m| m.modified().ok())).hash(&mut h);
        }
    }
    ((duration * 10.0).round() as i64).hash(&mut h);
    h.finish()
}

fn cache_get(k: u64) -> Option<Verdict> {
    CACHE.lock().ok()?.as_ref()?.get(&k).cloned()
}

/// Media versions (`cache_key`) with a verified map held: read nothing to
/// re-check, so they go first in their class (`preselect`).
static HELD: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

fn map_held(main: &HttpCtx, cand: &HttpCtx, duration: f64) -> bool {
    let k = cache_key(main, cand, duration);
    HELD.lock().is_ok_and(|h| h.as_ref().is_some_and(|h| h.contains(&k)))
}

fn cache_put(k: u64, media: Option<u64>, v: Verdict) {
    if !v.verified() { return }
    if let (Some(media), Ok(mut h)) = (media, HELD.lock()) {
        let h = h.get_or_insert_with(HashSet::new);
        if h.len() > 256 { h.clear(); }
        h.insert(media);
    }
    if let Ok(mut c) = CACHE.lock() {
        let m = c.get_or_insert_with(HashMap::new);
        if m.len() > 256 {
            m.clear();
        }
        m.insert(k, v);
    }
}

// ───────────────────────────── Session hooks ─────────────────────────────

/// Right before a file is opened (`apply_stream_opts`): Fusion's delay leaves
/// with the old file, and the new one's HTTP context is kept for its FILE_LOADED.
pub(crate) fn on_stream_opts(mpv: &MpvPlayer, spec: Option<&StreamSpec>) {
    dub_next::changing(spec);
    ORIG_AID.store(-1, Ordering::SeqCst);
    if let Some(a) = S.with(|s| s.borrow_mut().applied.take()) { detach(mpv, a); } else { drop_fusion_delay(mpv); }
    // mpv's `vf` outlives the file: Fusion's chain must not reach the next one.
    fv::stop("kaynak değişti");
    S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(t) = s.task.take() { t.abort(); }
        CUR_GEN.fetch_add(1, Ordering::SeqCst);
        s.main = None;
        s.pending = spec.map(|sp| (HttpCtx::from_lines(&sp.url, &sp.headers, sp.referer.as_deref()), sp.audio.clone()));
    });
}

/// A new file: a new session; the previous job is cancelled.
pub(crate) fn on_file_loaded(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    // Where this UI-thread handler spends its time (STATUS: ~295 ms here).
    let t0 = Instant::now();
    let mut laps = [0u128; 5];
    let path = crate::mpv::events::loaded_path().or_else(|| mpv_state.get().ok().and_then(|m| m.get_property_string("path").ok())).unwrap_or_default();
    laps[0] = t0.elapsed().as_micros();
    if let Ok(m) = mpv_state.get() {
        drop_fusion_delay(m);
    }
    laps[1] = t0.elapsed().as_micros();
    fv::stop("yeni dosya");
    laps[2] = t0.elapsed().as_micros();
    S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(t) = s.task.take() {
            t.abort();
        }
        let pending = s.pending.take();
        let gen = CUR_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        *s = Sess { file: gen, ..Sess::default() };
        match pending.filter(|(c, _)| c.matches_path(&path)) {
            Some((main, tracks)) => {
                s.main = Some(main);
                s.tracks = tracks;
            }
            // A local file (or a url opened outside the catalog: no headers).
            None if !path.is_empty() && mpv_state.get().is_ok_and(|m| {
                // A playlist transition can retain a previous item's global headers.
                // Never authorize a new remote dub from an assumed empty context.
                ["http-header-fields", "referrer"].iter().all(|k| m.get_property_string(k).is_ok_and(|v| v.is_empty()))
            }) => s.main = Some(HttpCtx::from_pairs(&path, [], None)),
            None => {}
        }
    });
    laps[3] = t0.elapsed().as_micros();
    show(ui, IDLE, String::new());
    ui.global::<Shell>().set_fu_active(false);
    laps[4] = t0.elapsed().as_micros();
    if laps[4] > 20_000 {
        tracing::info!(path_us = laps[0], delay_us = laps[1], stop_us = laps[2], sess_us = laps[3], show_us = laps[4], "perf: fusion file-loaded slow");
    }
}

/// mpv keeps EOF paused and seekable. Stop work there, discard file-owned
/// state only on END_FILE, and leave an incoming load's pending context intact.
pub(crate) fn on_end(ui: &MainWindow, ms: &Arc<MpvState>, unloaded: bool) {
    cancel(ui);
    if unloaded {
        CUR_GEN.fetch_add(1, Ordering::SeqCst);
        // Move audio-delay read/write off the UI thread (mpv-io runs FIFO).
        if fu::fusion_delay() != 0.0 {
            crate::mpv::io::exec(ms, drop_fusion_delay);
        }
        S.with(|s| {
            let mut s = s.borrow_mut();
            let pending = s.pending.take();
            *s = Sess { pending, ..Sess::default() };
        });
        ui.global::<Shell>().set_fu_active(false);
        show(ui, IDLE, String::new());
    }
}

/// Before `aid` changes to `id` (panel, keys): the dub's delay goes in or out
/// first, the rest of `audio-delay` stays.
pub(crate) fn before_aid(mpv: &MpvPlayer, id: i64) {
    dub_next::clear();
    if let Some(ui) = S.with(|s| s.borrow().ui.as_ref().and_then(Weak::upgrade)) {
        if analysing() || ADDING.load(Ordering::SeqCst) { cancel(&ui); }
    }
    S.with(|s| {
        let mut s = s.borrow_mut();
        let Some(a) = s.applied.as_mut() else { return };
        if id == a.aid && !a.on {
            a.on = set_fusion(mpv, fu::delay_for_offset(a.offset));
        } else if id != a.aid && a.on {
            set_fusion(mpv, 0.0);
            a.on = false;
        }
    });
}

/// Whether `id` is Fusion's own track (not remembered per file: it is gone on reload).
/// A Fusion search is running (reads, ffmpeg, the live capture): background
/// analyses that compete for the same buffer, network and cores wait (1.4).
pub(crate) fn analysing() -> bool {
    S.with(|s| s.borrow().task.is_some())
}

pub(crate) fn is_fusion_track(id: i64) -> bool {
    S.with(|s| s.borrow().applied.as_ref().is_some_and(|a| a.aid == id))
}

/// The label of Fusion's selected track: "Türkçe Dublaj · Fusion" only once a
/// match plays with its language and its track both proven (a `tr` tag, or the
/// stream's own title, on the one stream the gates allow: `Row::auto`). A
/// language not proven keeps the file's neutral label (`None`).
pub(crate) fn verified_label(id: i64, selected: bool) -> Option<&'static str> {
    S.with(|s| {
        let s = s.borrow();
        let a = s.applied.as_ref().filter(|a| a.aid == id && a.on && !a.manual && selected)?;
        let r = s.rows.get(a.row)?;
        (r.auto && r.cand.lang.named_turkish() && r.verdict.as_ref().is_some_and(|v| v.verified() || matches!(v, Verdict::Visual { .. }))).then_some(TRACK_TITLE)
    })
}

/// Fusion's part of `audio-delay` moves to `new`, the user's and Vision's stay.
fn set_fusion(mpv: &MpvPlayer, new: f64) -> bool {
    let old = fu::fusion_delay();
    if old == new { return true; }
    let Ok(cur) = mpv.get::<f64>("audio-delay") else { return false };
    if mpv.set("audio-delay", fu::rebase_fusion(cur, old, new)).is_err() { return false; }
    fu::set_fusion_delay(new);
    true
}

fn drop_fusion_delay(mpv: &MpvPlayer) {
    set_fusion(mpv, 0.0);
}

// ─────────────────────────────────── UI ───────────────────────────────────

fn show(ui: &MainWindow, state: i32, text: String) {
    let sh = ui.global::<Shell>();
    sh.set_fu_state(state);
    let summary = match state {
        VERIFIED if text.starts_with("Videonun kendi") => "Gömülü Türkçe ses seçildi",
        VERIFIED => "Türkçe dublaj · Senkron doğrulandı",
        PREPARING if text.contains("aranıyor") => "Türkçe ses aranıyor…",
        PREPARING if text.contains("doğrulanıyor") => "Ses kontrol ediliyor…",
        PREPARING => "Ses eşleştiriliyor…",
        NOT_FOUND if text.contains("tampon dolmadı") => "Ana kaynak yavaş",
        NOT_FOUND if text.contains("eşleşme bulunamadı") => "Dublaj senkronu doğrulanamadı",
        NOT_FOUND if text.contains("ipucu olan kaynak yok") => "Türkçe ses kaynağı bulunamadı",
        NOT_FOUND if text.contains("analiz edilemedi") => "Ses analizi tamamlanamadı",
        NOT_FOUND => "Uygun dublaj bulunamadı",
        MANUAL if text.contains("özgün sese dönüldü") => "Özgün sese dönüldü",
        MANUAL if text.starts_with("Türkçe dublaj etkin") => "Türkçe dublaj · Yerel eşleşme",
        MANUAL if text.starts_with("Elle uygulandı") => "Ses elle ayarlandı",
        // A failed add or switch says so: the generic hint hid the reason.
        MANUAL if ["özgün ses sürüyor", "eklenemedi", "eklenmedi", "açılamadı", "düzeltilemedi", "bulunamadı", "seçilemedi", "çalınamadı"].iter().any(|k| text.contains(k)) => "Türkçe ses uygulanamadı",
        MANUAL => "Ses seçimini kontrol edin",
        _ => text.as_str(),
    };
    sh.set_fu_status(summary.into());
    sh.set_fu_detail(text.into());
    refresh_rows(ui);
}

/// Short Turkish reason extracted from probe/analysis error notes.
fn failure_reason(note: &str) -> Option<&'static str> {
    let low = note.replace('İ', "i").to_lowercase();
    if low.contains("erişim reddedildi") || low.contains("403") {
        Some("Erişim reddedildi (403)")
    } else if low.contains("yetkisiz") || low.contains("401") {
        Some("Erişim hatası (401)")
    } else if low.contains("kaynak bulunamadı") || low.contains("404") {
        Some("Kaynak bulunamadı (404)")
    } else if low.contains("istek sınırı") || low.contains("429") {
        Some("İstek sınırı (429)")
    } else if low.contains("sunucu hatası") || low.contains("5xx") {
        Some("Sunucu hatası")
    } else if low.contains("probe süresi doldu") || low.contains("süre doldu") || low.contains("zaman aşımı") || low.contains("timeout") {
        Some("Zaman aşımı")
    } else if low.contains("zaman noktaları çelişiyor") || low.contains("ofset uyuşmazlığı") || low.contains("yanlış zaman aralığı") {
        Some("Ofset uyuşmazlığı")
    } else if low.contains("sessiz") || low.contains("silent") {
        Some("Sessiz ses")
    } else if low.contains("tampon dolmadı") || low.contains("ana kaynak yavaş") {
        Some("Ana kaynak yavaş")
    } else if low.contains("bağlantı kesildi") || low.contains("segment atlandı") || low.contains("akış erken bitti") {
        Some("Bağlantı hatası")
    } else if low.contains("ses akışı yok") || low.contains("türkçe ses akışı yok") {
        Some("Türkçe ses yok")
    } else if low.contains("kaynak açılamadı") {
        Some("Kaynak açılamadı")
    } else {
        None
    }
}

/// Verdict description with concrete failure reason when inconclusive/missing.
fn verdict_text(verdict: Option<&Verdict>, note: &str) -> String {
    let Some(v) = verdict else { return String::new() };
    match v {
        Verdict::Inconclusive => match failure_reason(note) {
            Some(reason) => format!("Yetersiz kanıt · {reason}"),
            None => v.text(),
        },
        Verdict::NotFound => match failure_reason(note) {
            Some(reason) => format!("Eşleşme yok · {reason}"),
            None => v.text(),
        },
        _ => v.text(),
    }
}

/// Compact single-line status badge and tone (0 neutral, 1 green, 2 yellow, 3 red).
fn row_badge(verdict: Option<&Verdict>, auto: bool, pending: bool, refused: bool, note: &str) -> (String, i32) {
    if refused {
        return ("Reddedildi".into(), 3);
    }
    match verdict {
        Some(Verdict::Verified { offset, .. }) => (format!("Doğrulandı · {offset:+.2} s"), 1),
        Some(Verdict::Visual { offset, .. }) => {
            if auto && !pending {
                (format!("Görsel kilit · {offset:+.2} s"), 1)
            } else {
                (format!("Yerel eşleşme · {offset:+.2} s"), 2)
            }
        }
        Some(Verdict::Weak { offset, .. }) => (format!("Zayıf eşleşme · {offset:+.2} s"), 2),
        Some(Verdict::OtherEdit) => {
            if failure_reason(note) == Some("Ofset uyuşmazlığı") {
                ("Ofset uyuşmazlığı".into(), 3)
            } else {
                ("Farklı kurgu".into(), 3)
            }
        }
        // Speed and offset measured, a standard film/TV conversion: green when
        // it may play by itself, yellow when the user decides.
        Some(Verdict::Tempo { rate, offset: Some(_) }) if fu::standard_speed(*rate) => {
            (format!("Hız uyarlandı (×{rate:.3})"), if auto { 1 } else { 2 })
        }
        Some(Verdict::Tempo { rate, .. }) => (format!("Hız farkı (×{rate:.3})"), 3),
        Some(Verdict::SameAudio) => ("Aynı ses olabilir · elle dene".into(), 2),
        Some(Verdict::Inconclusive) => (failure_reason(note).unwrap_or("Yetersiz kanıt").to_owned(), 3),
        Some(Verdict::NotFound) => (failure_reason(note).unwrap_or("Eşleşme yok").to_owned(), 3),
        None => {
            if let Some(stage) = note.strip_prefix("Analiz ediliyor · ") {
                (format!("Analiz ediliyor · {stage}"), 2)
            } else if note.contains("Analiz ediliyor") {
                ("Analiz ediliyor…".into(), 2)
            } else if note == "Senkron gerekmez" {
                ("Gömülü Türkçe ses".into(), 1)
            } else if let Some(reason) = failure_reason(note) {
                (reason.to_owned(), 3)
            } else if !note.is_empty() {
                (note.to_owned(), 0)
            } else {
                (String::new(), 0)
            }
        }
    }
}

fn refresh_rows(ui: &MainWindow) {
    let (items, offset) = S.with(|s| {
        let s = s.borrow();
        let applied = s.applied.as_ref();
        let items: Vec<FusionItem> = s
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let src = origin_text(&r.cand);
                let lang = r.cand.lang.label();
                let verdict = match r.verdict {
                    Some(Verdict::Tempo { rate, offset: Some(offset) }) if r.speed_fallback() =>
                        format!("Hız uyarlaması hazır ×{rate:.4} · ofset {offset:+.3} s · aynı hızda dublaj yoksa kendiliğinden çalar"),
                    _ => verdict_text(r.verdict.as_ref(), &r.note),
                };
                let (badge, tone) = row_badge(r.verdict.as_ref(), r.auto || r.speed_fallback(), r.pending, r.cand.isolation.is_err(), &r.note);
                let refused = r.cand.isolation.err().map(|e| e.text().to_owned()).unwrap_or_default();
                let manual = if applied.is_some_and(|a| a.row == i && a.manual) { "Elle ayarlandı".to_owned() } else { String::new() };
                let detail = [manual, lang, refused, r.note.clone()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
                FusionItem {
                    title: SharedString::from(format!("{src} · {}", r.cand.title)),
                    detail: detail.into(),
                    verdict: verdict.into(),
                    badge: badge.into(),
                    tone,
                    can_apply: !ADDING.load(Ordering::SeqCst) && r.can_apply(),
                    applied: applied.is_some_and(|a| a.row == i && a.on),
                }
            })
            .collect();
        let offset = applied.map(|a| format!("{:+.3} s", a.offset)).unwrap_or_default();
        (items, offset)
    });
    let sh = ui.global::<Shell>();
    sh.set_fu_items(ModelRc::new(VecModel::from(items)));
    sh.set_fu_offset(offset.into());
}

fn origin_text(c: &Candidate) -> &'static str {
    match c.origin {
        Origin::Embedded { .. } => "Gömülü",
        Origin::ProviderTrack => "Sağlayıcı ses izi",
        Origin::OtherLink { .. } => "Diğer kaynak",
        Origin::OtherProvider => "Başka eklenti",
        Origin::LocalFile => "Yerel dosya",
    }
}

fn host_of(ctx: &HttpCtx) -> String {
    if ctx.is_http() { crate::services::stream_caps::host_of(&ctx.url) } else { "yerel dosya".into() }
}

fn ui_do(w: &Weak<MainWindow>, gen: u64, f: impl FnOnce(&MainWindow) + Send + 'static) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if CUR_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        if let Some(ui) = w.upgrade() {
            f(&ui);
        }
    });
}

// ────────────────────────────────── Search ──────────────────────────────────

/// "Türkçe dublaj bul": embedded track first, then the provider's tracks and
/// the episode's other links, best three, analysed one by one.
pub(crate) fn resume_episode(ui: &MainWindow, ms: &Arc<MpvState>, main: &HttpCtx, flight: Option<dub_next::Flight>, clicked: Instant) {
    if S.with_borrow(|s| s.main.as_ref() != Some(main) || s.applied.is_some() || s.task.is_some()) { return; }
    find_episode(ui, ms, flight, clicked);
}

fn find(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    find_episode(ui, mpv_state, None, Instant::now());
}

fn find_episode(ui: &MainWindow, mpv_state: &Arc<MpvState>, flight: Option<dub_next::Flight>, clicked: Instant) {
    let Ok(mpv) = mpv_state.get() else { return };
    let duration = mpv.get::<f64>("duration").unwrap_or(0.0);
    let Some(main) = S.with(|s| s.borrow().main.clone()) else {
        let message = if mpv.get_property_string("path").is_ok_and(|p| !p.is_empty()) {
            "Kaynak bağlamı doğrulanamadı · videoyu yeniden aç"
        } else { "Önce bir video aç" };
        tracing::info!(message, "fusion: not started");
        return show(ui, NOT_FOUND, message.into());
    };
    if ADDING.load(Ordering::SeqCst) || S.with(|s| s.borrow().task.is_some()) {
        tracing::info!("fusion: not started, already at work");
        return;
    }

    // (1) A Turkish track inside the video: no fusion needed.
    let tracks = TracksService::get_all(mpv);
    if let Some(t) = tracks.iter().find(|t| t.track_type == "audio" && !t.external && Lang::of(&t.lang, &t.title).turkish()) {
        original(ui, mpv_state);
        // Internal embedded selection preserves the series preference.
        if TracksService::select_audio(mpv, t.id).is_err() {
            return show(ui, MANUAL, "Türkçe iz seçilemedi".into());
        }
        tracing::info!(aid_ms = clicked.elapsed().as_millis() as u64, "fusion: embedded");
        let cand = Candidate { origin: Origin::Embedded { aid: t.id }, ctx: main.clone(), title: if t.title.is_empty() { format!("İz {}", t.id) } else { t.title.clone() }, lang: Lang::of(&t.lang, &t.title), audio_only: false, seek_ok: Some(true), failed: false, isolation: Ok(()) };
        S.with(|s| s.borrow_mut().rows = vec![Row::new(cand, "Senkron gerekmez")]);
        refresh_panel(ui, mpv_state);
        return show(ui, VERIFIED, format!("Videonun kendi Türkçe ses izi seçildi ({})", if t.title.is_empty() { "etiket: tr" } else { t.title.as_str() }));
    }
    if !(duration.is_finite() && duration > 120.0) {
        return show(ui, NOT_FOUND, "Süre bilinmiyor ya da çok kısa: eşleştirme yapılamaz".into());
    }

    // (2) the provider's own tracks, (3) the episode's other links.
    let mut cands: Vec<Candidate> = S.with(|s| s.borrow().tracks.clone())
        .into_iter()
        .enumerate()
        .map(|(i, ctx)| {
            let title = format!("İz {} · {}", i + 1, host_of(&ctx));
            // The video's own external track: its headers go with it.
            let (ctx, isolation) = checked(&main, fu::companion_ctx(&main, ctx));
            Candidate { origin: Origin::ProviderTrack, isolation, title, ctx, lang: Lang::Unknown, audio_only: true, seek_ok: None, failed: false }
        })
        .collect();
    for l in crate::bridge::catalog::fusion_links(&main.url) {
        let (ctx, isolation) = checked(&main, l.ctx);
        cands.push(Candidate {
            origin: Origin::OtherLink { link: l.index },
            isolation,
            ctx,
            title: l.title,
            lang: Lang::of("", l.label.as_deref().unwrap_or("")),
            audio_only: false,
            seek_ok: l.seek_ok,
            failed: l.failed,
        });
    }
    let cross = crate::bridge::catalog::dub_query(&main.url);
    // Drop non-Turkish local "Multi-Dub" links (Hindi/Tamil/Telugu/English) when
    // cross-plugin Turkish search is available: they are never Turkish dubs and
    // otherwise clutter the top of the panel or waste probe time after a miss.
    if cross.is_some() {
        cands.retain(|c| {
            !(matches!(c.origin, Origin::OtherLink { .. })
                && c.lang.dub_without_turkish()
                && c.title.to_ascii_lowercase().contains("multi"))
        });
    }
    let pick = fu::preselect(&cands, MAX_CANDS, &|c| fu::Access { held: map_held(&main, &c.ctx, duration), stalled: sync::stalled(&c.ctx) });
    // Shown: what is analysed, then what was refused for a reason worth knowing.
    let mut rows: Vec<Row> = pick.iter().map(|&i| Row::new(cands[i].clone(), "Sırada")).collect();
    for (i, c) in cands.iter().enumerate() {
        if !pick.contains(&i) && (c.lang.maybe_turkish() || c.origin == Origin::ProviderTrack) {
            let note = if c.isolation.is_err() { String::new() } else if c.failed { "Bu bölümde açılamadı".into() } else { "Sınır: en çok 3 aday".into() };
            rows.push(Row::new(c.clone(), note));
        }
    }
    let n = pick.len();
    S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(i) = s.applied.as_ref().map(|a| a.row) {
            let playing = s.rows.remove(i);
            if let Some(a) = &mut s.applied { a.row = rows.len(); }
            rows.push(playing);
        }
        s.rows = rows;
    });
    if n == 0 && cross.is_none() {
        let any = S.with(|s| !s.borrow().rows.is_empty());
        return show(ui, if any { MANUAL } else { NOT_FOUND }, if any {
            "Uygun aday güvenle oynatılamıyor · yerel dosya seçebilirsin".into()
        } else {
            "Bu bölümde dublaj ipucu olan kaynak yok · yerel dosya seçebilirsin".into()
        });
    }
    run_episode(ui, mpv_state, main, duration, (0..n).collect(), cross, clicked, true, flight);
}

/// "Yerel dosya": the user's own dub, analysed the same way.
fn pick_local(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    let (w, mpv_state) = (ui.as_weak(), mpv_state.clone());
    let gen = CUR_GEN.load(Ordering::SeqCst);
    crate::bridge::pick_async(
        || crate::bridge::dialog().add_filter("Ses / video", &["mka", "m4a", "aac", "ac3", "eac3", "mp3", "flac", "opus", "ogg", "wav", "mkv", "mp4", "webm"]).pick_file(),
        move |p| {
            let Some(ui) = w.upgrade() else { return };
            if CUR_GEN.load(Ordering::SeqCst) != gen || S.with(|s| s.borrow().task.is_some()) {
                return;
            }
            let Some(main) = S.with(|s| s.borrow().main.clone()) else { return };
            let duration = mpv_state.get().ok().and_then(|m| m.get::<f64>("duration").ok()).unwrap_or(0.0);
            if !(duration.is_finite() && duration > 120.0) {
                return show(&ui, NOT_FOUND, "Süre bilinmiyor ya da çok kısa: eşleştirme yapılamaz".into());
            }
            let ctx = HttpCtx::from_pairs(&p.to_string_lossy(), [], None);
            let title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let row = S.with(|s| {
                let mut s = s.borrow_mut();
                let (ctx, isolation) = checked(&main, ctx);
                s.rows.push(Row::new(Candidate { origin: Origin::LocalFile, isolation, ctx, title, lang: Lang::Unknown, audio_only: false, seek_ok: Some(true), failed: false }, "Sırada"));
                s.rows.len() - 1
            });
            run(&ui, &mpv_state, main, duration, vec![row], None);
        },
    );
}

/// What one candidate yielded.
#[derive(Clone)]
struct Outcome {
    /// The analysed audio stream (`None`: none was).
    pick: Option<sync::AudioInfo>,
    /// Audio streams in the candidate (an `audio-add` brings them all).
    n_audio: usize,
    lang: Lang,
    audio_only: bool,
    verdict: Verdict,
    note: String,
    /// A verified match may play by itself: the stream is tagged Turkish, or
    /// it is the only unlabelled one and the source is named a dub.
    auto: bool,
    /// The language and track gates alone (what `auto` starts from).
    identified: bool,
    /// The sound and the picture both measured the same standard speed
    /// difference and nothing contradicts it: still not `auto` (a same-speed
    /// dub goes first), but played speed-corrected when the search finds none.
    speed_ready: bool,
    /// The audio match's anchors: (video s, offset s).
    anchors: Vec<(f64, f64)>,
    local: Option<LocalWindow>,
    tempo: Option<f64>,
    cache_key: Option<u64>,
    /// Language, track identity and shared timeline, each judged on its own.
    gates: String,
}

#[derive(Clone, Copy)]
struct LocalWindow {
    first: f64,
    last: f64,
    captured: Instant,
}

impl LocalWindow {
    fn still_near(self, mpv: &MpvPlayer) -> bool {
        let speed = mpv.get_num::<f64>("speed", 1.0);
        let end = self.last + speed * self.captured.elapsed().as_secs_f64() + 1.0;
        !mpv.get::<bool>("seeking").unwrap_or(false) && mpv.get::<f64>("time-pos").is_ok_and(|p| (self.first-1.0..=end).contains(&p))
    }
}

/// One search's whole time (all candidates, cross-plugin discovery included).
/// It ends sooner when the candidates run out; the length is for slow lines,
/// where discovery alone took most of the former 100 s.
const SESSION: Duration = Duration::from_secs(180);
/// Provider searches (small pages) wait this long for the player's first
/// buffer, then start beside it; media reads still wait for it.
const SEARCH_HEAD: Duration = Duration::from_secs(4);
/// Sources lost to a time limit that are asked once more at the end.
const SECOND_TRIES: usize = 2;
/// One candidate: probe, PCM reads and correlation, both modes.
const PER_CAND: Duration = Duration::from_secs(30);
/// One candidate's hard end, every stage included (a reference read still
/// bringing frames, `FAR_AUDIO`, the remote picture): two slow or unmatched
/// candidates must not hold both analysis slots for the whole session.
const CAND_MAX: Duration = Duration::from_secs(55);
/// The audio's spread windows after the buffered ones: their own time past
/// `PER_CAND` (within the session), so slow buffered reads cannot leave the
/// whole-timeline check without any.
const FAR_AUDIO: Duration = Duration::from_secs(30);
/// Unlabelled streams analysed in one candidate.
const MAX_STREAMS: usize = 3;

/// When each stage of a session was first reached (ms from its start; 0 =
/// not reached): what the detection latency is made of, per stage.
#[derive(Default)]
struct Stages {
    /// First other-plugin stream found.
    found: AtomicU64,
    second_cross: AtomicU64,
    cross_started: AtomicBool,
    /// First picture lock (any candidate).
    lock: AtomicU64,
    tagged: AtomicU64,
    identified: AtomicU64,
    selected: AtomicU64,
    verified: AtomicU64,
    /// First pair of advancing audio timestamps after selecting the new aid.
    played: AtomicU64,
    /// Monotonic counter incremented on visual lock or verdict progress.
    progress_seq: AtomicU64,
}

impl Stages {
    fn mark(at: &AtomicU64, t0: Instant) {
        let ms = (t0.elapsed().as_millis() as u64).max(1);
        let _ = at.compare_exchange(0, ms, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// One search: where answers go, the video, the reads shared by every
/// candidate (the video's windows are read once) and the session deadline.
struct Job {
    file: u64,
    seekable: bool,
    video: Option<u32>,
    w: Weak<MainWindow>,
    gen: u64,
    mpv_state: Arc<MpvState>,
    main: Source,
    /// The analysed main stream's language tag (a same-file own-language stream is matched to it).
    main_lang: Option<String>,
    duration: f64,
    reads: Arc<sync::Reads>,
    /// User request time includes the main open. Provider ranking must not.
    t0: Instant,
    started: Instant,
    end: Instant,
    discovery_ms: AtomicU64,
    stages: Arc<Stages>,
    examined: Mutex<HashSet<(u64, bool, bool)>>,
    analyses: tokio::sync::Semaphore,
    hosts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    applying: tokio::sync::Mutex<()>,
    /// Told when a speed-corrected dub is ready (`SPEED_WAIT` starts).
    speed: tokio::sync::Notify,
    /// The main video's far scenes, read once for every candidate.
    far_main: Arc<FarMain>,
    /// Live visual capture started with this search and reused across candidates.
    live_capture: Arc<Mutex<Option<Arc<fv::Shared>>>>,
    /// The main source may be read ahead for the visual evidence floor (`prefill_budget`).
    prefill: bool,
    prefix: bool,
    /// The last checked candidate's switch did not take: its own message
    /// (why) stays on the panel.
    switch_failed: AtomicBool,
    /// The playing series' provider and work (`DubOffsetCache`); `None` for a film.
    series: Option<String>,
    work: Option<String>,
}

/// Windows of the playing video from mpv's own buffer (SmartSkip's
/// `dump_window`: pieces, no seek): only while the same file plays, the
/// analysed stream is the selected audio, the player is not waiting for the
/// network and the whole window is buffered.
pub(super) fn buffer_dump(mpv: Arc<MpvPlayer>, path: String, stream: Option<u32>,
    current: impl Fn() -> bool + Send + Sync + 'static) -> sync::Dump {
    use crate::services::smartskip::stream;
    let current = Arc::new(current);
    Arc::new(move |a: f64, b: f64| {
        let current = current.clone();
        let (mpv, path) = (mpv.clone(), path.clone());
        Box::pin(async move {
            let epoch = crate::mpv::events::analysis_epoch();
            let dir = stream::TempDir::new("fusion").map_err(|e| e.to_string())?;
            // Cancelling an analysis cannot interrupt a running mpv command.
            // Keep its directory alive until the worker actually exits.
            let on = Arc::new(AtomicBool::new(true));
            let _stop = StopReference(on.clone());
            let (dir, list) = tokio::task::spawn_blocking(move || {
                let m = mpv.as_ref();
                let alive = || on.load(Ordering::SeqCst) && epoch == crate::mpv::events::analysis_epoch() && current() && m.get_property_string("path").is_ok_and(|p| p == path);
                let cs = buffer_state(m, &alive, stream)?;
                if !cs.covers(a, b) || (b - a > 30. && (cs.byte_rate <= 0. || cs.byte_rate * (b - a) > 96. * 1024. * 1024.)) {
                    return Err("pencere önbellekte değil".to_owned());
                }
                let valid = || buffer_state(m, &alive, stream).is_ok();
                let result = stream::dump_window(m, &dir.0, a, b, &valid)?;
                if !valid() { return Err("ses izi değişti".into()); }
                Ok((dir, result))
            })
            .await
            .map_err(|e| e.to_string())??;
            let (list, audio) = list;
            Ok((Box::new(dir) as Box<dyn Send>, list.to_string_lossy().into_owned(), audio))
        })
    })
}

/// mpv's buffer of the playing video, when it holds the analysed audio: same
/// session and file, not stalled, the analysed stream selected (the buffer
/// holds only the selected audio; never an external track).
fn buffer_state(m: &MpvPlayer, alive: &dyn Fn() -> bool, stream: Option<u32>) -> Result<crate::services::smartskip::stream::CacheState, String> {
    if !alive() || m.get::<bool>("paused-for-cache").unwrap_or(false) {
        return Err("oynatıcı uygun değil".to_owned());
    }
    if stream.is_none() || m.get_property_string("current-tracks/audio/ff-index").ok().and_then(|v| v.parse::<u32>().ok()) != stream || m.get_property_string("current-tracks/audio/external").is_ok_and(|e| e == "yes") {
        return Err("seçili ses izi analiz edilen değil".to_owned());
    }
    m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(crate::services::smartskip::stream::parse_cache_state).ok_or_else(|| "önbellek durumu yok".to_owned())
}

/// The session whose dub already plays provisionally: its remaining reads
/// only verify, so they rank as background work (`Helper::Verify`).
static VERIFYING: AtomicU64 = AtomicU64::new(0);

/// The playing video waits for its network, or holds too little to share
/// it with this session's next remote read (`playback::may_read`).
fn buffering(mpv: &MpvState, gen: u64) -> bool {
    use crate::bridge::playback::{may_read, Helper};
    let who = if VERIFYING.load(Ordering::SeqCst) == gen { Helper::Verify } else { Helper::Fusion };
    CUR_GEN.load(Ordering::SeqCst) == gen && mpv.get().is_ok_and(|m| !may_read(m, who))
}

/// Remote reads in flight must stop: the playing video is about to stall
/// (`playback::helpers_must_stop`).
fn starving(mpv: &MpvState, gen: u64) -> bool {
    CUR_GEN.load(Ordering::SeqCst) == gen && mpv.get().is_ok_and(|m| crate::bridge::playback::helpers_must_stop(&m))
}

/// Paused by the user or waiting for the network: the picture does not move.
fn held(mpv: &MpvState) -> bool {
    mpv.get().is_ok_and(|m| m.get::<bool>("pause").unwrap_or(false) || m.get::<bool>("paused-for-cache").unwrap_or(false))
}

/// What `buffer_state` holds now, and the playback position.
fn buffer_ranges(mpv: Arc<MpvState>, gen: u64, path: String, stream: Option<u32>) -> sync::Ranges {
    Arc::new(move || {
        let m = mpv.get().ok()?;
        let alive = || CUR_GEN.load(Ordering::SeqCst) == gen && m.get_property_string("path").is_ok_and(|p| p == path);
        let cs = buffer_state(m, &alive, stream).map_err(|e| tracing::debug!(error = %e, "fusion: buffer not usable")).ok()?;
        let pos = m.get_property_string("time-pos").ok()?.parse::<f64>().ok()?;
        Some((cs.ranges, pos))
    })
}

/// Race local and external candidates under the same budget and apply gate.
fn run(ui: &MainWindow, mpv_state: &Arc<MpvState>, main: HttpCtx, duration: f64, rows: Vec<usize>, cross: Option<crate::bridge::catalog::DubQuery>) {
    run_at(ui, mpv_state, main, duration, rows, cross, Instant::now(), true);
}

#[allow(clippy::too_many_arguments)]
fn run_at(ui: &MainWindow, mpv_state: &Arc<MpvState>, main: HttpCtx, duration: f64, rows: Vec<usize>, cross: Option<crate::bridge::catalog::DubQuery>, t0: Instant, allow_prefill: bool) {
    run_episode(ui, mpv_state, main, duration, rows, cross, t0, allow_prefill, None);
}

#[allow(clippy::too_many_arguments)]
fn run_episode(ui: &MainWindow, mpv_state: &Arc<MpvState>, main: HttpCtx, duration: f64, rows: Vec<usize>, cross: Option<crate::bridge::catalog::DubQuery>, t0: Instant, allow_prefill: bool, flight: Option<dub_next::Flight>) {
    let gen = CUR_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let all: Vec<(usize, Candidate)> = S.with(|s| rows.iter().filter_map(|&i| Some((i, s.borrow().rows.get(i)?.cand.clone()))).collect());
    show(ui, PREPARING, if all.is_empty() { "Türkçe kaynaklar aranıyor".into() } else { format!("Hazırlanıyor · {} aday", all.len()) });
    let (jobs, weak) = defer_weak_local(all, cross.is_some());
    let (main_stream, main_lang) = mpv_state.get().ok().and_then(|m| analysis_stream(m)).unzip();
    let main_lang = main_lang.flatten();
    let file = S.with(|s| s.borrow().file);
    let seekable = mpv_state.get().is_ok_and(|m| m.get::<bool>("seekable").unwrap_or(false) && !m.get::<bool>("partially-seekable").unwrap_or(false));
    let video = mpv_state.get().ok().and_then(|m| {
        if m.get::<bool>("current-tracks/video/external").unwrap_or(false) { return None; }
        m.get_property_string("current-tracks/video/ff-index").ok()?.parse().ok()
    });
    // Start live capture (and RAM-cache prefix dump) immediately when
    // cross-plugin search is active so 14 s of frames are already captured by
    // the time remote providers return and probe finishes.
    let start_capture = video.is_some()
        && (cross.is_some()
            || (!seekable
                && jobs.first().is_some_and(|(_, c)| {
                    !c.audio_only
                        && !sync::hls_master_candidate(&c.ctx)
                        && !map_held(&main, &c.ctx, duration)
                })));
    let prefill = allow_prefill && mpv_state.get().is_ok_and(|m| {
        let size = m.get::<i64>("file-size").ok().filter(|s| *s > 0).map(|s| s as f64);
        prefill_budget(main.is_http(), seekable, sync::stalled(&main), size, duration)
    });
    // High-bitrate or HLS streams can dump mpv's RAM demuxer cache (0 extra
    // network bytes); HTTP prefix fallback is gated inside `prefix::start`.
    let prefix = allow_prefill && !prefill && main.is_http();
    let started = Instant::now();
    tracing::info!(start_ms = t0.elapsed().as_millis() as u64, seekable, prefill, flight = flight.is_some(),
        "fusion: analysis start");
    let end = started + SESSION;
    let initial_live = if start_capture {
        match fv::start(mpv_state, gen) {
            Ok(s) => {
                if prefill {
                    start_prefill(&s, mpv_state, &main, gen, end);
                } else if prefix {
                    prefix::start(&s, mpv_state, main.clone(), gen, end);
                }
                Some(s)
            }
            Err(e) => {
                tracing::debug!(error = %e, "fusion: early capture not started");
                None
            }
        }
    } else {
        None
    };
    let job = Job { file, seekable, video, w: ui.as_weak(), gen, mpv_state: mpv_state.clone(), main: Source { ctx: main, stream: main_stream }, main_lang, duration, reads: Arc::new(sync::Reads::playing()), t0, started, end, discovery_ms: AtomicU64::new(0), stages: Arc::default(), examined: Mutex::default(), analyses: tokio::sync::Semaphore::new(2), hosts: Mutex::default(), applying: tokio::sync::Mutex::new(()), speed: tokio::sync::Notify::new(), far_main: Arc::default(), live_capture: Arc::new(Mutex::new(initial_live)), prefill, prefix, switch_failed: AtomicBool::new(false), series: cross.as_ref().and_then(crate::bridge::catalog::dub_series_key), work: cross.as_ref().map(crate::bridge::catalog::dub_work_key) };
    if let Ok(m) = mpv_state.get() {
        if let Ok(path) = m.get_property_string("path") {
            let dump = buffer_dump(m.clone(), path.clone(), main_stream, move || CUR_GEN.load(Ordering::SeqCst) == gen);
            job.reads.use_cache(&job.main, dump, buffer_ranges(mpv_state.clone(), gen, path, main_stream));
        }
    }
    job.reads.main_from_start.store(job.main.ctx.is_http() && !seekable, Ordering::Relaxed);
    let ms = mpv_state.clone();
    job.reads.defer_while(Arc::new(move || buffering(&ms, gen)));
    let ms = mpv_state.clone();
    job.reads.stop_while(Arc::new(move || starving(&ms, gen)));
    // Only a real stall of the playing video (`paused-for-cache`) holds a
    // candidate on another host, and only that judges the playing host.
    let ms = mpv_state.clone();
    job.reads.paused_while(&job.main.ctx, Arc::new(move || CUR_GEN.load(Ordering::SeqCst) == gen && ms.get().is_ok_and(|m| m.get::<bool>("paused-for-cache").unwrap_or(false))));
    // Deep Sleep must not stop the JVM between the local candidates and the
    // other plugins' search (1.1): the lease lives as long as the session.
    S.with(|s| {
        let mut s = s.borrow_mut();
        s.timing = Some((t0, job.stages.clone()));
        s.ui = Some(ui.as_weak());
    });
    if !jobs.is_empty() || !weak.is_empty() { Stages::mark(&job.stages.found, t0); }
    let engine_hold = cross.as_ref().and_then(|_| crate::bridge::catalog::engine_hold());
    let handle = runtime().spawn(async move {
        let _analysis = crate::mpv::motion_trace::task("fusion");
        let _active = sync::ActiveAnalysis::start();
        let _engine = engine_hold;
        let _capture = SessionCapture { w: job.w.clone(), gen };
        let _main_reads = job.reads.keep_main_reads(job.end);
        let preparing = flight.as_ref().map(|f| f.provider.clone());
        let alternatives = tokio::sync::Notify::new();
        let cross_slots = tokio::sync::Semaphore::new(2);
        let prepared = async {
            let Some(flight) = flight else { return false };
            let Ok(_slot) = cross_slots.acquire().await else { return false };
            let Some(ready) = flight.receive(&alternatives).await else { return false };
            episode::try_ready(&job, ready, &alternatives).await
        };
        let local = run_local(&job, jobs);
        let alternative = async {
            let Some(q) = cross else { return Some(false) };
            job.reads.flowing(job.end.min(Instant::now() + SEARCH_HEAD)).await;
            if CUR_GEN.load(Ordering::SeqCst) != gen { return None; }
            Some(cross_search(&job, q, preparing, &cross_slots).await)
        };
        let discovery = prepared_or_search(prepared, alternative, &alternatives);
        let first = tokio::select! {
            r = race_two(local, discovery) => r,
            () = speed_wait(&job) => None,
        };
        let mut found = first == Some(true);
        // Dub labels without a Turkish signal only once the other plugins had
        // their turn and found nothing (never after a stop).
        if first == Some(false) && !weak.is_empty() && CUR_GEN.load(Ordering::SeqCst) == gen {
            tracing::info!(n = weak.len(), "fusion: deferred local dub-by-name candidates");
            found = run_local(&job, weak).await == Some(true);
        }
        let speed_adapted = !found && play_speed_ready(&job).await;
        found |= speed_adapted;
        let starved = job.reads.starved.load(Ordering::Relaxed);
        let c = job.reads.cost();
        tracing::info!(
            total_ms = job.t0.elapsed().as_millis() as u64,
            discovery_ms = job.discovery_ms.load(Ordering::Relaxed),
            first_found_ms = job.stages.found.load(Ordering::Relaxed),
            second_cross_ms = job.stages.second_cross.load(Ordering::Relaxed),
            first_lock_ms = job.stages.lock.load(Ordering::Relaxed),
            first_tr_ms = job.stages.tagged.load(Ordering::Relaxed),
            identified_ms = job.stages.identified.load(Ordering::Relaxed),
            command_to_analysis_ms = job.started.duration_since(job.t0).as_millis() as u64,
            aid_ms = job.stages.selected.load(Ordering::Relaxed),
            verified_ms = job.stages.verified.load(Ordering::Relaxed),
            first_play_ms = job.stages.played.load(Ordering::Relaxed),
            probe_ms = c.probe_ms,
            pcm_ms = c.pcm_ms,
            corr_ms = c.corr_ms,
            cache_ms = c.cache_ms,
            cache_hits = job.reads.cache_hits.load(Ordering::Relaxed),
            deferred = job.reads.deferred.load(Ordering::Relaxed),
            ffmpeg_bytes = c.bytes,
            held_ms = c.held_ms,
            ffmpeg = c.spawns,
            found,
            speed_adapted,
            "fusion: session timing"
        );
        let failed = job.switch_failed.load(Ordering::Relaxed);
        ui_do(&job.w, gen, move |ui| {
            fv::stop("arama bitti");
            let cancelled = S.with(|s| {
                let mut s = s.borrow_mut();
                s.task = None;
                let winner = s.applied.as_ref().map(|a| a.row);
                cancel_unfinished_rows(&mut s.rows, winner)
            });
            if cancelled > 0 || stop_pending() > 0 { refresh_rows(ui); }
            // A verified dub plays; or the last switch failed and says why.
            if !found && !failed {
                if starved && S.with(|s| s.borrow().applied.is_none()) {
                    show(ui, NOT_FOUND, "Ana kaynak videodan yavaş geliyor (tampon dolmadı) · dublaj analizi durduruldu, daha hızlı bir kaynakla yeniden dene".into());
                } else {
                    finish(ui);
                }
            }
        });
    });
    S.with(|s| s.borrow_mut().task = Some(handle.abort_handle()));
}

/// How long the search still looks for a same-speed dub once a
/// speed-corrected one is ready to play.
const SPEED_WAIT: Duration = Duration::from_secs(45);

/// Ends [`SPEED_WAIT`] after the first speed-corrected dub became ready,
/// never in the middle of a switch. Pending for good without one.
async fn speed_wait(job: &Job) {
    job.speed.notified().await;
    tokio::time::sleep(SPEED_WAIT).await;
    drop(job.applying.lock().await);
    tracing::info!("fusion: no same-speed dub in time, speed-corrected one next");
}

/// No same-speed dub plays: the ready speed-corrected one, through the
/// `atempo` bridge. A dub that plays (or the user's own choice) stays.
async fn play_speed_ready(job: &Job) -> bool {
    let _guard = job.applying.lock().await;
    let mut tried = Vec::new();
    while tried.len() < 2 && CUR_GEN.load(Ordering::SeqCst) == job.gen {
        let (pick_tx, pick_rx) = tokio::sync::oneshot::channel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (ms, before) = (job.mpv_state.clone(), tried.clone());
        ui_do(&job.w, job.gen, move |ui| {
            let row = S.with(|s| {
                let s = s.borrow();
                // A dub taken back for a contradiction no longer counts.
                let kept = s.applied.as_ref().is_some_and(|a| a.on || a.manual
                    || !s.rows.get(a.row).is_some_and(|r| r.verdict.as_ref().is_some_and(contradiction)));
                speed_fallback(&s.rows, kept, &before)
            });
            let _ = pick_tx.send(row);
            if let Some(row) = row { apply(ui, &ms, row, None, Some(tx)); }
        });
        let Ok(Some(row)) = pick_rx.await else { return false };
        let done = rx.await == Ok(true);
        tracing::info!(row, done, "fusion: speed-corrected dub");
        job.switch_failed.store(!done, Ordering::Relaxed);
        if done { return true; }
        tried.push(row);
    }
    false
}

/// The episode's own candidates one by one, while the session lasts.
/// One that only ran out of time is asked again after the others.
async fn run_local(job: &Job, jobs: Vec<(usize, Candidate)>) -> Option<bool> {
    let mut queue: std::collections::VecDeque<_> = jobs.into_iter().map(|(r, c)| (r, c, false)).collect();
    let mut again = 0;
    while let Some((row, cand, second)) = queue.pop_front() {
        if Instant::now() >= job.end || job.reads.starved.load(Ordering::Relaxed) { break; }
        let left = job.end.saturating_duration_since(Instant::now()).as_secs_f64();
        let live_span = job.live_capture.lock().ok()
            .and_then(|g| g.as_ref().filter(|s| s.ended().is_none()).cloned())
            .and_then(|s| s.cap.lock().ok().and_then(|c| c.span()).map(|(a, b)| b - a))
            .unwrap_or(0.0);
        if left + live_span < VIS_FIRST && !map_held(&job.main.ctx, &cand.ctx, job.duration) { continue; }
        let retry = cand.clone();
        let status = if second { "Yavaş kaynak yeniden deneniyor" } else { "Ses eşleştiriliyor" };
        let checked = check_opened(job, row, cand, "", status.into(), None).await;
        if checked.done { return Some(true); }
        if checked.late && !second && again < SECOND_TRIES {
            again += 1;
            queue.push_back((row, retry, true));
        }
    }
    Some(false)
}

/// With other plugins to search, the episode's own links whose only hint is
/// a dub label without any Turkish signal ("Multi-Dub", "Dub") wait for that
/// search instead of taking an analysis slot from it. Order is kept.
fn defer_weak_local(all: Vec<(usize, Candidate)>, cross: bool) -> (Vec<(usize, Candidate)>, Vec<(usize, Candidate)>) {
    if !cross { return (all, Vec::new()); }
    all.into_iter().partition(|(_, c)| !(matches!(c.origin, Origin::OtherLink { .. }) && c.lang.dub_without_turkish()))
}

fn candidate_key(job: &Job, cand: &Candidate) -> (u64, bool, bool) {
    (cache_key(&job.main.ctx, &cand.ctx, job.duration), cand.lang.named_turkish(), cand.seek_ok != Some(false))
}

/// Probe the row and reuse a verified map or analyse it. Stop searching when
/// the result authorizes an automatic switch.
async fn check(job: &Job, row: usize, cand: Candidate, dub_provider: &str, status: String, reuse: Option<episode::Reuse>) -> bool {
    check_opened(job, row, cand, dub_provider, status, reuse).await.done
}

/// What one candidate check came to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Checked {
    /// The dub is selected and playing.
    done: bool,
    /// The source opened and showed audio streams: it was really analysed.
    /// A probe timeout, an open error or no audio at all says nothing of the
    /// dub and costs no analysis quota.
    opened: bool,
    /// Not opened because a time limit came first: worth one more try.
    late: bool,
}

async fn check_opened(job: &Job, row: usize, mut cand: Candidate, dub_provider: &str, status: String, reuse: Option<episode::Reuse>) -> Checked {
    let not_opened = Checked::default();
    if cand.isolation.is_err() { return not_opened; }
    let gate = job.hosts.lock().unwrap().entry(host_of(&cand.ctx)).or_default().clone();
    let _host = gate.lock().await;
    let Ok(_slot) = job.analyses.acquire().await else { return not_opened };
    if Instant::now() >= job.end || CUR_GEN.load(Ordering::SeqCst) != job.gen { return not_opened; }
    if !dub_provider.is_empty() && job.stages.cross_started.swap(true, Ordering::Relaxed) {
        Stages::mark(&job.stages.second_cross, job.t0);
    }
    let t = Instant::now();
    let deadline = (t + job.reads.paced(PER_CAND)).min(job.end);
    if reuse.is_none() { read_interior_ahead(job); }
    let light = if reuse.as_ref().is_some_and(|r| r.probed) { None } else { job.reads.light_src_with_video(&cand.ctx, deadline).await };
    tracing::info!(row, at_ms = job.t0.elapsed().as_millis() as u64, manifest_ms = t.elapsed().as_millis() as u64,
        audio_child = light.is_some(), visual_variant = light.as_ref().is_some_and(|(_, v)| v.is_some()), "fusion: manifest decision");
    let proof = reuse.and_then(|r| r.report);
    let mut visual_ctx = None;
    if let Some((child, video)) = light {
        cand.ctx = child;
        cand.lang = Lang::of("", "Türkçe Dublaj");
        cand.audio_only = true;
        visual_ctx = video;
        let resolved = cand.clone();
        ui_do(&job.w, job.gen, move |_| S.with(|s| {
            if let Some(r) = s.borrow_mut().rows.get_mut(row) { r.cand = resolved; }
        }));
    }
    ui_do(&job.w, job.gen, move |ui| {
        S.with(|s| if let Some(r) = s.borrow_mut().rows.get_mut(row) { r.note = "Analiz ediliyor · bağlanıyor".into() });
        show(ui, PREPARING, status);
        refresh_rows(ui);
    });
    let picture_ctx = if cand.audio_only { visual_ctx.clone() } else { Some(cand.ctx.clone()) };
    // Match on the actual request and language evidence, across both discovery paths.
    let key = candidate_key(job, &cand);
    if job.examined.lock().is_ok_and(|mut seen| !seen.insert(key)) {
        ui_do(&job.w, job.gen, move |ui| {
            S.with(|s| if let Some(r) = s.borrow_mut().rows.get_mut(row) { r.note = "Bu kaynak daha önce incelendi".into(); });
            refresh_rows(ui);
        });
        return not_opened;
    }
    let permit = Mutex::new(None);
    let early_fired = AtomicBool::new(false);
    // What is playing on the picture's word (`settle`).
    let played = Mutex::new(None);
    // What the switch really did: `true` only once the dub was heard playing.
    let (tx, early_rx) = tokio::sync::oneshot::channel();
    let early_tx = Mutex::new(Some(tx));
    let mut out = {
        // The probed stream is kept at once: playable by hand even if the
        // match times out, fails or is cancelled.
        let (w, gen) = (job.w.clone(), job.gen);
        let probed = move |p: Probed| {
            let tr = p.lang.turkish();
            if tr { Stages::mark(&job.stages.tagged, job.t0); }
            ui_do(&w, gen, move |ui| {
                S.with(|s| {
                    if let Some(r) = s.borrow_mut().rows.get_mut(row) {
                        (r.pick, r.n_audio, r.cand.lang, r.cand.audio_only) = (p.pick, p.n_audio, p.lang, p.audio_only);
                    }
                });
                if tr { show(ui, PREPARING, "Dublaj bulundu · Ses eşleştiriliyor".into()); }
                refresh_rows(ui);
            });
        };
        let vis = VisualJob { prefix: job.prefix.then(|| job.main.ctx.clone()), proof, file: job.file, seekable: job.seekable, video: job.video, w: job.w.clone(), gen: job.gen, mpv_state: job.mpv_state.clone(), row, end: job.end, since: t, reads: job.reads.clone(), far_main: job.far_main.clone(), live: job.live_capture.clone(), main: job.prefill.then(|| job.main.ctx.clone()), visual_ctx, stages: job.stages.clone(), t0: job.t0, offset_key: offset_key(job.series.as_deref(), dub_provider), can_widen: cand.seek_ok != Some(false) };
        // The picture decided with every gate passed: play now, the audio
        // goes on in the background (see `examine`).
        let (w, gen, ms) = (job.w.clone(), job.gen, job.mpv_state.clone());
        let early_permit = &permit;
        let fired = &early_fired;
        let report = &early_tx;
        let playing = &played;
        let early = move |e: Outcome| {
            // Two candidates may run side by side: only one provisional apply.
            let Ok(guard) = job.applying.try_lock() else { return false };
            *early_permit.lock().unwrap() = Some(guard);
            VERIFYING.store(gen, Ordering::SeqCst);
            fired.store(true, Ordering::SeqCst);
            *playing.lock().unwrap() = Some(e.clone());
            tracing::info!(ms = t.elapsed().as_millis() as u64, verdict = ?e.verdict, "fusion: early provisional apply");
            let (ms, tx) = (ms.clone(), report.lock().ok().and_then(|mut r| r.take()));
            ui_do(&w, gen, move |ui| {
                crate::bridge::catalog::playback_stage("fusion_provisional");
                let local = e.local;
                set_row(row, e);
                S.with(|s| if let Some(r) = s.borrow_mut().rows.get_mut(row) { r.pending = true });
                refresh_rows(ui);
                apply(ui, &ms, row, local, tx);
            });
            true
        };
        let o = Box::pin(examine(&job.main, job.main_lang.as_deref(), &cand, job.duration, &job.reads, deadline, &probed, Some(&vis), &early)).await;
        job.reads.forget(&cand.ctx);
        tracing::info!(host = %host_of(&cand.ctx), ms = t.elapsed().as_millis() as u64, "fusion: candidate timing");
        o
    };
    let early = early_fired.load(Ordering::SeqCst);
    let opened = out.pick.is_some();
    let late = !opened && (out.note.contains("süresi doldu") || out.note.contains("tamponu dolmadı"));
    if late {
        if let Ok(mut seen) = job.examined.lock() { seen.remove(&key); }
    }
    tracing::info!(host = %host_of(&cand.ctx), verdict = ?out.verdict, auto = out.auto, streams = out.n_audio, early, "fusion: candidate");
    // Only a definite contradiction takes a playing dub back.
    let contradicted = early && contradiction(&out.verdict);
    if let Some(played) = played.into_inner().ok().flatten() {
        if settle(&mut out, played) {
            tracing::info!(verdict = ?out.verdict, "fusion: no further proof, playing sync kept");
        }
    }
    let playable = out.auto && matches!(out.verdict, Verdict::Verified { .. } | Verdict::Visual { .. });
    if !early && playable {
        let guard = job.applying.lock().await;
        *permit.lock().unwrap() = Some(guard);
    }
    let keep_preference = out.tempo.is_none() && out.auto && (out.verdict.verified() || matches!(out.verdict, Verdict::Visual { .. }));
    let verified = out.auto && out.verdict.verified();
    let search_hint = match out.verdict {
        Verdict::Verified { offset, .. } | Verdict::Visual { offset, .. } if out.auto => Some(offset),
        _ => None,
    };
    if verified { Stages::mark(&job.stages.verified, job.t0); }
    if out.speed_ready { job.speed.notify_one(); }
    // Played on one picture match: more scenes are compared while it plays.
    let thin = match out.verdict {
        Verdict::Visual { offset, .. } if out.auto && out.tempo.is_none() => Some(offset),
        _ => None,
    };
    let ms = job.mpv_state.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = (!early && playable).then_some(tx);
    ui_do(&job.w, job.gen, move |ui| {
        let (local, text) = (out.local, out.verdict.text());
        set_row(row, out);
        if verified { crate::bridge::catalog::playback_stage("fusion_verified"); }
        refresh_rows(ui);
        if !early {
            if tx.is_some() { apply(ui, &ms, row, local, tx); }
            return;
        }
        // `None`: the provisional apply did not take (or still adds: `apply`
        // checks the row's verdict before switching).
        match S.with(|s| s.borrow().applied.as_ref().filter(|a| a.row == row).map(|a| a.manual)) {
            Some(false) if contradicted => {
                tracing::info!("fusion: provisional selection rolled back");
                original(ui, &ms);
                show(ui, MANUAL, format!("Senkron doğrulanamadı ({text}) · özgün sese dönüldü"));
            }
            Some(true) if contradicted => show(ui, MANUAL, format!("Senkron doğrulanamadı ({text}) · elle ayar korundu")),
            Some(false) => {
                S.with(|s| {
                    let s = s.borrow();
                    if let Some(r) = s.applied.as_ref().filter(|a| a.on).and_then(|a| s.rows.get(a.row)) {
                        if let (Some(key), Some(v)) = (r.cache_key, r.verdict.as_ref().filter(|v| v.verified() && r.auto)) {
                            let d = ms.get().ok().and_then(|m| m.get::<f64>("duration").ok());
                            cache_put(key, s.main.as_ref().zip(d).map(|(main, d)| cache_key(main, &r.cand.ctx, d)), v.clone());
                        }
                    }
                });
                playing_status(ui);
            }
            _ => {}
        }
    });
    // Success is the selected, playing track: a switch that did not take
    // (refused, position or selection changed, not heard) lets the search go on.
    let done = match (early, contradicted) {
        (_, true) => false,
        (true, false) => early_rx.await == Ok(true),
        (false, false) => playable && rx.await == Ok(true),
    };
    if done && keep_preference {
        if let (Some(k), Some(offset), Ok(mut c)) = (offset_key(job.series.as_deref(), dub_provider), search_hint, DUB_OFFSETS.lock()) {
            c.put(k, offset);
        }
    }
    if done && keep_preference && CUR_GEN.load(Ordering::SeqCst) == job.gen {
        if let Some(series) = job.series.clone() {
            let hint = search_hint.unwrap_or(0.0);
            let (provider, host, title, track) = (dub_provider.to_owned(), host_of(&cand.ctx), cand.title.clone(), cand.audio_only);
            ui_do(&job.w, job.gen, move |_| {
                if S.with_borrow(|s| s.applied.as_ref().is_some_and(|a| a.on && !a.manual && a.row == row)) {
                    dub_next::remember(series, provider, host, &title, track, hint);
                }
            });
        }
        if verified && !dub_provider.is_empty() {
            crate::bridge::catalog::record_dub_verified(dub_provider, job.started.elapsed().as_millis() as u64, job.work.as_deref().unwrap_or_default());
        }
    }
    if let (true, true, Some(offset), Some(video), Some(picture)) = (done, job.seekable && cand.seek_ok != Some(false), thin, job.video, picture_ctx) {
        let scalers = job.live_capture.lock().ok().and_then(|g| g.as_ref().map(|s| s.scalers.clone())).unwrap_or_default();
        runtime().spawn(watch::Watch {
            w: job.w.clone(), gen: job.gen, ms: job.mpv_state.clone(), row, main: job.main.ctx.clone(), cand: picture,
            video, duration: job.duration, offset, scalers, key: offset_key(job.series.as_deref(), dub_provider),
            provider: dub_provider.to_owned(), work: job.work.clone().unwrap_or_default(), took_ms: job.started.elapsed().as_millis() as u64,
        }.run());
    }
    if early {
        // The provisional dub is gone: the next candidate is the user's search again.
        let _ = VERIFYING.compare_exchange(job.gen, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
    let failed = (early || playable) && !contradicted && !done;
    job.switch_failed.store(failed, Ordering::Relaxed);
    if failed {
        tracing::info!(host = %host_of(&cand.ctx), early, "fusion: switch did not take, search goes on");
    }
    Checked { done, opened, late }
}

/// Evidence that rules a played dub out (not merely unconfirmed).
const fn contradiction(v: &Verdict) -> bool {
    matches!(v, Verdict::SameAudio | Verdict::Tempo { .. } | Verdict::OtherEdit)
}

/// The final result of a dub that already plays on a clean picture lock.
/// Missing proof (a slow far read, silent windows, one stray audio point) is
/// not evidence against it: unless the result contradicts it or plays by
/// itself, what was played stands. `true`: the played outcome was put back.
fn settle(out: &mut Outcome, played: Outcome) -> bool {
    if contradiction(&out.verdict)
        || (out.auto && matches!(out.verdict, Verdict::Verified { .. } | Verdict::Visual { .. }))
    {
        return false;
    }
    let note = std::mem::take(&mut out.note);
    let anchors = std::mem::take(&mut out.anchors);
    *out = Outcome { note: format!("{note} · ek kanıt yetersiz, çalan senkron korundu"), anchors, ..played };
    true
}

/// A candidate's result into its row (gates first).
fn set_row(row: usize, out: Outcome) {
    S.with(|s| {
        if let Some(r) = s.borrow_mut().rows.get_mut(row) {
            r.pick = out.pick;
            r.n_audio = out.n_audio;
            r.auto = out.auto;
            r.speed_ready = out.speed_ready;
            r.tempo = out.tempo;
            r.cache_key = out.cache_key;
            r.cand.lang = out.lang;
            r.cand.audio_only = out.audio_only;
            r.verdict = Some(out.verdict);
            r.pending = false;
            r.note = if out.gates.is_empty() { out.note } else { format!("{} · {}", out.gates, out.note) };
        }
    });
}

/// What the probe settled before any match: the stream to play.
struct Probed {
    pick: Option<sync::AudioInfo>,
    n_audio: usize,
    lang: Lang,
    audio_only: bool,
}

/// At most this many streams from other plugins are analysed (opened and
/// matched); `SESSION` still bounds the whole search.
const MAX_CROSS: usize = 6;
/// Streams that never opened (probe timeout, open error, no audio) do not
/// count against `MAX_CROSS`; this many of them end the search on their own.
const MAX_CROSS_UNOPENED: usize = 8;

/// The cross-plugin analysis quota: a slot is reserved before a candidate
/// runs and given back when the source never opened.
#[derive(Default)]
struct CrossBudget {
    analysed: std::sync::atomic::AtomicUsize,
    unopened: std::sync::atomic::AtomicUsize,
}

impl CrossBudget {
    fn exhausted(&self) -> bool {
        self.analysed.load(Ordering::Relaxed) >= MAX_CROSS || self.unopened.load(Ordering::Relaxed) >= MAX_CROSS_UNOPENED
    }

    /// Reserves an analysis slot; `false` when the quota is spent.
    fn reserve(&self) -> bool {
        if self.unopened.load(Ordering::Relaxed) >= MAX_CROSS_UNOPENED { return false; }
        if self.analysed.fetch_add(1, Ordering::Relaxed) < MAX_CROSS { return true; }
        self.analysed.fetch_sub(1, Ordering::Relaxed);
        false
    }

    /// Settles a reserved slot; `true` while the search may go on.
    fn settle(&self, opened: bool) -> bool {
        if !opened {
            self.analysed.fetch_sub(1, Ordering::Relaxed);
            self.unopened.fetch_add(1, Ordering::Relaxed);
        }
        !self.exhausted()
    }
}

async fn prepared_or_search(
    prepared: impl std::future::Future<Output = bool>,
    alternative: impl std::future::Future<Output = Option<bool>>,
    alternatives: &tokio::sync::Notify,
) -> Option<bool> {
    tokio::pin!(prepared);
    tokio::select! {
        biased;
        hit = &mut prepared => if hit { Some(true) } else { alternative.await },
        _ = alternatives.notified() => race_two(async { Some(prepared.await) }, alternative).await,
    }
}

async fn discovery_allowed(reads: &sync::Reads, end: Instant) -> bool {
    !reads.starved.load(Ordering::Relaxed) && reads.flowing(end).await
        && Instant::now() < end && !reads.starved.load(Ordering::Relaxed)
}

/// Cancelling Fusion (or a new file) aborts the background discovery task.
struct StopDiscovery(tokio::task::AbortHandle);

impl Drop for StopDiscovery {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long a found unknown-language stream waits for discovery to bring a
/// better tier before it is read (B2: 44 s idle behind 35–40 s providers).
const DISCOVERY_GRACE: Duration = Duration::from_millis(750);
/// How long a fast-class #1 provider gets exclusive runway before a second
/// provider may join if no lock/anchor/verdict progress has arrived.
const FAST_RACE_AFTER: Duration = Duration::from_secs(5);

/// Drive discovered links in best-tier order; abort background discovery only
/// after a candidate completes with a definitive success (`Ok(true)`), or on
/// drop (cancel / source change / end of search). A provisional rollback
/// returns `Ok(false)`, keeping discovery alive for alternative providers.
async fn consume_discovered<T: Clone, Tier, Race, TryCand, Fut>(
    mut rx: tokio::sync::mpsc::Receiver<T>,
    search_abort: tokio::task::AbortHandle,
    end: Instant,
    discovery_ms: &AtomicU64,
    grace_for: Duration,
    tier: Tier,
    race: Race,
    mut try_cand: TryCand,
) -> bool
where
    // Whether the best candidate and the next one are worth running side by
    // side (different providers, respecting fast-provider runway): at most two.
    Race: Fn(&T, &T, Duration) -> bool,
    // (language tier, host stalled a read earlier, provider history rank
    // 0..=3). Provider history comes first: a proven provider (rank 0/1)
    // before untried ones, an always-failing one (3) after every other,
    // whatever their language tier; a stalled host goes after the others of
    // its tier. Nothing is ruled out.
    Tier: Fn(&T) -> (u8, bool, u8),
    TryCand: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = Option<bool>>,
{
    let _stop = StopDiscovery(search_abort);
    let mut found = Vec::with_capacity(rx.max_capacity());
    let mut active: Vec<(T, Instant, std::pin::Pin<Box<Fut>>)> = Vec::with_capacity(2);
    let mut open = true;
    let mut stopped = false;
    let mut grace = None;
    loop {
        // Bound pending work even when the producer never yields. Once
        // stopped, only a definitive win from an active peer can change it.
        let now = Instant::now();
        stopped |= now >= end;
        if !stopped && active.len() < 2 {
            while open && found.len() < rx.max_capacity() {
                match rx.try_recv() {
                    Ok(d) => found.push(d),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => open = false,
                }
            }
            // An unknown language or a failing provider waits briefly for a
            // better one still being discovered.
            let late = |d: &T| { let t = tier(d); t.0 >= 3 || t.2 >= 3 };
            if found.iter().any(|d| late(d)) {
                grace.get_or_insert_with(|| Instant::now() + grace_for);
            }
            let next = found.iter().enumerate()
                .filter(|(_, d)| active.first().is_none_or(|(first, started, _)| race(first, d, now.saturating_duration_since(*started))))
                .filter(|(_, d)| !open || !late(d) || grace.is_some_and(|g| now >= g))
                .min_by_key(|(_, d)| {
                    let (lang, stalled, rank) = tier(d);
                    (rank.min(2).saturating_sub(1) + u8::from(rank >= 3), lang, stalled, rank)
                })
                .map(|(i, _)| i);
            if let Some(i) = next {
                let d = found.remove(i);
                active.push((d.clone(), now, Box::pin(try_cand(d))));
                continue;
            }
        }
        if active.is_empty() && (stopped || !open) { return false; }
        let room = !stopped && active.len() < 2 && open;
        let race_wake = (!stopped && active.len() == 1 && !found.is_empty())
            .then(|| active[0].1 + FAST_RACE_AFTER)
            .filter(|&t| t > now);
        let wake = [grace.filter(|&g| g > now), race_wake].into_iter().flatten().min().unwrap_or(end).min(end);
        let idle = active.is_empty();
        // Poll the analyses first, including when the channel is always
        // readable. A closed channel is never polled again.
        tokio::select! {
            biased;
            (i, result) = std::future::poll_fn(|cx| {
                for (i, (_, _, task)) in active.iter_mut().enumerate() {
                    if let std::task::Poll::Ready(r) = task.as_mut().poll(cx) {
                        return std::task::Poll::Ready((i, r));
                    }
                }
                std::task::Poll::Pending
            }), if !idle => {
                drop(active.remove(i));
                match result {
                    Some(true) => return true,
                    Some(false) => (),
                    None => stopped = true,
                }
            }
            d = rx.recv(), if room && found.len() < rx.max_capacity() => {
                if let Some(d) = d { found.push(d); } else { open = false; }
            }
            _ = tokio::time::sleep_until(wake.into()), if room || race_wake.is_some() => (),
        }
        if idle { discovery_ms.fetch_add(now.elapsed().as_millis() as u64, Ordering::Relaxed); }
    }
}

/// Two candidates side by side: the first `Some(true)` wins and the other is
/// dropped (cancelled); otherwise both finish and `None` (stop) outranks
/// `Some(false)`.
async fn race_two<F1, F2>(a: F1, b: F2) -> Option<bool>
where
    F1: std::future::Future<Output = Option<bool>>,
    F2: std::future::Future<Output = Option<bool>>,
{
    tokio::pin!(a, b);
    let (mut a_done, mut b_done) = (None, None);
    while a_done.is_none() || b_done.is_none() {
        tokio::select! {
            r = &mut a, if a_done.is_none() => {
                if r == Some(true) { return r; }
                a_done = Some(r);
            }
            r = &mut b, if b_done.is_none() => {
                if r == Some(true) { return r; }
                b_done = Some(r);
            }
        }
    }
    if a_done == Some(None) || b_done == Some(None) { None } else { Some(false) }
}

/// Pure racing decision: different providers (ignoring case), different hosts,
/// different URLs; if `#1` is in the fast provider class, it gets exclusive
/// runway for `FAST_RACE_AFTER` (5 s) and stays exclusive once it has made
/// progress (visual lock, audio anchor or verdict).
fn can_race_with_fast(
    pa: &str,
    ua: &str,
    pb: &str,
    ub: &str,
    first_fast: bool,
    elapsed: Duration,
    progressed: bool,
) -> bool {
    if pa.eq_ignore_ascii_case(pb)
        || crate::services::stream_caps::host_of(ua) == crate::services::stream_caps::host_of(ub)
        || ua.trim_end_matches('/') == ub.trim_end_matches('/')
    {
        return false;
    }
    if first_fast {
        !progressed && elapsed >= FAST_RACE_AFTER
    } else {
        true
    }
}

/// Two found streams may be tried side by side: different providers (names
/// compared ignoring case: "Dizilife" = "DiziLife"), different host and url;
/// a fast-class `#1` waits `FAST_RACE_AFTER` without progress before racing.
fn can_race(pa: &str, ua: &str, pb: &str, ub: &str, elapsed: Duration, progressed: bool) -> bool {
    can_race_with_fast(pa, ua, pb, ub, crate::bridge::catalog::dub_provider_fast(pa), elapsed, progressed)
}

/// Streams found by discovery that are probed ahead, side by side.
const PREFETCH: usize = 3;

/// Other plugins, same episode: each dub-hinted stream is added as a row and
/// analysed as it arrives; the first verified one is played.
async fn cross_search(job: &Job, q: crate::bridge::catalog::DubQuery, preparing: Option<String>, slots: &tokio::sync::Semaphore) -> bool {
    ui_do(&job.w, job.gen, |ui| show(ui, PREPARING, "Türkçe kaynaklar aranıyor".into()));
    let (tx, mut found) = tokio::sync::mpsc::channel(16);
    let (fwd, rx) = tokio::sync::mpsc::channel(16);
    let search = runtime().spawn(crate::bridge::catalog::find_dubs(q, tx, preparing));
    let search_abort = search.abort_handle();
    // The first few streams found are probed side by side right away (short
    // cap), while discovery and the candidate in hand go on; each one's own
    // turn then reuses its probe (`Reads::probe`).
    let (reads, main_ctx, end) = (job.reads.clone(), job.main.ctx.clone(), job.end);
    let (stages, t0) = (job.stages.clone(), job.t0);
    let relay = runtime().spawn(async move {
        let mut hosts = HashSet::new();
        let mut seen = HashSet::new();
        let mut probes = Vec::new();
        while let Some(d) = found.recv().await {
            let d: crate::bridge::catalog::DubLink = d;
            Stages::mark(&stages.found, t0);
            let key = cache_key(&main_ctx, &d.ctx, 0.0);
            // A later explicit Turkish label may resolve an untagged stream.
            if !seen.insert((key, d.lang().named_turkish())) { continue; }
            if probes.len() < PREFETCH {
                let (ctx, isolation) = checked(&main_ctx, d.ctx.clone());
                if isolation.is_ok() && ctx.is_http() && !reads.forbidden(&ctx) && hosts.insert(host_of(&ctx)) {
                    probes.push(StopDiscovery(reads.prefetch(Source { ctx, stream: None }, end)));
                }
            }
            if fwd.send(d).await.is_err() { break }
        }
        // Keep in-flight probes usable even if the last provider has finished.
        drop(fwd);
        std::future::pending::<()>().await;
        drop(probes);
    });
    let _relay = StopDiscovery(relay.abort_handle());
    let budget = CrossBudget::default();
    let late = Mutex::new(Vec::new());
    let progress_at_start = AtomicU64::new(0);
    let current_progress = || {
        job.stages.progress_seq.load(Ordering::Relaxed)
            + job.reads.anchors_found.load(Ordering::Relaxed)
    };
    let won = consume_discovered(rx, search_abort, job.end, &job.discovery_ms, DISCOVERY_GRACE, |d| {
        (d.tier(), sync::stalled(&d.ctx), crate::bridge::catalog::dub_provider_rank(&d.provider))
    }, |a, b, elapsed| {
        let progressed = current_progress() > progress_at_start.load(Ordering::Relaxed);
        can_race(&a.provider, &a.ctx.url, &b.provider, &b.ctx.url, elapsed, progressed)
    }, |d| {
        progress_at_start.store(current_progress(), Ordering::Relaxed);
        let (budget, late) = (&budget, &late);
        async move {
            let Ok(_slot) = slots.acquire().await else { return None };
            if budget.exhausted() || !discovery_allowed(&job.reads, job.end).await
                || CUR_GEN.load(Ordering::SeqCst) != job.gen { return None; }
            let provider = d.provider.clone();
            let lang = d.lang();
            let (ctx, isolation) = checked(&job.main.ctx, d.ctx);
            let ok = isolation.is_ok();
            let cand = Candidate {
                origin: Origin::OtherProvider,
                isolation,
                lang,
                title: d.title,
                ctx,
                audio_only: d.track,
                seek_ok: None,
                failed: false,
            };
            if ok && (job.reads.forbidden(&cand.ctx) || job.examined.lock().is_ok_and(|seen| seen.contains(&candidate_key(job, &cand)))) {
                return Some(false);
            }
            let note = if ok { "Sırada" } else { "" };
            let (tx_row, rx_row) = tokio::sync::oneshot::channel();
            let c2 = cand.clone();
            ui_do(&job.w, job.gen, move |ui| {
                let i = S.with(|s| {
                    let mut s = s.borrow_mut();
                    s.rows.push(Row::new(c2, note));
                    s.rows.len() - 1
                });
                refresh_rows(ui);
                let _ = tx_row.send(i);
            });
            let Ok(row) = rx_row.await else { return None };
            if !ok {
                return Some(false);
            }
            if job.reads.starved.load(Ordering::Relaxed) || !budget.reserve() { return None; }
            let again = cand.clone();
            let checked = check_opened(job, row, cand, &provider, "Ses eşleştiriliyor".into(), None).await;
            if checked.late {
                if let Ok(mut l) = late.lock() { l.push((row, again, provider.clone())); }
            }
            if checked.done {
                tracing::info!("fusion: dub playing, stopping remaining discovery");
                return Some(true);
            }
            let starved = job.reads.starved.load(Ordering::Relaxed);
            // A failure while the main source starved says nothing of the provider.
            if checked.opened && !starved && CUR_GEN.load(Ordering::SeqCst) == job.gen {
                crate::bridge::catalog::record_dub_failed(&provider);
            }
            let more = budget.settle(checked.opened);
            if !checked.opened {
                tracing::info!(provider = %provider, "fusion: cross candidate never opened, quota slot returned");
            }
            if !more || starved { None } else { Some(false) }
        }
    })
    .await;
    if won { return true; }
    // Nothing found, but some sources only ran out of time: by now the player
    // holds more and the limits know the line (`Reads::paced`).
    for (row, cand, provider) in late.into_inner().unwrap_or_default().into_iter().take(SECOND_TRIES) {
        if Instant::now() + PER_CAND >= job.end || !discovery_allowed(&job.reads, job.end).await || CUR_GEN.load(Ordering::SeqCst) != job.gen { break; }
        tracing::info!(provider = %provider, "fusion: timed-out source tried again");
        if check_opened(job, row, cand, &provider, "Yavaş kaynak yeniden deneniyor".into(), None).await.done { return true; }
    }
    false
}

/// The video's own audio stream to compare against (ffmpeg index): the one
/// being heard, or the one Fusion will return to; not always the first.
fn analysis_stream(mpv: &MpvPlayer) -> Option<(u32, Option<String>)> {
    let orig = S.with(|s| s.borrow().applied.as_ref().and_then(|a| a.orig));
    let n = mpv.get_num::<i64>("track-list/count", 0);
    let mut tracks = Vec::new();
    for i in 0..n {
        let p = |k: &str| mpv.get_property_string(&format!("track-list/{i}/{k}")).unwrap_or_default();
        if p("type") != "audio" || p("external") == "yes" {
            continue;
        }
        let Ok(ff) = p("ff-index").parse::<u32>() else { continue };
        let id = p("id").parse::<i64>().ok();
        let chosen = orig.map_or(p("selected") == "yes", |o| id == Some(o));
        tracks.push(RefTrack { ff, lang: p("lang"), title: p("title"), chosen });
    }
    pick_reference(&tracks)
}

/// One embedded audio stream of the playing file (`analysis_stream`).
struct RefTrack {
    ff: u32,
    lang: String,
    title: String,
    /// Selected now, or the original before Fusion switched.
    chosen: bool,
}

/// The main file's audio the dub is compared with: the chosen stream, else
/// the first. A multi-audio release playing another dub (Hindi, Russian…)
/// compares against its English stream instead: a foreign dub of a
/// multi-audio release is often a re-cut TV mix, while the English stream
/// shares the M&E the Turkish dub was built on. Turkish or unlabelled
/// chosen streams are kept.
fn pick_reference(tracks: &[RefTrack]) -> Option<(u32, Option<String>)> {
    let out = |t: &RefTrack| (t.ff, Some(t.lang.clone()).filter(|l| !l.is_empty()));
    let code = |t: &RefTrack| crate::util::lang_code(&t.lang);
    let chosen = tracks.iter().find(|t| t.chosen).or_else(|| tracks.first())?;
    let foreign = code(chosen).is_some_and(|c| c != "en" && c != "tr");
    if foreign {
        if let Some(en) = tracks.iter().find(|t| code(t).as_deref() == Some("en") && !is_commentary(&t.title)) {
            return Some(out(en));
        }
    }
    Some(out(chosen))
}

/// The search ended without an automatic switch: say where it stands.
fn finish(ui: &MainWindow) {
    let (applied, manual, any_weak, any) = S.with(|s| {
        let s = s.borrow();
        let weak = s.rows.iter().any(|r| matches!(r.verdict, Some(Verdict::Weak { .. })));
        let manual = s.rows.iter().any(|r| r.verdict.as_ref().is_some_and(Verdict::verified) && !r.auto);
        (s.applied.is_some(), manual, weak, s.rows.iter().any(|r| r.verdict.is_some()))
    });
    if applied {
        if S.with(|s| s.borrow().applied.as_ref().is_some_and(|a| a.on)) { playing_status(ui); } else { sync_ui(ui); }
        return;
    }
    if S.with(|s| s.borrow().rows.iter().any(|r| matches!(r.verdict, Some(Verdict::Visual { .. })))) && !manual {
        show(ui, MANUAL, "Görüntü yerel olarak eşleşti · kontrol edip elle uygulayabilirsin".into());
    } else if manual {
        show(ui, MANUAL, "Eşleşme doğrulandı ama sesin Türkçe olduğu kanıtlanamadı · kontrol edip elle uygulayabilirsin".into());
    } else if any_weak {
        show(ui, MANUAL, "Zayıf eşleşme · kontrol edip elle uygulayabilirsin".into());
    } else if S.with(|s| s.borrow().rows.iter().any(|r| matches!(r.verdict, Some(Verdict::Tempo { .. })) && r.can_apply())) {
        show(ui, MANUAL, "Hız farkı ölçüldü · dublaj hızı düzeltilerek elle uygulanabilir".into());
    } else if S.with(|s| s.borrow().rows.iter().any(Row::can_apply)) {
        show(ui, MANUAL, "Eşleşme doğrulanamadı · Türkçe aday elle denenebilir (ofset 0, kaydırılabilir)".into());
    } else if any {
        show(ui, NOT_FOUND, "Güvenilir eşleşme bulunamadı · yerel dosya seçebilirsin".into());
    } else if S.with(|s| s.borrow().rows.is_empty()) {
        show(ui, NOT_FOUND, "Bu bölüm için dublaj ipucu olan kaynak yok (diğer eklentiler dahil) · yerel dosya seçebilirsin".into());
    } else if S.with(|s| s.borrow().rows.iter().all(|r| r.cand.isolation.is_err())) {
        show(ui, MANUAL, "Bulunan adaylar güvenle oynatılamıyor · yerel dosya seçebilirsin".into());
    } else {
        show(ui, NOT_FOUND, "Aday analiz edilemedi".into());
    }
}

/// Whether a track title indicates commentary or audio description rather than the main dub.
fn is_commentary(title: &str) -> bool {
    crate::services::fusion::is_commentary(title)
}

/// Whether `stream_idx` belongs to an HLS program that also carries video
/// (separate HLS audio rendition linked to a video variant).
fn hls_program_with_video(info: &sync::ProbeInfo, stream_idx: u32) -> bool {
    info.programs.iter().any(|p| p.video && p.audio.contains(&stream_idx))
}

/// Deterministically choose the highest-confidence Turkish-tagged stream.
/// Returns `(audio_vec_index, auto_allowed, program_timeline, track_gate)`.
fn pick_turkish_stream(info: &sync::ProbeInfo, tur: &[usize]) -> Option<(usize, bool, bool, &'static str)> {
    if tur.is_empty() {
        return None;
    }
    if tur.len() == 1 {
        let i = tur[0];
        let prog_video = hls_program_with_video(info, info.audio[i].index);
        return Some((i, true, prog_video, "İz ✓ tek Türkçe etiketli akış"));
    }
    let tur_indices: Vec<u32> = tur.iter().map(|&i| info.audio[i].index).collect();
    // Several Turkish streams, one per HLS variant: one dub, many qualities.
    if let Some((idx, has_video)) = sync::dub_variants(&info.programs, &tur_indices) {
        let i = info.audio.iter().position(|a| a.index == idx).unwrap_or(tur[0]);
        return Some((i, true, has_video, "İz ✓ aynı dublajın kalite varyantları"));
    }
    let tr_tag = Lang::Tagged("tr".into());
    // Commentary and description aside: the one main dub, or one dub in
    // several bitrates/codecs (same title once those words are gone).
    let main: Vec<usize> = tur.iter().copied().filter(|&i| !is_commentary(&info.audio[i].title) && tr_tag.names_untagged(&info.audio[i].title)).collect();
    let one_dub = main.len() == 1
        || (main.len() > 1 && main.iter().all(|&i| sync::dub_name(&info.audio[i].title) == sync::dub_name(&info.audio[main[0]].title)));
    if one_dub {
        let best = *main.iter().max_by_key(|&&i| {
            let a = &info.audio[i];
            (info.muxed.contains(&a.index), hls_program_with_video(info, a.index), a.channels, std::cmp::Reverse(a.index))
        })?;
        let gate = if main.len() == 1 { "İz ✓ tek ana Türkçe akış (yorum/betimleme hariç)" } else { "İz ✓ aynı dublajın varyantları" };
        return Some((best, true, hls_program_with_video(info, info.audio[best].index), gate));
    }
    // Multiple Turkish-tagged streams (e.g. separate HLS audio renditions or
    // multi-bitrate/codec tracks): rank deterministically by trust and timeline evidence.
    let best_i = *tur.iter().max_by_key(|&&i| {
        let a = &info.audio[i];
        (
            !is_commentary(&a.title),
            tr_tag.names_untagged(&a.title),
            info.muxed.contains(&a.index),
            hls_program_with_video(info, a.index),
            Lang::of("", &a.title).named_turkish(),
            a.channels,
            std::cmp::Reverse(a.index),
        )
    })?;
    let picked = &info.audio[best_i];
    let auto_ok = !is_commentary(&picked.title) && tr_tag.names_untagged(&picked.title);
    let prog_video = hls_program_with_video(info, picked.index);
    let gate = if auto_ok {
        "İz ✓ en yüksek güvenilirlikli Türkçe akış"
    } else {
        "İz ✗ birden çok Türkçe etiketli akış"
    };
    Some((best_i, auto_ok, prog_video, gate))
}

/// Audio-side fail-closed gate for `Outcome::auto`: blocks automatic apply on
/// contradictions, when Side→Mid fallback downgraded a Side `SameAudio` window,
/// or when Side windows have ambiguous/SameAudio matches without at least two
/// clearly differing dialogue windows.
fn audio_auto_ok(verdict: &Verdict, a: &sync::Analysis, side_downgraded: bool) -> bool {
    !contradiction(verdict)
        && !side_downgraded
        && (a.ambiguous() == 0 || a.clear_differs() >= 2)
        && (a.same() == 0 || a.clear_differs() >= 2)
}

/// Against a file's own Turkish tag: every compared window has the original's
/// whole mix, and at least three do.
fn same_audio_certain(a: &sync::Analysis) -> bool {
    a.same() >= 3 && a.windows.iter().all(|(_, w)| matches!(w, Window::SameAudio { .. } | Window::Silent | Window::Failed(_)))
}

// A lone shared music/effects window cannot select a dub. It also cannot
// disprove an already selected, tagged Turkish track on the picture clock
// when its measured timing agrees. Reconcile still checks the far picture.
fn keep_timed_dub(offset: Option<f64>, verdict: &Verdict, a: &sync::Analysis) -> bool {
    let Some(offset) = offset else { return false };
    matches!(verdict, Verdict::Inconclusive)
        && a.same() == 0 && a.ambiguous() == 1 && a.differs() == 1
        && a.windows.iter().any(|(_, w)| matches!(w,
            Window::Matched { anchor, rate, .. }
                if *rate == 1.0 && (anchor.target - anchor.source - offset).abs() <= 0.04))
}

/// Probe the candidate (language evidence, which streams), then match the
/// streams that may be the dub. A stream tagged with another language is
/// never one; several unlabelled ones are each analysed and left to the user.
#[allow(clippy::too_many_arguments)]
const ANALYSING: &str = "Analiz ediliyor";

/// The stages one candidate is running (picture, audio), named in its row's
/// "Analiz ediliyor" note so a long analysis is never a blind wait.
struct StageNote<'a> {
    vj: Option<&'a VisualJob>,
    on: AtomicU8,
}

impl StageNote<'_> {
    const PICTURE: u8 = 1;
    const AUDIO: u8 = 2;

    fn text(bits: u8) -> Option<String> {
        let stage = match bits {
            Self::PICTURE => "görüntü",
            Self::AUDIO => "ses",
            3 => "görüntü + ses",
            _ => return None,
        };
        Some(format!("{ANALYSING} · {stage}"))
    }

    fn set(&self, stage: u8, on: bool) {
        let bits = if on { self.on.fetch_or(stage, Ordering::Relaxed) | stage } else { self.on.fetch_and(!stage, Ordering::Relaxed) & !stage };
        let (Some(vj), Some(text)) = (self.vj, Self::text(bits)) else { return };
        let row = vj.row;
        ui_do(&vj.w, vj.gen, move |ui| {
            let changed = S.with(|s| {
                s.borrow_mut().rows.get_mut(row).filter(|r| r.verdict.is_none() && r.note.starts_with(ANALYSING)).map(|r| r.note = text).is_some()
            });
            if changed { refresh_rows(ui); }
        });
    }
}

/// After a candidate's probe succeeds, grant a full `PER_CAND` window for
/// visual + audio matching without exceeding the candidate's hard `cand_end`.
fn post_probe_deadline(now: Instant, deadline: Instant, window: Duration, cand_end: Option<Instant>) -> Instant {
    match cand_end {
        Some(end) => deadline.max((now + window).min(end)),
        None => deadline,
    }
}

async fn examine(main: &Source, main_lang: Option<&str>, cand: &Candidate, duration: f64, reads: &sync::Reads, deadline: Instant, probed: &(dyn Fn(Probed) + Sync), vis: Option<&VisualJob>, early: &(dyn Fn(Outcome) -> bool + Sync)) -> Outcome {
    let mut o = Outcome { pick: None, n_audio: 0, lang: cand.lang.clone(), audio_only: cand.audio_only, verdict: Verdict::NotFound, note: String::new(), auto: false, identified: false, speed_ready: false, anchors: Vec::new(), local: None, tempo: None, cache_key: None, gates: String::new() };
    // visual_match_once owns lazy installation, prefill and prefix. A
    // cached map, prepared proof or audio-only probe needs no vf change.
    let info = match reads.probe(&Source { ctx: cand.ctx.clone(), stream: None }, deadline).await {
        Ok(i) => i,
        Err(e) => {
            o.verdict = Verdict::Inconclusive;
            o.note = e;
            return o;
        }
    };
    let deadline = post_probe_deadline(Instant::now(), deadline, reads.paced(PER_CAND), vis.map(VisualJob::cand_end));
    o.n_audio = info.audio.len();
    o.audio_only = !info.video;
    // A tag outranks the provider's name.
    let langs: Vec<Lang> = info.audio.iter().map(|a| Lang::of(a.lang.as_deref().unwrap_or(""), "")).collect();
    // A local file selection or a bare "Dublaj" does not identify the language.
    let mut program_timeline = false;
    let (streams, auto, gates): (Vec<&sync::AudioInfo>, bool, [String; 2]) = if langs.iter().any(Lang::turkish) {
        let tur: Vec<usize> = (0..langs.len()).filter(|&i| {
            let title = &info.audio[i].title;
            langs[i].turkish() && !is_commentary(title) && !fu::excludes_dub(title, true)
        }).collect();
        if tur.is_empty() {
            o.note = "Türkçe ana ses akışı yok".into();
            return o;
        }
        let (i, one, prog_tl, track) = pick_turkish_stream(&info, &tur).expect("non-empty");
        program_timeline = prog_tl;
        o.lang = langs[i].clone();
        (vec![&info.audio[i]], one, ["Dil ✓ etiket: Türkçe".into(), track.into()])
    } else {
        let untagged: Vec<&sync::AudioInfo> = info.audio.iter().zip(&langs).filter(|(_, l)| !matches!(l, Lang::Tagged(_))).map(|(a, _)| a).collect();
        if untagged.is_empty() {
            o.lang = langs.first().cloned().unwrap_or(Lang::Unknown);
            o.note = "Türkçe ses akışı yok".into();
            return o;
        }
        // Language and track identity are separate gates: the provider's
        // explicit words may name the language, never pick among streams.
        // The stream's own title may (an HLS rendition NAME "Türkçe"
        // beside "Original"): only when exactly one names Turkish audio.
        let own_tr: Vec<&sync::AudioInfo> = untagged.iter().copied().filter(|a| !is_commentary(&a.title) && Lang::of("", &a.title).named_turkish()).collect();
        let one = if untagged.len() == 1 && !is_commentary(&untagged[0].title) { Some(untagged[0]) } else if own_tr.len() == 1 { Some(own_tr[0]) } else { None };
        let own = one.is_some_and(|a| Lang::of("", &a.title).named_turkish());
        let lang_ok = one.is_some_and(|a| cand.lang.names_untagged(&a.title));
        let track_ok = one.is_some() && (own || info.audio.len() == 1);
        let auto = lang_ok && track_ok;
        debug_assert_eq!(auto, one.is_some_and(|a| cand.lang.identifies_untagged(&a.title, info.audio.len() == 1)));
        let lang_gate = match one {
            Some(a) if own => format!("Dil ✓ iz başlığı «{}»", a.title.trim()),
            Some(a) if lang_ok => format!("Dil ✓ sağlayıcı «{}» · {}", said(&cand.lang), if a.title.trim().is_empty() { "iz başlığı yok".to_owned() } else { format!("iz başlığı nötr «{}»", a.title.trim()) }),
            Some(a) if !a.title.trim().is_empty() => format!("Dil ✗ {} · iz başlığı «{}»", cand.lang.label(), a.title.trim()),
            Some(_) => format!("Dil ✗ {}", cand.lang.label()),
            None => format!("Dil ✗ {} etiketsiz akış", untagged.len()),
        };
        let track_gate = match one {
            Some(_) if track_ok && info.audio.len() == 1 => "İz ✓ tek ses akışı".to_owned(),
            Some(_) if track_ok => "İz ✓ Türkçe başlıklı tek etiketsiz akış".to_owned(),
            Some(_) => format!("İz ✗ {} ses akışında etiketsiz akış adını taşımıyor", info.audio.len()),
            None => format!("İz ✗ {} etiketsiz akış, hangisi olduğu belirsiz", untagged.len()),
        };
        // A stream the file itself titles a dub goes first ("Türkçe Dublaj";
        // not "Türkçe Altyazılı"): stable, the file's order otherwise.
        let mut untagged = untagged;
        if let Some(a) = one.filter(|a| auto && !a.title.is_empty() && Lang::of("", &a.title).named_turkish()) {
            o.lang = Lang::of("", &a.title);
        }
        // The identified stream first (it is the one checked), then by title.
        untagged.sort_by_key(|a| (!one.is_some_and(|o| std::ptr::eq(o, *a)), !Lang::of("", &a.title).maybe_turkish()));
        let limit = if auto { 1 } else { MAX_STREAMS };
        (untagged.into_iter().take(limit).collect(), auto, [lang_gate, track_gate])
    };
    // An unidentified language never plays by itself (`auto` stays false:
    // no auto-apply), but the candidate is still analysed so its manual
    // offset and "Uygula" are offered; returning here left `pick` unset and
    // eliminated every unlabelled dub before the picture check.
    if let Some(vj) = vis.filter(|_| auto) {
        Stages::mark(&vj.stages.identified, vj.t0);
        tracing::info!(at_ms = vj.t0.elapsed().as_millis() as u64, row = vj.row, "fusion: Turkish track identified");
    }
    let several = streams.len() > 1;
    o.pick = streams.first().map(|s| (*s).clone());
    probed(Probed { pick: o.pick.clone(), n_audio: o.n_audio, lang: o.lang.clone(), audio_only: o.audio_only });
    // The picture (when the candidate has one, or carries a separate master
    // video variant) and the audio at once: the picture's local answer is shown
    // as soon as it is there.
    let visual_src: Option<&HttpCtx> = if info.video { Some(&cand.ctx) } else { vis.and_then(|v| v.visual_ctx.as_ref()) };
    let (kbps, has_video) = (info.kbps, visual_src.is_some());
    // The package-level timeline check (one container, packet clocks) is
    // its own gate; it is not relaxed for a language claim.
    let timeline = program_timeline || o.pick.as_ref().is_some_and(|s| info.muxed.contains(&s.index));
    let muxed = auto && timeline;
    // Separate HLS audio rendition + master lowest-bitrate video variant:
    // never assume `muxed`; independently verify that both start PTS values
    // agree within 120 ms before allowing automatic playback.
    let shared_timeline = if !info.video && auto {
        if let Some(vctx) = visual_src {
            let audio_start = o.pick.as_ref().and_then(|s| info.starts.get(&s.index).copied()).or(info.start_time);
            let video_start = if audio_start.is_some() {
                reads.video_start_pts(vctx, deadline.min(Instant::now() + reads.paced(Duration::from_secs(6)))).await
            } else {
                None
            };
            sync::shared_timeline_ok(video_start, audio_start)
        } else {
            false
        }
    } else {
        false
    };
    let visual_auto = muxed || shared_timeline;
    o.auto = auto;
    o.identified = auto;
    let tl_gate = if timeline {
        "Ortak zaman çizgisi ✓ aynı kapsayıcı"
    } else if shared_timeline {
        "Ortak zaman çizgisi ✓ HLS PTS doğrulandı"
    } else {
        "Ortak zaman çizgisi ✗ kanıtlanmadı"
    };
    o.gates = format!("{} · {} · {tl_gate}", gates[0], gates[1]);
    // No automatic path (language or track gate failed) and a picture to
    // match: the picture gives the manual offset, the audio is read only if
    // it cannot.
    let picture_possible = has_video && vis.is_some_and(|v| v.video.is_some());
    let skip_audio = !auto && picture_possible;
    // Probe again on reuse: headers, stream identity, packet sample and the
    // main playback version must still agree. Store only the numerical map.
    let key = info.sample.filter(|_| auto).and_then(|sample| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let pick = o.pick.as_ref()?;
        let load = if main.ctx.is_http() || cand.ctx.is_http() { vis.map(|v| v.file) } else { None };
        (cache_key(&main.ctx, &cand.ctx, duration), main.stream, main_lang, vis.and_then(|v| v.video), load, sample,
         info.duration.to_bits(), pick.index, &pick.lang, &pick.codec, pick.channels).hash(&mut h);
        Some(h.finish())
    });
    o.cache_key = key;
    if let Some(v) = key.and_then(cache_get) {
        o.verdict = v;
        o.note = "Doğrulanmış ofset önbellekten · ses izi yeniden denetlendi".into();
        return o;
    }
    if let Some(vj) = vis.filter(|v| v.proof.is_some()) {
        if let Some(rep) = vj.proof.as_ref().filter(|rep| rep.remote.is_some() && clean_lock(rep, visual_auto)) {
            Stages::mark(&vj.stages.lock, vj.t0);
            vj.stages.progress_seq.fetch_add(1, Ordering::Relaxed);
            reconcile(&mut o, rep, visual_auto, duration);
            if o.verdict.verified() && o.auto {
                o.note = "Bu bölüm için önceden doğrulanan iki görüntü penceresi".into();
                return o;
            }
        }
    }
    // A unique original track is useful only on the selected TR packet clock.
    // Do not assume that two languages in a file share an edit.
    let own = main_lang.and_then(crate::util::lang_code).filter(|l| l != "tr").and_then(|l| {
        let mut tracks = info.audio.iter().filter(|a| a.lang.as_deref().and_then(crate::util::lang_code).as_ref() == Some(&l));
        let track = tracks.next()?;
        if tracks.next().is_some() || !auto || several || !o.lang.turkish() { return None; }
        let delta = info.starts.get(&track.index)? - info.starts.get(&o.pick.as_ref()?.index)?;
        (delta.abs() <= VIS_AGREE).then_some(track)
    });
    let audio_decided = AtomicBool::new(false);
    let local_locked = AtomicBool::new(false);
    // Set once the picture alone let the dub play: the audio then runs only
    // for a contradiction, not for reads that could merely upgrade it.
    let early_sent = AtomicBool::new(false);
    let selected_offset = std::sync::OnceLock::new();
    let phase = StageNote { vj: vis, on: AtomicU8::new(0) };
    let base = o.clone();
    let audio = async {
        let mut o = o;
        let rank = |v: &Verdict| match v {
            Verdict::Verified { .. } => 3,
            Verdict::Weak { .. } => 2,
            Verdict::NotFound | Verdict::Inconclusive => 0,
            _ => 1,
        };
        let mut best: Option<(sync::AudioInfo, sync::Analysis, Verdict, bool)> = None;
        // Buffered windows within the candidate's time; the spread ones get
        // `FAR_AUDIO` more, never past the session.
        let dl = sync::Deadline { near: deadline, end: vis.map_or(deadline, |v| (deadline + reads.paced(FAR_AUDIO)).min(v.cand_end()).max(deadline)) };
        phase.set(StageNote::AUDIO, true);
        // Prefer the shared original when its packet clock agrees with the selected TR.
        // Still require the independent dub evidence below (Verdict::same_file).
        let same = if muxed && Instant::now() < deadline {
            if let Some(e) = own {
                let src = Source { ctx: cand.ctx.clone(), stream: Some(e.index) };
                // Preserve time for independent TR anchors even when the original stalls.
                let own_start = Instant::now();
                let own_end = deadline.min(own_start + Duration::from_secs(3));
                let a = sync::analyse(main, &src, duration, Mode::Mid, Budget::default(), reads,
                    sync::Deadline { near: own_end, end: own_end }).await;
                let verdict = a.verdict(duration).0;
                tracing::info!(ms = own_start.elapsed().as_millis() as u64, ?verdict, "fusion: same-file own-language stream");
                // Keep the full-duration and ambiguity gates. A common score
                // alone never establishes the TR language or its timeline.
                let strong = a.windows.iter().filter(|(_, w)| matches!(w,
                    Window::Matched { peak, margin, rate, .. } if *peak >= 0.60 && *margin >= 0.15 && *rate == 1.0)).count();
                (strong >= 3).then_some(verdict)
            } else { None }
        } else { None };
        for s in streams {
            if Instant::now() >= deadline {
                break;
            }
            let src = Source { ctx: cand.ctx.clone(), stream: Some(s.index) };
            // FFmpeg duplicates mono into L/R, so L-R is identically zero.
            let mode = if s.channels == 1 { Mode::Mid } else { Mode::Side };
            let side = sync::analyse(main, &src, duration, mode, Budget::default(), reads, dl).await;
            // One or two stereo matches cannot establish a timeline. Give the
            // centre mix the remaining budget, never a fresh deadline.
            let mid = if mode == Mode::Side && Instant::now() < dl.end && should_try_mid(&side, duration) {
                Some(sync::analyse(main, &src, duration, Mode::Mid, Budget::default(), reads, dl).await)
            } else {
                None
            };
            let side_had_same = side.same() > 0;
            let (a, (v, _)) = merge_side_mid(side, mid, duration);
            let side_downgraded = side_had_same && a.mode == Mode::Mid && matches!(v, Verdict::Weak { .. });
            let stop = v.verified();
            if best.as_ref().is_none_or(|(_, _, b, _)| rank(&v) > rank(b)) {
                best = Some((s.clone(), a, v, side_downgraded));
            }
            if stop {
                break;
            }
        }
        phase.set(StageNote::AUDIO, false);
        let Some((s, a, mut v, side_downgraded)) = best else {
            o.verdict = Verdict::Inconclusive;
            o.note = "Süre doldu".into();
            return o;
        };
        o.anchors = a.anchors().iter().map(|x| (x.source, x.target - x.source)).collect();
        // Per window: where it was read (`near`: the player's buffer) and what it gave.
        let wins: Vec<String> = a.windows.iter().map(|(v, w)| {
            let near = if a.near.contains(v) { "*" } else { "" };
            match w {
                Window::Matched { anchor, peak, margin, .. } => format!("{v:.0}{near}:{:+.3}/{peak:.2}/{margin:.2}", anchor.target - anchor.source),
                Window::SameAudio { anchor } => format!("{v:.0}{near}:same{:+.3}", anchor.target - anchor.source),
                Window::Silent => format!("{v:.0}{near}:silent"),
                Window::NoMatch => format!("{v:.0}{near}:nomatch"),
                Window::Failed(_) => format!("{v:.0}{near}:fail"),
            }
        }).collect();
        tracing::info!(host = %host_of(&cand.ctx), plan = ?a.plan, windows = %wins.join(" "), "fusion: audio windows");
        let offsets: Vec<_> = o.anchors.iter().map(|(_, offset)| *offset).collect();
        let carried = same.as_ref().and_then(|e| Verdict::same_file(e, &v, &offsets));
        let mode = if a.mode == Mode::Side { "M&E (B)" } else { "diyalog (A)" };
        o.note = format!("{mode} · okunan: aday {:.0} s, ana video {:.0} s, {:.1} s", a.read_cand, a.read_main, a.elapsed.as_secs_f64());
        if let (Some(e), 0) = (a.windows.iter().find_map(|(_, w)| if let Window::Failed(e) = w { Some(e.clone()) } else { None }), a.anchors().len()) {
            o.note.push_str(&format!(" · {e}"));
        } else if a.anchors().is_empty() && a.windows.iter().any(|(_, w)| matches!(w, Window::Silent)) {
            o.note.push_str(" · sessiz ses");
        }
        if !a.near.is_empty() {
            o.note.push_str(&format!(" · {} pencere oynatıcı önbelleğinden", a.near.len()));
        }
        if let Some(c) = carried {
            o.note.push_str(if c.verified() { " · aynı dosyadaki özgün dil diyalogla eşleşti, Türkçe akış aynı zaman çizgisinde" } else { " · aynı dosyadaki özgün dil eşleşti, Türkçe akış teyit etmedi · elle onay" });
            v = c;
        } else if a.verdict(duration).1 {
            o.note.push_str(" · geçici: yalnız oynatma çevresinde eşleşti, kayma/kurgu denetlenmedi · elle onay");
        }
        if a.same() > 0 && !a.far_same_audio() {
            o.note.push_str(&format!(" · {} pencerede ortak ses", a.same()));
        }
        if v.verified() && !auto {
            o.note.push_str(if several { " · birden çok etiketsiz ses akışı: elle onay" } else { " · sesin dili doğrulanamadı: elle onay" });
        }
        if v == Verdict::SameAudio && auto && visual_auto && picture_possible && o.lang.turkish() && !same_audio_certain(&a) {
            // Two shared music/effects windows are not the dialogue: the
            // file's own Turkish tag stands and the picture decides.
            o.note.push_str(" · ortak müzik/efekt olabilir, görüntü karar verir");
            v = Verdict::Inconclusive;
        }
        o.pick = Some(s);
        let decided = matches!(v, Verdict::Verified { .. } | Verdict::SameAudio | Verdict::Tempo { .. } | Verdict::OtherEdit);
        audio_decided.store(decided, Ordering::Relaxed);
        if decided {
            if let Some(vj) = vis {
                vj.stages.progress_seq.fetch_add(1, Ordering::Relaxed);
            }
        }
        o.verdict = v;
        o.auto = auto && (audio_auto_ok(&o.verdict, &a, side_downgraded)
            || (!side_downgraded && visual_auto && o.lang.turkish()
                && keep_timed_dub(selected_offset.get().copied(), &o.verdict, &a)));
        o
    };
    let ends = |o: &mut Outcome| {
        if let Verdict::Verified { offset, .. } | Verdict::Visual { offset, .. } = o.verdict {
            // A displaced start explains an equal displacement at the end. The
            // rest is usually other end credits or a bumper: the anchors (or
            // the picture) that agreed on one offset still stand, so this only
            // warns. A real cut inside the episode shows as conflicting
            // anchors (`Plan::Conflicting`) or a disagreeing picture.
            if info.duration > 0.0 && ((duration + offset) * o.tempo.unwrap_or(1.) - info.duration).abs() > 10.0_f64.max(0.005 * duration) {
                o.note.push_str(" · kaynakların bitiş zamanları farklı (jenerik/kesim farkı olabilir)");
            }
        }
    };
    const PENDING: &str = "ses analizi arka planda sürüyor, kesin çelişkide özgün sese dönülür";
    let picture = async {
        let vj = vis.filter(|v| has_video && v.video.is_some())?;
        let vctx = visual_src?;
        if audio_decided.load(Ordering::Relaxed) { return None; }
        tracing::info!(row = vj.row, at_ms = vj.t0.elapsed().as_millis() as u64,
            original = own.is_some(), separate_video = !info.video, "fusion: picture start");
        phase.set(StageNote::PICTURE, true);
        let fast_scene = auto && visual_auto && live_duration_matches(duration, info.duration, 0., 1.);
        let r = visual_match(vj, vctx, kbps, deadline, Some((&main.ctx, duration)), fast_scene).await;
        phase.set(StageNote::PICTURE, false);
        // Whether the remote picture window will really be read (shown as such).
        let remote_plan: Result<(), &str> = match &r {
            _ if audio_decided.load(Ordering::Relaxed) => Err("ses analizi karar verdi"),
            _ if !auto => Err("dil/iz kapısı geçmedi"),
            _ if !(timeline || shared_timeline) => Err("ortak zaman çizgisi kanıtlanmadı"),
            Ok(rep) if rep.refs.overflow => Err("referans okuması sınırı aştı"),
            _ if cand.seek_ok == Some(false) || (!vj.seekable && !main.ctx.is_http()) => Err("kaynak atlanamıyor"),
            _ => Ok(()),
        };
        match &r {
            Ok(rep) => {
                tracing::info!(outcome = ?rep.outcome, live_s = rep.live_s, live_lost = rep.live_lost, ref_s = rep.refs.secs, ref_frames = rep.refs.frames, ref_ms = rep.refs.ms, overflow = rep.refs.overflow, ref_kbps = ?rep.refs.avg_bps.map(|b| (b / 1000.0).round()), probe_kbps = ?kbps, net_mb = ?rep.net_mb, match_ms = rep.match_ms, wall_ms = rep.wall_ms, held_ms = rep.held_ms, remote = ?remote_plan, duration, candidate_s = info.duration, ref_duration = ?rep.refs.duration, "fusion: visual sync");
                if let visual::Outcome::Lock { offset, windows, span, .. } = rep.outcome {
                    local_locked.store(true, Ordering::Relaxed);
                    Stages::mark(&vj.stages.lock, vj.t0);
                    vj.stages.progress_seq.fetch_add(1, Ordering::Relaxed);
                    let audio_state = if skip_audio { "ses analizi başlatılmadı" } else if audio_decided.load(Ordering::Relaxed) { "" } else { "ses analizi sürüyor" };
                    if rep.refs.tempo.is_none() {
                        post_local(vj, Verdict::Visual { offset, windows, span }, format!("{} · {}", base.gates, rep.note()), remote_plan, audio_state);
                    }
                    // A clean same-speed local lock with every gate passed plays
                    // now: the far picture and the audio go on in the background
                    // and roll it back only on a real contradiction.
                    if !audio_decided.load(Ordering::Relaxed) {
                        if let Some(e) = provisional(&base, rep, visual_auto, duration, PENDING) {
                            let mut e = e;
                            ends(&mut e);
                            if !early_sent.swap(true, Ordering::Relaxed) {
                                tracing::info!(at_ms = vj.t0.elapsed().as_millis() as u64, remote = ?remote_plan, "fusion: clean local lock, provisional switch before remote check");
                                if early(e) { let _ = selected_offset.set(offset); }
                            }
                        }
                    }
                }
            }
            Err(e) => tracing::info!(error = %e, "fusion: visual sync not used"),
        }
        let mut rep = r.ok()?;
        // Seekable sources can supply an independent picture anchor.
        if remote_plan.is_ok() {
            if let visual::Outcome::Lock { offset, .. } = rep.outcome {
                // A lock on the last vote after SmartSkip can otherwise
                // have zero time left for independent verification.
                let far_end = deadline.max(Instant::now() + reads.paced(Duration::from_secs(12))).min(vj.cand_end());
                if reads.flowing(far_end).await {
                    if let Some(raw @ visual::Outcome::Lock { offset: raw_offset, .. }) = rep.refs.original_clock.take() {
                        let far = remote_picture(vj, &main.ctx, vctx, rep.p0, rep.live_s, duration, raw_offset, None, far_end).await;
                        if matches!(far, Some(visual::Outcome::Lock { offset: v, .. }) if (v - raw_offset).abs() <= VIS_AGREE) {
                            rep.outcome = raw;
                            rep.refs.tempo = None;
                            rep.remote = far;
                        }
                    }
                    if rep.remote.is_none() && Instant::now() < far_end {
                        rep.remote = remote_picture(vj, &main.ctx, vctx, rep.p0, rep.live_s, duration, offset, rep.refs.tempo, far_end).await;
                    }
                }
                if matches!(rep.remote, None | Some(visual::Outcome::Open(_))) && rep.live_lost == 0 {
                    let length = if info.duration > 0. { info.duration } else { rep.refs.duration.unwrap_or_default() };
                    let rate = rep.refs.tempo.unwrap_or(1.);
                    if (rep.refs.tempo.is_some() || !rep.refs.verify_rate) && live_duration_matches(duration, length, offset, rate) {
                        if let Some(second) = second_live_picture(vj, vctx, &rep, rate, offset).await {
                            rep.refs.second_live = true;
                            rep.remote = Some(second);
                        }
                    }
                }
            }
        }
        if clean_lock(&rep, visual_auto) {
            ui_do(&vj.w, vj.gen, |_| fv::stop("görsel analiz bitti"));
        }
        Some(rep)
    };
    tokio::pin!(audio, picture);
    if skip_audio {
        // A future is lazy: the audio reads start only if awaited below.
        let rep = (&mut picture).await;
        if let Some(rep) = rep.as_ref().filter(|r| matches!(r.outcome, visual::Outcome::Lock { .. })) {
            let mut o = base.clone();
            o.note = "ses okunmadı: otomatik uygulama yolu yok, görüntü ofseti elle uygulanabilir".into();
            reconcile(&mut o, rep, visual_auto, duration);
            ends(&mut o);
            return o;
        }
        let mut o = audio.await;
        if let Some(rep) = rep { reconcile(&mut o, &rep, visual_auto, duration); }
        ends(&mut o);
        return o;
    }
    // A candidate with a picture: the fast visual match runs alone for
    // `VISUAL_ALONE`, then PCM audio joins in parallel once playback's
    // network budget permits (`!buffering`). A clean lock plays at once and
    // cancels/skips the audio scan; Unsupported falls through to audio.
    if picture_possible && visual_auto && own.is_none() {
        let mut early_pic: Option<Option<VisualReport>> = match tokio::time::timeout(VISUAL_ALONE, &mut picture).await {
            Ok(rep) => Some(rep),
            Err(_) => None,
        };
        while early_pic.is_none()
            && Instant::now() < deadline
            && vis.is_some_and(|vj| buffering(&vj.mpv_state, vj.gen))
        {
            tokio::select! {
                biased;
                rep = &mut picture => {
                    early_pic = Some(rep);
                    break;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        if let Some(rep) = early_pic {
            let Some(rep) = rep else {
                let mut o = audio.await;
                ends(&mut o);
                return o;
            };
            let mut e = base.clone();
            e.note = PENDING.into();
            reconcile(&mut e, &rep, visual_auto, duration);
            ends(&mut e);
            if matches!(e.verdict, Verdict::OtherEdit) {
                tracing::info!("fusion: picture contradiction, audio not read");
                e.note = e.note.replace(PENDING, "ses okunmadı");
                return e;
            }
            if e.auto && matches!(e.verdict, Verdict::Verified { .. } | Verdict::Visual { .. }) && clean_lock(&rep, visual_auto) {
                tracing::info!(remote = ?rep.remote.as_ref().map(|r| matches!(r, visual::Outcome::Lock { .. })), "fusion: clean visual lock, audio scan skipped");
                e.note = e.note.replace(PENDING, "temiz görüntü kilidi · ses taraması atlandı");
                return e;
            }
            if e.auto && matches!(e.verdict, Verdict::Verified { .. } | Verdict::Visual { .. }) && !early_sent.swap(true, Ordering::Relaxed) {
                early(e);
            }
            let mut o = audio.await;
            reconcile(&mut o, &rep, visual_auto, duration);
            ends(&mut o);
            return o;
        }
        tracing::info!("fusion: visual match still running after adaptive wall, audio reads join");
    }
    let (mut o, picture) = tokio::select! {
        biased; // A ready, decisive audio result can avoid starting live capture.
        o = &mut audio => {
            // With the picture locked, its offset judges the audio's points
            // (`reconcile`): stray matches must not stop a dub in sync.
            if o.verdict == Verdict::SameAudio || (contradiction(&o.verdict) && !local_locked.load(Ordering::Relaxed)) {
                return o;
            }
            // Keep any pending remote check of a local lock. An independent
            // multi-anchor audio verdict needn't wait for an open picture scan.
            if o.auto && o.verdict.verified() && !local_locked.load(Ordering::Relaxed) {
                let mut o = o;
                ends(&mut o);
                return o;
            }
            (o, picture.await)
        }
        rep = &mut picture => {
            if let Some(rep) = &rep {
                let mut e = base.clone();
                e.note = PENDING.into();
                reconcile(&mut e, rep, visual_auto, duration);
                ends(&mut e);
                // The picture's own contradiction (other cut, remote window
                // disagreeing, ends apart) needs no audio: its reads stop here.
                if matches!(e.verdict, Verdict::OtherEdit) {
                    tracing::info!("fusion: picture contradiction, audio reads cancelled");
                    e.note = e.note.replace(PENDING, "ses okumaları durduruldu");
                    return e;
                }
                // All gates passed and the picture decided: play now. The
                // audio goes on only to catch a contradiction (rollback).
                // A strong local lock that a far picture window confirmed at
                // the same offset (`reconcile` → Verified) is decided: the
                // spread audio reads would only repeat it.
                if e.auto && e.verdict.verified() && strong_lock(rep) {
                    tracing::info!("fusion: strong visual lock independently confirmed, audio reads stopped");
                    e.note = e.note.replace(PENDING, "güçlü görüntü kilidi ikinci sahnede doğrulandı, ses taraması atlandı");
                    return e;
                }
                if e.auto && matches!(e.verdict, Verdict::Verified { .. } | Verdict::Visual { .. }) && clean_lock(rep, visual_auto) {
                    tracing::info!("fusion: clean visual lock, audio reads stopped");
                    e.note = e.note.replace(PENDING, "temiz görüntü kilidi · ses taraması atlandı");
                    return e;
                }
                if e.auto && matches!(e.verdict, Verdict::Verified { .. } | Verdict::Visual { .. }) && !early_sent.swap(true, Ordering::Relaxed) {
                    early(e);
                }
            }
            (audio.await, rep)
        }
    };
    if let Some(rep) = picture { reconcile(&mut o, &rep, visual_auto, duration); }
    ends(&mut o);
    o
}

/// What the provider's (or a file's) words said, verbatim.
fn said(l: &Lang) -> String {
    match l {
        Lang::TitleOnly(t) => t.clone(),
        other => other.label(),
    }
}

// ─────────────────────────────── Live Visual Sync ───────────────────────────────

/// Where one candidate's picture match reports.
struct VisualJob {
    prefix: Option<HttpCtx>,
    proof: Option<VisualReport>,
    file: u64,
    seekable: bool,
    video: Option<u32>,
    w: Weak<MainWindow>,
    gen: u64,
    mpv_state: Arc<MpvState>,
    row: usize,
    /// The session's end (shared prefill/prefix reads).
    end: Instant,
    /// When this candidate's check began (`cand_end`).
    since: Instant,
    reads: Arc<sync::Reads>,
    far_main: Arc<FarMain>,
    /// Live capture shared across discovery and candidates in this search.
    live: Arc<Mutex<Option<Arc<fv::Shared>>>>,
    /// The main source, when its prefill fits the budget (`prefill_budget`).
    main: Option<HttpCtx>,
    /// Separate master HLS lowest-bitrate video variant for visual matching
    /// when the candidate plays an external audio-only rendition.
    visual_ctx: Option<HttpCtx>,
    stages: Arc<Stages>,
    /// The session's start (`Stages`).
    t0: Instant,
    /// This candidate's series/provider pair (`DubOffsetCache`).
    offset_key: Option<u64>,
    can_widen: bool,
}

impl VisualJob {
    /// This candidate's hard end (`CAND_MAX`): a reference read still
    /// bringing frames, the far audio and the remote picture stop there.
    fn cand_end(&self) -> Instant {
        (self.since + self.reads.paced(CAND_MAX)).min(self.end)
    }
}

/// Ensures the session's live visual capture is always removed when `run()`
/// ends, errors or is aborted (without touching a newer session's capture).
struct SessionCapture {
    w: Weak<MainWindow>,
    gen: u64,
}

impl Drop for SessionCapture {
    fn drop(&mut self) {
        let _ = VERIFYING.compare_exchange(self.gen, 0, Ordering::SeqCst, Ordering::SeqCst);
        ui_do(&self.w, self.gen, |_| fv::stop("arama bitti"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureAction {
    /// Active capture for this session: reuse directly.
    Reuse,
    /// No active capture, or one that ended (a lock, a seek): start fresh.
    /// After a seek the new capture holds only frames past the jump.
    StartFresh,
}

fn capture_action(ended: Option<Option<&str>>) -> CaptureAction {
    match ended {
        Some(None) => CaptureAction::Reuse,
        None | Some(Some(_)) => CaptureAction::StartFresh,
    }
}

/// Main-source seconds read ahead of the playhead into a new live capture.
/// ≤ 20 s keeps `choose_visual_anchor` on the capture's start.
const PREFILL_S: f64 = 18.0;
/// Network budget of one prefill on an HTTP main (≈ 11 Mbit/s over `PREFILL_S`).
const PREFILL_BYTES: f64 = 24.0 * 1024.0 * 1024.0;
/// Seconds and bytes of the second prefill: only for a match that stayed open
/// over the first one (a dark opening with few usable pictures), and only when
/// the line has plenty to spare. It ends with the match.
const PREFILL_FAR_S: f64 = 36.0;
const PREFILL_FAR_BYTES: f64 = 96.0 * 1024.0 * 1024.0;

/// Whether the main may be read ahead for the visual evidence floor: a local
/// file always; HTTP only seekable, not stalled, with a known size whose mean
/// rate keeps `PREFILL_S` under `PREFILL_BYTES` (HLS has no size: live only).
fn prefill_budget(http: bool, seekable: bool, stalled: bool, size: Option<f64>, duration: f64) -> bool {
    if !http { return true; }
    seekable && !stalled && duration > 0.0 && size.is_some_and(|b| b / duration * PREFILL_S <= PREFILL_BYTES)
}

/// Reads the main's own frames over `[p0, p0 + PREFILL_S]` into the live
/// capture with the candidate's reader and the live scalers (same timeline,
/// same features), so the matcher has its `VIS_FIRST` floor without waiting
/// for playback. Playback position and speed are untouched; on failure the
/// live frames alone still fill the capture (the path before).
fn start_prefill(s: &Arc<fv::Shared>, mpv_state: &Arc<MpvState>, main: &HttpCtx, gen: u64, end: Instant) {
    if s.prefill.load(Ordering::Relaxed) { return; }
    // A helper read like any other (`NetBudget`): not while the playing
    // video waits for its network or holds too little to share it (1.2).
    if main.is_http() && buffering(mpv_state, gen) {
        tracing::info!("fusion: visual prefill deferred, playback buffer low");
        return;
    }
    if s.prefill.swap(true, Ordering::SeqCst) { return; }
    let (s, main, ms) = (s.clone(), main.clone(), mpv_state.clone());
    let (a, b) = (s.p0.max(0.0), s.p0.max(0.0) + PREFILL_S);
    let deadline = end.min(Instant::now() + Duration::from_secs(12));
    runtime().spawn_blocking(move || {
        let t = Instant::now();
        // The starvation check reads mpv: at most every 250 ms, not per frame line.
        let checked = std::cell::Cell::new((Instant::now(), false));
        let http = main.is_http();
        let alive = || {
            if CUR_GEN.load(Ordering::SeqCst) != gen || s.ended().is_some() { return false; }
            if !http { return true; }
            let (at, cut) = checked.get();
            if cut { return false; }
            if at.elapsed() < Duration::from_millis(250) { return true; }
            let cut = starving(&ms, gen);
            checked.set((Instant::now(), cut));
            !cut
        };
        match fv::read_reference(&main, &[(a, b)], &s.scalers, &s.cap, &alive, deadline, |_| {}) {
            Ok(st) => tracing::info!(from = a, frames = st.frames, ms = t.elapsed().as_millis() as u64, "fusion: visual prefill"),
            Err(e) => tracing::info!(from = a, error = %e, ms = t.elapsed().as_millis() as u64, "fusion: visual prefill failed, live only"),
        }
    });
}

/// Anchor PTS for a candidate's visual match over a live capture that may
/// already hold frames from discovery or a previous candidate: keep everything
/// up to 20 s, or take the freshest 16 s window so `REF_NEAR` stays aligned
/// around the live playhead without matching stale frames.
fn choose_visual_anchor(p0: f64, span: Option<(f64, f64)>) -> f64 {
    match span {
        Some((a, b)) if b - a > 20.0 => (b - 16.0).max(a),
        Some((a, _)) => a,
        None => p0,
    }
}

/// Re-anchor to the start of a newly arrived backward dump when its frames
/// extend well before the current anchor and already meet `VIS_FIRST`.
fn rebase_backward_anchor(anchor: f64, p0: f64, span: Option<(f64, f64)>) -> Option<f64> {
    let (lo, hi) = span?;
    if lo < anchor - 1.5 && hi - lo >= VIS_FIRST {
        let next = choose_visual_anchor(p0, Some((lo, hi)));
        if next < anchor - 1.5 {
            return Some(next);
        }
    }
    None
}

/// Stops a blocking reference read when its async owner leaves.
struct StopReference(Arc<AtomicBool>);

impl Drop for StopReference {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Live seconds before the first decision, before the reference widens, and at most.
const VIS_FIRST: f64 = 14.0;

fn needs_still_window(span: f64, paused: bool, idle: Duration) -> bool {
    span < VIS_FIRST && (paused || idle >= Duration::from_secs(3))
}

#[test]
fn short_capture_can_use_an_independent_window() {
    assert!(needs_still_window(6., true, Duration::ZERO));
    assert!(needs_still_window(6., false, Duration::from_secs(4)));
    assert!(!needs_still_window(6., false, Duration::from_secs(1)));
    assert!(!needs_still_window(15., true, Duration::ZERO));

    // Six seconds of live capture cannot vote. A contiguous independent
    // window must recover the known 72-frame offset on the same clock.
    let main = visual::fixture(include_bytes!("../services/fusion/fixtures/live_v1080.bin"));
    let cand = visual::fixture(include_bytes!("../services/fusion/fixtures/ref_r720_p72.bin"));
    let start = main[0].pts;
    let window = |seconds| &main[..main.partition_point(|f| f.pts < start + seconds)];
    assert!(!matches!(visual::live_match(window(6.), &cand).0, visual::Outcome::Lock { .. }));
    let outcome = visual::live_match(window(PREFILL_S), &cand).0;
    assert!(matches!(outcome, visual::Outcome::Lock { offset, .. } if (offset + 3.003).abs() < 0.01), "{outcome:?}");
}
// A partial batch may complete the last 8 s vote before the candidate expires.
// Recheck only new frames, keeping the matcher's normal evidence requirements.
fn visual_batch_due(count: usize, analysed: usize, remaining: Duration) -> bool {
    count > analysed && (count - analysed >= 48 || remaining <= Duration::from_millis(250))
}
const VIS_WIDEN: f64 = 30.0;
const VIS_MAX: f64 = 60.0;
/// Candidate seconds read around the live start: −12…+24 s first, then
/// −30…+45 s, then ±120 s (240 s of the candidate at most; never the whole
/// episode).
const REF_NEAR: (f64, f64) = (-3.0, 16.0);
/// Second stage when `REF_NEAR` found no lock (no remembered offset).
const REF_MID: (f64, f64) = (-12.0, 24.0);
/// The first read is matched before it ends once it is within this much
/// of its end (the late forward offsets come with the next pass).
const REF_EARLY: f64 = 1.5;
/// Offset search around a remembered offset of the same pair of providers
/// and series (`DubOffsetCache`): ±6 s.
const HINT_SPAN: f64 = 6.0;

/// Visual offsets locked in earlier episodes: (main provider, dub provider,
/// series) → offset. A bounded LRU in memory, numbers and hashes only; the
/// device sync carries it over (`offsets`, `learn_offsets`). A
/// hint narrows where the first read looks; the matcher's gates still
/// decide, and a miss widens as before.
struct DubOffsetCache {
    entries: VecDeque<(u64, f64)>,
}

impl DubOffsetCache {
    const MAX: usize = 256;

    const fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    fn get(&mut self, key: u64) -> Option<f64> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let e = self.entries.remove(i)?;
        self.entries.push_back(e);
        Some(e.1)
    }

    fn put(&mut self, key: u64, offset: f64) {
        self.entries.retain(|(k, _)| *k != key);
        if self.entries.len() >= Self::MAX {
            self.entries.pop_front();
        }
        self.entries.push_back((key, offset));
    }
}

static DUB_OFFSETS: Mutex<DubOffsetCache> = Mutex::new(DubOffsetCache::new());

/// The key of a series' dub from `dub_provider` (empty: the playing
/// provider's own links); `None` for a film or an unknown work.
fn offset_key(series: Option<&str>, dub_provider: &str) -> Option<u64> {
    use sha2::Digest as _;
    // The same on every device and in every version, unlike the standard hasher.
    let h = sha2::Sha256::digest(format!("{}\u{1f}{dub_provider}", series?).as_bytes());
    h.first_chunk().map(|b| u64::from_be_bytes(*b))
}

/// What was learned so far, for the device sync: key → milliseconds.
pub(crate) fn offsets() -> std::collections::BTreeMap<String, i64> {
    let c = DUB_OFFSETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    c.entries.iter().map(|(k, s)| (format!("{k:016x}"), (s * 1000.0).round() as i64)).collect()
}

/// Takes in what another device learned. One learned here meanwhile stays:
/// `before` is what [`offsets`] gave when the sync began.
pub(crate) fn learn_offsets<'a>(new: impl Iterator<Item = (&'a String, i64)>, before: &std::collections::BTreeMap<String, i64>) {
    let now = offsets();
    let mut c = DUB_OFFSETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for (key, ms) in new {
        let known = now.get(key);
        // No dub is hours away from its video.
        if known == Some(&ms) || known != before.get(key) || ms.abs() > 3_600_000 { continue; }
        if let Ok(k) = u64::from_str_radix(key, 16) { c.put(k, ms as f64 / 1000.0); }
    }
}

/// The first read's window: around a remembered offset (±`HINT_SPAN`,
/// with the live span after it), else `REF_NEAR`.
fn near_window(hint: Option<f64>) -> (f64, f64) {
    hint.map_or(REF_NEAR, |o| (o - HINT_SPAN, o + HINT_SPAN + VIS_FIRST))
}
const REF_FIRST: (f64, f64) = (-30.0, 45.0);
const REF_WIDE: f64 = 120.0;
/// Picture and audio offsets that are one.
const VIS_AGREE: f64 = 0.060;
/// Audio anchors this far from the live start are independent of the picture's match.
const REMOTE: f64 = 60.0;

/// What one picture match found and cost.
#[derive(Clone)]
struct VisualReport {
    outcome: visual::Outcome,
    remote: Option<visual::Outcome>,
    captured: Instant,
    /// Why it stopped early (seek, stall, time), if it did.
    why: Option<String>,
    p0: f64,
    live_s: f64,
    live_lost: usize,
    refs: fv::RefStats,
    /// Seconds read × the candidate's average rate: mpv counts no bytes. A
    /// lower bound: each range also reads from the keyframe before it.
    net_mb: Option<f64>,
    match_ms: u64,
    wall_ms: u64,
    /// Time no reference read ran because playback's network came first
    /// (`NetBudget`): separates our gating from a slow candidate host.
    held_ms: u64,
}

impl VisualReport {
    fn note(&self) -> String {
        let what = match &self.outcome {
            visual::Outcome::Lock { offset, windows, span, .. } => format!("ofset {offset:+.3} s ({windows} pencere, {span:.0} s)"),
            visual::Outcome::Open(r) => self.why.as_ref().map_or_else(|| (*r).to_owned(), |w| format!("{r} ({w})")),
            visual::Outcome::Unsupported(e) => e.clone(),
        };
        let net = self.net_mb.map(|m| format!(", ≈{m:.0} MB")).unwrap_or_default();
        let lost = if self.refs.overflow { " · log taştı, aday karesi eksik olabilir" } else { "" };
        format!(
            "görüntü: {what} · canlı {:.0} s ({} kayıp kare) · aday {:.0} s, {} kare, {:.1} s{net} · eşleştirme {} ms{lost}",
            self.live_s,
            self.live_lost,
            self.refs.secs,
            self.refs.frames,
            self.refs.ms as f64 / 1000.0,
            self.match_ms
        )
    }
}

/// The candidate's picture against the playing one: the live chain goes in
/// (UI thread), the candidate is read around the live start meanwhile, and
/// the two are matched as playback brings more frames. The chain leaves on a
/// lock (evidence enough); otherwise when the search ends.
/// Seeks (`"atlama"`) one candidate's picture match survives by starting over
/// at the new position; past these the candidate's picture is given up.
const VIS_RESTARTS: usize = 2;

/// `visual_match_once`, started again at the new position when a seek (an
/// automatic intro skip, the user) ends the live capture mid-match: the
/// candidate keeps its picture evidence path instead of falling to the audio
/// (1.4). The new capture starts fresh (no match spans the jump).
async fn visual_match(vj: &VisualJob, ctx: &HttpCtx, kbps: Option<f64>, deadline: Instant, far: Option<(&HttpCtx, f64)>, fast_scene: bool) -> Result<VisualReport, String> {
    let mut restarts = 0;
    let history = Arc::new(Mutex::new(ReferenceHistory::default()));
    loop {
        match visual_match_once(vj, ctx, kbps, deadline, &history, restarts > 0, far, fast_scene).await {
            Err(e) if e == fv::SEEK_END && restarts < VIS_RESTARTS && deadline.saturating_duration_since(Instant::now()).as_secs_f64() > VIS_FIRST / 2.0 => {
                restarts += 1;
                tracing::info!(restarts, "fusion: visual match restarted after a seek");
            }
            r => return r,
        }
    }
}

// Owned by one candidate, one request context and one file generation.
// Only complete, continuous reference ranges survive a playback seek.
// A jump never splices two different parts of the playing video together.
#[derive(Default)]
struct ReferenceHistory {
    scalers: Vec<(&'static str,String)>,
    spans: Vec<(f64,f64)>,
    frames: Capture,
}

impl ReferenceHistory {
    fn missing(&self, requested: Vec<(f64,f64)>) -> Vec<(f64,f64)> {
        let mut ranges: Vec<(f64,f64)> = Vec::new();
        for (a,b) in requested.into_iter().filter(|(a,b)| b > a) {
            if let Some(last) = ranges.last_mut().filter(|r| a >= r.0 && a <= r.1) {
                last.1 = last.1.max(b);
            } else {
                ranges.push((a,b));
            }
        }
        for &(lo,hi) in &self.spans {
            ranges = ranges.into_iter().flat_map(|(a,b)| [(a,b.min(lo)),(a.max(hi),b)])
                .filter(|(a,b)| b>a).collect();
        }
        ranges
    }

    fn retain(&mut self, ranges: &[(f64,f64)], cap: &Capture) {
        for &(a,b) in ranges {
            if self.spans.len() >= 12 || self.frames.len() >= 16000 { break; }
            let mut part = Capture::default();
            part.add(cap.frames_since(a).into_iter().take_while(|f| f.pts <= b + 0.05));
            let Some((lo,hi)) = part.span() else {continue};
            if lo > a+0.12 || hi < b-0.12 {continue;}
            let frames = part.frames();
            let Ok(period) = visual::period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>()) else {continue};
            if part.lost(period)==0 && self.frames.len()+frames.len() <= 16000 {
                self.spans.push((a,b));
                self.frames.add(frames);
            }
        }
    }
}

// The main read already runs on a blocking worker. Join the second reader
// before leaving the scope, including on cancellation or a failed main read.
fn scene_pair<T: Send>(parallel: bool, main: impl FnOnce() -> Option<T>,
    candidate: impl Fn() -> Option<T> + Sync) -> Option<(T, T)> {
    std::thread::scope(|scope| {
        if parallel {
            if let Ok(job) = std::thread::Builder::new().spawn_scoped(scope, &candidate) {
                let a = main();
                let b = job.join().ok().flatten();
                return Some((a?, b?));
            }
        }
        Some((main()?, candidate()?))
    })
}

#[test]
fn op14_scene_pair_preserves_order_and_requires_both_reads() {
    for parallel in [false, true] {
        assert_eq!(scene_pair(parallel, || Some(1), || Some(2)), Some((1, 2)));
        assert_eq!(scene_pair(parallel, || None, || Some(2)), None);
        assert_eq!(scene_pair(parallel, || Some(1), || None), None);
    }
    assert_eq!(scene_pair(false, || None::<u8>, || panic!("unnecessary read")), None);
}

// Scheduling only. A match still needs the complete independent window,
// the normal visual verdict and the subsequent audio/remote checks.
fn early_interior(eligible: bool, votes: usize, accepted: usize, ratio: Option<f64>) -> bool {
    eligible && votes >= 3 && accepted == 0 && ratio.is_none()
}

#[test]
fn op14_early_interior_requires_a_clear_near_miss() {
    assert!(early_interior(true, 3, 0, None));
    assert!(!early_interior(false, 3, 0, None));
    assert!(!early_interior(true, 2, 0, None));
    assert!(!early_interior(true, 3, 1, None));
    assert!(!early_interior(true, 3, 0, Some(25. / 24.)));
}

/// Candidate seconds around an interior main window (`interior_at`) the
/// low-motion probe reads without a remembered offset: `REF_FIRST` plus the
/// 16 s window.
const INTERIOR_REF: (f64, f64) = (REF_FIRST.0, REF_FIRST.1 + 16.0);

/// Where a low-motion opening (titles, a dark or static first shot) is
/// matched instead: a 16 s main window inside the film, at least 30 s away
/// from the live capture (up to `VIS_MAX`) and from the far verification
/// window `remote_picture` reads, so both stay independent evidence.
fn interior_at(p0: f64, live_s: f64, duration: f64) -> Option<f64> {
    interior_spots(p0, live_s, duration).next()
}

fn interior_spots(p0: f64, live_s: f64, duration: f64) -> impl Iterator<Item = f64> {
    let known = duration.is_finite() && duration >= 240.0 && p0.is_finite();
    let remote = if p0 + live_s / 2.0 < duration / 2.0 { duration * 0.88 - 16.0 } else { duration * 0.12 };
    let clear = |at: f64, lo: f64, hi: f64| at + 16.0 + 30.0 <= lo || at >= hi + 30.0;
    [0.40, 0.25, 0.65].into_iter().map(move |f| duration * f).filter(move |&at| {
        known && at >= 30.0 && at + 16.0 + 30.0 <= duration
            && clear(at, p0, p0 + live_s.max(VIS_MAX))
            && clear(at, remote, remote + 16.0)
    })
}

/// The candidate seconds an eager interior match reads around the main
/// window: equal running times leave only a small shift to look for.
const EAGER_REF: (f64, f64) = (-6.0, 22.0);
/// Scenes tried that way: any of them may be dark or still.
const EAGER_SPOTS: usize = 3;

/// A scene that could not be read (a passing 5xx) says nothing about the
/// candidate: it is read once more, after the ones not tried yet.
fn reread_scene(at: f64, answered: bool, queue: &mut VecDeque<f64>, again: &mut Vec<f64>) {
    if !answered && !again.contains(&at) {
        again.push(at);
        queue.push_back(at);
    }
}

#[test]
fn an_unread_scene_is_read_once_more_and_an_answered_one_is_not() {
    let (mut queue, mut again) = (VecDeque::from([2.0, 3.0]), Vec::new());
    reread_scene(1.0, false, &mut queue, &mut again);
    assert_eq!(queue, [2.0, 3.0, 1.0]);
    reread_scene(2.0, true, &mut queue, &mut again);
    reread_scene(1.0, false, &mut queue, &mut again);
    assert_eq!(queue, [2.0, 3.0, 1.0]);
}

/// The playing video's own window at `at`: the shared one, read here if it
/// is not there yet. Blocking (never on a runtime worker).
#[allow(clippy::too_many_arguments)]
fn interior_main(live: &fv::Shared, main: &HttpCtx, at: f64, video: Option<u32>, duration: f64,
    alive: &dyn Fn() -> bool, deadline: Instant) -> Option<Vec<visual::Frame>> {
    let read = || far_frames(main, at, at + 16.0, video, duration, &live.scalers, alive, deadline);
    let kept = tokio::runtime::Handle::current().block_on(
        live.interior_main.get_or_try_init(|| async { read().map(|f| (at, f)).ok_or(()) })).ok()?;
    if kept.0 == at { Some(kept.1.clone()) } else { read() }
}

/// The main half of the interior match does not depend on the candidate:
/// read it as soon as one is being opened, beside its probe.
fn read_interior_ahead(job: &Job) {
    let (Some(video), true) = (job.video, job.seekable) else { return };
    let Some(live) = job.live_capture.lock().ok().and_then(|g| g.clone()) else { return };
    let Some(at) = interior_at(live.p0, 0.0, job.duration) else { return };
    if live.interior_ahead.swap(true, Ordering::SeqCst) { return; }
    let (ms, main, gen, duration, t0) = (job.mpv_state.clone(), job.main.ctx.clone(), job.gen, job.duration, job.t0);
    let end = job.end.min(Instant::now() + Duration::from_secs(20));
    runtime().spawn(async move {
        let live_on = { let live = live.clone(); move || CUR_GEN.load(Ordering::SeqCst) == gen && live.ended().is_none() && Instant::now() < end };
        while !ms.get().is_ok_and(|m| crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Verify)) {
            if !live_on() { return; }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let _ = runtime().spawn_blocking(move || {
            let budget = reference_budget(&ms, gen);
            let t = Instant::now();
            let ok = interior_main(&live, &main, at, Some(video), duration, &|| live_on() && budget(), end).is_some();
            tracing::info!(at, ok, ms = t.elapsed().as_millis() as u64, at_ms = t0.elapsed().as_millis() as u64, "fusion: interior main read ahead");
        }).await;
    });
}

/// One bounded independent picture read of `[a, b]` without seeking or
/// filtering the playing decoder: complete (no lost frame, no overflow),
/// from the requested start (a host may ignore it), at least `VIS_FIRST`
/// long. `want`: the main's video stream and duration must be the playing ones.
#[allow(clippy::too_many_arguments)]
fn far_frames(ctx: &HttpCtx, a: f64, b: f64, want: Option<u32>, duration: f64,
    scalers: &[(&'static str, String)], alive: &dyn Fn() -> bool, deadline: Instant) -> Option<Vec<visual::Frame>> {
    if !alive() { return None; }
    let cap = Mutex::new(Capture::default());
    let stats = fv::read_reference(ctx, &[(a,b)], scalers, &cap, alive, deadline, |_| {}).ok()?;
    if stats.overflow || want.is_some_and(|id| stats.video != Some(id)
        || stats.duration.is_none_or(|d| !d.is_finite() || (d-duration).abs() > 0.1)) { return None; }
    let cap = cap.into_inner().ok()?;
    let frames = cap.frames();
    let period = visual::period(&frames.iter().map(|f| f.pts).collect::<Vec<_>>()).ok()?;
    if cap.lost(period) != 0 { return None; }
    (frames.first()?.pts >= a - 0.01 && frames.first()?.pts <= a + 0.12
        && frames.last()?.pts <= b + 0.1 && frames.last()?.pts - frames.first()?.pts >= VIS_FIRST).then_some(frames)
}

#[allow(clippy::too_many_arguments)]
async fn visual_match_once(vj: &VisualJob, ctx: &HttpCtx, kbps: Option<f64>, deadline: Instant,
    history: &Arc<Mutex<ReferenceHistory>>, after_seek: bool, far: Option<(&HttpCtx, f64)>, fast_scene: bool) -> Result<VisualReport, String> {
    let t0 = Instant::now();
    let gen = vj.gen;
    // Reuse the session's active live capture (started with discovery or kept
    // from a prior candidate). A capture a seek (SmartSkip, user) ended is
    // replaced by a fresh one at the new position: no match spans the jump.
    let existing = vj.live.lock().ok().and_then(|g| g.clone());
    let ended = existing.as_ref().map(|s| s.ended());
    let live = match capture_action(ended.as_ref().map(|o| o.as_deref())) {
        CaptureAction::Reuse => existing.expect("checked"),
        CaptureAction::StartFresh => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let ms = vj.mpv_state.clone();
            let slot = vj.live.clone();
            ui_do(&vj.w, gen, move |_| {
                let live = slot.lock().ok().and_then(|g| g.clone()).filter(|s| s.ended().is_none());
                if tx.is_closed() { return; }
                let result = live.map_or_else(|| fv::start(&ms, gen), Ok);
                if let Ok(s) = &result {
                    if let Ok(mut g) = slot.lock() { *g = Some(s.clone()); }
                }
                let _ = tx.send(result);
            });
            let s = rx.await.map_err(|_| "oturum değişti".to_owned())??;
            if let Some(main) = &vj.main { start_prefill(&s, &vj.mpv_state, main, gen, vj.end); }
            s
        }
    };
    if let Some(main) = &vj.prefix { prefix::start(&live, &vj.mpv_state, main.clone(), gen, vj.end); }
    // A capture started under a thin buffer may not have received any prefill yet.
    if let Some(main) = &vj.main {
        if !live.prefill.load(Ordering::Relaxed) && !buffering(&vj.mpv_state, gen)
            && live.cap.lock().is_ok_and(|c| c.span().is_none_or(|(a,b)| b-a < VIS_FIRST)) {
            start_prefill(&live, &vj.mpv_state, main, gen, vj.end);
        }
    }
    let mut anchor = choose_visual_anchor(live.p0, live.cap.lock().ok().and_then(|c| c.span()));
    let refcap = Arc::new(Mutex::new(Capture::default()));
    // The reader stops with this match (cancel, a new file, done).
    let on = Arc::new(AtomicBool::new(true));
    let _off = StopReference(on.clone());
    let progress = Arc::new(Mutex::new(fv::RefStats::default()));
    // A read still bringing frames may outlast `PER_CAND` (the widened search
    // starts only at `VIS_WIDEN` live seconds), up to the candidate's hard end
    // (`CAND_MAX`), never the whole session: an unmatched candidate must give
    // its analysis slot back. The loop below cuts a read that stalls.
    let hard_end = vj.cand_end().max(deadline);
    let read = |ranges: Vec<(f64, f64)>| {
        let ms = vj.mpv_state.clone();
        let (ctx, cap, on, sc, progress) = (ctx.clone(), refcap.clone(), on.clone(), live.scalers.clone(), progress.clone());
        let history = history.clone();
        runtime().spawn_blocking(move || {
            let budget = reference_budget(&ms, gen);
            let yielded = std::cell::Cell::new(false);
            let alive = || {
                if !on.load(Ordering::SeqCst) || CUR_GEN.load(Ordering::SeqCst) != gen { return false; }
                if ctx.is_http() && !budget() { yielded.set(true); }
                !yielded.get()
            };
            let missing = {
                let mut old = history.lock().map_err(|_| "reference history".to_owned())?;
                if old.scalers != sc {
                    *old = ReferenceHistory { scalers: sc.clone(), ..Default::default() };
                }
                let mut c = cap.lock().map_err(|_| "capture".to_owned())?;
                let added = c.add(old.frames.frames().into_iter().filter(|f|
                    ranges.iter().any(|&(a,b)| f.pts >= a && f.pts <= b)));
                if added > 0 { tracing::info!(added, "fusion: reference reused after seek"); }
                old.missing(ranges)
            };
            if missing.is_empty() { return Ok::<_, String>(fv::RefStats::default()); }
            let stats = fv::read_reference(&ctx, &missing, &sc, &cap, &alive, hard_end, |stats| {
                if let Ok(mut p) = progress.lock() { *p = stats.clone(); }
            });
            if yielded.get() { return Err(REFERENCE_YIELDED.into()); }
            let stats = stats?;
            if !stats.overflow && on.load(Ordering::SeqCst) && CUR_GEN.load(Ordering::SeqCst) == gen {
                if let (Ok(mut old), Ok(c)) = (history.lock(), cap.lock()) {
                    if old.scalers == sc { old.retain(&missing,&c); }
                }
            }
            Ok(stats)
        })
    };
    let at = |base: f64, a: f64, b: f64| ((base + a).max(0.0), (base + b).max(0.0));
    // No reference read starts while the player waits for its network.
    let flowing = || !buffering(&vj.mpv_state, gen);
    let hint = vj.offset_key.and_then(|k| DUB_OFFSETS.lock().ok()?.get(k));
    let mut near = near_window(hint);
    let first_ready = near.1 - REF_EARLY - (VIS_FIRST - visual::QUICK_SPAN);
    // Following a skip the first few seconds often have no distinguishing
    // frames. Continue the same connection instead of reopening two tails.
    if after_seek && hint.is_none() && vj.can_widen { near.1 = VIS_WIDEN; }
    let mut mid = (REF_MID.0, REF_MID.1.max(near.1));
    let mut wait_for_extension = None;
    if let Some(o) = hint {
        tracing::info!(offset = o, "fusion: visual search around the series' remembered offset");
    }
    const REFERENCE_YIELDED: &str = "oynatma bütçesi bekleniyor";
    let mut near_lo = (anchor + near.0).max(0.0);
    let mut reading = flowing().then(|| read(vec![at(anchor, near.0, near.1)]));
    let mut resumed = false;
    let mut stage = 0;
    let mut have_ref = false;
    let mut analysed_ref = 0;
    let mut refs = fv::RefStats::default();
    let mut quick_at = 0;
    let mut verify_rate = false;
    let mut tempo = None;
    let mut original_clock = None;
    let mut retargeted = false;
    let (mut seen, mut grew, mut analysed) = (live.live_frames.load(Ordering::Relaxed), Instant::now(), 0usize);
    // When the reference last brought frames (or a read started).
    let (mut ref_seen, mut ref_grew) = (0usize, Instant::now());
    let mut match_ms = 0u64;
    let mut held_ms = 0u64;
    let mut live_ready_ms = None;
    let mut reference_ready_ms = None;
    let mut outcome = visual::Outcome::Open("görüntü yetersiz");
    let mut why = None;
    let mut best_vote: Option<(f64, f64, f64)> = None;
    // A low-motion opening never locks around p0 (every window under
    // `min_motion`): one independent interior window is matched meanwhile.
    let mut interior: Option<(f64, tokio::task::JoinHandle<Option<visual::Outcome>>)> = None;
    let mut interior_tried = false;
    // Equal running times on one container clock: the interior scene is
    // matched at once, beside the scene playing now. Whichever locks first
    // plays; a miss leaves the wider interior probe below as it was.
    let eager_on = fast_scene && !after_seek && vj.seekable && vj.can_widen && vj.video.is_some();
    let mut eager: VecDeque<f64> = far.filter(|_| eager_on)
        .map(|(_, d)| interior_spots(live.p0, 0.0, d).take(EAGER_SPOTS).collect()).unwrap_or_default();
    let mut reread = Vec::new();
    let scene = |main: &HttpCtx, dur: f64, at: f64, lo: f64, hi: f64, parallel: bool| {
        let (main, cand, live, ms, on, video) = (main.clone(), ctx.clone(), live.clone(), vj.mpv_state.clone(), on.clone(), vj.video);
        runtime().spawn_blocking(move || {
            let t0 = Instant::now();
            let timed = |read: &dyn Fn(&dyn Fn() -> bool) -> Option<Vec<visual::Frame>>| {
                let budget = reference_budget(&ms, gen);
                let alive = || on.load(Ordering::SeqCst) && CUR_GEN.load(Ordering::SeqCst) == gen
                    && Instant::now() < hard_end && budget();
                let t = Instant::now();
                Some((read(&alive)?, t.elapsed().as_millis() as u64))
            };
            let ((main_fr, main_ms), (cand_fr, candidate_ms)) = scene_pair(parallel,
                || timed(&|alive| interior_main(&live, &main, at, video, dur, alive, hard_end)),
                || timed(&|alive| far_frames(&cand, lo.max(0.0), hi, None, dur, &live.scalers, alive, hard_end)))?;
            let total_ms = t0.elapsed().as_millis() as u64;
            tracing::info!(parallel, main_ms, candidate_ms, total_ms, "fusion: interior probe read");
            Some(visual::analyse(&main_fr, &cand_fr, &visual::Params::default()).0)
        })
    };
    let mut still = None;
    let mut last_frame = Instant::now();
    let mut tried_still = false;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if interior.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            let (at, h) = interior.take().expect("checked");
            let r = h.await.ok().flatten();
            if let Some(reason) = live.ended() { return Err(reason); }
            if CUR_GEN.load(Ordering::SeqCst) != gen { return Err("oturum değişti".into()); }
            tracing::info!(at, outcome = ?r, "fusion: interior picture probe");
            if eager_on { reread_scene(at, r.is_some(), &mut eager, &mut reread); }
            if let Some(o @ visual::Outcome::Lock { .. }) = r {
                if !have_ref {
                    if let Ok(p) = progress.lock() { refs = p.clone(); }
                }
                refs.interior_lock = true;
                tempo = None;
                original_clock = None;
                outcome = o;
                break;
            }
        }
        let mut completed = false;
        if reading.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
            match reading.take().expect("checked").await.map_err(|e| e.to_string())? {
                Ok(s) => {
                    refs.frames += s.frames;
                    refs.secs += s.secs;
                    refs.ms += s.ms;
                    refs.overflow |= s.overflow;
                    refs.duration = refs.duration.or(s.duration);
                    refs.avg_bps = refs.avg_bps.or(s.avg_bps);
                    if stage > 0 || near_lo <= (anchor + near.0).max(0.0) + 0.5 {
                        have_ref = true;
                        completed = true;
                    }
                }
                Err(e) if e == REFERENCE_YIELDED && !have_ref && !resumed && Instant::now() < deadline => {
                    resumed = true;
                    tracing::debug!("fusion: first reference yielded to playback");
                }
                Err(e) if have_ref => {
                    why = Some(format!("geniş okuma: {e}"));
                    break;
                }
                Err(e) => return Err(format!("aday görüntüsü: {e}")),
            }
        }
        if let Some(reason) = live.ended() { return Err(reason); }
        if stage == 0 && analysed == 0 {
            if let Some(next) = rebase_backward_anchor(anchor, live.p0, live.cap.lock().ok().and_then(|c| c.span())) {
                anchor = next;
                tracing::info!(anchor, p0 = live.p0, "fusion: visual anchor rebased to backward dump");
                if have_ref && near_lo > (anchor + near.0).max(0.0) + 0.5 {
                    have_ref = false;
                }
            }
        }
        if interior.is_none() && !eager.is_empty() && Instant::now() < deadline && flowing() && vj.mpv_state.get().is_ok_and(|m|
            crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Verify)) {
            if let Some(((main, dur), at)) = far.zip(eager.pop_front()) {
                let (lo, hi) = hint.map_or((at + EAGER_REF.0, at + EAGER_REF.1), |o| (at + o - 4.0, at + o + 20.0));
                tracing::info!(at, lo, hi, at_ms = vj.t0.elapsed().as_millis() as u64, "fusion: eager interior picture start");
                interior = Some((at, scene(main, dur, at, lo, hi, true)));
            }
        }
        let (count, span) = live.cap.lock().map(|c| {
            let (n, sp) = c.window_since(anchor);
            (n, sp.map_or(0.0, |(a, b)| b - a))
        }).unwrap_or_default();
        // Paused or refilling: no frames come, those captured stay; the
        // stall counter waits (the session's deadlines do not). Playback's
        // own frames, not the capture's size: a prefill already holds the
        // PTS playback passes through next (1.2).
        let played = live.live_frames.load(Ordering::Relaxed);
        if played > seen { last_frame = Instant::now(); }
        if played > seen || held(&vj.mpv_state) { (seen, grew) = (played, Instant::now()); }

        // Pausing, or a stalled filter, may leave less than the eight seconds
        // needed even for a quick vote. Reuse the candidate reference and
        // decode a contiguous main window without seeking the player.
        if !tried_still && have_ref && span < VIS_FIRST && vj.seekable && flowing()
            && needs_still_window(span, vj.mpv_state.get().is_ok_and(|m| m.get::<bool>("pause").unwrap_or(false)), last_frame.elapsed())
        {
            tried_still = true;
            if let (Some((main, dur)), Some(video)) = (far, vj.video) {
                let start = anchor.max(0.).min((dur - PREFILL_S).max(0.));
                let limit = deadline.min(Instant::now() + Duration::from_secs(12));
                let frames = live.still_window.get_or_init(|| async {
                    let (ms, src, capture) = (vj.mpv_state.clone(), main.clone(), live.clone());
                    runtime().spawn_blocking(move || {
                        let budget = reference_budget(&ms, gen);
                        let alive = || CUR_GEN.load(Ordering::SeqCst) == gen && capture.ended().is_none()
                            && Instant::now() < limit && budget();
                        far_frames(&src, start, start + PREFILL_S, Some(video), dur, &capture.scalers, &alive, limit)
                    }).await.ok().flatten()
                }).await;
                if let Some(reason) = live.ended() { return Err(reason); }
                if let Some(frames) = frames {
                    tracing::info!(span, frames = frames.len(), "fusion: independent main window");
                    still = Some(frames);
                    grew = Instant::now();
                }
            }
        }
        let (count, span) = still.map_or((count, span), |f| (f.len(), f[f.len()-1].pts - f[0].pts));

        // Compare a growing near reference once it covers the live span and
        // a forward search margin. Later expansion fills both missing sides.
        let partial = progress.lock().map(|p| p.clone()).unwrap_or_default();
        let (ref_count, ref_end) = refcap.lock().map(|c| (c.len(), c.span().map_or(0.0, |(_, b)| b))).unwrap_or_default();
        if ref_count > ref_seen { (ref_seen, ref_grew) = (ref_count, Instant::now()); }
        let progressive = reading.is_some() && stage == 0 && !partial.overflow
            && near_lo <= (anchor + near.0).max(0.0) + 0.5
            && ref_end >= anchor + first_ready;
        let ready = (have_ref && reading.is_none()) || progressive;
        if ready { reference_ready_ms.get_or_insert_with(|| t0.elapsed().as_millis() as u64); }
        if span >= visual::QUICK_SPAN { live_ready_ms.get_or_insert_with(|| t0.elapsed().as_millis() as u64); }
        let quick = span < VIS_FIRST;
        let due = if quick {
            count >= quick_at + 48 || completed
        } else {
            completed || visual_batch_due(count, analysed, deadline.saturating_duration_since(Instant::now())) || ref_count >= analysed_ref + 48
        };
        if ready && span >= visual::QUICK_SPAN && due {
            let fr = still.cloned().unwrap_or_else(|| live.frames_since(anchor));
            if quick { quick_at = fr.len(); } else { analysed = fr.len(); }
            let rf = refcap.lock().map(|c| c.frames()).unwrap_or_default();
            analysed_ref = rf.len();
            let t = Instant::now();
            let ((o, votes, rate), ratio, original) = tokio::task::spawn_blocking(move || {
                let ratio = visual::film_ratio(&fr, &rf);
                // A 24 fps encode can duplicate frames without changing
                // running time. Keep a second hypothesis on the real PTS.
                let original = ratio.filter(|r| (r - 1.).abs() < 0.002)
                    .map(|_| visual::live_match(&fr, &rf).0)
                    .filter(|o| matches!(o, visual::Outcome::Lock { .. }));
                let mut rf = rf;
                if let Some(r) = ratio { visual::on_main_clock(&mut rf, r); }
                (visual::live_match(&fr, &rf), ratio, original)
            }).await.map_err(|e| e.to_string())?;
            if let Some(reason) = live.ended() { return Err(reason); }
            match_ms += t.elapsed().as_millis() as u64;
            // Accepted windows: start, offset, best / runner-up distance, motion.
            let ok: Vec<String> = votes.iter().filter(|v| v.ok).map(|v| format!("{:.0}:{:+.3}/{:.2}/{:.2}/{:.3}", v.start, v.offset, v.s1, v.s2, v.motion)).collect();
            if let Some(b) = votes.iter().filter(|v| v.s1.is_finite()).min_by(|a, b| a.s1.total_cmp(&b.s1)) {
                if best_vote.is_none_or(|(s1, _, _)| b.s1 < s1) {
                    best_vote = Some((b.s1, b.s2, b.motion));
                }
            }
            tracing::info!(span, windows = votes.len(), accepted = %ok.join(" "), outcome = ?o, "fusion: visual votes");
            original_clock = original;
            tempo = ratio;
            if !matches!(o, visual::Outcome::Lock { .. }) {
                if let Some(raw) = original_clock.take() {
                    outcome = raw;
                    tempo = None;
                    verify_rate = true;
                    break;
                }
            }
            verify_rate = rate || tempo.is_some();
            // Late seeks can put the correct PAL window minutes away.
            if let Some(r) = ratio.filter(|r| !retargeted && !progressive && vj.can_widen
                && !matches!(o, visual::Outcome::Lock { .. }) && (anchor * (*r - 1.)).abs() > 4.
                && Instant::now() < deadline && flowing()) {
                retargeted = true;
                reading = Some(read(vec![at(anchor * r, -12., 30.)]));
                continue;
            }
            let done = matches!(o, visual::Outcome::Lock { .. }) || (!quick && !progressive && matches!(o, visual::Outcome::Unsupported(_)));
            let low = !done && votes.len() >= 2 && votes.iter().all(|v| v.motion < visual::Params::default().min_motion);
            let flat = !done && !quick && stage >= 1 && ok.is_empty();
            // A completed near read with no accepted windows can start the
            // independent scene while the live ring continues to grow.
            let early = stage == 0 && have_ref && !after_seek && hint.is_none()
                && !refs.overflow && matches!(o, visual::Outcome::Open(_))
                && early_interior(fast_scene, votes.len(), ok.len(), ratio);
            if ratio.is_none() && (low || flat || early) && !interior_tried && interior.is_none() && vj.seekable && vj.can_widen
                && Instant::now() < deadline && flowing() {
                if let Some(((main, dur), at)) = far.and_then(|(m, d)| Some(((m, d), interior_at(anchor, span, d)?))) {
                    let parallel = fast_scene && vj.video.is_some() && vj.mpv_state.get().is_ok_and(|m|
                        crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Verify));
                    if (low || flat) || parallel {
                        interior_tried = true;
                        let (lo, hi) = hint.map_or((at + INTERIOR_REF.0, at + INTERIOR_REF.1), |o| (at + o - 4.0, at + o + 20.0));
                        tracing::info!(at, lo, hi, parallel, early, stage, at_ms = vj.t0.elapsed().as_millis() as u64, "fusion: interior picture start");
                        interior = Some((at, scene(main, dur, at, lo, hi, parallel)));
                    }
                }
            }
            if !done && !quick { live.undecided.store(true, Ordering::Relaxed); }
            outcome = o;
            if done {
                if progressive {
                    on.store(false, Ordering::SeqCst);
                    // Collect the last published counters, including overflow
                    // observed while matching the snapshot.
                    if let Ok(p) = progress.lock() { refs = p.clone(); }
                }
                break;
            }
        }
        if reading.is_none() {
            ref_grew = Instant::now();
        }
        if reading.is_none() && Instant::now() >= deadline {
            // No new stage past the candidate's deadline.
        } else if reading.is_none() && !flowing() {
            // Deferred: the stage's read starts once playback flows again.
            held_ms += 250;
        } else if reading.is_none() && stage == 0 && !have_ref {
            near_lo = near_lo.min((anchor + near.0).max(0.0));
            reading = Some(read(vec![at(anchor, near.0, near.1)]));
        } else if reading.is_none() && analysed > 0 && !vj.can_widen {
            // Every additional seek would start another full download.
            break;
        } else if reading.is_none() && stage == 0 && analysed > 0 && hint.is_none() {
            // The narrow first read missed: −12…+24 s, the sides it lacks.
            // Low information in the first local window: get fresh main
            // frames before widening to both distant tails. Never extend a
            // network prefill or read the same tail for two candidates.
            if let Some(main) = vj.main.as_ref().filter(|m| !m.is_http() && span < 20.0) {
                if !live.extended.swap(true, Ordering::SeqCst) {
                    // Cover the new frames in the same second pass. Give the
                    // local decoder a bounded lead before fetching both tails.
                    mid.1 = PREFILL_S + VIS_FIRST;
                    wait_for_extension = Some(Instant::now() + Duration::from_secs(1));
                    let (s, ctx, on) = (live.clone(), main.clone(), on.clone());
                    runtime().spawn_blocking(move || {
                        let alive = || on.load(Ordering::SeqCst) && CUR_GEN.load(Ordering::SeqCst) == gen && s.ended().is_none();
                        let _ = fv::read_reference(&ctx, &[(anchor + PREFILL_S, anchor + PREFILL_S + VIS_FIRST)], &s.scalers, &s.cap, &alive, deadline, |_| {});
                    });
                }
            }
            stage = 1;
            reading = Some(read(vec![at(anchor, mid.0, near.0), at(anchor, near.1, mid.1)]));
        } else if reading.is_none() && stage == 1 && span < mid.1 - 0.1
            && wait_for_extension.is_some_and(|until| Instant::now() < until) {
            // Re-match as each batch arrives, without another remote seek.
        } else if reading.is_none() && (stage == 0 || stage == 1) && analysed > 0 {
            let (lo, hi) = if stage == 0 { near } else { mid };
            stage = 2;
            reading = Some(read(vec![at(anchor, REF_FIRST.0.min(lo), lo), at(anchor, hi, REF_FIRST.1.max(hi))]));
        } else if reading.is_none() && stage == 2 && span >= VIS_WIDEN && count <= analysed + 48 {
            stage = 3;
            reading = Some(read(vec![at(anchor, -REF_WIDE, REF_FIRST.0), at(anchor, REF_FIRST.1, REF_WIDE)]));
        } else if reading.is_none() && stage == 3 && span >= VIS_MAX && interior.is_none() {
            break;
        }
        if grew.elapsed() > Duration::from_secs(10) {
            why = Some("oynatma ilerlemiyor".into());
            break;
        }
        // Past the candidate's deadline only a reference read still bringing
        // frames goes on (to the session's end): its evidence is on the way,
        // and its completion is matched above.
        let ref_moving = (reading.is_some() && ref_grew.elapsed() < Duration::from_secs(5)) || interior.is_some();
        if Instant::now() >= deadline && !(ref_moving && Instant::now() < hard_end) {
            why = Some(if reading.is_some() && Instant::now() < hard_end { "referans okuması ilerlemiyor".into() } else { "süre doldu".into() });
            break;
        }
    }

    let wall = t0.elapsed().as_millis() as u64;
    tracing::info!(wall_ms = wall, live_ms = live_ready_ms.unwrap_or(0), reference_ms = reference_ready_ms.unwrap_or(0),
        decision_ms = wall.saturating_sub(live_ready_ms.max(reference_ready_ms).unwrap_or(wall)),
        stage, after_seek, "fusion: picture critical path");
    let (first_pts, live_s, live_lost) = {
        let fr = still.cloned().unwrap_or_else(|| live.frames_since(anchor));
        let mut c = Capture::default();
        c.add(fr.iter().copied());
        let lost = visual::period(&fr.iter().map(|f| f.pts).collect::<Vec<_>>()).map_or(0, |t| c.lost(t));
        let (a, b) = c.span().unwrap_or((anchor, anchor));
        (a, b - a, lost)
    };
    if matches!(outcome, visual::Outcome::Open(_)) {
        if let Some((s1, s2, mot)) = best_vote {
            let stat = format!("en iyi s1={s1:.2}/s2={s2:.2}, hareket={mot:.2}");
            why = Some(match why {
                Some(w) => format!("{w} · {stat}"),
                None => stat,
            });
        }
    }
    refs.verify_rate = verify_rate;
    refs.tempo = tempo;
    refs.original_clock = original_clock;
    Ok(VisualReport { captured: Instant::now(), remote: None, outcome, why, p0: first_pts, live_s, live_lost, net_mb: refs.avg_bps.map(|b| b / 1000.0).or(kbps.filter(|k| *k > 0.0)).filter(|_| ctx.is_http()).map(|k| k * refs.secs / 8000.0), refs, match_ms, wall_ms: t0.elapsed().as_millis() as u64, held_ms })
}

// The reader checks cancellation for each mpv event. Sampling the player's
// demuxer at that rate would itself compete with playback.
fn reference_budget(ms: &MpvState, gen: u64) -> impl Fn() -> bool + '_ {
    let last = std::cell::Cell::new(None::<Instant>);
    move || {
        if last.get().is_some_and(|t| t.elapsed() < Duration::from_millis(250)) { return true; }
        last.set(Some(Instant::now()));
        !starving(ms, gen)
    }
}

// An inaccessible remote range is not a contradiction. A PAL transfer
// changes running time by minutes. Require that independent signal AND
// another disjoint scene on the player's uninterrupted clock.
fn live_duration_matches(main: f64, candidate: f64, offset: f64, rate: f64) -> bool {
    let tolerance = if rate == 1. { 4. } else if (rate - 1.).abs() > 0.03 { 8. } else { return false };
    main >= 300. && candidate > 0. && ((main + offset) * rate - candidate).abs() <= tolerance
}

async fn second_live_picture(vj: &VisualJob, ctx: &HttpCtx, rep: &VisualReport, rate: f64, offset: f64) -> Option<visual::Outcome> {
    // Different colour grades can pass the full matcher but not its
    // eight-second shortcut. In that case require four full votes in
    // each scene and enough motion for the normal 8 s windows.
    let strict = matches!(rep.outcome, visual::Outcome::Lock { windows, s1, margin, .. }
        if windows >= 3 && s1 <= 0.12 && margin >= 0.25);
    if !strict && !matches!(rep.outcome, visual::Outcome::Lock { windows, span, s1, margin, .. }
        if windows >= 4 && span >= 6. && s1 <= 0.20 && margin >= 0.16) { return None; }
    let need = if strict { 12. } else { 18. };
    let live = vj.live.lock().ok()?.clone()?;
    let deadline = vj.cand_end();
    // An accelerated interior lock leaves more of the low-evidence opening
    // in the ring. Allow two full observation windows before sampling again,
    // only if the candidate still has time to capture and read that scene.
    let normal = (rep.live_s + 1.).max(20.);
    let later = normal.max(2. * VIS_FIRST);
    let room = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
    let mut start = rep.p0 + normal;
    if rep.refs.interior_lock && !strict && later > normal {
        let end = live.cap.lock().ok()?.window_since(rep.p0).1?.1;
        if room >= (rep.p0 + later + need - end).max(0.) + 5. {
            start = rep.p0 + later;
        }
    }
    let gen = vj.gen;
    let frames = loop {
        if live.ended().is_some() || CUR_GEN.load(Ordering::SeqCst) != gen
            || Instant::now() + Duration::from_secs(3) >= deadline { return None; }
        if live.cap.lock().ok()?.window_since(start).1.is_some_and(|(a,b)| b-a >= need) {
            break live.frames_since(start);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let pos = frames.first()?.pts;
    let frames: Vec<_> = frames.into_iter().take_while(|f| f.pts <= pos + need + 4.).collect();
    let last = frames.last()?.pts;
    let ms = vj.mpv_state.clone();
    let ctx = ctx.clone();
    let on = Arc::new(AtomicBool::new(true));
    let _off = StopReference(on.clone());
    tokio::task::spawn_blocking(move || {
        let budget = reference_budget(&ms, gen);
        let alive = || on.load(Ordering::SeqCst) && CUR_GEN.load(Ordering::SeqCst) == gen
            && live.ended().is_none() && Instant::now() < deadline && budget();
        let mut cand = far_frames(&ctx, (pos + offset - 4.) * rate, (last + offset + 4.) * rate,
            None, 0., &live.scalers, &alive, deadline)?;
        if !alive() || visual::film_ratio(&frames, &cand).unwrap_or(1.) != rate { return None; }
        visual::on_main_clock(&mut cand, rate);
        let result = visual::live_match(&frames, &cand).0;
        tracing::info!(pos, ?result, "fusion: live confirmation");
        match result {
            visual::Outcome::Lock { windows, span, s1, margin, .. }
                if (strict && windows >= 3 && s1 <= 0.12 && margin >= 0.25)
                    || (windows >= 4 && span >= 6. && s1 <= 0.20 && margin >= 0.16) => Some(result),
            _ => None,
        }
    }).await.ok().flatten()
}

#[test]
fn live_confirmation_requires_matching_runtime() {
    let rate = 25. * 1001. / 24000.;
    assert!(live_duration_matches(3434.198, 3432.47, -1.023, 1.));
    assert!(!live_duration_matches(3434.198, 3425., -1.023, 1.));
    assert!(live_duration_matches(3291., 3433., 0., rate));
    assert!(!live_duration_matches(3291., 3291., 0., rate));
    assert!(!live_duration_matches(3291., 0., 0., rate));
    assert!(!live_duration_matches(3291., 3294., 0., 1.001));
}

/// The playing video's far scenes by position (ms), decoded once per search:
/// 16 s of a 4K remux is ~100 MB, and every candidate's far check (and each
/// clock tried for one candidate) asks for the same ones.
#[derive(Default)]
struct FarMain(Mutex<HashMap<i64, Arc<tokio::sync::OnceCell<Arc<Vec<visual::Frame>>>>>>);

impl FarMain {
    /// The scene at `pos`, read by the first asker while others wait (until
    /// `deadline`). A failed read is not kept: the next asker reads again.
    /// Blocking (never on a runtime worker).
    fn get(&self, pos: f64, deadline: Instant, read: impl FnOnce() -> Option<Vec<visual::Frame>>) -> Option<Arc<Vec<visual::Frame>>> {
        let cell = self.0.lock().ok()?.entry((pos * 1000.0).round() as i64).or_default().clone();
        tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout_at(deadline.into(), cell.get_or_try_init(|| async { read().map(Arc::new).ok_or(()) })).await.ok()?.ok().cloned()
        })
    }
}

/// One bounded independent sample, without seeking or filtering the playing
/// decoder. Use the same matcher and the same per-source HTTP contexts.
#[allow(clippy::too_many_arguments)]
async fn remote_picture(vj: &VisualJob, main: &HttpCtx, cand: &HttpCtx, p0: f64, live_s: f64, duration: f64, offset: f64, tempo: Option<f64>, deadline: Instant) -> Option<visual::Outcome> {
    let at = if p0 + live_s / 2.0 < duration / 2.0 { duration * 0.88 - 16.0 } else { duration * 0.12 };
    let gap = (at - (p0 + live_s)).max(p0 - (at + 16.0));
    if gap < REMOTE.max(0.4 * duration) || at + offset < 4.0 || Instant::now() >= deadline { return None; }
    // Some demuxers do not advertise seeking even when the HTTP object
    // permits it. Never open a far reader on that assumption alone.
    if !vj.seekable {
        let player = vj.mpv_state.get().ok()?;
        let size = player.get_num::<i64>("file-size",0);
        let start = Instant::now();
        let admitted = || CUR_GEN.load(Ordering::SeqCst) == vj.gen
            && crate::bridge::playback::may_read(player, crate::bridge::playback::Helper::Verify);
        let allowed = admitted() && !sync::hls_master_candidate(main)
            && tokio::time::timeout_at(deadline.into(), async {
                // If mpv has no size, require two independent, exact 206
                // responses with the same total before attempting a far seek.
                let total = if size > 0 { size as u64 } else {
                    let Some((n, _)) = crate::services::stream_caps::fusion_version(main).await else { return false };
                    n
                };
                admitted() && crate::services::stream_caps::fusion_tail_range(main, total).await
            }).await.unwrap_or(false);
        tracing::info!(allowed, known_size = size > 0, ms = start.elapsed().as_millis() as u64,
            "fusion: independent range proof");
        if !allowed {return None;}
    }
    let (main, cand, gen, video) = (main.clone(), cand.clone(), vj.gen, vj.video);
    // The live scalers, as every other reference read (1.3); none if no capture ran.
    let scalers = vj.live.lock().ok().and_then(|g| g.as_ref().map(|s| s.scalers.clone())).unwrap_or_default();
    let on = Arc::new(AtomicBool::new(true));
    let _off = StopReference(on.clone());
    let (ms, far_main) = (vj.mpv_state.clone(), vj.far_main.clone());
    tokio::task::spawn_blocking(move || {
        let budget = reference_budget(&ms, gen);
        let alive = || budget() && on.load(Ordering::SeqCst) && CUR_GEN.load(Ordering::SeqCst) == gen && Instant::now() < deadline;
        let read = |ctx: &HttpCtx, a, b, want: Option<u32>| far_frames(ctx, a, b, want, duration, &scalers, &alive, deadline);
        let probe = |pos: f64| -> Option<visual::Outcome> {
            let main_fr = far_main.get(pos, deadline, || read(&main, pos, pos + 16.0, video))?;
            let rate = tempo.unwrap_or(1.);
            let mut cand_fr = read(&cand, (pos + offset - 4.0)*rate, (pos + offset + 20.0)*rate, None)?;
            if let Some(r) = tempo {
                if visual::film_ratio(&main_fr, &cand_fr) != Some(r) { return None; }
                visual::on_main_clock(&mut cand_fr, r);
            }
            let (outcome, votes) = visual::analyse(&main_fr, &cand_fr, &visual::Params::default());
            tracing::info!(pos, main = main_fr.len(), cand = cand_fr.len(), votes = votes.len(), ?outcome, "fusion: far picture");
            Some(outcome)
        };
        // A failed read (`None`: slow or cut far read, dark frames) is no
        // answer either: the next place is tried as for an open one.
        let mut answer = probe(at);
        // 88% of a TV episode often lands in dark outro/end credits, and one
        // still scene decides nothing: ask at 70%, then 55% (30% and 45% when
        // watching late) before leaving the lock unconfirmed.
        for share in [0.70, 0.55] {
            if answer.as_ref().is_some_and(|a| !matches!(a, visual::Outcome::Open(_)))
                || !alive() || Instant::now() + Duration::from_secs(3) >= deadline { break; }
            let alt = if p0 + live_s / 2.0 < duration / 2.0 { duration * share - 16.0 } else { duration * (1.0 - share) };
            let alt_gap = (alt - (p0 + live_s)).max(p0 - (alt + 16.0));
            if alt_gap < REMOTE.max(0.4 * duration) || alt + offset < 4.0 { break; }
            answer = probe(alt).or(answer);
        }
        answer
    }).await.ok().flatten()
}

/// The picture's local answer, before the audio has had its say: playable on
/// the user's word, never by itself.
fn post_local(vj: &VisualJob, v: Verdict, note: String, remote: Result<(), &str>, audio: &str) {
    let row = vj.row;
    let offset = match v {
        Verdict::Visual { offset, .. } => offset,
        _ => return,
    };
    // Only what really runs is said to run.
    let mut state = match remote {
        Ok(()) => "uzak doğrulama sürüyor".to_owned(),
        Err(why) => format!("uzak doğrulama yok: {why}"),
    };
    if !audio.is_empty() { state = format!("{state} · {audio}"); }
    ui_do(&vj.w, vj.gen, move |ui| {
        S.with(|s| {
            if let Some(r) = s.borrow_mut().rows.get_mut(row).filter(|r| r.verdict.is_none()) {
                r.verdict = Some(v);
                r.pending = true;
                r.note = format!("{note} · {state}");
            }
        });
        show(ui, PREPARING, format!("Görüntü eşleşti (ofset {offset:+.3} s) · {state} · elle uygulanabilir"));
    });
}

/// The outcome a clean same-speed local lock plays with before any far
/// check: every gate passed (`muxed`, references within budget, one frame
/// rate, no tempo) and `reconcile` keeps it automatic. `None`: it waits.
fn provisional(base: &Outcome, rep: &VisualReport, muxed: bool, duration: f64, note: &str) -> Option<Outcome> {
    if !(muxed && base.auto && !rep.refs.overflow && !rep.refs.verify_rate && rep.refs.tempo.is_none()
        && matches!(rep.outcome, visual::Outcome::Lock { .. }))
    {
        return None;
    }
    let mut e = base.clone();
    e.note = note.into();
    reconcile(&mut e, rep, muxed, duration);
    (e.auto && matches!(e.verdict, Verdict::Verified { .. } | Verdict::Visual { .. })).then_some(e)
}

/// A local picture lock well above the acceptance bar: several windows,
/// a clearly small best distance and a wide gap to the runner-up.
fn strong_lock(rep: &VisualReport) -> bool {
    matches!(rep.outcome, visual::Outcome::Lock { windows, s1, margin, .. } if windows >= 3 && s1 <= 0.12 && margin >= 0.25)
        && matches!(rep.remote, Some(visual::Outcome::Lock { .. }))
}

/// How long the visual match runs alone before the audio reads join it.
const VISUAL_ALONE: Duration = Duration::from_secs(8);

/// A lock that plays without the audio scan: two or more agreeing windows
/// (the matcher's own s1/margin/conflict gates already passed), one
/// container's timeline, references read within their budget, and no far
/// window that failed to confirm it.
fn clean_lock(rep: &VisualReport, muxed: bool) -> bool {
    matches!(rep.outcome, visual::Outcome::Lock { windows, .. } if windows >= 2)
        && muxed
        && !rep.refs.overflow
        && rep.remote.as_ref().is_some_and(|r| matches!(r, visual::Outcome::Lock { .. }))
}

/// How far a sound anchor may sit from the picture's speed-corrected map.
const SPEED_AGREE: f64 = 0.150;

/// Whether the picture's speed and offset may play by themselves when no
/// same-speed dub does: a standard conversion of an identified Turkish track,
/// no far picture elsewhere, and the sound's anchors on the same map (one
/// stray is no repeatable contradiction, as everywhere here).
fn speed_proven(o: &Outcome, rep: &VisualReport, rate: f64, offset: f64) -> bool {
    let far = match &rep.remote {
        Some(visual::Outcome::Lock { offset: v, .. }) => (v - offset).abs() <= VIS_AGREE,
        Some(visual::Outcome::Unsupported(_)) => false,
        _ => true,
    };
    let stray = o.anchors.iter().filter(|(t, delta)| ((t + delta) / rate - t - offset).abs() > SPEED_AGREE).count();
    o.identified && far && !rep.refs.overflow && fu::standard_speed(rate)
        && o.pick.as_ref().is_some_and(|p| (1..=8).contains(&p.channels))
        && stray <= 1 && (stray == 0 || o.anchors.len() > 2)
}

/// The picture's lock against the audio's result. The audio speaks for the
/// dub's own timeline; agreeing anchors away from the live window are the
/// independent check that the candidate's picture and its Turkish audio share it.
fn reconcile(o: &mut Outcome, rep: &VisualReport, muxed: bool, duration: f64) {
    o.speed_ready = false;
    o.note = format!("{} · {}", rep.note(), o.note);
    let remote_offset = match &rep.remote {
        Some(visual::Outcome::Lock { offset, .. }) => Some(*offset),
        _ => None,
    };
    // A drifting or unreadable picture (other frame rate/speed) is not proof
    // of another cut: never auto, the audio's verdict stands. A local lock
    // with an unsupported far window still runs the conflict checks below.
    if matches!(rep.outcome, visual::Outcome::Unsupported(_)) || matches!(rep.remote, Some(visual::Outcome::Unsupported(_))) {
        o.auto = false;
        o.note.push_str(" · FPS/hız farkı · elle onay");
    }
    let visual::Outcome::Lock { offset, windows, span, .. } = rep.outcome else { return };
    // The audio heard another speed and the picture measured it with its
    // offset: still never automatic, but playable by hand (speed corrected).
    if let (Verdict::Tempo { rate: heard, .. }, Some(rate)) = (&o.verdict, rep.refs.tempo) {
        o.speed_ready = (heard - rate).abs() <= fu::SPEED_TOLERANCE && speed_proven(o, rep, rate, offset);
        o.auto = false;
        o.cache_key = None;
        o.tempo = Some(rate);
        o.verdict = Verdict::Tempo { rate, offset: Some(offset) };
        o.note.push_str(&format!(" · ses ve görüntü hız farkı buldu (×{rate:.6}) · {}", if o.speed_ready { "aynı hızda dublaj yoksa kullanılır" } else { "elle uygulanabilir" }));
        return;
    }
    let off = |v: f64| (v - offset).abs() > VIS_AGREE;
    if matches!(o.verdict, Verdict::Tempo { .. } | Verdict::OtherEdit) && rep.refs.tempo.is_none()
        && o.anchors.iter().any(|(_, v)| !off(*v)) && o.anchors.iter().filter(|(_, v)| off(*v)).count() <= 1
    {
        // One stray audio match bent the audio's own fit: judged below
        // against the picture's offset, like any single outlier.
        o.verdict = Verdict::Inconclusive;
        o.note.push_str(" · ses noktaları görüntü ofsetine göre değerlendirildi");
    }
    if contradiction(&o.verdict) { o.auto = false; return; }
    if let Some(rate) = rep.refs.tempo {
        // Both independent picture measurements are in corrected seconds.
        // Never reuse a fixed-delay cache entry for rate-adjusted media.
        o.cache_key = None;
        if muxed && !rep.refs.overflow && remote_offset.is_some_and(|v| (v-offset).abs() <= VIS_AGREE)
            && o.pick.as_ref().is_some_and(|p| (1..=8).contains(&p.channels))
            && o.anchors.iter().all(|(t, delta)| ((t + delta) / rate - t - offset).abs() <= VIS_AGREE)
        {
            o.tempo = Some(rate);
            o.verdict = Verdict::Verified { offset, matched: 2, max_error: (remote_offset.unwrap() - offset).abs() };
            o.note.push_str(&format!(" · iki sahnede doğrulandı · ses hızı ×{rate:.6}"));
        } else {
            // Rate and local offset are measured; only the far proof is
            // missing: never automatic, the user may play it speed-corrected.
            // Audio anchors on the picture's map are the sound's own measure.
            o.speed_ready = !o.anchors.is_empty() && speed_proven(o, rep, rate, offset);
            o.auto = false;
            o.tempo = Some(rate);
            o.verdict = Verdict::Tempo { rate, offset: Some(offset) };
            o.note.push_str(" · hız farkı uzakta doğrulanamadı · elle uygulanabilir");
        }
        return;
    }
    let conflicting = o.anchors.iter().filter(|(_, v)| (v - offset).abs() > VIS_AGREE).count();
    let agreeing = o.anchors.iter().filter(|(_, v)| (v - offset).abs() <= VIS_AGREE).count();
    let verdict_conflict = matches!(o.verdict, Verdict::Verified { offset: v, .. } | Verdict::Weak { offset: v, .. } if (v - offset).abs() > VIS_AGREE);
    let remote_conflict = remote_offset.is_some_and(|v| (v - offset).abs() > VIS_AGREE);
    let remote_agree = remote_offset.is_some_and(|v| (v - offset).abs() <= VIS_AGREE);
    if conflicting >= 2 || verdict_conflict || remote_conflict {
        o.auto = false;
        o.verdict = Verdict::OtherEdit;
        o.note.push_str(" · zaman noktaları çelişiyor");
        return;
    }
    // One disagreeing anchor is not a repeatable contradiction (another cut
    // needs two, or a far picture locked elsewhere), but it is not agreement
    // either: never auto and never promoted to Verified by this function.
    if conflicting == 1 {
        o.auto = false;
        if (strong_lock(rep) || windows >= 3) && (agreeing >= 2 || remote_agree) {
            if !o.verdict.verified() {
                o.verdict = Verdict::Visual { offset, windows, span };
                o.local = Some(LocalWindow { first: rep.p0, last: rep.p0 + rep.live_s, captured: rep.captured });
            }
            o.note.push_str(" · 1 aykırı ses noktası yok sayıldı · elle onay");
        } else {
            o.verdict = Verdict::Inconclusive;
            o.note.push_str(" · tek aykırı ses noktası · elle onay");
        }
        return;
    }
    if o.verdict.verified() { return }
    let remote_audio: Vec<_> = o.anchors.iter().filter(|(t,_)| *t < rep.p0 - REMOTE || *t > rep.p0 + rep.live_s + REMOTE).collect();
    let (first, last) = remote_audio.iter().fold((rep.p0, rep.p0 + rep.live_s), |(lo, hi), a| (lo.min(a.0), hi.max(a.0)));
    let independent_audio = last - first >= 0.4 * duration
        && remote_audio.iter().any(|a| remote_audio.iter().any(|b| (a.0-b.0).abs() >= REMOTE));
    // Even a single remote audio match is useful when the picture,
    // the audio and the end of the programme independently agree.
    // A 24/23.976 transfer or a short clip cannot use this shortcut.
    let corroborated = muxed && o.auto && !rep.refs.verify_rate && !rep.refs.overflow
        && rep.live_lost == 0 && duration >= 1200.
        && rep.refs.duration.is_some_and(|d| (duration + offset - d).abs() <= 0.25)
        && matches!(rep.outcome, visual::Outcome::Lock { windows, s1, margin, .. }
            if windows >= 4 && s1 <= 0.20 && margin >= 0.15)
        && remote_audio.iter().any(|(t, v)| {
            (*t < rep.p0 - 600. || *t > rep.p0 + rep.live_s + 600.) && (*v - offset).abs() <= 0.04
        });
    if muxed && remote_offset.is_some() || independent_audio || corroborated {
        let error = remote_offset.into_iter().chain(o.anchors.iter().map(|a| a.1)).map(|v| (v-offset).abs()).fold(0.0, f64::max);
        o.verdict = Verdict::Verified { offset, matched: 1 + remote_audio.len() + usize::from(muxed && remote_offset.is_some()), max_error: error };
        if corroborated && remote_offset.is_none() && !independent_audio {
            o.cache_key = None;
            o.note.push_str(" · görüntü, uzak ses ve süre doğrulandı");
        } else if rep.refs.second_live {
            o.cache_key = None;
            o.note.push_str(" · ikinci canlı sahne ve süre doğrulandı");
        } else {
            o.note.push_str(if muxed && remote_offset.is_some() { " · uzak görüntü eşleşti" } else { " · uzak ses noktaları doğruladı" });
        }
    } else {
        o.verdict = Verdict::Visual { offset, windows, span };
        // A clean same-speed local visual lock with all language/timeline gates
        // passed and zero contradictions plays automatically (unverified,
        // uncached); rate-mismatch locks still require distant confirmation.
        o.auto &= muxed && !rep.refs.overflow && !rep.refs.verify_rate;
        o.local = Some(LocalWindow { first: rep.p0, last: rep.p0 + rep.live_s, captured: rep.captured });
        if rep.refs.verify_rate { o.note.push_str(" · kare hızı farkı, uzak teyit gerekli"); }
        else if o.auto { o.note.push_str(" · yerel görsel kilit ile uygulandı"); }
        else { o.note.push_str(" · uzak eşleşme doğrulanamadı · elle onay"); }
    }
}

// ────────────────────────────────── Playback ──────────────────────────────────

/// Keep the persistence check even when the clock advances immediately. A slow
/// audio device may need longer, but a selected aid alone is never success.
///
/// Time the player holds (paused, waiting for its cache, seeking: an external
/// HTTP track that was just selected must fill its own cache first) does not
/// count against the check; a hard cap still ends it.
/// `manual`: the user's own choice is kept while mpv keeps it selected (the
/// clock may not move yet: paused, slow host); only a dropped track fails.
const WATCH_TICK: Duration = Duration::from_millis(50);
/// Unheld playback time after which the dub must be heard.
const WATCH_ACTIVE: Duration = Duration::from_secs(5);
/// Wall-clock cap, holds included.
const WATCH_CAP: Duration = Duration::from_secs(30);

/// See the note above `WATCH_TICK`.
#[allow(clippy::too_many_arguments)]
fn watch_audio_held(ms: Arc<MpvState>, gen: u64, ticket: u64, aid: i64, since: Instant,
    prev: Option<f64>, advanced: bool, held_for: Duration, manual: bool, finish: impl FnOnce(bool) + 'static) {
    slint::Timer::single_shot(WATCH_TICK, move || {
        if CUR_GEN.load(Ordering::SeqCst) != gen { return; }
        let Some(((start, stages), turkish)) = S.with(|s| {
            let s = s.borrow();
            let a = s.applied.as_ref().filter(|a| a.ticket == ticket && a.on)?;
            Some((s.timing.clone()?, s.rows.get(a.row)?.cand.lang.named_turkish()))
        }) else { return };
        let Ok(m) = ms.get() else { return };
        let selected = m.get::<i64>("aid").ok() == Some(aid);
        let hold = held(&ms) || m.get::<bool>("seeking").unwrap_or(false);
        let held_for = if hold { held_for + WATCH_TICK } else { held_for };
        let active = since.elapsed().saturating_sub(held_for);
        let pts = m.get::<f64>("audio-pts").ok().filter(|p| selected && p.is_finite() && !hold);
        let moving = prev.zip(pts).is_some_and(|(p, q)| q > p + 0.005 && q - p < 0.5);
        if !advanced && moving {
            Stages::mark(&stages.played, start);
            if turkish { crate::bridge::catalog::playback_stage("fusion_audio_advancing"); }
            tracing::info!(ms = start.elapsed().as_millis() as u64, "fusion: audio clock advancing");
        }
        if turkish && advanced && moving && since.elapsed() >= VERIFY_AFTER
            && m.get_property_string("audio-params/format").is_ok_and(|f| !f.is_empty()) {
            crate::bridge::catalog::playback_stage("fusion_audio_persistent");
        }
        let advanced = selected && (advanced || moving);
        let done = if manual {
            // Kept while selected; a dropped track shows within ~3 s.
            since.elapsed() >= VERIFY_AFTER && (advanced || !selected || since.elapsed() >= Duration::from_secs(3))
        } else {
            (active >= VERIFY_AFTER && (advanced || !selected)) || active >= WATCH_ACTIVE || since.elapsed() >= WATCH_CAP
        };
        if done {
            let ok = if manual { selected } else { advanced };
            tracing::info!(at_ms = start.elapsed().as_millis() as u64, selected, advanced, manual,
                held_ms = held_for.as_millis() as u64, "fusion: persistent selection");
            finish(ok);
        } else {
            watch_audio_held(ms, gen, ticket, aid, since, pts, advanced, held_for, manual, finish);
        }
    });
}

/// Merge `extension_picky=0` into an existing mpv `demuxer-lavf-o` string
/// without duplicating it.
fn with_lax_hls_opt(prev: &str) -> String {
    if prev.trim().is_empty() {
        "extension_picky=0".to_owned()
    } else if prev.contains("extension_picky=") {
        prev.to_owned()
    } else {
        format!("{prev},extension_picky=0")
    }
}

fn log_moved(mpv: &MpvPlayer, w: Option<LocalWindow>, when: &str) {
    tracing::info!(when, first = w.map(|w| w.first), last = w.map(|w| w.last), age_ms = w.map(|w| w.captured.elapsed().as_millis() as u64),
        pos = mpv.get::<f64>("time-pos").ok(), seeking = mpv.get::<bool>("seeking").ok(), aid = mpv.get::<i64>("aid").ok(),
        "fusion: switch refused, playback is not where the match was made");
}

/// Add row `row` to mpv as an external track (off the UI thread: mpv opens it),
/// keep exactly the stream that was analysed, switch to it with its delay,
/// then check it is really playing.
/// `report` hears `true` once the dub is heard playing; dropped (any
/// failure, a newer switch, a new file) it reads as `false`.
fn apply(ui: &MainWindow, mpv_state: &Arc<MpvState>, row: usize, local: Option<LocalWindow>, report: Option<tokio::sync::oneshot::Sender<bool>>) {
    // The user's own click never ends silently: every refusal is shown.
    let manual = report.is_none();
    let Ok(mpv) = mpv_state.get() else {
        if manual { show(ui, MANUAL, "Oynatıcı hazır değil · dublaj eklenemedi".into()); }
        return;
    };
    let Some((main, raw_ctx, found, pick, n_audio, tagged, tempo)) = S.with(|s| {
        let s = s.borrow();
        let r = s.rows.get(row).filter(|r| r.can_apply())?;
        Some((s.main.clone()?, r.cand.ctx.clone(), r.offset(), r.pick.clone(), r.n_audio, (r.cand.lang.turkish(), r.auto), r.tempo))
    }) else {
        if manual {
            let why = S.with(|s| s.borrow().rows.get(row).map(|r| match &r.cand.isolation {
                Err(e) => e.text().to_owned(),
                Ok(_) if r.pick.is_none() => "Adayın ses izi belirlenemedi · dublaj eklenemedi".to_owned(),
                Ok(_) => "Aday artık uygulanamıyor · aramayı yenileyin".to_owned(),
            }));
            show(ui, MANUAL, why.unwrap_or_else(|| "Aday listesi değişti · aramayı yenileyin".to_owned()).into());
        }
        return;
    };
    let offset = found.unwrap_or(0.0);
    let (raw_ctx, pick, n_audio) = if let Some(rate) = tempo {
        let Some(track) = pick else {
            return show(ui, MANUAL, "Adayın ses izi belirlenemedi · ses hızı düzeltilemedi".into());
        };
        let clock = fu::loopback::Tempo {
            rate, seconds: mpv.get_num::<f64>("duration", 0.) + offset,
            index: track.index, channels: track.channels,
        };
        let Some(local) = fu::loopback::register_with(&main, &raw_ctx, Some(clock)) else {
            return show(ui, MANUAL, "Ses hızı düzeltilemedi".into());
        };
        (local, None, 1)
    } else { (raw_ctx, pick, n_audio) };
    let lax_hls = sync::lax_hls(&raw_ctx);
    let opaque_hls = lax_hls && !sync::hls_master_candidate(&raw_ctx);
    let Some(ctx) = play_ctx(&main, raw_ctx) else {
        return show(ui, MANUAL, "Yerel köprü açılamadı · dublaj eklenemedi".into());
    };
    // Checked again right here: the context mpv will send is the one checked.
    if let Err(e) = fu::isolation(&main, &ctx) {
        return show(ui, MANUAL, e.text().into());
    }
    if local.is_some_and(|w| !w.still_near(mpv)) {
        log_moved(mpv, local, "before adding");
        return show(ui, MANUAL, "Konum değişti · yerel eşleşmeyi yeniden denetle".into());
    }
    if ADDING.swap(true, Ordering::SeqCst) {
        if manual { show(ui, MANUAL, "Önceki dublaj ekleme işlemi sürüyor · yeniden deneyin".into()); }
        return;
    }
    if S.with(|s| s.borrow().applied.is_some()) {
        original(ui, mpv_state);
    }
    let gen = CUR_GEN.load(Ordering::SeqCst);
    let orig = mpv.get::<i64>("aid").ok();
    let ticket = APPLY_TICKET.fetch_add(1, Ordering::SeqCst) + 1;
    let before = TracksService::get_all(mpv);
    show(ui, PREPARING, "Dublaj ekleniyor".into());
    let (w, mpv_arc, ms) = (ui.as_weak(), mpv.clone(), mpv_state.clone());
    runtime().spawn_blocking(move || {
        struct Adding;
        impl Drop for Adding {
            fn drop(&mut self) { ADDING.store(false, Ordering::SeqCst); }
        }
        let adding = Adding;
        let current = || CUR_GEN.load(Ordering::SeqCst) == gen && mpv_arc.get_property_string("path").is_ok_and(|p| main.matches_path(&p));
        if !current() {
            // "Dublaj ekleniyor" must not stay on screen for a source that left.
            let _ = slint::invoke_from_event_loop(move || {
                drop(adding);
                if let Some(ui) = w.upgrade().filter(|_| manual && CUR_GEN.load(Ordering::SeqCst) == gen) {
                    show(&ui, MANUAL, "Oynatılan kaynak değişti · dublaj eklenmedi".into());
                }
            });
            return;
        }
        let t = Instant::now();
        // `auto`: added, not selected; the current track keeps playing until the
        // switch. No language is given: mpv keeps the file's own tags (a title
        // or tag given here would go to every stream of a multi-stream file).
        // The dub's own title only with the language and the track proven;
        // a `tr` tag the gates did not single out keeps the file's label.
        let title = match tagged {
            (true, true) => Some(TRACK_TITLE),
            (true, false) => None,
            (false, _) => Some(UNTAGGED_TITLE),
        };
        // Masked HLS dubs (`.jpg`/`.png` segments or opaque playlist URLs) need
        // the same `extension_picky=0` relaxation that probe and RefReader use;
        // restored right after `audio-add` opens the external demuxer.
        struct RestoreLavf {
            mpv: Arc<MpvPlayer>,
            lavf_o: Option<String>,
            lavf_fmt: Option<String>,
        }
        impl Drop for RestoreLavf {
            fn drop(&mut self) {
                if let Some(prev) = &self.lavf_o {
                    let _ = self.mpv.set::<&str>("demuxer-lavf-o", prev);
                }
                if let Some(prev) = &self.lavf_fmt {
                    let _ = self.mpv.set::<&str>("demuxer-lavf-format", prev);
                }
            }
        }
        let _restore_lavf = if lax_hls {
            let prev_o = mpv_arc.get_property_string("demuxer-lavf-o").ok().unwrap_or_default();
            let _ = mpv_arc.set::<&str>("demuxer-lavf-o", &with_lax_hls_opt(&prev_o));
            let prev_fmt = if opaque_hls {
                let p = mpv_arc.get_property_string("demuxer-lavf-format").ok().unwrap_or_default();
                let _ = mpv_arc.set::<&str>("demuxer-lavf-format", "hls");
                Some(p)
            } else {
                None
            };
            Some(RestoreLavf { mpv: mpv_arc.clone(), lavf_o: Some(prev_o), lavf_fmt: prev_fmt })
        } else {
            None
        };
        let added = match title.filter(|_| n_audio <= 1) {
            Some(title) => mpv_arc.command(&["audio-add", &ctx.url, "auto", title]),
            None => mpv_arc.command(&["audio-add", &ctx.url, "auto"]),
        };
        drop(_restore_lavf);
        if let Err(e) = &added {
            // `MpvError` carries the redacted command (`error::redact_command`).
            tracing::warn!(error = %e, manual, "fusion: audio-add failed");
        }
        // New external tracks of this very file (mpv reports the path it was given).
        let mut new = Vec::new();
        for t in TracksService::get_all(&mpv_arc) {
            if !t.external || !ctx.matches_path(&t.external_filename) || before.iter().any(|old| old.id == t.id && old.track_type == t.track_type) { continue; }
            match t.track_type.as_str() {
                "audio" => new.push(t),
                // audio-add also imports the container's picture and subtitles.
                "video" | "sub" => { let _ = mpv_arc.command(&[&format!("{}-remove", t.track_type), &t.id.to_string()]); }
                _ => {}
            }
        }
        let aid = added.is_ok().then(|| fu::match_track(&new, pick.as_ref(), n_audio)).flatten();
        // Only the analysed stream stays.
        for t in new.iter().filter(|t| Some(t.id) != aid) {
            mpv_arc.command(&["audio-remove", &t.id.to_string()]).log_err("fusion: audio-remove extra");
        }
        tracing::info!(ms = t.elapsed().as_millis() as u64, added = new.len(), matched = aid.is_some(), manual, "fusion: apply timing");
        let _ = slint::invoke_from_event_loop(move || {
            drop(adding);
            let Some(ui) = w.upgrade() else { return };
            refresh_rows(&ui);
            let ui = &ui;
            let Ok(mpv) = ms.get() else { return };
            if CUR_GEN.load(Ordering::SeqCst) != gen || !mpv.get_property_string("path").is_ok_and(|p| main.matches_path(&p)) {
                if let Some(id) = aid {
                    if TracksService::get_all(mpv).iter().any(|t| t.track_type == "audio" && t.id == id && t.external && ctx.matches_path(&t.external_filename)) {
                        let _ = mpv.command(&["audio-remove", &id.to_string()]);
                    }
                }
                return;
            }
            let Some(aid) = aid else {
                let text = if added.is_err() { "Dublaj açılamadı · özgün ses sürüyor" } else { "Analiz edilen ses izi güvenle bulunamadı · özgün ses sürüyor" };
                return show(ui, MANUAL, text.into());
            };
            // A contradiction that arrived while the track was being added.
            // A speed difference is none for a track added speed-corrected.
            if !manual && S.with(|s| s.borrow().rows.get(row).is_some_and(|r| r.verdict.as_ref().is_some_and(contradiction)
                && !(tempo.is_some() && r.tempo == tempo && r.speed_fallback()))) {
                let _ = mpv.command(&["audio-remove", &aid.to_string()]);
                return show(ui, MANUAL, "Ses analizi çelişki buldu · özgün ses sürüyor".into());
            }
            if local.is_some_and(|w| !w.still_near(mpv)) || (mpv.get::<i64>("aid").ok() != orig && mpv.get::<i64>("aid").ok() != Some(aid)) {
                log_moved(mpv, local, "after adding");
                let _ = mpv.command(&["audio-remove", &aid.to_string()]);
                return show(ui, MANUAL, "Konum veya ses seçimi değişti · aday elle uygulanabilir".into());
            }
            // Delay first, then aid (see the module notes).
            if !set_fusion(mpv, fu::delay_for_offset(offset)) {
                let _ = mpv.command(&["audio-remove", &aid.to_string()]);
                return show(ui, MANUAL, "Gecikme ayarlanamadı · özgün ses sürüyor".into());
            }
            S.with(|s| s.borrow_mut().applied = Some(Applied { row, aid, orig, ticket, offset, on: true, manual }));
            ORIG_AID.store(orig.unwrap_or(-1), Ordering::SeqCst);
            if TracksService::select_audio(mpv, aid).is_err() {
                original(ui, &ms);
                return show(ui, MANUAL, "İz seçilemedi · özgün sese dönüldü".into());
            }
            let cancelled = S.with(|s| {
                let mut s = s.borrow_mut();
                let winner = s.applied.as_ref().map(|a| a.row);
                winner.map_or(0, |w| mark_winner_applied(&mut s.rows, w))
            });
            ui.global::<Shell>().set_fu_active(true);
            refresh_panel(ui, &ms);
            if cancelled > 0 {
                refresh_rows(ui);
            }
            show(ui, PREPARING, "Senkron doğrulanıyor".into());
            let automatic = report.is_some();
            if automatic {
                crate::bridge::catalog::playback_stage("fusion_aid_selected");
                S.with(|s| if let Some((start, stages)) = &s.borrow().timing {
                    Stages::mark(&stages.selected, *start);
                });
            }
            let (w, monitor) = (ui.as_weak(), ms.clone());
            let finish = move |clock: bool| {
                if CUR_GEN.load(Ordering::SeqCst) != gen || !S.with(|s| s.borrow().applied.as_ref().is_some_and(|a| a.ticket == ticket && a.on)) { return; }
                let (Some(ui), Ok(mpv)) = (w.upgrade(), ms.get()) else { return };
                // The user's own choice stays while mpv keeps the track selected:
                // its format may still be opening (slow host, paused player).
                let playing = clock && mpv.get::<i64>("aid").ok() == Some(aid)
                    && (!automatic || mpv.get_property_string("audio-params/format").is_ok_and(|f| !f.is_empty()));
                if playing {
                    S.with(|s| {
                        let s = s.borrow();
                        if let Some(r) = s.applied.as_ref().filter(|a| !a.manual).and_then(|a| s.rows.get(a.row)) {
                            if let (Some(key), Some(v)) = (r.cache_key, r.verdict.as_ref().filter(|v| v.verified() && r.auto)) {
                                let d = mpv.get::<f64>("duration").ok();
                                cache_put(key, s.main.as_ref().zip(d).map(|(main, d)| cache_key(main, &r.cand.ctx, d)), v.clone());
                            }
                        }
                    });
                    playing_status(&ui);
                    if let Some(tx) = report { let _ = tx.send(true); }
                } else {
                    original(&ui, &ms);
                    show(&ui, MANUAL, "Dublaj çalınamadı · özgün sese dönüldü".into());
                }
                refresh_panel(&ui, &ms);
            };
            watch_audio_held(monitor, gen, ticket, aid, Instant::now(), None, false, Duration::ZERO, !automatic, finish);
        });
    });
}

/// The user's click while a cancelled add is still identifying its tracks
/// (`ADDING`): wait for it to clear instead of dropping the click.
fn apply_when_free(w: Weak<MainWindow>, ms: Arc<MpvState>, row: usize, gen: u64, tries: u32) {
    if gen != CUR_GEN.load(Ordering::SeqCst) { return; }
    let Some(ui) = w.upgrade() else { return };
    if !ADDING.load(Ordering::SeqCst) {
        return apply(&ui, &ms, row, None, None);
    }
    if tries >= 100 {
        return show(&ui, MANUAL, "Önceki dublaj ekleme işlemi bitmedi · yeniden deneyin".into());
    }
    if tries == 0 { show(&ui, PREPARING, "Dublaj ekleniyor".into()); }
    slint::Timer::single_shot(Duration::from_millis(100), move || apply_when_free(w, ms, row, gen, tries + 1));
}

/// "Özgün sese dön": delay first, then the original track; the dub is removed.
fn original(ui: &MainWindow, mpv_state: &Arc<MpvState>) {
    ORIG_AID.store(-1, Ordering::SeqCst);
    let Some(a) = S.with(|s| s.borrow_mut().applied.take()) else { return };
    if let Ok(mpv) = mpv_state.get() { detach(mpv, a); }
    ui.global::<Shell>().set_fu_active(false);
    show(ui, IDLE, "Özgün ses".into());
    refresh_panel(ui, mpv_state);
}

fn detach(mpv: &MpvPlayer, a: Applied) {
    set_fusion(mpv, 0.0);
    if a.on {
        mpv.set::<&str>("aid", &a.orig.map_or_else(|| "no".into(), |id| id.to_string())).log_err("fusion: original aid");
    }
    // mpv may already have dropped the track on a decoder error.
    let _ = mpv.command(&["audio-remove", &a.aid.to_string()]);
}

/// The user's offset correction while the dub plays (small steps settle in ~1 s).
fn nudge(ui: &MainWindow, mpv_state: &Arc<MpvState>, by: f64) {
    let Ok(mpv) = mpv_state.get() else { return };
    let on = S.with(|s| {
        let mut s = s.borrow_mut();
        let a = s.applied.as_mut()?;
        a.offset += by;
        a.manual = true;
        let (row, on, offset) = (a.row, a.on, a.offset);
        if let Some(key) = s.rows.get_mut(row).and_then(|r| r.cache_key.take()) {
            if let Ok(mut cache) = CACHE.lock() {
                if let Some(m) = cache.as_mut() { m.remove(&key); }
            }
        }
        Some((on, offset))
    });
    if let Some((true, offset)) = on {
        set_fusion(mpv, fu::delay_for_offset(offset));
        playing_status(ui);
    } else { refresh_rows(ui); }
}

fn cancel(ui: &MainWindow) {
    fv::stop("iptal");
    let task = S.with(|s| s.borrow_mut().task.take());
    if task.is_some() || ADDING.load(Ordering::SeqCst) {
        CUR_GEN.fetch_add(1, Ordering::SeqCst);
        if let Some(t) = task { t.abort(); }
        S.with(|s| {
            for r in s.borrow_mut().rows.iter_mut().filter(|r| r.verdict.is_none()) {
                r.note = "İptal edildi".into();
            }
        });
        show(ui, IDLE, "İptal edildi".into());
    }
    if stop_pending() > 0 { refresh_rows(ui); }
}

/// Mark other in-flight or queued rows as cancelled once a winner is applied.
/// Rows with a settled verdict or a non-active note are left untouched.
fn cancel_unfinished_rows(rows: &mut [Row], winner: Option<usize>) -> usize {
    let mut changed = 0;
    for (i, r) in rows.iter_mut().enumerate() {
        if winner == Some(i) || r.verdict.is_some() {
            continue;
        }
        if r.note.contains("Analiz ediliyor") || r.note == "Sırada" {
            r.note = "İptal edildi".into();
            changed += 1;
        }
    }
    changed
}

/// Immediately cancel other active/queued rows when `winner` is applied
/// (including early provisional apply), before `run` finishes.
fn mark_winner_applied(rows: &mut [Row], winner: usize) -> usize {
    cancel_unfinished_rows(rows, Some(winner))
}

/// Checks that no longer run (cancel, the user's own choice) are not shown
/// as running: their "… sürüyor" parts go, the provisional verdict stays.
fn stop_pending() -> usize {
    S.with(|s| {
        let mut n = 0;
        for r in s.borrow_mut().rows.iter_mut().filter(|r| r.pending) {
            r.pending = false;
            let kept: Vec<&str> = r.note.split(" · ").filter(|p| !p.contains("sürüyor")).collect();
            r.note = format!("{} · doğrulama durduruldu", kept.join(" · "));
            n += 1;
        }
        n
    })
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    APP.with(|a| *a.borrow_mut() = Some(app_state.clone()));
    let sh = ui.global::<Shell>();
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_find(move || if let Some(ui) = w.upgrade() { find(&ui, &ms) });
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_local(move || if let Some(ui) = w.upgrade() { dub_next::clear(); pick_local(&ui, &ms) });
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_apply(move |i| {
        let Some(ui) = w.upgrade() else { return };
        dub_next::clear();
        // The user's choice ends the search: its buffered windows would be gone
        // anyway (an external track plays) and it must not replace the choice.
        cancel(&ui);
        if let Ok(i) = usize::try_from(i) {
            apply_when_free(ui.as_weak(), ms.clone(), i, CUR_GEN.load(Ordering::SeqCst), 0);
        }
    });
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_original(move || if let Some(ui) = w.upgrade() { dub_next::clear(); cancel(&ui); original(&ui, &ms); });
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_nudge(move |by| if let Some(ui) = w.upgrade() { nudge(&ui, &ms, f64::from(by)) });
    let (w, ms) = (ui.as_weak(), mpv_state.clone());
    sh.on_fu_cancel(move || if let Some(ui) = w.upgrade() {
        dub_next::clear();
        let verifying = S.with(|s| s.borrow().applied.as_ref().is_some_and(|a| a.on && !a.manual));
        cancel(&ui);
        if verifying { original(&ui, &ms); }
    });
}

/// Mode B found no differing dialogue (no `Matched` window) yet read something
/// (not all failed): mode A runs on the same, already held windows.
fn mid_fallback<T>(w: &[(T, Window)]) -> bool {
    !w.iter().any(|(_, w)| matches!(w, Window::Matched { .. })) && w.iter().any(|(_, w)| !matches!(w, Window::Failed(_)))
}

fn should_try_mid(side: &sync::Analysis, duration: f64) -> bool {
    if side.far_same_audio() { return false; }
    let verdict = side.verdict(duration).0;
    verdict != Verdict::SameAudio && (mid_fallback(&side.windows)
        || (verdict == Verdict::Inconclusive && (1..=2).contains(&side.differs()) && side.same() == 0))
}

/// Merge Side (mode B) analysis with an optional Mid (mode A) fallback.
/// Far SameAudio short-circuits immediately; weaker Side SameAudio evidence
/// (single window or near-only) downgrades Mid Verified/Weak to `Verdict::Weak`
/// (never Verified, never SameAudio, provisional false).
fn merge_side_mid(
    side: sync::Analysis,
    mid: Option<sync::Analysis>,
    duration: f64,
) -> (sync::Analysis, (Verdict, bool)) {
    let side_verdict = side.verdict(duration);
    if side_verdict.0 == Verdict::SameAudio || side.far_same_audio() {
        return (side, (Verdict::SameAudio, false));
    }
    let Some(mid) = mid else {
        return (side, side_verdict);
    };
    let mid_verdict = mid.verdict(duration);
    if side.differs() > 0 {
        // A second pass must independently verify the offset and explain
        // every stereo anchor. Never turn a failed retry into a negative result.
        let agrees = matches!(mid_verdict.0, Verdict::Verified { offset, .. }
            if side.windows.iter().all(|(_, w)| match w {
                Window::Matched { anchor, rate, .. } => *rate == 1.0 &&
                    (anchor.target - anchor.source - offset).abs() <= VIS_AGREE,
                _ => true,
            }));
        if !agrees { return (side, side_verdict); }
    }
    if side.same() > 0 {
        if let Verdict::Verified { offset, matched, .. } | Verdict::Weak { offset, matched } = mid_verdict.0 {
            return (mid, (Verdict::Weak { offset, matched }, false));
        }
    }
    (mid, mid_verdict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mid_runs_with_single_same_audio_window() {
        let same = Window::SameAudio { anchor: media_timeline::Anchor { source: 5.0, target: 5.0 } };
        assert!(mid_fallback(&[(0.0, same.clone())]));
        assert!(mid_fallback(&[(0.0, same), (1.0, Window::Failed("x".into()))]));
        assert!(!mid_fallback(&[(0.0, Window::Failed("x".into()))]));
        let m = Window::Matched { anchor: media_timeline::Anchor { source: 5.0, target: 5.0 }, peak: 0.5, margin: 2.0, rate: 1.0, mid: 0.1 };
        assert!(!mid_fallback(&[(0.0, m)]));
    }

    /// A strong local picture lock and an audio result that only had some
    /// windows match (no offset disagreeing): the lock stays. A far anchor at
    /// another offset still rolls it back (another cut).
    #[test]
    fn inconclusive_audio_does_not_undo_a_visual_lock() {
        let d = 2400.0;
        let lock = visual::Outcome::Lock { offset: 2.5, windows: 5, span: 12.0, s1: 0.08, margin: 0.4 };
        let rep = VisualReport { outcome: lock, remote: None, captured: Instant::now(), why: None, p0: 300.0, live_s: 14.0, live_lost: 0, refs: fv::RefStats::default(), net_mb: None, match_ms: 0, wall_ms: 0, held_ms: 0 };
        let audio = Verdict::of(&fu::Plan::Insufficient, (0, 1), 1, 4, d);
        assert_eq!(audio, Verdict::Inconclusive);
        let o = |anchors: Vec<(f64, f64)>| Outcome { pick: None, n_audio: 1, lang: Lang::Unknown, audio_only: false, verdict: audio.clone(), note: String::new(), auto: true, anchors, local: None, identified: true, speed_ready: false, tempo: None, cache_key: None, gates: String::new() };
        let mut agree = o(vec![(1500.0, 2.51)]);
        reconcile(&mut agree, &rep, true, d);
        assert!(matches!(agree.verdict, Verdict::Visual { offset, .. } if (offset - 2.5).abs() < 1e-9), "{:?}", agree.verdict);
        assert!(agree.auto && !agree.verdict.verified(), "clean same-speed visual lock plays automatically without promoting to Verified");
        let mut timed = VisualReport { outcome: rep.outcome.clone(), refs: fv::RefStats::default(), remote: None, why: None, ..rep };
        timed.refs.duration = Some(d + 2.52);
        let mut supported = o(vec![(1500., 2.51)]);
        reconcile(&mut supported, &timed, true, d);
        assert!(supported.auto && supported.verdict.verified());
        for (at, length, rate_check) in [(700., d + 2.52, false), (1500., d + 3., false), (1500., d + 2.52, true)] {
            timed.refs.duration = Some(length);
            timed.refs.verify_rate = rate_check;
            let mut blocked = o(vec![(at, 2.51)]);
            reconcile(&mut blocked, &timed, true, d);
            assert!(!blocked.verdict.verified());
            if rate_check { assert!(!blocked.auto); }
        }
        let mut other = o(vec![(1500.0, 9.0)]);
        reconcile(&mut other, &rep, true, d);
        assert_eq!(other.verdict, Verdict::Inconclusive, "a single outlier without corroboration is inconclusive, never auto");
        assert!(!other.auto);
        let mut two_bad = o(vec![(1200.0, 9.0), (1500.0, 9.5)]);
        reconcile(&mut two_bad, &rep, true, d);
        assert_eq!(two_bad.verdict, Verdict::OtherEdit, "two disagreeing anchors still indicate another cut");
        assert!(!two_bad.auto);
        // Confirmed far away by the picture: strong enough to stop the audio scan.
        let far = VisualReport { remote: Some(visual::Outcome::Lock { offset: 2.5, windows: 3, span: 6.0, s1: 0.1, margin: 0.3 }), ..rep };
        assert!(strong_lock(&far));
    }

    /// A clean lock skips the audio scan only with every gate: two windows,
    /// one container, references in budget, no far window disagreeing.
    #[test]
    fn clean_lock_needs_every_gate() {
        let lock = |windows| visual::Outcome::Lock { offset: 2.5, windows, span: 6.0, s1: 0.1, margin: 0.3 };
        let rep = |windows| VisualReport { outcome: lock(windows), remote: None, captured: Instant::now(), why: None, p0: 300.0, live_s: 12.0, live_lost: 0, refs: fv::RefStats::default(), net_mb: None, match_ms: 0, wall_ms: 0, held_ms: 0 };
        assert!(!clean_lock(&rep(2), true));
        assert!(!clean_lock(&rep(1), true), "one window");
        assert!(!clean_lock(&rep(2), false), "no common timeline");
        let mut over = rep(3);
        let mut film = rep(3);
        film.refs.verify_rate = true;
        assert!(!clean_lock(&film, true));
        over.refs.overflow = true;
        assert!(!clean_lock(&over, true), "references over budget");
        assert!(!clean_lock(&VisualReport { remote: Some(visual::Outcome::Open("x")), ..rep(3) }, true), "far window unconfirmed");
        assert!(clean_lock(&VisualReport { remote: Some(lock(2)), ..rep(3) }, true));
        assert!(!clean_lock(&VisualReport { outcome: visual::Outcome::Open("x"), ..rep(3) }, true));
    }

    /// First reference stage is the narrow −3…+16 s (19 s) read; the audio
    /// joins only after the visual had `VISUAL_ALONE` to finish it.
    #[test]
    fn first_reference_stage_is_narrow() {
        assert_eq!(near_window(None), (-3.0, 16.0));
        assert!(REF_MID.0 < REF_NEAR.0 && REF_MID.1 > REF_NEAR.1 && REF_FIRST.0 < REF_MID.0 && REF_FIRST.1 > REF_MID.1);
        assert_eq!(VISUAL_ALONE, Duration::from_secs(8));
    }

    #[test]
    fn provider_names_differing_in_case_are_one_provider() {
        assert!(!can_race("Dizilife", "https://a/x", "DiziLife", "https://b/x", Duration::ZERO, false));
        assert!(!can_race("A", "https://a/x/", "B", "https://a/x", Duration::ZERO, false));
        assert!(can_race("A", "https://a/x", "B", "https://b/x", Duration::ZERO, false));
    }

    /// The race keeps the first success and drops the slower candidate;
    /// failures of both end it with `Some(false)`, a stop with `None`.
    #[test]
    fn race_two_first_clean_lock_wins_and_cancels_the_other() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let t = Instant::now();
            let slow = async { tokio::time::sleep(Duration::from_secs(30)).await; Some(true) };
            let fast = async { tokio::time::sleep(Duration::from_millis(20)).await; Some(true) };
            assert_eq!(race_two(slow, fast).await, Some(true));
            assert!(t.elapsed() < Duration::from_secs(5), "the slow one was cancelled");
            let fail = async { Some(false) };
            let late = async { tokio::time::sleep(Duration::from_millis(20)).await; Some(true) };
            assert_eq!(race_two(fail, late).await, Some(true), "an early failure does not end the race");
            assert_eq!(race_two(async { Some(false) }, async { Some(false) }).await, Some(false));
            assert_eq!(race_two(async { None }, async { Some(false) }).await, None);
        });
    }

    /// A remembered offset for a (series, dub provider) narrows the first
    /// reference reads to it ±6 s; the cache is a bounded LRU.
    #[test]
    fn dub_offset_cache_narrows_the_reference_window() {
        assert_eq!(near_window(None), REF_NEAR);
        let (lo, hi) = near_window(Some(3.0));
        assert_eq!((lo, hi), (3.0 - HINT_SPAN, 3.0 + HINT_SPAN + VIS_FIRST));
        let (lo, hi) = near_window(Some(42.0));
        assert!(lo > REF_NEAR.1 && hi - VIS_FIRST - lo == 2.0 * HINT_SPAN, "a far offset is read first, ±6 s around it");
        let k = offset_key(Some("s\u{1f}x"), "DubA").unwrap();
        assert_ne!(Some(k), offset_key(Some("s\u{1f}x"), "DubB"), "per dub provider");
        assert_eq!(offset_key(None, "DubA"), None, "films keep no hint");
        let mut c = DubOffsetCache::new();
        c.put(k, 3.0);
        assert_eq!(c.get(k), Some(3.0));
        c.put(k, 4.0);
        assert_eq!(c.get(k), Some(4.0), "latest offset wins");
        for i in 0..2 * DubOffsetCache::MAX as u64 {
            c.put(i + 1_000_000, 0.0);
            if i == 10 {
                assert_eq!(c.get(k), Some(4.0), "a read keeps it recent");
            }
        }
        assert_eq!(c.get(k), None, "evicted after the bound");
        assert!(c.entries.len() <= DubOffsetCache::MAX);
        assert_eq!(k, 0x8014_3d33_3a4e_f600, "other devices and versions make the same key");
    }

    #[test]
    fn synced_offsets_do_not_replace_newer_ones() {
        let (a, b, c) = ("00000000000000a1".to_owned(), "00000000000000b2".to_owned(), "00000000000000c3".to_owned());
        let before = offsets();
        DUB_OFFSETS.lock().unwrap().put(0xa1, 1.5);
        // `a` was learned here after the sync began; `c` cannot be true.
        learn_offsets([(&a, 9000), (&b, -2250), (&c, 90_000_000)].into_iter(), &before);
        let now = offsets();
        assert_eq!((now.get(&a), now.get(&b), now.get(&c)), (Some(&1500), Some(&-2250), None));
    }

    #[test]
    fn cache_key_is_the_media_version() {
        let c = |u: &str| HttpCtx::from_pairs(u, [], None);
        let main = c("https://v.example/e1.m3u8?token=a");
        let dub = c("https://a.example/e1.m4a?sig=1");
        let k = cache_key(&main, &dub, 2700.04);
        assert_eq!(k, cache_key(&main, &c("https://a.example/e1.m4a?sig=1#t=3"), 2700.0));
        assert_ne!(k, cache_key(&main, &c("https://a.example/e1.m4a?sig=1&lang=en"), 2700.0), "another rendition");
        assert_ne!(k, cache_key(&main, &c("https://a.example/e2.m4a"), 2700.0), "another episode");
        assert_ne!(k, cache_key(&main, &dub, 2650.0), "another cut");
    }

    #[test]
    fn op106_empty_and_overlapping_ranges_are_not_reopened() {
        let h = ReferenceHistory::default();
        assert_eq!(h.missing(vec![(0.,0.), (4.,12.), (10.,20.)]), [(4.,20.)]);
    }

    #[test]
    fn b21_last_vote_before_deadline() {
        // Live SmartSkip sample grew from 27.61 to 29.53 s at ~24 fps.
        assert!(!visual_batch_due(708, 662, Duration::from_secs(1)));
        assert!(visual_batch_due(708, 662, Duration::from_millis(100)));
        assert!(visual_batch_due(708, 662, Duration::ZERO));
        assert!(!visual_batch_due(708, 708, Duration::ZERO));
    }

    #[test]
    fn b21_seek_only_reads_uncovered_ranges() {
        let mut h = ReferenceHistory::default();
        let mut cap = Capture::default();
        cap.add((0..=400).map(|i| visual::Frame{pts:i as f64/25., f:[0;12], g:None}));
        h.retain(&[(0.,16.)],&cap);
        assert_eq!(h.missing(vec![(10.,24.),(100.,118.)]),[(16.,24.),(100.,118.)]);
        assert!(h.missing(vec![(1.,15.)]).is_empty());
        let mut bad = ReferenceHistory::default();
        bad.retain(&[(0.,24.)],&cap);
        assert!(bad.spans.is_empty());
    }

    #[test]
    fn visual_anchor_keeps_short_capture_and_slices_long_reused_capture() {
        assert_eq!(choose_visual_anchor(100.0, None), 100.0);
        assert_eq!(choose_visual_anchor(100.0, Some((100.0, 114.0))), 100.0);
        assert_eq!(choose_visual_anchor(100.0, Some((100.0, 120.0))), 100.0);
        // Long reused capture across candidates: anchor shifts to freshest 16 s window.
        assert_eq!(choose_visual_anchor(100.0, Some((100.0, 138.0))), 122.0);
    }

    #[test]
    fn prefill_budget_local_always_http_bounded() {
        const H: f64 = 3600.0;
        assert!(prefill_budget(false, false, false, None, 0.0));
        // 4 GB / h (≈ 9 Mbit/s): 18 s ≈ 20 MB, inside the budget.
        assert!(prefill_budget(true, true, false, Some(4.0e9), H));
        // 40 GB / h remux: 200 MB per 18 s, live only.
        assert!(!prefill_budget(true, true, false, Some(40.0e9), H));
        // HLS (no size), unseekable, stalled host or unknown duration: live only.
        assert!(!prefill_budget(true, true, false, None, H));
        assert!(!prefill_budget(true, false, false, Some(1.0e9), H));
        assert!(!prefill_budget(true, true, true, Some(1.0e9), H));
        assert!(!prefill_budget(true, true, false, Some(1.0e9), 0.0));
    }

    #[test]
    fn capture_reuse_restarts_after_seek_and_lock_stop() {
        assert_eq!(capture_action(None), CaptureAction::StartFresh);
        assert_eq!(capture_action(Some(None)), CaptureAction::Reuse);
        // A seek (SmartSkip) ends the capture; the next match starts a new one past the jump.
        assert_eq!(capture_action(Some(Some("atlama"))), CaptureAction::StartFresh);
        assert_eq!(capture_action(Some(Some("görsel analiz bitti"))), CaptureAction::StartFresh);
    }

    #[tokio::test]
    async fn op1011f_stuck_handoff_allows_one_alternative() {
        let calls = AtomicU64::new(0);
        let search = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(true)
        };
        let alternatives = tokio::sync::Notify::new();
        let main = HttpCtx::from_lines("https://main.invalid/", &[], None);
        let flight = |mode: &str| dub_next::Flight::fixture(4, crate::bridge::catalog::DubLink {
            provider: "winner".into(), title: String::new(),
            ctx: HttpCtx::from_lines("https://dub.invalid/", &[], None),
            label: None, track: false,
        }, main.clone(), mode.into());
        let ready = async { flight("").receive(&alternatives).await.is_some() };
        assert_eq!(prepared_or_search(ready, search(), &alternatives).await, Some(true));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let expired = async { flight("D").receive(&alternatives).await.is_some() };
        assert_eq!(prepared_or_search(expired, search(), &alternatives).await, Some(true));
        assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
        let flight = dub_next::Flight::blocked();
        let prepared = async { flight.receive(&alternatives).await.is_some() };
        let result = tokio::time::timeout(Duration::from_secs(1), prepared_or_search(prepared, search(), &alternatives)).await;
        assert_eq!(result.ok(), Some(Some(true)));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn op1011f_late_candidate_starts_before_first_is_released() {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let (started, wait) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        let search = tokio::spawn(async move {
            tx.send(1).await.unwrap();
            wait.await.unwrap();
            tx.send(2).await.unwrap();
        });
        let slots = tokio::sync::Semaphore::new(2);
        let ms = AtomicU64::new(0);
        let run = consume_discovered(rx, search.abort_handle(), Instant::now() + SESSION, &ms,
            DISCOVERY_GRACE, |_| (1, false, 2), |_, _, _| true, |id| {
                let signal = started.take();
                let slots = &slots;
                async move {
                    let _permit = slots.try_acquire().unwrap();
                    if id == 1 {
                        signal.unwrap().send(()).unwrap();
                        std::future::pending::<()>().await;
                    }
                    assert_eq!(slots.available_permits(), 0);
                    Some(true)
                }
            });
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), run).await.ok(), Some(true));
        assert_eq!(slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn op1011f_closed_channel_same_host_and_stop_drain_only_active_peer() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        for item in [("a", "https://one.invalid/a"), ("b", "https://one.invalid/b"),
                     ("c", "https://two.invalid/c"), ("d", "https://three.invalid/d")] {
            tx.try_send(item).unwrap();
        }
        drop(tx);
        let producer = tokio::spawn(std::future::pending::<()>());
        let mut starts = Vec::new();
        let ms = AtomicU64::new(0);
        let won = consume_discovered(rx, producer.abort_handle(), Instant::now() + SESSION, &ms,
            DISCOVERY_GRACE, |_| (1, false, 2), |a, b, elapsed| can_race(a.0, a.1, b.0, b.1, elapsed, false), |(name, _)| {
                starts.push(name);
                async move {
                    if name == "a" { return None; }
                    tokio::task::yield_now().await;
                    Some(true)
                }
            }).await;
        assert!(won);
        assert_eq!(starts, ["a", "c"]);
        assert!(producer.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn op1011f_cancellation_releases_both_slots_and_producer() {
        let (tx, rx) = tokio::sync::mpsc::channel(3);
        for id in 0..3 { tx.try_send(id).unwrap(); }
        let producer = tokio::spawn(async move { tx.closed().await; std::future::pending::<()>().await });
        let slots = tokio::sync::Semaphore::new(2);
        let ms = AtomicU64::new(0);
        let started = tokio::sync::Notify::new();
        {
            let run = consume_discovered(rx, producer.abort_handle(), Instant::now() + SESSION, &ms,
                DISCOVERY_GRACE, |_| (1, false, 2), |_, _, _| true, |_| async {
                    let _slot = slots.try_acquire().unwrap();
                    if slots.available_permits() == 0 { started.notify_one(); }
                    std::future::pending().await
                });
            tokio::pin!(run);
            tokio::select! {
                _ = &mut run => panic!("both candidates are pending"),
                _ = started.notified() => assert_eq!(slots.available_permits(), 0),
                _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("second slot never used"),
            }
        }
        assert_eq!(slots.available_permits(), 2);
        assert!(producer.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn op1011f_discovery_obeys_buffer_and_session_budget() {
        let reads = sync::Reads::default();
        assert!(!discovery_allowed(&reads, Instant::now()).await);
        reads.starved.store(true, Ordering::Relaxed);
        assert!(!discovery_allowed(&reads, Instant::now() + SESSION).await);
        reads.starved.store(false, Ordering::Relaxed);
        reads.defer_while(Arc::new(|| true));
        assert!(!discovery_allowed(&reads, Instant::now() + Duration::from_millis(5)).await);
        assert_eq!(reads.cost().spawns, 0);
    }

    #[test]
    fn unknown_language_waits_only_grace_and_better_tier_still_goes_first() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            // A slow provider keeps discovery open for 5 s; the unknown-language
            // stream is read after the 300 ms grace, not after discovery.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let search = tokio::spawn(async move {
                let _ = tx.send(("unk", 3u8)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let (dms, tried) = (AtomicU64::new(0), Mutex::new(Vec::new()));
            let t = Instant::now();
            let ok = consume_discovered(rx, search.abort_handle(), Instant::now() + Duration::from_secs(10), &dms, Duration::from_millis(300), |(_, t)| (*t, false, 2), |_, _, _| false, |(name, _)| {
                tried.lock().unwrap().push((name, t.elapsed()));
                async { Some(true) }
            }).await;
            assert!(ok);
            let tried = tried.into_inner().unwrap();
            assert_eq!(tried[0].0, "unk");
            assert!(tried[0].1 >= Duration::from_millis(250) && tried[0].1 < Duration::from_secs(2), "{:?}", tried[0].1);

            // A Turkish stream found inside the grace goes before the unknown one;
            // a stalled host goes last within its tier.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let search = tokio::spawn(async move {
                let _ = tx.send(("unk", 3u8)).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = tx.send(("tr-stalled", 1u8)).await;
                let _ = tx.send(("tr", 1u8)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let order = Mutex::new(Vec::new());
            let ok = consume_discovered(rx, search.abort_handle(), Instant::now() + Duration::from_secs(10), &dms, Duration::from_millis(300), |(n, t)| (*t, *n == "tr-stalled", 2), |_, _, _| false, |(name, _)| {
                order.lock().unwrap().push(name);
                async move { Some(name == "unk") }
            }).await;
            assert!(ok);
            assert_eq!(order.into_inner().unwrap(), vec!["tr", "tr-stalled", "unk"]);
        });
    }

    #[test]
    fn provider_history_orders_found_dubs_of_one_tier() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dms = AtomicU64::new(0);
            // An always-failing provider found first waits the grace; a proven
            // one found inside it goes first, an untried one next.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let search = tokio::spawn(async move {
                let _ = tx.send(("DiziLife", 3u8)).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = tx.send(("Untried", 2u8)).await;
                let _ = tx.send(("RecTV", 0u8)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let order = Mutex::new(Vec::new());
            let ok = consume_discovered(rx, search.abort_handle(), Instant::now() + Duration::from_secs(10), &dms, Duration::from_millis(300), |(_, p)| (1, false, *p), |_, _, _| false, |(name, _)| {
                order.lock().unwrap().push(name);
                async move { Some(name == "DiziLife") }
            }).await;
            assert!(ok);
            assert_eq!(order.into_inner().unwrap(), vec!["RecTV", "Untried", "DiziLife"]);
            // Never ruled out: alone, the failing provider still runs.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let search = tokio::spawn(async move {
                let _ = tx.send(("DiziBol", 3u8)).await;
            });
            let ok = consume_discovered(rx, search.abort_handle(), Instant::now() + Duration::from_secs(5), &dms, Duration::from_millis(100), |(_, p)| (1, false, *p), |_, _, _| false, |_| async { Some(true) }).await;
            assert!(ok);
        });
    }

    /// A low-motion opening is matched at an interior window clear of the
    /// live capture and of the far verification window; never on short files.
    #[test]
    fn interior_window_avoids_live_and_remote_windows() {
        let d = 2700.0;
        let at = interior_at(5.0, 20.0, d).unwrap();
        assert_eq!(at, d * 0.40);
        let remote = d * 0.88 - 16.0;
        assert!(at >= 5.0 + VIS_MAX + 30.0 && at + 16.0 + 30.0 <= remote);
        // Live near 40 %: another interior position, still clear of both.
        let at = interior_at(d * 0.40 - 10.0, 20.0, d).unwrap();
        assert_eq!(at, d * 0.25);
        // Live in the second half: the far window is at 12 %.
        let at = interior_at(d * 0.70, 20.0, d).unwrap();
        assert!((at - d * 0.12).abs() >= 46.0 && (at - d * 0.70).abs() >= 46.0, "{at}");
        assert_eq!(interior_at(5.0, 20.0, 200.0), None);
        assert_eq!(interior_at(5.0, 20.0, f64::NAN), None);
    }

    #[test]
    fn multi_audio_reference_prefers_english_over_selected_foreign_dub() {
        let tr = |ff: u32, lang: &str, title: &str, chosen: bool| RefTrack { ff, lang: lang.into(), title: title.into(), chosen };
        // Hindi selected, English commentary and English main present.
        let v = [tr(0, "hin", "", true), tr(1, "eng", "Commentary", false), tr(2, "eng", "", false)];
        assert_eq!(pick_reference(&v), Some((2, Some("eng".into()))));
        // English or Turkish or unlabelled chosen: kept.
        assert_eq!(pick_reference(&[tr(0, "eng", "", false), tr(1, "tur", "", true)]).map(|r| r.0), Some(1));
        assert_eq!(pick_reference(&[tr(0, "", "", true), tr(1, "eng", "", false)]).map(|r| r.0), Some(0));
        // No English stream: the chosen foreign one stays.
        assert_eq!(pick_reference(&[tr(0, "hin", "", true), tr(1, "rus", "", false)]).map(|r| r.0), Some(0));
        // Nothing chosen: the first.
        assert_eq!(pick_reference(&[tr(3, "eng", "", false), tr(4, "hin", "", false)]).map(|r| r.0), Some(3));
        assert_eq!(pick_reference(&[]), None);
    }

    /// Real `dub_perf.json` shape: RecTV (11 wins, 0 failures → rank 1) found
    /// only under its plugin locale (tier 2) goes before an untried provider
    /// and a 1-win/26-failure one (rank 3) whose dubs are titled Turkish.
    #[test]
    fn proven_provider_goes_first_across_language_tiers() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let dms = AtomicU64::new(0);
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let search = tokio::spawn(async move {
                let _ = tx.send(("DiziLife", 0u8, 3u8)).await;
                let _ = tx.send(("Untried", 0u8, 2u8)).await;
                let _ = tx.send(("RecTV", 2u8, 1u8)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let order = Mutex::new(Vec::new());
            let ok = consume_discovered(rx, search.abort_handle(), Instant::now() + Duration::from_secs(10), &dms, Duration::from_millis(200), |(_, t, p)| (*t, false, *p), |_, _, _| false, |(name, _, _)| {
                order.lock().unwrap().push(name);
                async move { Some(name == "DiziLife") }
            }).await;
            assert!(ok);
            assert_eq!(order.into_inner().unwrap(), vec!["RecTV", "Untried", "DiziLife"]);
        });
    }

    #[test]
    fn cross_quota_is_spent_only_by_sources_that_opened() {
        let b = CrossBudget::default();
        // Probe timeouts and open errors give their slot back.
        for _ in 0..MAX_CROSS_UNOPENED - 1 {
            assert!(b.reserve());
            assert!(b.settle(false));
        }
        for i in 0..MAX_CROSS {
            assert!(b.reserve(), "analysed {i}");
            assert_eq!(b.settle(true), i + 1 < MAX_CROSS);
        }
        assert!(!b.reserve() && b.exhausted());
        // Unopened sources alone end the search too.
        let b = CrossBudget::default();
        for i in 0..MAX_CROSS_UNOPENED {
            assert!(b.reserve());
            assert_eq!(b.settle(false), i + 1 < MAX_CROSS_UNOPENED);
        }
        assert!(!b.reserve());
        // Two candidates side by side cannot both take the last slot.
        let b = CrossBudget::default();
        for _ in 0..MAX_CROSS - 1 { assert!(b.reserve()); }
        assert!(b.reserve());
        assert!(!b.reserve());
        assert!(MAX_CROSS >= 6);
    }

    #[test]
    fn weak_local_dub_labels_wait_for_the_other_plugins() {
        let mk = |origin: Origin, label: &str| Candidate { origin, ctx: HttpCtx::from_pairs("https://a.example/v.m3u8", [], None), title: label.into(), lang: Lang::of("", label), audio_only: false, seek_ok: Some(true), failed: false, isolation: Ok(()) };
        let all = vec![
            (0, mk(Origin::OtherLink { link: 0 }, "Multi-Dub")),
            (1, mk(Origin::OtherLink { link: 1 }, "Dublaj")),
            (2, mk(Origin::ProviderTrack, "")),
            (3, mk(Origin::OtherLink { link: 2 }, "Dub")),
            (4, mk(Origin::OtherLink { link: 3 }, "Türkçe Dublaj")),
        ];
        let (now, later) = defer_weak_local(all.clone(), true);
        assert_eq!(now.iter().map(|j| j.0).collect::<Vec<_>>(), vec![1, 2, 4]);
        assert_eq!(later.iter().map(|j| j.0).collect::<Vec<_>>(), vec![0, 3]);
        // Nothing else to search: they keep their place.
        let (now, later) = defer_weak_local(all, false);
        assert_eq!(now.len(), 5);
        assert!(later.is_empty());
    }

    /// The live case: the episode's own "Vidly • Multi-Dub" link, labelled the
    /// way `catalog::fusion_links` does, is deferred behind the cross search; a
    /// Turkish "Dublaj" link and an explicit "Türkçe Dublaj" are not.
    #[test]
    fn multi_dub_link_label_is_deferred() {
        use crate::bridge::sources::fusion_label_for;
        let label = |name: &str, source: &str| fusion_label_for(&serde_json::json!({"name": name, "source": source, "url": "u"}), None, Some("DiziPal"));
        let mk = |link: usize, l: Option<String>| (link, Candidate { origin: Origin::OtherLink { link }, ctx: HttpCtx::from_pairs("https://a.example/v.m3u8", [], None), title: String::new(), lang: Lang::of("", l.as_deref().unwrap_or("")), audio_only: false, seek_ok: Some(true), failed: false, isolation: Ok(()) });
        let multi = label("Vidly • Multi-Dub", "Vidly");
        assert!(Lang::of("", multi.as_deref().unwrap()).dub_without_turkish(), "{multi:?}");
        for (name, src) in [("Dubbed", "Server"), ("Vidly Dub 1080p", "Vidly")] {
            assert!(Lang::of("", label(name, src).as_deref().unwrap()).dub_without_turkish(), "{name}");
        }
        let all = vec![mk(0, multi), mk(1, label("DiziPal Dublaj", "Vidly")), mk(2, label("Türkçe Dublaj", "Vidly"))];
        let (now, later) = defer_weak_local(all, true);
        assert_eq!(now.iter().map(|j| j.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(later.iter().map(|j| j.0).collect::<Vec<_>>(), vec![0]);
    }

    #[test]
    fn analysing_badge_names_the_stage() {
        assert_eq!(StageNote::text(StageNote::PICTURE).as_deref(), Some("Analiz ediliyor · görüntü"));
        assert_eq!(StageNote::text(StageNote::AUDIO).as_deref(), Some("Analiz ediliyor · ses"));
        assert_eq!(StageNote::text(3).as_deref(), Some("Analiz ediliyor · görüntü + ses"));
        assert_eq!(StageNote::text(0), None);
        assert_eq!(row_badge(None, false, false, false, "Analiz ediliyor · ses"), ("Analiz ediliyor · ses".into(), 2));
        assert!(PER_CAND <= Duration::from_secs(30) && CAND_MAX * 2 < SESSION && FAR_AUDIO + PER_CAND >= CAND_MAX);
        // Slow HLS probe (18 s) still receives a full post-probe matching budget up to CAND_MAX.
        let t0 = Instant::now();
        let d = post_probe_deadline(t0 + Duration::from_secs(18), t0 + PER_CAND, PER_CAND, Some(t0 + CAND_MAX));
        assert_eq!(d.duration_since(t0), Duration::from_secs(48));
        // Never exceeds cand_end even if probe took 29 s.
        let capped = post_probe_deadline(t0 + Duration::from_secs(29), t0 + PER_CAND, PER_CAND, Some(t0 + CAND_MAX));
        assert_eq!(capped.duration_since(t0), CAND_MAX);
        assert_eq!(with_lax_hls_opt(""), "extension_picky=0");
        assert_eq!(with_lax_hls_opt("foo=1"), "foo=1,extension_picky=0");
        assert_eq!(with_lax_hls_opt("extension_picky=0"), "extension_picky=0");
    }

    #[test]
    fn discovery_stays_alive_after_provisional_rollback_and_stops_on_final_success() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let slow_finished = Arc::new(AtomicBool::new(false));
            let sf = slow_finished.clone();
            let producer = tokio::spawn(async move {
                // First candidate arrives quickly; alternative provider arrives
                // only after the first candidate's provisional rollback.
                let _ = tx.send(("cand1", 2u8)).await;
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = tx.send(("cand2", 2u8)).await;
                tokio::time::sleep(Duration::from_secs(10)).await;
                sf.store(true, Ordering::SeqCst);
            });
            let abort = producer.abort_handle();
            let dms = AtomicU64::new(0);
            let mut seen = Vec::new();
            let ok = consume_discovered(rx, abort, Instant::now() + Duration::from_secs(2), &dms, DISCOVERY_GRACE, |(_, t)| (*t, false, 2), |_, _, _| false, |(name, _)| {
                seen.push(name);
                async move {
                    if name == "cand1" {
                        // Simulate provisional apply followed by late contradiction rollback.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Some(false)
                    } else {
                        // Alternative candidate succeeds definitively.
                        Some(true)
                    }
                }
            })
            .await;
            assert!(ok, "alternative candidate after rollback should succeed");
            assert_eq!(seen, vec!["cand1", "cand2"]);
            let _ = producer.await;
            assert!(!slow_finished.load(Ordering::SeqCst), "lingering discovery must be aborted after final success");
        });
    }

    /// Cancel or the user's own choice: a provisional row no longer says a
    /// check runs for it; its verdict (manual apply) and other notes stay.
    #[test]
    fn stopped_checks_are_not_shown_running() {
        let cand = Candidate { origin: Origin::LocalFile, ctx: HttpCtx::from_pairs("C:/dub.mkv", [], None), title: "x".into(), lang: Lang::Unknown, audio_only: false, seek_ok: None, failed: false, isolation: Ok(()) };
        S.with(|s| {
            let mut s = s.borrow_mut();
            s.rows.clear();
            let mut r = Row::new(cand.clone(), "görüntü: ofset -3.003 s · uzak doğrulama sürüyor · ses analizi sürüyor");
            (r.pending, r.verdict) = (true, Some(Verdict::Visual { offset: -3.003, windows: 4, span: 14.0 }));
            s.rows.push(r);
            s.rows.push(Row::new(cand, "Bu kaynak daha önce incelendi"));
        });
        assert_eq!(stop_pending(), 1);
        assert_eq!(stop_pending(), 0);
        S.with(|s| {
            let s = s.borrow();
            assert_eq!(s.rows[0].note, "görüntü: ofset -3.003 s · doğrulama durduruldu");
            assert!(!s.rows[0].pending && s.rows[0].verdict.is_some());
            assert_eq!(s.rows[1].note, "Bu kaynak daha önce incelendi");
            s.rows.len()
        });
        S.with(|s| s.borrow_mut().rows.clear());
    }

    /// Which stream is chosen, and whether it may play by itself (local media).
    #[test]
    #[ignore = "needs ffmpeg; generates media and runs a local HTTP server"]
    fn examine_picks_the_dub_stream_and_gates_auto() {
        use crate::services::fusion::live::{src, D};
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let main = src("main.mkv", &[]);
        let cand = |name: &str, label: &str| Candidate { origin: Origin::OtherProvider, ctx: src(name, &[]).ctx, title: name.into(), lang: if label.is_empty() { Lang::Unknown } else { Lang::of("", label) }, audio_only: true, seek_ok: None, failed: false, isolation: Ok(()) };
        let reads = sync::Reads::default();
        let ex_in = |name: &str, label: &str, lang: Option<&str>| {
            let t = Instant::now();
            let o = rt.block_on(examine(&main, lang, &cand(name, label), D, &reads, Instant::now() + PER_CAND, &|_| {}, None, &|_| false));
            println!("{name} [{label}]: {:?} auto {} pick {:?} n {} | {} | {:?}", o.verdict, o.auto, o.pick.as_ref().map(|p| p.index), o.n_audio, o.note, t.elapsed());
            o
        };
        let ex = |name: &str, label: &str| ex_in(name, label, None);
        // English first, Turkish second: the Turkish stream, automatically.
        let o = ex("dub_multi.mkv", "");
        assert!(o.verdict.verified() && o.auto);
        assert_eq!(o.pick.as_ref().map(|p| (p.index, p.lang.as_deref())), Some((1, Some("tur"))));
        // Its English matches the video's at 0 s, but the Turkish stream was
        // muxed on its own timeline here: the Turkish stream's own map stands.
        let e = ex_in("dub_multi.mkv", "", Some("eng"));
        assert!(e.verdict.verified() && e.auto);
        assert_eq!(e.verdict, o.verdict);
        // A Turkish subtitle cannot turn a tagged English track into a dub.
        let sub = ex("sub_tr.mkv", "Türkçe Altyazılı");
        assert_eq!(sub.verdict, Verdict::NotFound);
        assert!(sub.pick.is_none() && !sub.auto);
        // An untagged track can match the timeline without proving its
        // language. Keep the manual choice, never switch automatically.
        for (name, label) in [
            ("dub_untagged.m4a", "Dublaj"),
            ("dub_untagged.m4a", ""), ("dub_multi_untagged.mkv", "Dublaj"),
            ("dub_titled.mka", "Dublaj"), ("dub_titled_en.mka", "Türkçe Dublaj"),
        ] {
            let o = ex(name, label);
            assert!(!o.auto, "{name} [{label}]");
            assert!(o.pick.is_some() && o.verdict.verified(), "{name} [{label}]");
            assert!(o.note.contains("elle onay"));
        }
        let o = ex("dub_untagged.m4a", "Türkçe Dublaj");
        assert!(o.verdict.verified() && o.auto);
        let o = ex("dub_titled.mka", "DiziYou Türkçe Dublaj");
        assert!(o.verdict.verified() && o.auto);
    }

    #[test]
    fn row_badge_maps_verdicts_reasons_and_tones() {
        assert_eq!(row_badge(None, false, false, false, "Analiz ediliyor"), ("Analiz ediliyor…".into(), 2));
        assert_eq!(row_badge(Some(&Verdict::Verified { offset: 0.42, matched: 4, max_error: 0.01 }), true, false, false, ""), ("Doğrulandı · +0.42 s".into(), 1));
        assert_eq!(row_badge(Some(&Verdict::Visual { offset: -0.87, windows: 3, span: 12.0 }), true, false, false, ""), ("Görsel kilit · -0.87 s".into(), 1));
        assert_eq!(row_badge(Some(&Verdict::Visual { offset: -0.87, windows: 3, span: 12.0 }), false, false, false, ""), ("Yerel eşleşme · -0.87 s".into(), 2));
        assert_eq!(row_badge(Some(&Verdict::Visual { offset: -0.87, windows: 3, span: 12.0 }), true, true, false, ""), ("Yerel eşleşme · -0.87 s".into(), 2));
        assert_eq!(row_badge(Some(&Verdict::Weak { offset: 0.15, matched: 2 }), false, false, false, ""), ("Zayıf eşleşme · +0.15 s".into(), 2));
        assert_eq!(row_badge(Some(&Verdict::OtherEdit), false, false, false, ""), ("Farklı kurgu".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::OtherEdit), false, false, false, "zaman noktaları çelişiyor"), ("Ofset uyuşmazlığı".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::SameAudio), false, false, false, ""), ("Aynı ses olabilir · elle dene".into(), 2));
        assert_eq!(row_badge(Some(&Verdict::Tempo { rate: 1.043, offset: None }), false, false, false, ""), ("Hız farkı (×1.043)".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::Inconclusive), false, false, false, ""), ("Yetersiz kanıt".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::Inconclusive), false, false, false, "cdn.example: probe süresi doldu"), ("Zaman aşımı".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::Inconclusive), false, false, false, "cdn.example: erişim reddedildi (403)"), ("Erişim reddedildi (403)".into(), 3));
        assert_eq!(row_badge(Some(&Verdict::Inconclusive), false, false, false, "M&E (B) · sessiz ses"), ("Sessiz ses".into(), 3));
        assert_eq!(row_badge(None, false, false, true, ""), ("Reddedildi".into(), 3));
        assert_eq!(verdict_text(Some(&Verdict::Inconclusive), "cdn.example: erişim reddedildi (403)"), "Yetersiz kanıt · Erişim reddedildi (403)");
        assert_eq!(verdict_text(Some(&Verdict::Inconclusive), "cdn.example: probe süresi doldu"), "Yetersiz kanıt · Zaman aşımı");
    }

    /// Several Turkish-tagged streams: commentary/description aside, one main
    /// dub or one dub in several bitrates is identified (auto); two
    /// different dubs keep the ranked pick and its own gate.
    #[test]
    fn multi_turkish_streams_exclude_commentary_and_accept_one_dub() {
        let a = |index: u32, channels: u32, title: &str| sync::AudioInfo { index, lang: Some("tr".into()), channels, codec: "aac".into(), title: title.into() };
        let info = |audio: Vec<sync::AudioInfo>| sync::ProbeInfo { video: true, audio, ..sync::ProbeInfo::default() };
        let p = info(vec![a(1, 2, "Betimleme"), a(2, 2, "Türkçe")]);
        let (i, auto, _, gate) = pick_turkish_stream(&p, &[0, 1]).unwrap();
        assert_eq!((p.audio[i].index, auto), (2, true));
        assert!(gate.contains("tek ana"), "{gate}");
        let p = info(vec![a(1, 2, "Türkçe 128k"), a(2, 6, "Türkçe AAC 5.1")]);
        let (i, auto, _, gate) = pick_turkish_stream(&p, &[0, 1]).unwrap();
        assert_eq!((p.audio[i].index, auto), (2, true), "the 5.1 variant");
        assert!(gate.contains("varyant"), "{gate}");
        let p = info(vec![a(1, 2, "Türkçe Netflix"), a(2, 2, "Türkçe TV")]);
        let (_, _, _, gate) = pick_turkish_stream(&p, &[0, 1]).unwrap();
        assert!(!gate.contains("varyant") && !gate.contains("tek ana"), "{gate}");
        // Only commentary: never identified as the dub.
        let p = info(vec![a(1, 2, "Yorum"), a(2, 2, "Audio Description")]);
        assert!(!pick_turkish_stream(&p, &[0, 1]).unwrap().1);
    }

    #[test]
    fn visual_multi_turkish_streams_picks_deterministically_and_allows_auto() {
        let info = sync::ProbeInfo {
            duration: 2400.0,
            video: true,
            audio: vec![
                sync::AudioInfo { index: 1, lang: Some("eng".into()), channels: 6, codec: "eac3".into(), title: "English".into() },
                sync::AudioInfo { index: 2, lang: Some("tur".into()), channels: 2, codec: "aac".into(), title: "Yorum / Commentary".into() },
                sync::AudioInfo { index: 3, lang: Some("tur".into()), channels: 2, codec: "aac".into(), title: "Dublaj".into() },
                sync::AudioInfo { index: 4, lang: Some("tur".into()), channels: 6, codec: "eac3".into(), title: "Türkçe Dublaj".into() },
            ],
            // Separate HLS audio rendition linked to a video program (not in muxed packet sample).
            programs: vec![sync::Program { audio: vec![1, 2, 3, 4], video: true }],
            muxed: vec![1],
            ..sync::ProbeInfo::default()
        };
        let tur = vec![1, 2, 3];
        let (picked_i, auto, prog_tl, _gate) = pick_turkish_stream(&info, &tur).expect("picked");
        assert_eq!(info.audio[picked_i].index, 4, "highest-confidence non-commentary Turkish stream wins");
        assert!(auto && prog_tl);
        let timeline = prog_tl || info.muxed.contains(&info.audio[picked_i].index);
        let muxed = auto && timeline;
        let rep = VisualReport {
            outcome: visual::Outcome::Lock { offset: -0.87, windows: 3, span: 12.0, s1: 0.08, margin: 0.35 },
            remote: None,
            captured: Instant::now(),
            why: None,
            p0: 120.0,
            live_s: 14.0,
            live_lost: 0,
            refs: fv::RefStats::default(),
            net_mb: None,
            match_ms: 0,
            wall_ms: 0,
            held_ms: 0,
        };
        assert!(!clean_lock(&rep, muxed));
        let mut o = Outcome {
            pick: Some(info.audio[picked_i].clone()),
            n_audio: info.audio.len(),
            lang: Lang::Tagged("tr".into()),
            audio_only: false,
            verdict: Verdict::Inconclusive,
            note: String::new(),
            auto,
            anchors: Vec::new(),
            local: None, identified: true, speed_ready: false,
            tempo: None, cache_key: None,
            gates: String::new(),
        };
        reconcile(&mut o, &rep, muxed, 2400.0);
        assert!(matches!(o.verdict, Verdict::Visual { .. }));
        assert!(o.auto, "HLS timeline + clean visual lock plays automatically");
    }

    #[test]
    fn other_edit_same_audio_and_tempo_never_auto() {
        let rep = VisualReport {
            outcome: visual::Outcome::Lock { offset: 1.25, windows: 4, span: 14.0, s1: 0.07, margin: 0.4 },
            remote: Some(visual::Outcome::Lock { offset: 1.25, windows: 3, span: 10.0, s1: 0.08, margin: 0.35 }),
            captured: Instant::now(),
            why: None,
            p0: 200.0,
            live_s: 14.0,
            live_lost: 0,
            refs: fv::RefStats::default(),
            net_mb: None,
            match_ms: 0,
            wall_ms: 0,
            held_ms: 0,
        };
        for v in [Verdict::OtherEdit, Verdict::SameAudio, Verdict::Tempo { rate: 25.0 / 23.976, offset: None }] {
            let mut o = Outcome {
                pick: None,
                n_audio: 1,
                lang: Lang::Tagged("tr".into()),
                audio_only: false,
                verdict: v.clone(),
                note: String::new(),
                auto: true,
                anchors: Vec::new(),
                local: None, identified: true, speed_ready: false,
                tempo: None, cache_key: None,
                gates: String::new(),
            };
            reconcile(&mut o, &rep, true, 2400.0);
            assert!(!o.auto, "{v:?} must never stay auto");
            assert_eq!(o.verdict, v);
        }
    }

    fn lock_report(remote: Option<visual::Outcome>) -> VisualReport {
        VisualReport {
            outcome: visual::Outcome::Lock { offset: 0.042, windows: 4, span: 6.0, s1: 0.18, margin: 0.2 },
            remote, captured: Instant::now(), why: None, p0: 300.0, live_s: 14.0, live_lost: 0,
            refs: fv::RefStats::default(), net_mb: None, match_ms: 0, wall_ms: 0, held_ms: 0,
        }
    }

    fn outcome(verdict: Verdict, anchors: Vec<(f64, f64)>) -> Outcome {
        Outcome {
            pick: None, n_audio: 1, lang: Lang::Tagged("tr".into()), audio_only: false, verdict, note: String::new(),
            auto: true, anchors, local: None, identified: true, speed_ready: false, tempo: None, cache_key: None, gates: String::new(),
        }
    }

    /// The recorded rollbacks: the dub was in sync at +0.042 and the later
    /// evidence was thin or one stray point, never a contradiction.
    #[test]
    fn missing_proof_keeps_the_playing_dub() {
        let d = 7200.0;
        let rep = lock_report(None);
        let played = provisional(&outcome(Verdict::NotFound, vec![]), &rep, true, d, "").expect("clean lock plays");
        for (verdict, auto, anchors) in [
            (Verdict::Inconclusive, false, vec![(900.0, 0.022), (2400.0, 0.013)]),
            (Verdict::Inconclusive, true, vec![(2400.0, -14.349)]),
            (Verdict::OtherEdit, true, vec![(900.0, 0.04), (2400.0, -14.349)]),
            (Verdict::Tempo { rate: 0.994, offset: None }, true, vec![(900.0, 0.04), (2400.0, -14.349)]),
            (Verdict::NotFound, true, vec![]),
        ] {
            let mut o = Outcome { auto, ..outcome(verdict.clone(), anchors) };
            reconcile(&mut o, &rep, true, d);
            assert!(!contradiction(&o.verdict), "{verdict:?} -> {:?}", o.verdict);
            settle(&mut o, played.clone());
            assert!(o.auto, "{verdict:?}");
            assert!(matches!(o.verdict, Verdict::Visual { offset, .. } if offset == 0.042), "{verdict:?} -> {:?}", o.verdict);
        }
    }

    #[test]
    fn real_contradictions_still_end_the_playing_dub() {
        let d = 7200.0;
        let elsewhere = visual::Outcome::Lock { offset: 4.0, windows: 4, span: 6.0, s1: 0.1, margin: 0.3 };
        let played = provisional(&outcome(Verdict::NotFound, vec![]), &lock_report(None), true, d, "").unwrap();
        for (verdict, anchors, remote) in [
            (Verdict::OtherEdit, vec![(900.0, 0.04), (2400.0, 9.0), (4800.0, 9.01)], None),
            (Verdict::Weak { offset: 9.0, matched: 2 }, vec![(2400.0, 9.0), (4800.0, 9.01)], None),
            (Verdict::SameAudio, vec![(900.0, 0.04), (2400.0, 0.04), (4800.0, 0.04)], None),
            (Verdict::Inconclusive, vec![], Some(elsewhere)),
        ] {
            let mut o = outcome(verdict.clone(), anchors);
            reconcile(&mut o, &lock_report(remote), true, d);
            assert!(contradiction(&o.verdict) && !o.auto, "{verdict:?} -> {:?}", o.verdict);
            assert!(!settle(&mut o, played.clone()));
            assert!(contradiction(&o.verdict) && !o.auto);
        }
    }

    #[test]
    fn a_turkish_tag_yields_only_to_certain_same_audio() {
        let d = 7200.0;
        let same = |t: f64| (t, Window::SameAudio { anchor: media_timeline::Anchor { source: t, target: t } });
        let mk = |windows: Vec<(f64, Window)>| sync::Analysis {
            mode: Mode::Side, windows, plan: fu::Plan::Insufficient, read_cand: 30.0, read_main: 30.0,
            elapsed: Duration::from_secs(1), near: Vec::new(),
        };
        assert_eq!(mk(vec![same(900.0), same(2400.0)]).verdict(d).0, Verdict::SameAudio);
        assert!(!same_audio_certain(&mk(vec![same(900.0), same(2400.0)])));
        assert!(!same_audio_certain(&mk(vec![same(900.0), same(2400.0), same(4800.0), (6000.0, Window::NoMatch)])));
        assert!(same_audio_certain(&mk(vec![same(900.0), same(2400.0), same(4800.0), (6000.0, Window::Silent)])));
    }

    #[test]
    fn reconcile_unsupported_and_single_outlier_avoid_false_other_edit() {
        let d = 2400.0;
        let base_rep = |outcome, remote| VisualReport {
            outcome,
            remote,
            captured: Instant::now(),
            why: None,
            p0: 300.0,
            live_s: 14.0,
            live_lost: 0,
            refs: fv::RefStats::default(),
            net_mb: None,
            match_ms: 0,
            wall_ms: 0,
            held_ms: 0,
        };
        let mk_out = |verdict, anchors| Outcome {
            pick: None,
            n_audio: 1,
            lang: Lang::Tagged("tr".into()),
            audio_only: false,
            verdict,
            note: String::new(),
            auto: true,
            anchors,
            local: None, identified: true, speed_ready: false,
            tempo: None, cache_key: None,
            gates: String::new(),
        };
        // 1) Visual Unsupported (local or remote) never overwrites audio verdict with OtherEdit.
        let mut o = mk_out(Verdict::Weak { offset: 1.2, matched: 2 }, vec![(300.0, 1.2)]);
        reconcile(&mut o, &base_rep(visual::Outcome::Unsupported("fps farkı".into()), None), true, d);
        assert_eq!(o.verdict, Verdict::Weak { offset: 1.2, matched: 2 });
        assert!(!o.auto);
        assert!(o.note.contains("FPS/hız farkı · elle onay"));
        // Remote Unsupported beside a local lock: conflicts still decide, never auto.
        let lock_rep = |remote| base_rep(visual::Outcome::Lock { offset: 2.5, windows: 4, span: 14.0, s1: 0.08, margin: 0.35 }, remote);
        let mut o = mk_out(Verdict::Inconclusive, vec![(1200.0, 9.0), (1800.0, 9.2)]);
        reconcile(&mut o, &lock_rep(Some(visual::Outcome::Unsupported("kayma".into()))), true, d);
        assert_eq!(o.verdict, Verdict::OtherEdit);
        assert!(!o.auto);
        let mut o = mk_out(Verdict::Inconclusive, vec![(600.0, 2.51), (1800.0, 2.49)]);
        reconcile(&mut o, &lock_rep(Some(visual::Outcome::Unsupported("kayma".into()))), true, d);
        assert!(!matches!(o.verdict, Verdict::OtherEdit));
        assert!(!o.auto, "an unsupported far window never plays automatically");

        // 2) Single outlier anchor + strong visual lock + 2 agreeing anchors -> not OtherEdit, manual only.
        let lock = visual::Outcome::Lock { offset: 2.5, windows: 4, span: 14.0, s1: 0.08, margin: 0.35 };
        let rep = base_rep(lock.clone(), None);
        let mut o = mk_out(Verdict::Inconclusive, vec![(600.0, 2.51), (1800.0, 2.49), (1200.0, 9.0)]);
        reconcile(&mut o, &rep, true, d);
        assert!(!matches!(o.verdict, Verdict::OtherEdit), "{:?}", o.verdict);
        assert!(!o.auto);
        assert!(o.note.contains("1 aykırı ses noktası yok sayıldı · elle onay"));

        // 3) Two conflicting anchors -> still OtherEdit and auto=false.
        let mut o = mk_out(Verdict::Inconclusive, vec![(600.0, 2.51), (1200.0, 9.0), (1800.0, 9.2)]);
        reconcile(&mut o, &rep, true, d);
        assert_eq!(o.verdict, Verdict::OtherEdit);
        assert!(!o.auto);
    }

    #[test]
    fn side_same_audio_evidence_survives_mid_fallback() {
        let d = 2400.0;
        let anchor = |t: f64| media_timeline::Anchor { source: t, target: t + 1.0 };
        let side_same = sync::Analysis {
            mode: Mode::Side,
            windows: vec![
                (300.0, Window::SameAudio { anchor: anchor(300.0) }),
                (1800.0, Window::SameAudio { anchor: anchor(1800.0) }),
            ],
            plan: fu::Plan::Offset { offset: 1.0, matched: 2, max_error: 0.01, from: 300.0, to: 1800.0 },
            read_cand: 20.0,
            read_main: 20.0,
            elapsed: Duration::from_secs(1),
            near: Vec::new(),
        };
        let mid_verified = sync::Analysis {
            mode: Mode::Mid,
            windows: vec![
                (300.0, Window::Matched { anchor: anchor(300.0), peak: 0.9, margin: 0.5, rate: 1.0, mid: 0.9 }),
                (1050.0, Window::Matched { anchor: anchor(1050.0), peak: 0.9, margin: 0.5, rate: 1.0, mid: 0.9 }),
                (1800.0, Window::Matched { anchor: anchor(1800.0), peak: 0.9, margin: 0.5, rate: 1.0, mid: 0.9 }),
            ],
            plan: fu::Plan::Offset { offset: 1.0, matched: 3, max_error: 0.01, from: 300.0, to: 1800.0 },
            read_cand: 30.0,
            read_main: 30.0,
            elapsed: Duration::from_secs(1),
            near: Vec::new(),
        };
        let mut lone = mid_verified.clone();
        lone.mode = Mode::Side;
        lone.windows.truncate(2);
        lone.plan = fu::Plan::Insufficient;
        assert!(should_try_mid(&lone, d));
        assert!(merge_side_mid(lone.clone(), Some(mid_verified.clone()), d).1.0.verified());
        lone.windows.truncate(1);
        assert!(should_try_mid(&lone, d));
        assert!(merge_side_mid(lone.clone(), Some(mid_verified.clone()), d).1.0.verified());
        let mut conflict = lone.clone();
        if let Window::Matched { anchor, .. } = &mut conflict.windows[0].1 {
            anchor.target += 0.5;
        }
        assert_eq!(merge_side_mid(conflict, Some(mid_verified.clone()), d).1.0, Verdict::Inconclusive);
        assert_eq!(merge_side_mid(lone.clone(), Some(lone), d).1.0, Verdict::Inconclusive);
        assert!(!should_try_mid(&side_same, d));
        let (_, (v, _)) = merge_side_mid(side_same, Some(mid_verified.clone()), d);
        assert_eq!(v, Verdict::SameAudio);
        assert!(contradiction(&v));

        // A single Side SameAudio window (0 differing dialogue) downgrades Mid to Weak (never Verified, never SameAudio).
        let side_one_same = sync::Analysis {
            mode: Mode::Side,
            windows: vec![(300.0, Window::SameAudio { anchor: anchor(300.0) })],
            plan: fu::Plan::Insufficient,
            read_cand: 10.0,
            read_main: 10.0,
            elapsed: Duration::from_secs(1),
            near: Vec::new(),
        };
        let side_had_same = side_one_same.same() > 0;
        let (a2, (v2, prov2)) = merge_side_mid(side_one_same, Some(mid_verified.clone()), d);
        assert_eq!(a2.mode, Mode::Mid);
        assert_eq!(v2, Verdict::Weak { offset: 1.0, matched: 3 });
        assert!(!prov2);
        let side_downgraded = side_had_same && a2.mode == Mode::Mid && matches!(v2, Verdict::Weak { .. });
        assert!(side_downgraded);
        assert!(!audio_auto_ok(&v2, &a2, side_downgraded));

        // Near-only SameAudio windows in Side do not short-circuit to SameAudio; Mid is downgraded to Weak.
        let side_near_same = sync::Analysis {
            mode: Mode::Side,
            windows: vec![
                (100.0, Window::SameAudio { anchor: anchor(100.0) }),
                (110.0, Window::SameAudio { anchor: anchor(110.0) }),
            ],
            plan: fu::Plan::Insufficient,
            read_cand: 20.0,
            read_main: 20.0,
            elapsed: Duration::from_secs(1),
            near: vec![100.0, 110.0],
        };
        let (a3, (v3, prov3)) = merge_side_mid(side_near_same, Some(mid_verified), d);
        assert_eq!(a3.mode, Mode::Mid);
        assert_eq!(v3, Verdict::Weak { offset: 1.0, matched: 3 });
        assert!(!prov3);

        // Downstream visual lock (`reconcile`) cannot turn the downgraded case into auto = true.
        let mut o = Outcome {
            pick: None,
            n_audio: 1,
            lang: Lang::Tagged("tr".into()),
            audio_only: false,
            verdict: v2.clone(),
            note: String::new(),
            auto: audio_auto_ok(&v2, &a2, side_downgraded),
            anchors: vec![(300.0, 1.0), (1050.0, 1.0), (1800.0, 1.0)],
            local: None, identified: true, speed_ready: false,
            tempo: None, cache_key: None,
            gates: String::new(),
        };
        let rep = VisualReport {
            outcome: visual::Outcome::Lock { offset: 1.0, windows: 4, span: 14.0, s1: 0.07, margin: 0.4 },
            remote: Some(visual::Outcome::Lock { offset: 1.0, windows: 3, span: 10.0, s1: 0.08, margin: 0.35 }),
            captured: Instant::now(),
            why: None,
            p0: 200.0,
            live_s: 14.0,
            live_lost: 0,
            refs: fv::RefStats::default(),
            net_mb: None,
            match_ms: 0,
            wall_ms: 0,
            held_ms: 0,
        };
        reconcile(&mut o, &rep, true, d);
        assert!(!o.auto, "reconcile must never flip downgraded Side->Mid case to auto=true");
    }

    #[test]
    fn ambiguous_gate_blocks_auto_until_two_clear_differs() {
        let a = |t: f64| media_timeline::Anchor { source: t, target: t + 1.0 };
        let verified = Verdict::Verified { offset: 1.0, matched: 3, max_error: 0.01 };
        let mk = |mode, windows| sync::Analysis {
            mode,
            windows,
            plan: fu::Plan::Offset { offset: 1.0, matched: 3, max_error: 0.01, from: 300.0, to: 1800.0 },
            read_cand: 30.0,
            read_main: 30.0,
            elapsed: Duration::from_secs(1),
            near: Vec::new(),
        };
        // 1 ambiguous (low-bitrate 0.31/0.25) + 1 clear differs -> auto blocked.
        let blocked = mk(Mode::Side, vec![
            (300.0, Window::Matched { anchor: a(300.0), peak: 0.31, margin: 0.1, rate: 1.0, mid: 0.25 }),
            (1050.0, Window::Matched { anchor: a(1050.0), peak: 0.70, margin: 0.2, rate: 1.0, mid: 0.20 }),
        ]);
        assert!(!audio_auto_ok(&verified, &blocked, false));
        let mut single = blocked.clone();
        single.windows.truncate(1);
        single.plan = fu::Plan::Insufficient;
        let v = single.verdict(2400.).0;
        assert!(!audio_auto_ok(&v, &single, false));
        assert!(!keep_timed_dub(None, &v, &single));
        assert!(keep_timed_dub(Some(1.004), &v, &single));
        assert!(!keep_timed_dub(Some(1.1), &v, &single));
        assert!(!keep_timed_dub(Some(1.), &Verdict::OtherEdit, &single));
        single.windows.push((600., Window::SameAudio { anchor: a(600.) }));
        assert!(!keep_timed_dub(Some(1.), &v, &single));
        // 1 ambiguous + 2 clear differs -> auto allowed.
        let allowed = mk(Mode::Side, vec![
            (300.0, Window::Matched { anchor: a(300.0), peak: 0.31, margin: 0.1, rate: 1.0, mid: 0.25 }),
            (1050.0, Window::Matched { anchor: a(1050.0), peak: 0.70, margin: 0.2, rate: 1.0, mid: 0.20 }),
            (1800.0, Window::Matched { anchor: a(1800.0), peak: 0.65, margin: 0.2, rate: 1.0, mid: 0.15 }),
        ]);
        assert!(audio_auto_ok(&verified, &allowed, false));
        // Mode::Mid has ambiguous() == 0 -> auto allowed (unless side_downgraded).
        let mid = mk(Mode::Mid, vec![
            (300.0, Window::Matched { anchor: a(300.0), peak: 0.9, margin: 0.4, rate: 1.0, mid: 0.9 }),
        ]);
        assert!(audio_auto_ok(&verified, &mid, false));
        assert!(!audio_auto_ok(&verified, &mid, true));
    }

    #[test]
    fn can_apply_allows_same_audio_but_keeps_tempo_blocked_and_no_invented_offset() {
        let cand = Candidate {
            origin: Origin::OtherProvider,
            isolation: Ok(()),
            ctx: HttpCtx::from_pairs("https://cand.example/v.m3u8", [], None),
            title: "RecTV · Matrix".into(),
            lang: Lang::of("", "Türkçe Dublaj"),
            audio_only: false,
            seek_ok: Some(true),
            failed: false,
        };
        let mut r = Row::new(cand, "");
        r.pick = Some(sync::AudioInfo { index: 1, lang: Some("tur".into()), channels: 2, codec: "aac".into(), title: String::new() });
        r.verdict = Some(Verdict::SameAudio);
        assert!(r.can_apply(), "SameAudio should be manually unlockable");
        assert_eq!(r.offset(), None, "SameAudio must not invent an offset");
        // Rate or offset unknown: closed (the audio's own tempo offset is
        // another clock and is never used).
        r.verdict = Some(Verdict::Tempo { rate: 25.0 / 23.976, offset: None });
        r.tempo = Some(25.0 / 23.976);
        assert!(!r.can_apply() && r.offset().is_none(), "Tempo without an offset stays blocked");
        r.verdict = Some(Verdict::Tempo { rate: 25.0 / 23.976, offset: Some(0.080) });
        r.tempo = None;
        assert!(!r.can_apply() && r.offset().is_none(), "Tempo without a measured rate stays blocked");
        // Hata 2: rate and local offset measured → playable by hand (atempo bridge).
        r.tempo = Some(25.0 / 23.976);
        assert!(r.can_apply());
        assert_eq!(r.offset(), Some(0.080));
        assert!(contradiction(r.verdict.as_ref().unwrap()), "still never automatic");
    }

    #[test]
    fn op12_foreign_probe_never_offers_apply() {
        let src = Source { ctx: HttpCtx::from_pairs("https://cdn.example/video.mp4", [], None), stream: None };
        let cand = Candidate { origin: Origin::OtherProvider, isolation: Ok(()), ctx: src.ctx.clone(),
            title: String::new(), lang: Lang::of("", "Türkçe Dublaj"), audio_only: false, seek_ok: None, failed: false };
        let reads = sync::Reads::default();
        reads.seed_probe(&src.ctx, sync::ProbeInfo { audio: vec![
            sync::AudioInfo { index: 1, lang: Some("eng".into()), channels: 2, codec: "aac".into(), title: String::new() }
        ], ..Default::default() });
        let out = runtime().block_on(examine(&src, None, &cand, 600., &reads, Instant::now() + PER_CAND,
            &|_| {}, None, &|_| false));
        assert!(out.pick.is_none() && !out.auto);
    }

    #[test]
    fn fast_provider_racing_waits_for_runway_and_respects_progress() {
        assert_eq!(DISCOVERY_GRACE, Duration::from_millis(750));
        assert_eq!(FAST_RACE_AFTER, Duration::from_secs(5));
        // Fast #1 under 5 s: no race.
        assert!(!can_race_with_fast("FastA", "https://a.example/1", "OtherB", "https://b.example/2", true, Duration::from_secs(4), false));
        // Fast #1 at >= 5 s with no progress and distinct provider/host/url: race allowed.
        assert!(can_race_with_fast("FastA", "https://a.example/1", "OtherB", "https://b.example/2", true, Duration::from_secs(5), false));
        // Fast #1 at >= 5 s WITH progress: still no race.
        assert!(!can_race_with_fast("FastA", "https://a.example/1", "OtherB", "https://b.example/2", true, Duration::from_secs(8), true));
        // Same host, same url, or same provider: never race.
        assert!(!can_race_with_fast("FastA", "https://a.example/1", "OtherB", "https://a.example/2", true, Duration::from_secs(8), false));
        assert!(!can_race_with_fast("FastA", "https://a.example/1/", "OtherB", "https://a.example/1", true, Duration::from_secs(8), false));
        assert!(!can_race_with_fast("FastA", "https://a.example/1", "fasta", "https://b.example/2", true, Duration::from_secs(8), false));
    }

    #[test]
    fn cancel_unfinished_rows_marks_active_others_and_preserves_settled() {
        let mk_cand = |title: &str| Candidate {
            origin: Origin::OtherLink { link: 0 },
            isolation: Ok(()),
            ctx: HttpCtx::from_pairs("https://cand.example/v.mp4", [], None),
            title: title.into(),
            lang: Lang::Unknown,
            audio_only: false,
            seek_ok: Some(true),
            failed: false,
        };
        let mut winner = Row::new(mk_cand("w"), "temiz görüntü kilidi");
        winner.verdict = Some(Verdict::Visual { offset: 0.0, windows: 3, span: 14.0 });
        let analysing = Row::new(mk_cand("a"), "Analiz ediliyor");
        let queued = Row::new(mk_cand("q"), "Sırada");
        let mut settled = Row::new(mk_cand("s"), "farklı kurgu");
        settled.verdict = Some(Verdict::OtherEdit);
        let dedup = Row::new(mk_cand("d"), "Bu kaynak daha önce incelendi");
        let mut rows = vec![winner, analysing, queued, settled, dedup];

        assert_eq!(cancel_unfinished_rows(&mut rows, Some(0)), 2);
        assert_eq!(rows[0].note, "temiz görüntü kilidi");
        assert_eq!(rows[1].note, "İptal edildi");
        assert_eq!(rows[2].note, "İptal edildi");
        assert_eq!(rows[3].note, "farklı kurgu");
        assert_eq!(rows[4].note, "Bu kaynak daha önce incelendi");

        let (badge, tone) = row_badge(rows[1].verdict.as_ref(), rows[1].auto, rows[1].pending, false, &rows[1].note);
        assert_ne!(badge, "Analiz ediliyor…");
        assert_eq!((badge.as_str(), tone), ("İptal edildi", 0));
    }

    #[test]
    fn early_apply_cancels_other_active_and_queued_rows_immediately() {
        let mk_cand = |title: &str| Candidate {
            origin: Origin::OtherProvider,
            isolation: Ok(()),
            ctx: HttpCtx::from_pairs("https://cand.example/v.mp4", [], None),
            title: title.into(),
            lang: Lang::Tagged("tr".into()),
            audio_only: false,
            seek_ok: Some(true),
            failed: false,
        };
        let mut provisional = Row::new(mk_cand("early-winner"), "ses analizi arka planda sürüyor");
        provisional.verdict = Some(Verdict::Visual { offset: -0.4, windows: 3, span: 12.0 });
        provisional.pending = true;
        provisional.auto = true;
        let peer_active = Row::new(mk_cand("peer"), "Analiz ediliyor");
        let queued = Row::new(mk_cand("queued"), "Sırada");
        let mut settled = Row::new(mk_cand("settled"), "farklı kurgu");
        settled.verdict = Some(Verdict::OtherEdit);
        let dedup = Row::new(mk_cand("dedup"), "Bu kaynak daha önce incelendi");
        let mut rows = vec![provisional, peer_active, queued, settled, dedup];

        // Early provisional apply cancels active/queued peers immediately.
        assert_eq!(mark_winner_applied(&mut rows, 0), 2);
        assert_eq!(rows[0].note, "ses analizi arka planda sürüyor");
        assert!(rows[0].pending);
        assert_eq!(rows[1].note, "İptal edildi");
        assert_eq!(rows[2].note, "İptal edildi");
        assert_eq!(rows[3].note, "farklı kurgu");
        assert_eq!(rows[4].note, "Bu kaynak daha önce incelendi");

        // End-of-run cleanup is idempotent.
        assert_eq!(cancel_unfinished_rows(&mut rows, Some(0)), 0);
    }

    #[test]
    fn rebase_backward_anchor_shifts_only_on_backward_dump() {
        // Forward dump around p0=150: anchor stays at 150.
        assert_eq!(rebase_backward_anchor(150.0, 150.0, Some((149.0, 167.0))), None);
        // Backward dump (135..152): rebases to first_pts=135.
        assert_eq!(rebase_backward_anchor(150.0, 150.0, Some((135.0, 152.0))), Some(135.0));
        // Already rebased: idempotent.
        assert_eq!(rebase_backward_anchor(135.0, 150.0, Some((135.0, 152.0))), None);
        // Too short backward span (< VIS_FIRST): no rebase.
        assert_eq!(rebase_backward_anchor(150.0, 150.0, Some((140.0, 152.0))), None);
    }
}

#[cfg(test)]
mod visual_tests;
