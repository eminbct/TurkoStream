//! Subtitle panel, coordinator, OpenSubtitles discovery, automatic/manual
//! audio sync, and next-episode TR subtitle preload — all off-thread work
//! marshalled back to the UI through the shared tokio runtime.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::bridge::panels::refresh_panel;
use crate::bridge::persist;
use crate::bridge::playback::{self, Helper};
use crate::bridge::runtime;
use crate::bridge::subfiles::{self, SubItem};
use crate::error::LogErr;
use crate::mpv::player::MpvPlayer;
use crate::services;
use crate::services::fusion::{self, HttpCtx};
use crate::services::opensubtitles::{Fit, SubResult};
use crate::services::sub_sync;
use crate::services::tracks::TracksService;
use crate::state::{AppState, MpvState};
use crate::util;
use crate::{MainWindow, Shell, SubSearchRow};

/// Raw online search results behind the search list, so a download looks up by index.
fn search_store() -> &'static Mutex<Vec<SubResult>> {
    static S: OnceLock<Mutex<Vec<SubResult>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

thread_local! {
    static SEARCH_TITLE: RefCell<String> = const { RefCell::new(String::new()) };
    static SEARCH_GENERATION: Cell<u64> = const { Cell::new(0) };
}

/// Bumped on every file change; the coordinator task checks it after each await.
static COORD_GENERATION: AtomicU64 = AtomicU64::new(0);

fn coord_current(generation: u64) -> bool {
    COORD_GENERATION.load(Ordering::SeqCst) == generation
}

fn next_search_generation() -> u64 {
    SEARCH_GENERATION.with(|g| {
        g.set(g.get() + 1);
        g.get()
    })
}

/// Cancels the running embedded-subtitle translation (one at a time).
static COORD_CANCEL: Mutex<Option<tokio::sync::watch::Sender<bool>>> = Mutex::new(None);

fn next_coord_generation() -> u64 {
    if let Ok(mut c) = COORD_CANCEL.lock() {
        if let Some(old) = c.take() {
            let _ = old.send(true);
        }
    }
    COORD_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// A cancel receiver tied to the current generation: it fires when the next file starts.
fn coord_cancel_rx() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    if let Ok(mut c) = COORD_CANCEL.lock() {
        *c = Some(tx);
    }
    rx
}

/// Bitmap subtitle codecs cannot be translated as text.
fn is_text_sub_codec(codec: &str) -> bool {
    let c = codec.to_ascii_lowercase();
    matches!(c.as_str(), "ass" | "ssa" | "subrip" | "srt" | "webvtt" | "vtt" | "mov_text"
        | "text" | "ttml" | "microdvd" | "sami" | "subviewer" | "realtext" | "mpl2" | "jacosub" | "pjs" | "vplayer")
}

fn is_bitmap_sub_codec(codec: &str) -> bool {
    matches!(
        codec.trim().to_ascii_lowercase().as_str(),
        "hdmv_pgs_subtitle" | "pgssub" | "dvd_subtitle" | "dvdsub" | "dvb_subtitle"
    )
}

fn no_source_note(tracks: &[TrackInfo]) -> &'static str {
    if tracks.iter().any(|t| t.track_type == "sub" && is_bitmap_sub_codec(&t.codec)) {
        "Yalnızca görsel (PGS) altyazı var; metin çevirisi yapılamaz."
    } else {
        "Çevrilebilir gömülü metin altyazı bulunamadı."
    }
}

pub(super) mod dual;
mod flow;
pub(crate) mod headless;
mod live;
mod partial;
use flow::{Policy, Target, Io};
use services::tracks::TrackInfo;

fn hearing(t: &TrackInfo) -> bool {
    let name = t.title.to_lowercase();
    ["sdh", "hearing", "işitme", "[cc]"].iter().any(|v| name.contains(v))
}

fn native_rank(t: &TrackInfo) -> (bool,bool,bool,i64) {
    (t.external, hearing(t), !t.selected, t.id)
}

fn is_translatable_track(t: &services::tracks::TrackInfo) -> bool {
    t.track_type == "sub"
        && is_text_sub_codec(&t.codec)
        && !t.forced_only()
        && !is_full_tr(t)
        && (t.external || t.ff_index.is_some_and(|i| i >= 0))
}

/// Order among sources: English first, then without sound descriptions.
fn source_rank(t: &services::tracks::TrackInfo) -> (bool, bool, i64) {
    let en = util::same_language(&t.lang, "en") || util::same_language(&t.title, "en");
    (!en, hearing(t), t.id)
}

fn pick_translate_source(tracks: &[services::tracks::TrackInfo]) -> Option<&services::tracks::TrackInfo> {
    tracks
        .iter()
        .filter(|t| is_translatable_track(t))
        .min_by_key(|t| (t.external, source_rank(t)))
}

fn pick_selected_or_translate_source(tracks: &[services::tracks::TrackInfo]) -> Option<&services::tracks::TrackInfo> {
    tracks
        .iter()
        .find(|t| t.selected && is_translatable_track(t))
        .or_else(|| pick_translate_source(tracks))
}

/// Cache file for one translated track of one source (stable across runs).
fn translated_cache_path(source: &str, track_key: &str, ext: &str) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (source, track_key, "edge-gtx-v1").hash(&mut h);
    let dir = subfiles::cache_dir().join("auto_tr_trans");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{:016x}.{ext}", h.finish()))
}

/// Metadata passed from the catalog (or parsed from local filename) into
/// OpenSubtitles discovery and audio sync.
#[derive(Clone, Debug, Default)]
pub(crate) struct SubHint {
    /// Shown title, unique per episode ("Show — S1 · B2").
    pub title: String,
    /// Subtitle search query ("Show S01E02").
    pub query: String,
    pub season: u32,
    pub episode: u32,
    /// Release/file name (`Show.S01E02.1080p.WEB-DL-GRP`).
    pub release: String,
    /// OpenSubtitles hash and size of a remote file, when its source tells them.
    pub hash: Option<(String, u64)>,
    /// Optional per-release metadata supplied by the source.
    pub fps: Option<f64>,
    pub original_language: Option<String>,
    pub imdb_id: String,
    pub series: bool,
    pub year: i32,
    /// Isolated HTTP context of the playing video stream (for sync PCM).
    pub stream_http: Option<HttpCtx>,
}

static SEARCH_HINT: Mutex<Option<SubHint>> = Mutex::new(None);

pub(crate) fn set_search_hint(h: Option<SubHint>) {
    if let Ok(mut g) = SEARCH_HINT.lock() {
        *g = h;
    }
}

/// The hash of the playing file: read from a local one, told by the source for
/// a remote one (never read over the network here, see [`background_hash`]).
async fn file_hash(path: String, hint: &SubHint) -> Option<(String, u64)> {
    if path.is_empty() || path.contains("://") {
        return hint.hash.clone();
    }
    tokio::task::spawn_blocking(move || services::opensubtitles::compute_hash(&path).ok()).await.ok().flatten()
}

/// The last remote file hashed, by address (each translated window searches
/// again). A refused read is not repeated either.
static REMOTE_HASH: Mutex<Option<(String, Option<(String, u64)>)>> = Mutex::new(None);

/// [`file_hash`] for a search nobody waits for: a remote file whose source
/// tells no hash is read (two ranges of 64 KiB), but only while playback has
/// buffer to spare and the server serves any offset. Never a playlist.
async fn background_hash(mpv: Arc<MpvPlayer>, path: String, hint: SubHint) -> Option<(String, u64)> {
    let known = file_hash(path.clone(), &hint).await;
    if known.is_some() || !path.contains("://") {
        return known;
    }
    if let Some((_, hash)) = REMOTE_HASH.lock().ok()?.as_ref().filter(|(p, _)| *p == path) {
        return hash.clone();
    }
    let ctx = sync_source(&path, hint.stream_http.as_ref(), None).ctx;
    if !ctx.is_http()
        || playback::refresh_cap(&mpv) == crate::services::stream_caps::Seek::CacheOnly
        || !playback::may_read(&mpv, Helper::Preload)
    {
        return None;
    }
    let headers: Vec<(String, String)> = ctx.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let hash = services::opensubtitles::remote_hash(&ctx.url, &headers).await;
    tracing::info!(found = hash.is_some(), "subtitle: remote file hash");
    *REMOTE_HASH.lock().ok()? = Some((path, hash.clone()));
    hash
}

fn search_hint() -> Option<SubHint> {
    SEARCH_HINT.lock().ok().and_then(|h| h.clone())
}

pub(crate) fn stream_title() -> Option<String> {
    search_hint().map(|h| h.title).filter(|t| !t.is_empty())
}

/// `smart_sub.share_filename`, mirrored for searches off the UI thread.
static SHARE_FILENAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn build_fit(hint: &SubHint, fallback_release: &str, fps: f64, duration: f64) -> Fit {
    let (mut season, mut episode, mut series) = (hint.season, hint.episode, hint.series);
    let release = if hint.release.is_empty() { fallback_release.to_string() } else { hint.release.clone() };
    if !series && season == 0 && episode == 0 {
        if let Some(tag) = services::opensubtitles::episode_tag_of(&release) {
            season = tag.season.unwrap_or(0);
            episode = tag.episode;
            series = true;
        }
    }
    Fit {
        season,
        episode,
        release,
        fps,
        duration,
        imdb_id: hint.imdb_id.clone(),
        series,
        year: hint.year,
        share_filename: SHARE_FILENAME.load(Ordering::Relaxed),
    }
}

fn default_search_query(hint: Option<&SubHint>) -> String {
    hint.map(|h| if h.query.is_empty() { h.title.as_str() } else { h.query.as_str() })
        .filter(|q| !q.is_empty() && !q.contains("://"))
        .unwrap_or_default()
        .to_string()
}

fn norm_query(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// If the user typed a different query than the prefilled default (case/space-insensitive),
/// clear `imdb_id` and `year` so `opensubtitles::search` resolves the new title instead of
/// reusing the playing media's IMDb ID. Season/episode stay preserved.
fn fit_for_manual_search(mut fit: Fit, user_query: &str, default_query: &str) -> Fit {
    let nu = norm_query(user_query);
    if !nu.is_empty() && nu != norm_query(default_query) {
        fit.imdb_id.clear();
        fit.year = 0;
    }
    fit
}

pub(crate) fn reset_search_for_current_file(ui: &MainWindow) {
    let title = ui.get_media_title().to_string();
    let key = format!("{title}|{}", search_hint().map(|h| h.release).unwrap_or_default());
    if SEARCH_TITLE.with(|t| *t.borrow() == key) {
        return;
    }
    SEARCH_TITLE.with(|t| *t.borrow_mut() = key);
    next_search_generation();

    ui.set_search_results(ModelRc::new(VecModel::from(Vec::<SubSearchRow>::new())));
    ui.set_search_error(String::new().into());
    ui.set_sub_lang_counts(String::new().into());
    ui.set_has_searched(false);
    ui.set_searching(false);
    if let Ok(mut store) = search_store().lock() {
        store.clear();
    }
    let query = default_search_query(search_hint().as_ref());
    ui.set_search_query(query.into());
}

pub(crate) fn apply_sub_style(mpv: &MpvPlayer, app_state: &Arc<AppState>) {
    if let Ok(style) = app_state.with(|s, _| services::tracks::SubStyle::from(&s.subtitle_style)) {
        services::tracks::TracksService::set_sub_style(mpv, &style).log_err("apply subtitle style");
    }
}

pub(crate) fn push_sub_style(ui: &MainWindow, app_state: &Arc<AppState>) {
    let Ok(st) = app_state.with(|s, _| s.subtitle_style.clone()) else { return };
    ui.set_sub_font(st.font.into());
    ui.set_sub_size(st.size as i32);
    ui.set_sub_bold(st.bold);
    ui.set_sub_border_size(st.border_size as i32);
    ui.set_sub_position(st.position as i32);
    ui.set_sub_shadow(st.shadow as i32);
    let (r, g, b) = util::hex_to_rgb(&st.color);
    ui.set_sub_color(slint::Color::from_rgb_u8(r, g, b));
    ui.set_sub_color_hex(st.color.into());
    let (r, g, b) = util::hex_to_rgb(&st.border_color);
    ui.set_sub_border_color(slint::Color::from_rgb_u8(r, g, b));
    ui.set_sub_border_color_hex(st.border_color.into());
}

fn save_and_apply_sub_style(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let c = ui.get_sub_color();
    let bc = ui.get_sub_border_color();
    let style = services::tracks::SubStyle {
        font: ui.get_sub_font().to_string(),
        size: ui.get_sub_size().max(0) as u32,
        color: util::rgb_to_hex(c.red(), c.green(), c.blue()),
        border_color: util::rgb_to_hex(bc.red(), bc.green(), bc.blue()),
        border_size: ui.get_sub_border_size().max(0) as u32,
        position: ui.get_sub_position().max(0) as u32,
        bold: ui.get_sub_bold(),
        shadow: ui.get_sub_shadow().max(0) as u32,
    };
    if let Ok(m) = mpv_state.get() {
        services::tracks::TracksService::set_sub_style(m, &style).log_err("apply subtitle style");
    }
    if app_state.with(|s,_|s.subtitle_style.position != style.position).unwrap_or(false) {
        user_edit();
        ui.set_sub_note("Elle ayarlanan konum korunuyor.".into());
    }
    let _ = app_state.with(|s, _| s.subtitle_style = (&style).into());
    if let Ok(m) = mpv_state.get() { caption_layout(ui, m, app_state); }
    persist::save_debounced(app_state);
}

static FILE_TASKS: Mutex<Vec<tokio::task::AbortHandle>> = Mutex::new(Vec::new());

fn spawn_file_task(work: impl std::future::Future<Output = ()> + Send + 'static) {
    let mut tasks = FILE_TASKS.lock().unwrap_or_else(|e| e.into_inner());
    tasks.retain(|t| !t.is_finished());
    tasks.push(runtime().spawn(work).abort_handle());
}

pub(crate) fn on_end_file(ui: &MainWindow) {
    reset_for_new_file();
    ui.set_downloading_index(-1);
    ui.set_searching(false);
    SEARCH_TITLE.with_borrow_mut(String::clear);
    search_store().lock().unwrap_or_else(|e| e.into_inner()).clear();
    ui.set_search_results(ModelRc::new(VecModel::from(Vec::<SubSearchRow>::new())));
    ui.set_sub_lang_counts(String::new().into());
    SYNC_CARD.take();
    sync_clear(ui);
    translation_done(ui);
    ui.set_sub_tr_label(String::new().into());
}

pub(crate) fn reset_for_new_file() {
    AUTO_SESSION.with(|c| c.set(None));
    AUTO_PATHS.with_borrow_mut(Vec::clear);
    LATE.set(0);
    SINGLE_BUDGET.set(Arc::new(AtomicU64::new(12)));
    WORK_DIR.take();
    live::reset_accumulated();
    stop_auto();
    next_search_generation();
    for task in FILE_TASKS.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
        task.abort();
    }
    SYNC_GEN.fetch_add(1, Ordering::SeqCst);
    next_coord_generation();
}

// ---------------------------------------------------------------------------
// Event-Driven SubtitleCoordinator
// ---------------------------------------------------------------------------

thread_local! {
    // UI-thread ownership. A manual edit disarms even late track-list events.
    static AUTO_SESSION: Cell<Option<Session>> = const { Cell::new(None) };
    static READ_WAIT: RefCell<Option<(f64, tokio::sync::oneshot::Sender<()>)>> = const { RefCell::new(None) };
    static LATE: Cell<u8> = const { Cell::new(0) };
    static SINGLE_BUDGET: RefCell<Arc<AtomicU64>> = RefCell::new(Arc::new(AtomicU64::new(12)));
    static WORK_DIR: RefCell<Option<Arc<services::smartskip::stream::TempDir>>> = const { RefCell::new(None) };
    static AUTO_PATHS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static AUTO_JOB: RefCell<Option<tokio::task::AbortHandle>> = const { RefCell::new(None) };
}

/// The session (`SYNC_GEN`) whose timing check runs now; 0: none.
static SYNCING: AtomicU64 = AtomicU64::new(0);

fn syncing() -> bool {
    SYNCING.load(Ordering::SeqCst) == SYNC_GEN.load(Ordering::SeqCst)
}

fn auto_running() -> bool {
    AUTO_JOB.with_borrow(|job| job.as_ref().is_some_and(|j| !j.is_finished()))
}

fn stop_auto() {
    READ_WAIT.take();
    if let Some(job) = AUTO_JOB.take() { job.abort(); }
}

/// Turkish is wanted when it is the preferred subtitle language. A foreign
/// track picked by hand once is remembered for that stream only: earlier a
/// single pick (`remembered_sub_lang = "es"`) blocked every later automatic
/// Turkish track and translation. "Off" stays remembered.
fn wants_tr(s: &services::settings::PlayerSettings) -> bool {
    if s.remember_selections && s.remembered_sub_lang == "off" { return false; }
    prefers_tr(&s.preferred_subtitle_lang)
}

pub(crate) fn prefers_tr(preferred: &str) -> bool {
    preferred.is_empty() || util::lang_code(preferred).as_deref() == Some("tr")
}

fn is_full_tr(t: &services::tracks::TrackInfo) -> bool {
    t.track_type == "sub" && !t.forced_only()
        && util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title)).as_deref() == Some("tr")
}

#[cfg(test)]
fn native_tr(tracks: &[services::tracks::TrackInfo]) -> Option<&services::tracks::TrackInfo> {
    native_tr_by(tracks, |_| false)
}

/// The Turkish track the flow would try first (`flow::run`): a local text
/// sidecar whose cues do not cover the video ranks after every other one.
/// Without this, a wrong-span `.srt` that was selected first stays "native"
/// and a correct `.vtt` arriving later never re-runs the coordinator.
fn native_tr_by(
    tracks: &[services::tracks::TrackInfo],
    bad_span: impl Fn(&services::tracks::TrackInfo) -> bool,
) -> Option<&services::tracks::TrackInfo> {
    tracks.iter().filter(|t| is_full_tr(t) && !generated(t))
        .min_by_key(|t| (bad_span(t), native_rank(t)))
}

thread_local! {
    /// Sidecars are written once; their span verdict per video duration is cached.
    static SPAN_SEEN: RefCell<std::collections::HashMap<(String, u64), bool>> = RefCell::new(std::collections::HashMap::new());
}

fn span_bad_for(duration_s: f64) -> impl Fn(&services::tracks::TrackInfo) -> bool {
    move |t| {
        if !(t.external && is_text_sub_codec(&t.codec) && !t.external_filename.contains("://")) {
            return false;
        }
        let key = (normalized(&t.external_filename), duration_s.max(0.0).round() as u64);
        !SPAN_SEEN.with_borrow_mut(|seen| {
            *seen.entry(key).or_insert_with(|| subtitle_span_ok(std::path::Path::new(&t.external_filename), duration_s))
        })
    }
}

fn native_tr_now<'a>(m: &MpvPlayer, tracks: &'a [services::tracks::TrackInfo]) -> Option<&'a services::tracks::TrackInfo> {
    native_tr_by(tracks, span_bad_for(m.get::<f64>("duration").unwrap_or_default()))
}

fn caption_position(saved: u32, limit: i32, text: bool) -> u32 {
    if text && limit < 100 { saved.min(limit.max(0) as u32) } else { saved }
}

fn caption_layout(ui: &MainWindow, m: &MpvPlayer, app: &Arc<AppState>) {
    if !ui.get_has_file() { return; }
    let Ok(saved) = app.with(|s, _| s.subtitle_style.position) else { return };
    let sid = m.get::<i64>("sid").ok();
    let tracks = TracksService::get_all(m);
    let selected = tracks.iter().find(|t| t.track_type == "sub" && t.selected && Some(t.id) == sid);
    let visible = m.get::<bool>("sub-visibility").unwrap_or(false);
    let text = selected.is_some_and(|t| is_text_sub_codec(&t.codec));
    ui.set_sub_active(selected.is_some() && visible);
    let pos = caption_position(saved, ui.get_caption_limit(), text && visible);
    m.set("sub-pos", f64::from(pos)).log_err("caption layout");
    dual::place(m, ui.get_caption_top());
    tracing::debug!(visible, selected = selected.is_some(), text,
        tr = selected.is_some_and(|t| util::same_language(&t.lang, "tr")),
        time = m.get::<f64>("time-pos").unwrap_or_default(),
        cue = m.get_property_string("sub-text").is_ok_and(|v| !v.is_empty()), "mpv subtitle state");
}

#[derive(Clone,Copy)]
struct Session {
    native: Option<i64>,
    source: Option<i64>,
    epoch: u64,
    resume: f64,
    manual: bool,
    translate_only: bool,
    settled: bool,
}

impl Session {
    fn reconsider(self, tracks:&[TrackInfo], bad_span: impl Fn(&TrackInfo)->bool)->bool {
        let native = native_tr_by(tracks, bad_span).map(|t|t.id);
        let source = pick_translate_source(tracks).map(|t|t.id);
        !self.manual && (native.is_some() && native != self.native
            || native.is_none() && self.native.is_none() && source.is_some() && source != self.source && !self.settled)
    }
}

fn normalized(path: &str) -> String {
    let p = path.replace('\\', "/");
    p.trim_start_matches("//?/").trim_start_matches("file:///").to_lowercase()
}

fn generated(t: &TrackInfo) -> bool {
    t.external && AUTO_PATHS.with_borrow(|paths| paths.contains(&normalized(&t.external_filename)))
}

fn sources(m: &MpvPlayer) -> Vec<TrackInfo> {
    independent(&TracksService::get_all(m))
}

fn independent(all:&[TrackInfo])->Vec<TrackInfo> {
    all.iter().filter(|t| t.track_type=="sub" && !generated(t) &&
        !(t.external && all.iter().any(|a| a.external && a.track_type=="audio"
            && !a.external_filename.is_empty() && a.external_filename==t.external_filename))).cloned().collect()
}

pub(super) fn tracks_changed(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>) {
    let Ok(m) = ms.get() else { return };
    dual::sync(m, app);
    caption_layout(ui, m, app);
    sync_card_follows(ui, m);
    if let Some(s) = AUTO_SESSION.get().filter(|s| !s.manual && LATE.get() < 4) {
        if s.reconsider(&sources(m), span_bad_for(m.get::<f64>("duration").unwrap_or_default())) {
            LATE.set(LATE.get()+1);
            coordinate_for_file(ui, ms, app);
        }
    }
    if ui.get_active_panel() == "sub" { refresh_panel(ui, ms, app, "sub"); }
}

// Existing time events wake the next bounded read. No idle timer or worker.
pub(super) fn on_time(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>, t: f64) {
    if let Some(s) = AUTO_SESSION.get() {
        if s.epoch != crate::mpv::events::analysis_epoch() {
            if syncing() {
                // The timing of the whole file does not depend on the position:
                // a seek (SmartSkip's own among them) must not end the check.
                AUTO_SESSION.set(Some(Session { epoch: crate::mpv::events::analysis_epoch(), ..s }));
            } else if s.translate_only && !s.settled && s.source.is_some() {
                // An explicit translation follows the seek on the same source.
                start(ui, ms, app, true, true, s.source);
            } else if s.manual || s.settled && !s.resume.is_finite() && !auto_running() {
                stop_auto();
                next_coord_generation();
                AUTO_SESSION.set(if s.manual { None } else { Some(Session { epoch:crate::mpv::events::analysis_epoch(), ..s }) });
                if s.manual || ui.get_sub_note().contains("denetleniyor") { ui.set_sub_note("Konum değişti. Mevcut altyazı korundu.".into()); }
            } else { coordinate_for_file(ui,ms,app); }
        } else if t >= s.resume {
            if s.translate_only {
                start(ui, ms, app, true, true, s.source);
            } else {
                coordinate_for_file(ui, ms, app);
            }
        } else {
            READ_WAIT.with_borrow_mut(|wait| {
                let Some((next, tx)) = wait else { return };
                if tx.is_closed() { *wait = None; return; }
                if t < *next { return; }
                *next = t + 1.;
                if !fusion::sync::analysis_active() && ms.get().is_ok_and(|m| playback::may_read(m, Helper::Thumb)) {
                    if let Some((_, tx)) = wait.take() { let _ = tx.send(()); }
                }
            });
        }
    }
}

fn episode_key(h: &SubHint) -> String {
    super::sources::digest((&h.imdb_id, &h.query, h.year, h.series, h.season, h.episode))
}

pub(crate) fn coordinate_for_file(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>) {
    start(ui, ms, app, false, false, None);
}

/// `pin` keeps a translate-only session on the same source track across
/// windows: once its translation is shown, the original is no longer selected.
fn start(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>, manual: bool, translate_only: bool, pin: Option<i64>) {
    stop_auto();
    AUTO_SESSION.set(None);
    let generation = next_coord_generation();
    let edit = SYNC_GEN.fetch_add(1, Ordering::SeqCst)+1;
    clear_preview(None);
    let Ok(m) = ms.get().map(Arc::clone) else { return };
    caption_layout(ui, &m, app);
    let Ok(policy) = app.with(|s, _| {
        if translate_only {
            Policy::translate_only(s)
        } else {
            Policy::read(s, super::tracks::user_picked_sub(), manual)
        }
    }) else { return };
    if let Some(reason) = policy.blocked {
        tracing::info!(note = reason, "subtitle: coordinator blocked");
        ui.set_sub_note(reason.into());
        return;
    }
    let Ok(path) = m.get_property_string("path") else { return };
    if path.is_empty() { return; }
    let mut tracks = sources(&m);
    let native = native_tr_now(&m, &tracks).map(|t| t.id);
    let source = if translate_only {
        let id = pin
            .filter(|id| tracks.iter().any(|t| t.id == *id && is_translatable_track(t)))
            .or_else(|| pick_selected_or_translate_source(&tracks).map(|t| t.id));
        // flow::run re-picks the selected track; mark the pinned one.
        if let Some(id) = id {
            for t in &mut tracks { t.selected = t.id == id; }
        }
        id
    } else {
        pick_translate_source(&tracks).map(|t| t.id)
    };
    // No text track of its own: the flow looks for one online
    // (`flow::Io::online_source`) before giving up.
    let epoch = crate::mpv::events::analysis_epoch();
    AUTO_SESSION.set(Some(Session { native, source, epoch, resume:f64::INFINITY, manual, translate_only, settled:false }));
    let counted = source.and_then(|id| tracks.iter().find(|t| t.id == id)).map(|t| (t.id, translation_label(t)));
    if let Some((id, label)) = counted.as_ref().filter(|_| translate_only) {
        TRANSLATING.set(generation);
        translation_progress(ui, *id, 0, 0, label);
    } else {
        ui.set_sub_tr_label(String::new().into());
    }
    let translating = counted.as_ref().map(|_| TranslationShown(ui.as_weak(), generation));
    let shown_on = ui.as_weak();
    ui.set_sub_note("Altyazı izleri denetleniyor…".into());
    let mut hint = search_hint().unwrap_or_default();
    if hint.query.contains("://") {hint.query.clear();}
    if manual && !translate_only && hint.query.is_empty() {
        reset_search_for_current_file(ui);
        hint.query=ui.get_search_query().trim().to_owned();
    }
    let title = ui.get_media_title().to_string();
    let fit = build_fit(&hint,&title,m.get::<f64>("container-fps").unwrap_or_default(),m.get::<f64>("duration").unwrap_or_default());
    let job = live::Live::new(ui,ms,app,m,path,hint,edit,epoch,generation,policy,fit.duration);
    let handle = runtime().spawn(async move {
        let _translating = translating;
        let mut job = job;
        let mut tracks = tracks;
        let native_embedded = native.is_some_and(|id| tracks.iter().any(|t| t.id == id && !t.external));
        if !manual && !native_embedded && super::catalog::waiting_for_subs() {
            // A Turkish track that is already here is checked now; the ones
            // still downloading are looked at if its timing is not proven.
            for _ in 0..5 {
                let ready = |t: &services::tracks::TrackInfo| policy.sync && flow::ready_tr(t);
                if tracks.iter().any(ready) { break; }
                let done = tokio::time::timeout(Duration::from_millis(500), super::catalog::subs_ready()).await.is_ok();
                let Some(updated) = job.refresh_tracks().await else {return};
                tracks = updated;
                if done { break; }
            }
        }
        if !job.current() { return; }
        let near = job.position();
        tokio::select! {
            () = async { flow::run(&mut job,policy,&tracks,&fit,near).await; } => {}
            () = count_translation(shown_on, generation, counted) => {}
        }
        job.recover_partial();
    });
    AUTO_JOB.set(Some(handle.abort_handle()));
}

// ---------------------------------------------------------------------------
// Manual & Automatic Fusion/VAD/ALASS Subtitle Sync
// ---------------------------------------------------------------------------

/// Bumped on every new file and every manual sync: a sync run whose
/// generation is stale stops at its next window.
static SYNC_GEN: AtomicU64 = AtomicU64::new(0);

// Changing back to the same track or delay still invalidates queued work.
pub(super) fn user_edit() -> u64 {
    AUTO_SESSION.with(|c| c.set(None));
    live::restore_secondary_pin();
    live::restore_reference_pin();
    stop_auto();
    next_coord_generation();
    let edit = SYNC_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    clear_preview(None);
    edit
}

/// Playback first: a sync run reads audio only while its generation is
/// current, the same file is playing, and the network budget admits `who`
/// (local files always pass).
fn sync_gate(mpv: Arc<MpvPlayer>, video_path: String, generation: u64, who: Helper) -> impl Fn() -> bool + Send + Sync {
    move || {
        SYNC_GEN.load(Ordering::SeqCst) == generation
            && mpv.get_property_string("path").unwrap_or_default() == video_path
            && playback::may_read(&mpv, who)
    }
}

/// The audio the subtitle is aligned to, as a stream of the video file
/// (`0:<ff-index>`; inner `None`: the first audio stream). The file's own
/// selected stream when it plays: a multi-audio release whose first stream is
/// another language would not correlate. A Fusion dub (external) runs on its
/// own clock until Fusion's map: the stream it replaced is read instead, on
/// the video's clock, so Fusion's delay is never applied a second time.
/// When Fusion external audio is active and `fusion_orig` is unknown, falls
/// back to the default-flagged internal track, else original-language (non-TR /
/// `eng`), else the first internal audio track.
#[cfg(test)]
fn reference_audio_stream(tracks: &[services::tracks::TrackInfo], aid: Option<i64>, fusion_orig: Option<i64>) -> Option<Option<u32>> {
    reference_audio_stream_with(tracks, aid, fusion_orig, None, None)
}

fn reference_audio_stream_with(
    tracks: &[services::tracks::TrackInfo],
    aid: Option<i64>,
    fusion_orig: Option<i64>,
    default_aid: Option<i64>,
    orig_lang: Option<&str>,
) -> Option<Option<u32>> {
    let idx = |t: &services::tracks::TrackInfo| t.ff_index.and_then(|i| u32::try_from(i).ok());
    let internal = || tracks.iter().filter(|t| t.track_type == "audio" && !t.external);
    let is_tr = |lang: &str| {
        let l = lang.trim().to_ascii_lowercase();
        matches!(l.as_str(), "tr" | "tur" | "turkish")
    };
    let is_orig = |t: &services::tracks::TrackInfo| -> bool {
        if let Some(ol) = orig_lang.map(str::trim).filter(|s| !s.is_empty()) {
            util::same_language(&t.lang, ol)
        } else {
            let l = t.lang.trim().to_ascii_lowercase();
            !l.is_empty() && !is_tr(&l)
        }
    };
    if orig_lang.is_some_and(|l| !l.is_empty() && l != "und") {
        if let Some(t) = internal().filter(|t| is_orig(t)).min_by_key(|t| {
            (idx(t).is_none(), Some(t.id) != fusion_orig, Some(t.id) != aid, Some(t.id) != default_aid)
        }) {
            return idx(t).map(Some).or_else(|| (internal().count() == 1).then_some(None));
        }
    }
    match aid.and_then(|a| tracks.iter().find(|t| t.track_type == "audio" && t.id == a)) {
        Some(t) if !t.external => idx(t).map(Some).or_else(|| (internal().count() == 1).then_some(None)),
        _ => {
            if let Some(o) = fusion_orig.and_then(|o| internal().find(|t| t.id == o)) {
                return idx(o).map(Some).or_else(|| (internal().count() == 1).then_some(None));
            }
            let internals: Vec<&services::tracks::TrackInfo> = internal().collect();
            if internals.is_empty() {
                return None;
            }
            if internals.len() == 1 {
                return Some(idx(internals[0]));
            }
            // 1) Default-flagged internal audio track.
            if let Some(t) = default_aid.and_then(|d| internals.iter().copied().find(|t| t.id == d)) {
                if let Some(ff) = idx(t) {
                    return Some(Some(ff));
                }
            }
            // 2) Original-language internal audio track (explicit orig_lang, else non-TR preferring eng/en).
            let orig_pick = internals
                .iter()
                .copied()
                .filter(|t| idx(t).is_some() && is_orig(t))
                .min_by_key(|t| {
                    let l = t.lang.trim().to_ascii_lowercase();
                    (!(l == "eng" || l == "en"), t.id)
                });
            if let Some(t) = orig_pick {
                return idx(t).map(Some);
            }
            // 3) First internal audio track.
            internals.iter().copied().find_map(|t| idx(t).map(Some))
        }
    }
}

fn default_audio_track_id(mpv: &MpvPlayer) -> Option<i64> {
    let json = mpv.get_property_string("track-list").ok()?;
    let arr = serde_json::from_str::<serde_json::Value>(&json).ok()?;
    arr.as_array()?.iter().find_map(|v| {
        let is_audio = v.get("type").and_then(serde_json::Value::as_str) == Some("audio");
        let external = v.get("external").and_then(serde_json::Value::as_bool).unwrap_or(false);
        let is_default = v.get("default").and_then(serde_json::Value::as_bool).unwrap_or(false);
        (is_audio && !external && is_default)
            .then(|| v.get("id").and_then(serde_json::Value::as_i64))
            .flatten()
    })
}

fn current_reference_audio(mpv: &MpvPlayer) -> Option<Option<u32>> {
    let tracks = TracksService::get_all(mpv);
    // Prefer explicit container metadata and mpv's original disposition.
    // If both are absent, an active non-TR subtitle can identify its audio
    // counterpart when the user listens to a Turkish dub.
    let original = search_hint().and_then(|h| h.original_language).filter(|l| util::lang_code(l).is_some())
        .or_else(|| ["metadata/by-key/original_language", "metadata/by-key/ORIGINAL_LANGUAGE"]
            .iter().find_map(|key| mpv.get_property_string(key).ok().filter(|l| util::lang_code(l).is_some())))
        .or_else(|| {
            let list = mpv.get_property_string("track-list").ok()?;
            let json: serde_json::Value = serde_json::from_str(&list).ok()?;
            let t = json.as_array()?.iter().find(|t| t["type"] == "audio" && t["external"] != true && t["original"] == true)?;
            t["lang"].as_str().filter(|l| !l.is_empty() && *l != "und").map(str::to_owned)
        })
        .or_else(|| {
            let active = tracks.iter().find(|t| t.track_type == "audio" && t.selected && !t.external)?;
            if !util::same_language(&active.lang, "tr") { return None; }
            tracks.iter().find(|t| t.track_type == "sub" && t.selected && !t.lang.is_empty()
                && t.lang != "und" && !util::same_language(&t.lang, "tr")).map(|t| t.lang.clone())
        });
    reference_audio_stream_with(
        &tracks,
        mpv.get::<i64>("aid").ok(),
        crate::bridge::fusion::original_aid(),
        default_audio_track_id(mpv),
        original.as_deref(),
    )
}

fn sync_source(video_path: &str, stream_http: Option<&HttpCtx>, stream: Option<u32>) -> fusion::sync::Source {
    let ctx = stream_http
        .filter(|h| h.url == video_path)
        .cloned()
        .unwrap_or_else(|| HttpCtx::from_pairs(video_path, std::iter::empty(), None));
    fusion::sync::Source { ctx, stream }
}

/// A remote external text subtitle track (e.g. from a catalog plugin) whose
/// timing can serve as a reference on remote streams. Never picks local files:
/// those are either generated translation/synced outputs or the user's own
/// subtitle being aligned.
fn pick_external_reference(tracks: &[TrackInfo]) -> Option<&TrackInfo> {
    tracks
        .iter()
        .filter(|t| {
            t.track_type == "sub"
                && t.external
                && is_text_sub_codec(&t.codec)
                && (t.external_filename.starts_with("http://")
                    || t.external_filename.starts_with("https://"))
        })
        .filter(|t| {
            let l = t.title.to_lowercase();
            !t.forced_only() && !l.contains("commentary") && !l.contains("yorum")
        })
        .min_by_key(|t| {
            let l = t.title.to_lowercase();
            (l.contains("sdh") || l.contains("hearing") || l.contains("işitme"), t.id)
        })
}

/// Whether a local external subtitle file covers a plausible fraction of a
/// feature-length video (`>= 65%` and `<= 125%` of `duration_s`). Used to
/// demote wrong-episode/short plugin `.srt` files behind matching `.vtt` ones
/// and to keep broken foreign tracks out of `pick_plugin_local_reference`.
pub(super) fn subtitle_span_ok(path: &std::path::Path, duration_s: f64) -> bool {
    if !duration_s.is_finite() || duration_s < 600.0 {
        return true;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() == 0 || meta.len() > 16 * 1024 * 1024 {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let ext = path.extension().and_then(|e| e.to_str());
    let Ok(doc) = services::subtitle_extract::SubDoc::parse_bytes(&bytes, ext, "", false) else {
        return false;
    };
    if doc.cues.len() < 12 {
        return false;
    }
    let max_end_s = doc.cues.iter().map(|c| c.end_ms).max().unwrap_or(0) as f64 / 1000.0;
    max_end_s >= duration_s * 0.65 && max_end_s <= duration_s * 1.25
}

fn is_under_dir(path: &str, dir: &std::path::Path) -> bool {
    let p = normalized(path);
    let mut base = normalized(&dir.to_string_lossy());
    if !base.ends_with('/') {
        base.push('/');
    }
    p.starts_with(&base) && p.len() > base.len() && !p[base.len()..].contains("..")
}

/// Best non-Turkish plugin-downloaded local text subtitle inside `tmp/subs/`.
/// Strictly scoped to `subs_dir` so user local files and generated translation
/// or synced outputs under `sub_cache/` are never picked as a timing reference.
fn pick_plugin_local_reference<'a>(
    tracks: &'a [TrackInfo],
    subs_dir: &std::path::Path,
    duration_s: f64,
) -> Option<&'a TrackInfo> {
    tracks
        .iter()
        .filter(|t| {
            t.track_type == "sub"
                && t.external
                && is_text_sub_codec(&t.codec)
                && !t.external_filename.contains("://")
                && !is_full_tr(t)
                && is_under_dir(&t.external_filename, subs_dir)
        })
        .filter(|t| {
            let l = t.title.to_lowercase();
            !t.forced_only() && !l.contains("commentary") && !l.contains("yorum")
        })
        .filter(|t| subtitle_span_ok(std::path::Path::new(&t.external_filename), duration_s))
        .min_by_key(|t| {
            let en = util::same_language(&t.lang, "en") || util::same_language(&t.title, "en");
            (!en, hearing(t), t.id)
        })
}

/// Dialogue spans of an external plugin subtitle track: prefers a remote HTTP
/// track (using origin-safe headers), then falls back to an already-downloaded
/// non-Turkish plugin subtitle in `tmp/subs/` (0 network bytes, ~3 ms).
async fn external_reference(
    mpv: &MpvPlayer,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    duration_s: f64,
) -> Option<Vec<(f64, f64)>> {
    if !video_path.contains("://") {
        return None;
    }
    let tracks = TracksService::get_all(mpv);
    if let Some(t) = pick_external_reference(&tracks) {
        let url = &t.external_filename;
        let hdrs = live::sub_request_headers(url, stream_http);
        if let Ok(Ok(bytes)) = tokio::time::timeout(
            Duration::from_secs(10),
            subfiles::get_bytes(url, &hdrs, url),
        )
        .await
        {
            if !bytes.is_empty() && bytes.len() <= 16 * 1024 * 1024 && !bytes.starts_with(b"#EXTM3U") {
                if let Ok(doc) = services::subtitle_extract::SubDoc::parse_bytes(&bytes, None, "", false) {
                    return Some(sub_sync::dialogue_spans(&doc));
                }
            }
        }
    }
    let subs_dir = super::catalog::app_data_dir().join("tmp").join("subs");
    let local_path = pick_plugin_local_reference(&tracks, &subs_dir, duration_s)
        .map(|t| t.external_filename.clone())?;
    let bytes = tokio::fs::read(&local_path).await.ok()?;
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 || bytes.starts_with(b"#EXTM3U") {
        return None;
    }
    let doc = services::subtitle_extract::SubDoc::parse_bytes(&bytes, None, "", false).ok()?;
    Some(sub_sync::dialogue_spans(&doc))
}

fn three_spread(starts: &[f64]) -> Vec<f64> {
    if starts.len() <= 3 {
        starts.to_vec()
    } else {
        vec![starts[0], starts[starts.len() / 2], starts[starts.len() - 1]]
    }
}

/// Try dumping buffered ranges of `t` from mpv's demuxer cache when HTTP window
/// reads fail or are disallowed (`CacheOnly` / `Transport::Bounded`).
async fn remote_embedded_cache_dump(
    mpv: &Arc<MpvPlayer>,
    video_path: &str,
    t: &TrackInfo,
    fmt: &str,
    tracks: &[TrackInfo],
    chosen: &[f64],
) -> Option<(Vec<f64>, Vec<(f64, f64)>)> {
    // Reads the buffered part again: never with a short buffer.
    if playback::may_read(mpv, Helper::Fusion) {
        live::pin_wanted_reference(mpv, video_path);
    }
    let sid = mpv.get::<i64>("sid").ok();
    let sec_sid = mpv.get::<i64>("secondary-sid").ok();
    if !live::demuxed_now(mpv, t) {
        return None;
    }
    let sub_ordinal = live::embedded_sub_ordinal(tracks, t, &[sid, sec_sid])?;
    // A track pinned as the sync reference has packets only from its pin on.
    let since = live::reference_pin_since(video_path, t.id);
    // Slices begin where playback is (or the pin was): only a slice holding a
    // cue that was on screen can have its clock checked.
    let mut points = Vec::with_capacity(chosen.len() + 1);
    points.extend(since.or_else(|| mpv.get::<f64>("time-pos").ok().map(|p| (p - 5.0).max(0.0))));
    points.extend_from_slice(chosen);
    let cache_plan = || {
        mpv.get_property_string("demuxer-cache-state")
            .ok()
            .as_deref()
            .and_then(services::smartskip::stream::parse_cache_state)
            .map(|cs| plan_cache_slices(&cs.ranges, &points, since))
            .unwrap_or_default()
    };
    let mut slices = cache_plan();
    let cancel = coord_cancel_rx_shared();
    // Cues seen on screen while waiting: they put the dumps on mpv's clock.
    let mut shown: Vec<(String, f64)> = Vec::new();
    let see = |shown: &mut Vec<(String, f64)>| {
        if let Some(c) = live::shown_cue(mpv, t.id).filter(|c| shown.last() != Some(c)) {
            shown.push(c);
        }
    };
    if since.is_some() {
        // Freshly pinned: the cache is still filling from the pin position.
        let deadline = std::time::Instant::now() + REFERENCE_FILL_WAIT;
        while slice_windows(&slices) < 2 && std::time::Instant::now() < deadline {
            if *cancel.borrow() || mpv.get_property_string("path").ok().as_deref() != Some(video_path) {
                return None;
            }
            see(&mut shown);
            tokio::time::sleep(Duration::from_millis(500)).await;
            slices = cache_plan();
        }
    }
    if slices.is_empty() {
        return None;
    }
    tracing::info!(slices = ?slices, since = ?since, "sub_sync: remote embedded cache dump plan");
    let mut used_starts = Vec::new();
    let mut cues = Vec::new();
    for (a, b, windows) in slices {
        if *cancel.borrow() {
            return None;
        }
        let m = mpv.clone();
        let expected_path = video_path.to_owned();
        let id = t.id;
        let dumped = tokio::task::spawn_blocking(move || {
            let dir = services::smartskip::stream::TempDir::new("sub-ref").ok()?;
            let alive = || {
                m.get_property_string("path").ok().as_deref() == Some(expected_path.as_str())
                    && (m.get::<i64>("sid").ok() == Some(id) || live::secondary_held(&m, id))
            };
            let path = services::smartskip::stream::dump_slice(&m, &dir.0, a, b, &alive).ok()?;
            Some((dir, path))
        })
        .await
        .ok()
        .flatten();
        let Some((dir, path)) = dumped else { continue };
        let doc = tokio::time::timeout(
            Duration::from_secs(15),
            services::subtitle_extract::dump_text(&path, fmt, a, b - a, sub_ordinal, cancel.clone()),
        )
        .await
        .ok()
        .flatten();
        drop(dir);
        if let Some(mut doc) = doc.filter(|d| !d.cues.is_empty()) {
            doc.apply_affine(1.0, a);
            // A dump starts at a keyframe or an earlier packet and its clock
            // can be off by a part of a second, which would go straight into
            // the correction. Compare it with the cue mpv shows.
            let deadline = std::time::Instant::now() + CLOCK_CHECK_WAIT;
            let clock = loop {
                see(&mut shown);
                let found = shown.iter().rev().find_map(|(text, at)| live::calibration_match(&doc, text, *at));
                let playing = mpv.get::<f64>("time-pos").is_ok_and(|p| p >= a && p < b)
                    && !mpv.get::<bool>("pause").unwrap_or(false);
                if found.is_some() || !playing || *cancel.borrow() || std::time::Instant::now() >= deadline {
                    break found;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            };
            tracing::info!(from = a, seen = shown.len(), offset_ms = ?clock.map(|o| (o * 1000.0).round() as i64), "sub_sync: reference clock check");
            if let Some(off) = clock.filter(|o| o.abs() >= 0.02) {
                doc.apply_affine(1.0, off);
            }
            used_starts.extend(windows);
            cues.extend(sub_sync::dialogue_spans(&doc));
            if used_starts.len() >= 3 && sub_sync::sampled_reference_usable(&cues, &used_starts) {
                break;
            }
        }
    }
    (!cues.is_empty()).then_some((used_starts, cues))
}

/// How long a freshly pinned reference track may take to fill enough cache.
const REFERENCE_FILL_WAIT: Duration = Duration::from_secs(20);

/// How long a cache dump waits for a cue on screen to check its clock.
const CLOCK_CHECK_WAIT: Duration = Duration::from_secs(8);

fn slice_windows(slices: &[(f64, f64, Vec<f64>)]) -> usize {
    slices.iter().map(|s| s.2.len()).sum()
}

/// Cached slices `(a, b)` to dump for a sampled text reference, with the
/// `WIN_S` window starts each one covers. Slices start at the `chosen`
/// sample points the cache holds, else at the cached ranges' starts; nothing
/// before `since` (packets cached only from there). A range holding two
/// windows is dumped once as two adjacent, non-overlapping windows, so one
/// long buffered stretch still gives the solver its two independent votes.
fn plan_cache_slices(ranges: &[(f64, f64)], chosen: &[f64], since: Option<f64>) -> Vec<(f64, f64, Vec<f64>)> {
    const MIN_SLICE: f64 = 15.0;
    const SINGLE: f64 = 60.0;
    const MAX_SLICES: usize = 3;
    let win = sub_sync::WIN_S;
    let from = since.unwrap_or(0.0);
    let ranges: Vec<(f64, f64)> = ranges
        .iter()
        .map(|&(rs, re)| (rs.max(from), re))
        .filter(|&(rs, re)| re - rs >= MIN_SLICE)
        .collect();
    // Clear of the first window's end even after float rounding.
    const GAP: f64 = 0.5;
    let slice = |a: f64, re: f64| -> Option<(f64, f64, Vec<f64>)> {
        let pair = 2.0 * win + GAP;
        if re - a >= pair {
            Some((a, a + pair, vec![a, a + win + GAP]))
        } else if re - a >= MIN_SLICE {
            Some((a, (a + SINGLE).min(re), vec![a]))
        } else {
            None
        }
    };
    let mut out: Vec<(f64, f64, Vec<f64>)> = Vec::new();
    // Overlapping windows are not independent evidence (the solver refuses them).
    let push = |out: &mut Vec<(f64, f64, Vec<f64>)>, s: Option<(f64, f64, Vec<f64>)>| {
        if let Some(s) = s.filter(|s| !out.iter().any(|o| o.0 < s.1 && s.0 < o.1)) {
            out.push(s);
        }
    };
    for &s in chosen {
        if let Some(&(rs, re)) = ranges.iter().find(|&&(rs, re)| rs <= s + 0.05 && re >= s + MIN_SLICE) {
            push(&mut out, slice(s.max(rs), re));
        }
    }
    if slice_windows(&out) < 2 {
        for &(rs, re) in &ranges {
            push(&mut out, slice(rs, re));
        }
    }
    out.truncate(MAX_SLICES);
    out
}

/// Sampled dialogue spans from an embedded text track of a remote stream:
/// tries up to 3 candidate embedded text tracks in `pick_reference_subs` order,
/// taking the first that yields >= 150 voiced frames (or lines). Falls back to
/// mpv's demuxer cache dump when HTTP window reads fail or are disallowed.
async fn remote_embedded_reference(
    mpv: &Arc<MpvPlayer>,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    starts: &[f64],
    gate: &(dyn Fn() -> bool + Send + Sync),
) -> Option<SampledText> {
    if !video_path.contains("://") || starts.is_empty() {
        return None;
    }
    let ctx = sync_source(video_path, stream_http, None).ctx;
    if !ctx.is_http() {
        return None;
    }
    let seek_cap = playback::refresh_cap(mpv);
    let http_allowed = seek_cap != crate::services::stream_caps::Seek::CacheOnly
        && crate::services::stream_caps::file_options(&ctx.url).is_none();
    let tracks = TracksService::get_all(mpv);
    let candidates = pick_reference_subs(&tracks);
    if candidates.is_empty() {
        return None;
    }
    let chosen = three_spread(starts);
    for t in candidates.into_iter().take(3) {
        let Some(ff_index) = t.ff_index.filter(|&i| i >= 0) else { continue };
        let fmt = match t.codec.to_lowercase().as_str() {
            "ass" | "ssa" => "ass",
            "webvtt" | "vtt" => "vtt",
            _ => "srt",
        };
        let mut cues = Vec::new();
        let mut used_starts = chosen.clone();
        if http_allowed && !live::http_window_failed(video_path) && gate() {
            for &s in &chosen {
                if !gate() {
                    break;
                }
                let doc = tokio::time::timeout(
                    Duration::from_secs(20),
                    services::subtitle_extract::window(
                        video_path,
                        ff_index,
                        &t.codec,
                        fmt,
                        s,
                        60.0,
                        Some(&ctx),
                        coord_cancel_rx_shared(),
                    ),
                )
                .await
                .ok()
                .flatten();
                let Some(doc) = doc else {
                    // The other windows and tracks of this link would fail the
                    // same way, seconds each; mpv's cache has the text.
                    if gate() && !*coord_cancel_rx_shared().borrow() {
                        live::note_http_window_failed(video_path);
                    }
                    break;
                };
                cues.extend(sub_sync::dialogue_spans(&doc));
            }
        }
        // Same density rule as `sync_to_sampled_reference` (>= 2 windows with
        // >= 150 voiced frames), so a sparse forced track does not win.
        if !sub_sync::sampled_reference_usable(&cues, &used_starts) {
            if let Some((dump_starts, dump_cues)) =
                remote_embedded_cache_dump(mpv, video_path, t, fmt, &tracks, &chosen).await
            {
                if sub_sync::sampled_reference_usable(&dump_cues, &dump_starts) {
                    used_starts = dump_starts;
                    cues = dump_cues;
                }
            }
        }
        if sub_sync::sampled_reference_usable(&cues, &used_starts) {
            cues.sort_by(|a, b| a.0.total_cmp(&b.0));
            return Some(SampledText { starts: used_starts, cues });
        }
    }
    None
}

/// Candidate embedded text tracks to time against, ordered by preference:
/// inside the file (its clock is the video's), not forced, not commentary;
/// full dialogue (non-SDH) first, then by `id`.
fn pick_reference_subs(tracks: &[services::tracks::TrackInfo]) -> Vec<&services::tracks::TrackInfo> {
    let mut cands: Vec<&services::tracks::TrackInfo> = tracks
        .iter()
        .filter(|t| t.track_type == "sub" && !t.external && is_text_sub_codec(&t.codec))
        .filter(|t| {
            let l = t.title.to_ascii_lowercase();
            !t.forced_only() && !l.contains("commentary") && !l.contains("yorum")
        })
        .collect();
    cands.sort_by_key(|t| {
        let l = t.title.to_ascii_lowercase();
        (l.contains("sdh") || l.contains("hearing") || l.contains("işitme"), t.id)
    });
    cands
}

/// Best embedded text track to time against (first of `pick_reference_subs`).
fn pick_reference_sub(tracks: &[services::tracks::TrackInfo]) -> Option<&services::tracks::TrackInfo> {
    pick_reference_subs(tracks).into_iter().next()
}

/// Dialogue spans of the embedded reference, local files only: reading a
/// subtitle stream out of a remote container would download the whole file,
/// and a cache dump never spans the half of the film `sync_to_reference`
/// requires (it would dump the buffered video only to be rejected).
/// Bounded, cancelled with the file; any failure: no reference.
async fn embedded_reference(mpv: &MpvPlayer, video_path: &str) -> Option<Vec<(f64, f64)>> {
    if video_path.contains("://") {
        return None;
    }
    let tracks = TracksService::get_all(mpv);
    let t = pick_reference_sub(&tracks)?;
    t.ff_index.filter(|i| *i >= 0)?;
    let c = t.codec.to_ascii_lowercase();
    let doc = tokio::time::timeout(
        Duration::from_secs(20),
        services::subtitle_extract::extract_doc_from_video(video_path, t.id, t.ff_index, c.contains("ass") || c.contains("ssa"), None, Some(coord_cancel_rx_shared())),
    )
    .await
    .ok()?
    .ok()?;
    Some(sub_sync::dialogue_spans(&doc))
}

/// The coordinator's cancel signal without replacing it (a new file fires it).
fn coord_cancel_rx_shared() -> tokio::sync::watch::Receiver<bool> {
    let mut guard=COORD_CANCEL.lock().unwrap_or_else(|e|e.into_inner());
    guard.get_or_insert_with(||tokio::sync::watch::channel(false).0).subscribe()
}

// Only the alternatives of a single request share extracted dialogue.
#[derive(Default)]
struct TextReferences {
    /// The file's own subtitles, timed by its index; empty: it has none.
    indexed: Option<Vec<services::mkv_cues::IndexedTrack>>,
    mkv: Option<Arc<services::mkv_cues::Index>>,
    external: Option<Vec<(f64, f64)>>,
    embedded: Option<Vec<(f64, f64)>>,
    remote_embedded: Option<(Vec<f64>, SampledText)>,
    hls: Option<(Vec<f64>, SampledText)>,
    /// The stream's HLS playlist as its address gives it; empty: unread.
    playlist: Option<String>,
    /// Reads the audio's bytes alone; inner `None`: not offered here.
    audio: Option<Option<Arc<partial::AudioReader>>>,
    /// Dialogue of the last subtitle proven in time (another language of the
    /// same film): the best reference there is, and it costs no read.
    verified: Option<Vec<(f64, f64)>>,
    /// Ask `verified` alone, read nothing.
    verified_only: bool,
    /// Audio windows already read for an earlier candidate, of this stream.
    heard: (Option<u32>, Vec<(f64, Vec<f32>)>),
    /// Until when reads wait for the player's buffer (`AUTO_SYNC_WAIT`).
    turn: Option<std::time::Instant>,
    /// Told the first likely shift, before it is proven.
    provisional: Option<Box<dyn Fn(f64) + Send + Sync>>,
}

struct SampledText {
    starts: Vec<f64>,
    cues: Vec<(f64, f64)>,
}

/// `cues` against the subtitle already proven in time, if that settles it.
fn against_verified(cues: &[(f64, f64)], duration_s: f64, avoid: &[(f64, f64)], refs: &TextReferences) -> Option<sub_sync::SyncPlan> {
    let reference = refs.verified.as_ref()?;
    let plan = sub_sync::sync_to_reference(cues, reference, duration_s, avoid);
    tracing::info!(reference_cues = reference.len(), verified = plan.verified(), summary = %plan.summary(), "sub_sync: verified subtitle reference");
    plan.verified().then_some(plan)
}

const INDEX_TIMEOUT: Duration = Duration::from_secs(12);

/// Embedded subtitle timing from the Matroska index of the playing file: two
/// small reads, so neither the player's buffer nor its bandwidth matters.
async fn indexed_references(mpv: &MpvPlayer, video_path: &str, stream_http: Option<&HttpCtx>, duration_s: f64, mkv: &mut Option<Arc<services::mkv_cues::Index>>) -> Vec<services::mkv_cues::IndexedTrack> {
    let t = std::time::Instant::now();
    let ctx = sync_source(video_path, stream_http, None).ctx;
    let run = async {
        if ctx.is_http() {
            if video_path.to_ascii_lowercase().contains(".m3u8") || playback::refresh_cap(mpv) == crate::services::stream_caps::Seek::CacheOnly {
                return Err("aralık okunamayan akış");
            }
            let headers: Vec<(String, String)> = ctx.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let (url, headers) = (&ctx.url, &headers);
            services::mkv_cues::read_index(|at, len| async move {
                let mut got = subfiles::get_range(url, headers, at, len).await;
                if got.is_err() {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    got = subfiles::get_range(url, headers, at, len).await;
                }
                got.map_err(|e| tracing::info!(error = %e, "sub_sync: index range not read")).ok()
            }).await
        } else if !video_path.contains("://") {
            services::mkv_cues::read_index(|at, len| async move {
                use tokio::io::{AsyncReadExt, AsyncSeekExt};
                let mut f = tokio::fs::File::open(video_path).await.ok()?;
                f.seek(std::io::SeekFrom::Start(at)).await.ok()?;
                let mut out = Vec::new();
                f.take(len as u64).read_to_end(&mut out).await.ok()?;
                Some(out)
            }).await
        } else {
            Err("desteklenmeyen kaynak")
        }
    };
    let found = tokio::time::timeout(INDEX_TIMEOUT, run).await.unwrap_or(Err("zaman aşımı"));
    let ms = t.elapsed().as_millis() as u64;
    let mut tracks = match found {
        Ok(index) => {
            let tracks = index.subtitles().unwrap_or_default();
            if ctx.is_http() { *mkv = Some(Arc::new(index)); }
            tracks
        },
        Err(reason) => {
            tracing::info!(reason, ms, "sub_sync: no subtitle index");
            return Vec::new();
        }
    };
    // mpv's clock starts at zero, the file's may not.
    let origin = mpv.get::<f64>("demuxer-start-time").ok().filter(|t| t.is_finite()).unwrap_or(0.0);
    for t in &mut tracks {
        t.spans.iter_mut().for_each(|s| *s = (s.0 - origin, s.1 - origin));
    }
    tracks.retain(|t| index_covers(&t.spans, duration_s));
    tracks.truncate(3);
    tracing::info!(ms, origin, tracks = ?tracks.iter().map(|t| (t.codec.as_str(), t.spans.len())).collect::<Vec<_>>(), "sub_sync: subtitle index read");
    tracks
}

/// Dialogue of the whole film: what does not fit it belongs to another cut.
fn index_covers(spans: &[(f64, f64)], duration_s: f64) -> bool {
    let (Some(first), Some(last)) = (spans.first(), spans.last()) else { return false };
    spans.len() >= 100 && last.1 - first.0 >= duration_s * 0.5
}

type Alignment = (sub_sync::SyncPlan, &'static str);

/// None hands control to VAD. A forced run never polls the text future.
/// The low-cost secondary check explicitly requests verified text only.
async fn text_first(
    force_audio: bool,
    verified_only: bool,
    text: impl std::future::Future<Output = Result<Alignment, String>>,
) -> Result<Option<Alignment>, String> {
    if force_audio { return Ok(None); }
    let result = text.await?;
    Ok((verified_only || result.0.verified()).then_some(result))
}

// sub-delay is global to the player. Only preview an active, unchanged
// external track with no manual delay. Drop also runs on task cancellation.
struct PreviewDelay(u64);

struct ActivePreview {
    mpv: Arc<MpvPlayer>,
    epoch: u64,
    generation: u64,
    value: f64,
    original: f64,
}

static PREVIEW: Mutex<Option<ActivePreview>> = Mutex::new(None);

impl PreviewDelay {
    fn apply(mpv: &Arc<MpvPlayer>, path: &std::path::Path, value: f64, alive: &dyn Fn() -> bool) -> Option<Self> {
        let epoch = crate::mpv::events::media_epoch();
        let selected = TracksService::get_all(mpv).into_iter().find(|t| t.track_type == "sub" && t.selected && t.external)?;
        if normalized(&selected.external_filename) != normalized(&path.to_string_lossy()) { return None; }
        let mut slot = PREVIEW.lock().ok()?;
        let generation = SYNC_GEN.load(Ordering::SeqCst);
        let original = mpv.get::<f64>("sub-delay").ok()?;
        if slot.is_some() || !original.is_finite() || original.abs() >= 1e-3 || !alive() { return None; }
        TracksService::set_subtitle_delay(mpv, value).ok()?;
        *slot = Some(ActivePreview { mpv: mpv.clone(), epoch, generation, value, original });
        Some(Self(generation))
    }

    /// The cache-only pass of a manual run: any selected track, over the
    /// delay it started with; a later estimate replaces its own.
    fn hold(mpv: &Arc<MpvPlayer>, value: f64, original: f64) {
        let Ok(mut slot) = PREVIEW.lock() else { return };
        let generation = SYNC_GEN.load(Ordering::SeqCst);
        let Ok(current) = mpv.get::<f64>("sub-delay") else { return };
        let mine = match slot.as_ref() {
            Some(p) => p.generation == generation && (current - p.value).abs() < 1e-3,
            None => (current - original).abs() < 1e-3,
        };
        if mine && TracksService::set_subtitle_delay(mpv, value).is_ok() {
            *slot = Some(ActivePreview { mpv: mpv.clone(), epoch: crate::mpv::events::media_epoch(), generation, value, original });
        }
    }
}

fn preview_owned(owner: Option<u64>, generation: u64, value: f64, current: f64) -> bool {
    owner.is_none_or(|g| g == generation) && (current - value).abs() < 1e-3
}

fn clear_preview(owner: Option<u64>) {
    let mut slot = PREVIEW.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(p) = slot.as_ref() else { return };
    if owner.is_some_and(|g| g != p.generation) { return; }
    // mpv carries sub-delay across tracks. Roll back only our exact write.
    if p.epoch == crate::mpv::events::media_epoch()
        && p.mpv.get::<f64>("sub-delay").is_ok_and(|d| preview_owned(owner, p.generation, p.value, d)) {
        let _ = TracksService::set_subtitle_delay(&p.mpv, p.original);
    }
    *slot = None;
}

impl Drop for PreviewDelay {
    fn drop(&mut self) { clear_preview(Some(self.0)); }
}

/// Bind the bounded MKV range path to the existing FFmpeg concat decoder.
/// This reader runs behind the network gate, after the mpv cache missed.
fn cluster_reader(src: &fusion::sync::Source, stream: u32, origin: f64, index: Option<Arc<services::mkv_cues::Index>>) -> fusion::sync::Reads {
    let reads = fusion::sync::Reads::playing();
    let ctx = Arc::new(src.ctx.clone());
    let audio = Arc::new(tokio::sync::OnceCell::<Option<services::mkv_cues::AudioIndex>>::new());
    let dump: fusion::sync::Dump = Arc::new(move |a, b| {
        let (ctx, audio, index) = (ctx.clone(), audio.clone(), index.clone());
        Box::pin(async move {
            let headers: Vec<_> = ctx.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let read = |at, len| {
                let (url, headers) = (&ctx.url, &headers);
                async move { subfiles::get_range(url, headers, at, len).await.ok() }
            };
            let idx = audio.get_or_init(|| async {
                let index = match index {
                    Some(i) => i,
                    None => Arc::new(services::mkv_cues::read_index(&read).await.ok()?),
                };
                index.audio(stream as usize)
            }).await.as_ref().ok_or("ses dizini yok")?;
            let (at, len) = idx.range(a + origin, b + origin).ok_or("küme aralığı yok")?;
            let bytes = read(at, len).await.filter(|v| v.len() == len).ok_or("küme eksik")?;
            let audio = audio.clone();
            tokio::task::spawn_blocking(move || {
                let bytes = audio.get()?.as_ref()?.window(&bytes, a + origin)?;
                let dir = services::smartskip::stream::TempDir::new("subtitle-audio").ok()?;
                let list = dir.0.join("audio.ffconcat");
                std::fs::write(dir.0.join("track.mka"), bytes).ok()?;
                std::fs::write(&list, "ffconcat version 1.0\nfile track.mka\ninpoint 0\n").ok()?;
                Some((Box::new(dir) as Box<dyn Send>, list.to_string_lossy().into_owned(), 0usize))
            }).await.map_err(|_| "küme işlenemedi")?.ok_or_else(|| "ses kümesi okunamadı".to_owned())
        })
    });
    reads.use_cache(src, dump, Arc::new(|| None));
    reads
}

/// One alignment of `doc` to the playing file: the file's own subtitle index,
/// remote external plugin subtitle,
/// local embedded reference, remote embedded sampled text, HLS WebVTT, then the
/// reference audio stream. Returns the plan and its basis. `Err`: cancelled, or
/// no safe reference.
#[allow(clippy::too_many_arguments)]
async fn align_doc(
    doc: &services::subtitle_extract::SubDoc,
    mpv: &Arc<MpvPlayer>,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    duration_s: f64,
    gate: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
    refs: &mut TextReferences,
    force_audio: bool,
    sub_path: &std::path::Path,
) -> Result<(sub_sync::SyncPlan, &'static str), String> {
    let _analysis = crate::mpv::motion_trace::task("subtitle");
    let avoid = crate::bridge::smartskip::known_ranges();
    let cues = sub_sync::dialogue_spans(doc);
    if cues.len() < 12 || !duration_s.is_finite() || duration_s < 60. {
        return Ok((sub_sync::SyncPlan::unchanged(sub_sync::UnverifiedReason::NoReference, "Yeterli diyalog veya süre yok"), "altyazı"));
    }
    if !alive() { return Err("iptal edildi".into()); }
    let begun = std::time::Instant::now();
    let turn = *refs.turn.get_or_insert_with(|| begun + AUTO_SYNC_WAIT);
    let text = text_first(force_audio, refs.verified_only, async {
        if let Some(plan) = against_verified(&cues, duration_s, &avoid, refs) {
            return Ok((plan, "doğrulanmış altyazı"));
        }
        if refs.verified_only {
            return Ok((sub_sync::SyncPlan::unchanged(sub_sync::UnverifiedReason::LowConfidence, "Doğrulanmış altyazıyla eşleşmedi"), "altyazı"));
        }
        if refs.indexed.is_none() {
            refs.indexed = Some(indexed_references(mpv, video_path, stream_http, duration_s, &mut refs.mkv).await);
            if !alive() { return Err("iptal edildi".into()); }
        }
        if let Some(tracks) = refs.indexed.as_ref().filter(|t| !t.is_empty()) {
            let (tracks, avoid, t) = (tracks.clone(), avoid.clone(), std::time::Instant::now());
            let plan = tokio::task::spawn_blocking(move || {
                let mut plan = sub_sync::SyncPlan::unchanged(sub_sync::UnverifiedReason::LowConfidence, "Dosyanın altyazı dizinine uymuyor");
                for track in &tracks {
                    let next = sub_sync::sync_to_reference(&cues, &track.spans, duration_s, &avoid);
                    if next.verified() {
                        plan = next;
                        break;
                    }
                }
                plan
            }).await.map_err(|e| e.to_string())?;
            tracing::info!(ms = t.elapsed().as_millis() as u64, verified = plan.verified(), summary = %plan.summary(), "sub_sync: subtitle index reference");
            return Ok((plan, "dosyanın altyazı dizini"));
        }
        if video_path.contains("://") && refs.external.is_none() {
            refs.external = external_reference(mpv, video_path, stream_http, duration_s).await;
        }
        if let Some(reference) = &refs.external {
            if !sub_sync::same_subtitle(&cues, reference) {
                let plan = sub_sync::sync_to_reference(&cues, reference, duration_s, &avoid);
                tracing::info!(reference_cues = reference.len(), verified = plan.verified(), summary = %plan.summary(), "sub_sync: external reference");
                if plan.verified() {
                    return Ok((plan, "eklenti altyazısı"));
                }
            }
        }
        if !alive() {
            return Err("iptal edildi".into());
        }
        tracing::info!(ms = begun.elapsed().as_millis() as u64, found = refs.external.is_some(), "sub_sync: external reference looked up");
        if refs.embedded.is_none() { refs.embedded = embedded_reference(mpv, video_path).await; }
        if let Some(reference) = &refs.embedded {
            let plan = sub_sync::sync_to_reference(&cues, reference, duration_s, &avoid);
            tracing::info!(reference_cues = reference.len(), verified = plan.verified(), summary = %plan.summary(), "sub_sync: embedded reference");
            if plan.verified() {
                return Ok((plan, "gömülü altyazı"));
            }
        }
        if !alive() {
            return Err("iptal edildi".into());
        }
        let starts = sub_sync::reference_starts(duration_s, &avoid);
        // One wait for the whole file: later candidates do not begin it again.
        let t = std::time::Instant::now();
        if refs.hls.as_ref().is_none_or(|(plan, _)| *plan != starts) {
            // Small text files, so they need little of the player's buffer.
            let text = || alive() && playback::may_read_text(mpv);
            if video_path.to_ascii_lowercase().contains(".m3u8") { wait_turn(&text, alive, turn).await; }
            if refs.playlist.is_none() && text() { refs.playlist = Some(hls_playlist(video_path, stream_http).await.unwrap_or_default()); }
            refs.hls = hls_reference(refs.playlist.as_deref().unwrap_or_default(), video_path, stream_http, duration_s, &starts, &text).await.map(|r| (starts.clone(), r));
        }
        if let Some((_, reference)) = &refs.hls {
            let plan = sub_sync::sync_to_sampled_reference(&cues, &reference.cues, &reference.starts, duration_s);
            tracing::info!(reference_cues = reference.cues.len(), ms = t.elapsed().as_millis() as u64, verified = plan.verified(), summary = %plan.summary(), "sub_sync: stream WebVTT reference");
            if plan.verified() {
                return Ok((plan, "akış altyazısı"));
            }
        }
        if !alive() {
            return Err("iptal edildi".into());
        }
        tracing::info!(ms = begun.elapsed().as_millis() as u64, found = refs.hls.is_some(), "sub_sync: stream text looked up");
        let t_rem = std::time::Instant::now();
        if refs.remote_embedded.as_ref().is_none_or(|(plan, _)| *plan != starts) {
            if video_path.contains("://") && pick_reference_sub(&TracksService::get_all(mpv)).is_some() {
                // Refused or late: mpv's own cache may still hold the text.
                wait_turn(gate, alive, turn.min(std::time::Instant::now() + REMOTE_EMBEDDED_GATE_WAIT)).await;
            }
            refs.remote_embedded = remote_embedded_reference(mpv, video_path, stream_http, &starts, gate)
                .await
                .map(|r| (starts, r));
        }
        if let Some((_, reference)) = &refs.remote_embedded {
            let plan = sub_sync::sync_to_sampled_reference(&cues, &reference.cues, &reference.starts, duration_s);
            tracing::info!(reference_cues = reference.cues.len(), ms = t_rem.elapsed().as_millis() as u64, verified = plan.verified(), summary = %plan.summary(), "sub_sync: remote embedded reference");
            if plan.verified() {
                return Ok((plan, "gömülü altyazı"));
            }
        }
        if !alive() {
            return Err("iptal edildi".into());
        }
        Ok((sub_sync::SyncPlan::unchanged(sub_sync::UnverifiedReason::NoReference, "Metin referansı yok"), "altyazı"))
    }).await?;
    if let Some(result) = text { return Ok(result); }
    if !alive() { return Err("iptal edildi".into()); }
    let stream = current_reference_audio(mpv).ok_or_else(|| "özgün ses izi belirsiz".to_string())?;
    let src = sync_source(video_path, stream_http, stream);
    let reads = fusion::sync::Reads::playing();
    if refs.playlist.is_none() && src.ctx.is_http() && video_path.to_ascii_lowercase().contains(".m3u8") {
        let allowed = || alive() && playback::may_read_text(mpv);
        wait_turn(&allowed, alive, turn).await;
        if !alive() { return Err("iptal edildi".into()); }
        if allowed() { refs.playlist = Some(hls_playlist(video_path, stream_http).await.unwrap_or_default()); }
    }
    let tracks = TracksService::get_all(mpv);
    let lang = tracks.iter().find(|t| t.track_type == "audio" && !t.external
        && t.ff_index.and_then(|i| u32::try_from(i).ok()) == stream).map(|t| t.lang.as_str());
    let rendition = refs.playlist.as_deref()
        .and_then(|p| services::hls_audio::audio_rendition(p, &src.ctx.url, lang))
        .map(|url| fusion::sync::Source {
            ctx: HttpCtx { headers: fusion::sync::headers_for(&src.ctx, &url), url }, stream: None,
        });
    if refs.audio.is_none() && rendition.is_none() && alive() {
        let origin = mpv.get::<f64>("demuxer-start-time").ok().filter(|t| t.is_finite());
        refs.audio = Some(match (refs.playlist.as_deref().filter(|p| !p.is_empty()), origin) {
            (Some(playlist), Some(origin)) => partial::AudioReader::open(&src.ctx, playlist, duration_s, origin).await,
            _ => None,
        });
    }
    let partial = refs.audio.clone().flatten().filter(|_| stream.is_some() && rendition.is_none());
    // The audio alone is as small as text: it needs little of the buffer.
    let separate_audio = rendition.is_some();
    let gate = &|| if separate_audio || partial.as_ref().is_some_and(|p| p.usable()) { playback::may_read_text(mpv) } else { gate() };
    if separate_audio {
        let m = mpv.clone();
        reads.defer_while(Arc::new(move || !playback::may_read_text(&m)));
    }
    if src.ctx.is_http() && stream.is_some() {
        let epoch = crate::mpv::events::media_epoch();
        let generation = SYNC_GEN.load(Ordering::SeqCst);
        let dump = super::fusion::buffer_dump(mpv.clone(), video_path.to_owned(), stream, move ||
            epoch == crate::mpv::events::media_epoch() && generation == SYNC_GEN.load(Ordering::SeqCst));
        let dump = match &partial {
            Some(p) => {
                // Where it fails, a whole-stream read waits its usual turn.
                let (reader, p, m) = (p.clone(), p.clone(), mpv.clone());
                reads.defer_while(Arc::new(move || !p.usable() && !playback::may_read(&m, Helper::Fusion)));
                reader.dump(dump)
            }
            None => dump,
        };
        reads.use_cache(&src, dump, Arc::new(|| None));
    }
    if refs.heard.0 != stream { refs.heard = (stream, Vec::new()); }
    // It starts with the episode, while the stream still fills its buffer.
    let cached_now = || if src.ctx.is_http() {
        mpv.get_property_string("demuxer-cache-state")
            .ok()
            .and_then(|json| services::smartskip::stream::parse_cache_state(&json))
            .map(|cs| cs.ranges)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // Without spare bandwidth the played part is all there is to listen to:
    // keep enough of it for a window.
    let _back = (src.ctx.is_http() && !gate()).then(|| playback::KeepPlayed::start(mpv));
    if src.ctx.is_http() {
        let enough = || gate() || cached_now().iter().any(|r| r.1 - r.0 > sub_sync::FIRST_WIN_S + 5.0);
        wait_turn(&enough, alive, turn).await;
    }
    if !alive() {
        return Err("iptal edildi".into());
    }
    tracing::info!(ms = begun.elapsed().as_millis() as u64, admitted = gate(), "sub_sync: listening to the audio");
    let near = mpv.get::<f64>("time-pos").ok().filter(|t| t.is_finite() && *t >= 0.0);
    let reach = read_reach(mpv);
    let clusters = if src.ctx.is_http() && reach == sub_sync::Reach::Full
        && (refs.mkv.is_some() || (force_audio && video_path.to_ascii_lowercase().contains(".mkv"))) {
        let origin = mpv.get::<f64>("demuxer-start-time").unwrap_or_default();
        stream.filter(|_| origin.is_finite()).map(|i| cluster_reader(&src, i, origin, refs.mkv.clone()))
    } else { None };
    let provider = sub_sync::adapter::Ffmpeg { source: &src, reads: &reads, rendition, clusters };
    let mut preview = None;
    let started = std::time::Instant::now();
    let plan = sub_sync::sync_with_provider(doc, &provider, duration_s, &avoid, gate, alive, reach, near, &cached_now,
        &mut refs.heard.1, &mut |offset| {
            if let Some(tell) = refs.provisional.as_ref().filter(|_| alive()) { tell(offset); }
            if preview.is_none() && alive() && current_reference_audio(mpv) == Some(stream) {
                preview = PreviewDelay::apply(mpv, sub_path, offset, alive);
                if preview.is_some() {
                    tracing::info!(ms = started.elapsed().as_millis() as u64, offset, "sub_sync: provisional audio delay");
                }
            }
        }).await;
    drop(preview); // the verified plan, if any, carries the entire correction
    if !alive() || current_reference_audio(mpv) != Some(stream) {
        return Err("iptal edildi".into());
    }
    Ok((plan, "ses"))
}

/// What a helper read of the playing source can reach, one answer for the
/// automatic and the manual run: a remote source the player can seek only in
/// its buffer is served from the start; local files and seekable streams
/// (HLS included) at any offset.
fn read_reach(mpv: &MpvPlayer) -> sub_sync::Reach {
    if mpv.get::<bool>("demuxer-via-network").unwrap_or(false) && playback::refresh_cap(mpv) == crate::services::stream_caps::Seek::CacheOnly {
        sub_sync::Reach::FromStart
    } else {
        sub_sync::Reach::Full
    }
}

/// Byte and fetch bounds of the stream WebVTT reference.
const HLS_REF_MAX_SEGMENTS: usize = 64;
const HLS_REF_MAX_BYTES: usize = 2 * 1024 * 1024;
const HLS_REF_TIMEOUT: Duration = Duration::from_secs(20);

// Spend the segment cap on full windows across the edit, never a
// truncated prefix of the last window. Include each segment only once.
fn hls_sample(timeline: &[services::subtitle_extract::HlsTimedSegment], starts: &[f64]) -> Option<(Vec<usize>, Vec<f64>)> {
    let mut picked = std::collections::BTreeSet::new();
    let mut order = starts.to_vec();
    let mut kept = Vec::<f64>::new();
    while !order.is_empty() {
        let distance = |t: f64| kept.iter().map(|k| (k - t).abs()).fold(f64::INFINITY, f64::min);
        let i = if kept.is_empty() { 0 } else {
            (0..order.len()).max_by(|&a, &b| distance(order[a]).total_cmp(&distance(order[b])))?
        };
        let t = order.remove(i);
        let lo = timeline.partition_point(|s| s.start_s + s.dur_s <= t);
        let hi = timeline.partition_point(|s| s.start_s < t + sub_sync::WIN_S);
        if lo >= hi || timeline[hi - 1].start_s + timeline[hi - 1].dur_s < t + sub_sync::WIN_S { continue; }
        if picked.len() + (lo..hi).filter(|i| !picked.contains(i)).count() <= HLS_REF_MAX_SEGMENTS {
            picked.extend(lo..hi);
            kept.push(t);
        }
    }
    kept.sort_by(f64::total_cmp);
    (kept.len() >= 2).then(|| (picked.into_iter().collect(), kept))
}

fn stream_headers(video_path: &str, stream_http: Option<&HttpCtx>) -> Vec<(String, String)> {
    stream_http
        .filter(|h| h.url == video_path)
        .map(|h| h.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// The playing HLS stream's own playlist (the player has fetched it already;
/// small). `None`: not HLS, or no answer.
async fn hls_playlist(video_path: &str, stream_http: Option<&HttpCtx>) -> Option<String> {
    if !video_path.starts_with("http") || !video_path.to_ascii_lowercase().contains(".m3u8") { return None; }
    let headers = stream_headers(video_path, stream_http);
    let got = tokio::time::timeout(HLS_REF_TIMEOUT, subfiles::get_bytes(video_path, &headers, video_path)).await.ok()?.ok()?;
    Some(String::from_utf8_lossy(&got).into_owned())
}

/// Dialogue spans of the playing HLS stream's own WebVTT rendition, sampled
/// only in the windows at `starts`: the `master` playlist, the rendition's
/// media playlist,
/// and at most `HLS_REF_MAX_SEGMENTS` small segments. `None` (go on to the
/// audio): not HLS, no single subtitle group, a live or broken timeline, a
/// playlist whose length is not the video's, an ambiguous time base, a
/// cancel or any fetch failure.
async fn hls_reference(master: &str, video_path: &str, stream_http: Option<&HttpCtx>, duration_s: f64, starts: &[f64], gate: &(dyn Fn() -> bool + Send + Sync)) -> Option<SampledText> {
    if starts.len() < 2 || master.is_empty() || !gate() {
        return None;
    }
    let headers = stream_headers(video_path, stream_http);
    let run = async {
        let rendition = services::subtitle_extract::pick_hls_sub_rendition(master, video_path)?;
        if !gate() { return None; }
        let media = String::from_utf8_lossy(&subfiles::get_bytes(&rendition, &headers, video_path).await.ok()?).into_owned();
        let timeline = services::subtitle_extract::parse_hls_sub_timeline(&media, &rendition)?;
        let length = timeline.last().map_or(0.0, |s| s.start_s + s.dur_s);
        if (length - duration_s).abs() > 2.0 {
            tracing::info!(length, duration_s, "sub_sync: stream WebVTT timeline is not the video's");
            return None;
        }
        let (indices, starts) = hls_sample(&timeline, starts)?;
        let picked: Vec<_> = indices.into_iter().map(|i| timeline[i].clone()).collect();
        let mut fetched = Vec::with_capacity(picked.len());
        let mut bytes = 0usize;
        for chunk in picked.chunks(4) {
            if !gate() {
                return None;
            }
            let mut set = tokio::task::JoinSet::new();
            for (i, s) in chunk.iter().enumerate() {
                let (url, headers, owner) = (s.url.clone(), headers.clone(), video_path.to_string());
                set.spawn(async move { (i, subfiles::get_bytes(&url, &headers, &owner).await) });
            }
            let mut got: Vec<(usize, Result<Vec<u8>, String>)> = set.join_all().await;
            got.sort_by_key(|g| g.0);
            for (s, (_, b)) in chunk.iter().zip(got) {
                let b = b.ok()?;
                bytes += b.len();
                if bytes > HLS_REF_MAX_BYTES {
                    return None;
                }
                fetched.push((s.clone(), services::subtitle_extract::decode_subtitle_bytes(&b, "", false)));
            }
        }
        let doc = services::subtitle_extract::hls_vtt_reference(&fetched)?;
        tracing::info!(segments = fetched.len(), bytes, cues = doc.cues.len(), "sub_sync: stream WebVTT sampled");
        Some(SampledText { starts, cues: sub_sync::dialogue_spans(&doc) })
    };
    tokio::time::timeout(HLS_REF_TIMEOUT, run).await.ok().flatten().filter(|_| gate())
}

const SYNC_NOTE_BUFFER: &str = "Senkron: tampon yetersiz";
const SYNC_NOTE_READ_FAILED: &str = "Senkron: kaynak okunamadı";
const SYNC_NOTE_TIMEOUT: &str = "Senkron: zaman aşımı";
const SYNC_NOTE_NO_REF: &str = "Senkron: referans yok";
const SYNC_NOTE_LOW_CONF: &str = "Senkron: düşük güven, altyazı değiştirilmedi";

/// Maps a typed `sub_sync::UnverifiedReason` to a user-facing `sub-note` string.
fn sync_reason_note(reason: sub_sync::UnverifiedReason) -> &'static str {
    match reason {
        sub_sync::UnverifiedReason::InsufficientBuffer | sub_sync::UnverifiedReason::Cancelled => SYNC_NOTE_BUFFER,
        sub_sync::UnverifiedReason::ReadFailed => SYNC_NOTE_READ_FAILED,
        sub_sync::UnverifiedReason::Timeout => SYNC_NOTE_TIMEOUT,
        sub_sync::UnverifiedReason::NoReference => SYNC_NOTE_NO_REF,
        sub_sync::UnverifiedReason::LowConfidence => SYNC_NOTE_LOW_CONF,
    }
}

/// Maps an error message (non-`SyncPlan` failures) to a user-facing `sub-note` category.
fn sync_failure_note(reason: &str) -> &'static str {
    let low = reason.replace('İ', "i").to_lowercase();
    if low.contains("zaman aşımı") {
        SYNC_NOTE_TIMEOUT
    } else if low.contains(EMBEDDED_UNREAD) {
        SYNC_NOTE_READ_FAILED
    } else if low.contains("okuma bütçesi")
        || low.contains("oynatma önceliği")
        || low.contains("tampon")
        || low.contains("önbellek")
        || low.contains("ses penceresi okunamadı")
        || low.contains("süre doldu")
    {
        SYNC_NOTE_BUFFER
    } else if low.contains("özgün ses izi belirsiz")
        || low.contains("referans")
        || low.contains("yeterli diyalog")
        || low.contains("diyalog bölgesi yok")
    {
        SYNC_NOTE_NO_REF
    } else {
        SYNC_NOTE_LOW_CONF
    }
}

/// What one automatic alignment concluded.
#[derive(Debug)]
enum AutoSync {
    /// Timings moved: the aligned copy and the plan's summary.
    Synced(PathBuf),
    /// Verified as already in time.
    InSync,
    /// Not verified: the original stays, untouched, with a user-facing reason.
    Unverified(&'static str),
}

#[cfg(test)]
#[tokio::test]
async fn a_sync_waits_for_its_turn_and_no_longer() {
    use std::time::Instant;
    let t = Instant::now();
    let far = t + Duration::from_secs(20);
    assert!(wait_turn(&|| t.elapsed() >= Duration::from_millis(600), &|| true, far).await);
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(!wait_turn(&|| false, &|| false, far).await, "file left");
    assert!(!wait_turn(&|| false, &|| true, Instant::now() + Duration::from_millis(300)).await);
    assert!(wait_turn(&|| true, &|| true, t).await, "an open budget needs no time");
}

/// Until the read budget admits a read, `end`, or the file is left.
async fn wait_turn(gate: &(dyn Fn() -> bool + Send + Sync), alive: &(dyn Fn() -> bool + Send + Sync), end: std::time::Instant) -> bool {
    loop {
        if gate() { return true; }
        if !alive() || std::time::Instant::now() >= end { return false; }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

const REMOTE_EMBEDDED_GATE_WAIT: Duration = Duration::from_secs(8);

/// How long automatic alignment waits for the read budget to admit it.
const AUTO_SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

async fn run_auto_sync_file(
    sub_path: &std::path::Path,
    mpv: Arc<MpvPlayer>,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    duration_s: f64,
    generation: u64,
    refs: &mut TextReferences,
) -> Result<AutoSync, String> {
    let result = Box::pin(sync_one_file(sub_path, mpv.clone(), video_path, stream_http, duration_s, generation, refs)).await?;
    if !matches!(result, AutoSync::Unverified(_)) || refs.verified_only
        || !sub_path.starts_with(subfiles::cache_dir().join("preload")) {
        return Ok(result);
    }
    let Some(hint) = search_hint() else { return Ok(result) };
    let key = episode_key(&hint);
    for _ in 0..2 {
        if generation != SYNC_GEN.load(Ordering::SeqCst) { return Err("iptal edildi".into()); }
        let Some((other, _)) = take_preloaded(&key) else { break };
        if other == sub_path { continue; }
        // Reuse the first candidate's reference index and speech windows.
        match Box::pin(sync_one_file(&other, mpv.clone(), video_path, stream_http, duration_s, generation, refs)).await {
            Ok(AutoSync::InSync) => return Ok(AutoSync::Synced(other)),
            Ok(ready @ AutoSync::Synced(_)) => return Ok(ready),
            Err(e) if e == "iptal edildi" => return Err(e),
            _ => {}
        }
    }
    Ok(result)
}

async fn sync_one_file(
    sub_path: &std::path::Path,
    mpv: Arc<MpvPlayer>,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    duration_s: f64,
    generation: u64,
    refs: &mut TextReferences,
) -> Result<AutoSync, String> {
    if generation != SYNC_GEN.load(Ordering::SeqCst) { return Err("iptal edildi".into()); }
    let mut doc = services::subtitle_extract::extract_doc_from_file(&sub_path.to_string_lossy(), "", true)?;
    let reference = current_reference_audio(&mpv);
    let hint = search_hint().unwrap_or_default();
    let meta = (!video_path.contains("://")).then(|| std::fs::metadata(video_path).ok()).flatten();
    // The same file under a new signed link is still the same file: its exact
    // size and duration name it, the link only where the size is unknown.
    let size = mpv.get::<i64>("file-size").ok().filter(|n| *n > 0);
    let link = size.is_none_or(|_| !video_path.contains("://")).then_some((video_path, &hint.release, stream_http.map(|ctx| &ctx.headers)));
    let version = super::sources::digest((episode_key(&hint), link, duration_s.to_bits(), reference,
        size, mpv.get::<f64>("container-fps").ok().map(f64::to_bits),
        meta.and_then(|m| m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()),
        std::fs::read(sub_path).map_err(|_| "Altyazı okunamadı")?, "sync-3"));
    let out = subfiles::cache_dir().join("auto_tr").join(format!("{version}.synced.{}", doc.format.ext()));
    if let Some(ready) = out.is_file().then(|| services::subtitle_extract::extract_doc_from_file(&out.to_string_lossy(), "", true).ok()).flatten() {
        refs.verified = Some(sub_sync::dialogue_spans(&ready));
        return Ok(AutoSync::Synced(out));
    }
    let epoch = crate::mpv::events::media_epoch();
    // Use `Helper::Fusion` (enter 10 s / exit 6 s, immediate stop on `paused-for-cache`)
    // instead of `Helper::Verify` (enter 20 s / exit 14 s + strict `cache-speed >= 1.25 * rate`
    // check): HLS streams routinely report `cache-speed == 0` between segment fetches and hover
    // around 10–20 s buffered, causing `Verify` to repeatedly abort helper reads. Playback stays
    // protected by Fusion's 10 s/6 s buffer floor, and `sub_sync::read_pcm_cache_first` adds
    // 1.5 s continuous-refusal hysteresis so a single 250 ms dip does not kill an in-flight ffmpeg.
    let admitted = sync_gate(mpv.clone(), video_path.to_string(), generation, Helper::Fusion);
    let gate = || epoch == crate::mpv::events::media_epoch() && admitted();
    let alive = || epoch == crate::mpv::events::media_epoch() && SYNC_GEN.load(Ordering::SeqCst) == generation && mpv.get_property_string("path").unwrap_or_default() == video_path;
    let waited = std::time::Instant::now();
    let (plan, basis) = align_doc(&doc, &mpv, video_path, stream_http, duration_s, &gate, &alive, refs, false, sub_path).await?;
    let summary = format!("{} · {basis}", plan.summary());
    if !alive() || current_reference_audio(&mpv) != reference { return Err("iptal edildi".into()); }
    if plan.apply(&mut doc) {
        if let Some(parent) = out.parent() { std::fs::create_dir_all(parent).map_err(|_| "Önbellek açılamadı")?; }
        doc.write_atomic(&out)?;
        tracing::info!(summary = %summary, waited_ms = waited.elapsed().as_millis() as u64, "sub_sync: applied automatic alignment");
        refs.verified = Some(sub_sync::dialogue_spans(&doc));
        return Ok(AutoSync::Synced(out));
    }
    tracing::info!(summary = %summary, verified = plan.verified(), "sub_sync: automatic alignment unchanged");
    Ok(if plan.verified() {
        refs.verified = Some(sub_sync::dialogue_spans(&doc));
        AutoSync::InSync
    } else {
        AutoSync::Unverified(plan.unverified_reason().map_or(SYNC_NOTE_LOW_CONF, sync_reason_note))
    })
}

/// Whether an automatic result may replace the track it was computed for.
/// The user wins every race: another track picked, or any subtitle delay of
/// theirs (set before or during the run — the aligned copy plus their delay
/// would shift twice).
fn auto_replace_allowed(selected_external: Option<&str>, computed_for: &std::path::Path, delay_at_start: f64, delay_now: f64, user_picked: bool) -> bool {
    !user_picked
        && selected_external.is_some_and(|s| normalized(s) == normalized(&computed_for.to_string_lossy()))
        && delay_at_start.abs() < 1e-3
        && delay_now.abs() < 1e-3
}

// ---------------------------------------------------------------------------
// Live cards: timing check and translation (`PlayerState.sub-sync-*`, `sub-tr-*`)
// ---------------------------------------------------------------------------

/// The manual run the card belongs to.
struct SyncCard {
    generation: u64,
    /// The track it speaks of: with another one selected it has nothing to say.
    track: TrackInfo,
    /// Source of a translation the run interrupted; it goes on afterwards.
    resume: Option<i64>,
}

thread_local! {
    static SYNC_CARD: RefCell<Option<SyncCard>> = const { RefCell::new(None) };
    /// Coordinator generation of the translation the row counter shows.
    static TRANSLATING: Cell<u64> = const { Cell::new(0) };
}

/// "1:29", "1:02:03".
fn heard_text(seconds: f64) -> String {
    let s = if seconds.is_finite() { seconds.max(0.0) as u64 } else { 0 };
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// "+0,1 sn", "-2,4 sn", "0,0 sn".
fn offset_text(seconds: f64) -> String {
    let tenths = (seconds * 10.0).round();
    if tenths == 0.0 || !tenths.is_finite() { return "0,0 sn".into(); }
    format!("{:+.1} sn", tenths / 10.0).replace('.', ",")
}

/// "İngilizce → Türkçe".
fn translation_label(source: &TrackInfo) -> String {
    let lang = util::lang_code(&source.lang).or_else(|| util::lang_code(&source.title));
    let name = lang.as_deref().map(util::lang_label).filter(|n| !n.is_empty());
    format!("{} → Türkçe", name.as_deref().unwrap_or("Özgün dil"))
}

/// Languages of a search, Turkish first, then the most files:
/// "Türkçe (6) · İngilizce (4)". The smallest ones beyond eight are summed up.
fn lang_counts_text(counts: &std::collections::HashMap<String, usize>) -> String {
    const SHOWN: usize = 8;
    let mut by_name = std::collections::BTreeMap::<String, usize>::new();
    for (code, n) in counts {
        let name = util::lang_label(code);
        if !name.is_empty() && *n > 0 { *by_name.entry(name).or_default() += n; }
    }
    let mut rows: Vec<(String, usize)> = by_name.into_iter().collect();
    rows.sort_by(|a, b| (a.0 != "Türkçe", b.1).cmp(&(b.0 != "Türkçe", a.1)).then_with(|| a.0.cmp(&b.0)));
    let more = rows.len().saturating_sub(SHOWN);
    let mut text: Vec<String> = rows.iter().take(SHOWN).map(|(name, n)| format!("{name} ({n})")).collect();
    if more > 0 { text.push(format!("+{more} dil")); }
    text.join(" · ")
}

/// Listening: `heard` seconds of audio judged so far, `progress` 0..1
/// (0: not known, no bar). UI thread, like every card helper.
pub(crate) fn sync_listening(ui: &MainWindow, heard: f64, progress: f32) {
    ui.set_sub_sync_heard(if heard > 0.0 { heard_text(heard) } else { String::new() }.into());
    ui.set_sub_sync_progress(if progress.is_finite() { progress.clamp(0.0, 1.0) } else { 0.0 });
    ui.set_sub_sync_phase("listening".into());
}

/// A likely shift that is still being proven; `None`: not known yet.
pub(crate) fn sync_provisional(ui: &MainWindow, offset: Option<f64>) {
    ui.set_sub_sync_offset(offset.map(offset_text).unwrap_or_default().into());
    ui.set_sub_sync_phase("provisional".into());
}

/// Proven and applied; `None`: an aligned copy, no single shift to name.
pub(crate) fn sync_done(ui: &MainWindow, offset: Option<f64>) {
    ui.set_sub_sync_offset(offset.map(offset_text).unwrap_or_default().into());
    ui.set_sub_sync_phase("synced".into());
}

pub(crate) fn sync_failed(ui: &MainWindow, message: &str) {
    ui.set_sub_sync_msg(message.into());
    ui.set_sub_sync_phase("error".into());
}

pub(crate) fn sync_clear(ui: &MainWindow) {
    ui.set_sub_sync_phase(String::new().into());
    ui.set_sub_sync_heard(String::new().into());
    ui.set_sub_sync_offset(String::new().into());
    ui.set_sub_sync_msg(String::new().into());
    ui.set_sub_sync_progress(0.0);
}

fn sync_running(ui: &MainWindow) -> bool {
    matches!(ui.get_sub_sync_phase().as_str(), "listening" | "provisional")
}

/// `done` of `total` lines of source track `track` are translated
/// (`total` 0: not known yet); `label` names the result.
pub(crate) fn translation_progress(ui: &MainWindow, track: i64, done: usize, total: usize, label: &str) {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    ui.set_sub_tr_track(i32::try_from(track).unwrap_or(-1));
    ui.set_sub_tr_done(count(done.min(total)));
    ui.set_sub_tr_total(count(total));
    ui.set_sub_tr_label(label.into());
    ui.set_sub_tr_active(true);
}

/// The counter goes, the result keeps its name.
pub(crate) fn translation_done(ui: &MainWindow) {
    ui.set_sub_tr_active(false);
    ui.set_sub_tr_track(-1);
    ui.set_sub_tr_done(0);
    ui.set_sub_tr_total(0);
}

/// Feeds the row counter while the coordinator's flow runs; ends with it.
async fn count_translation(w: slint::Weak<MainWindow>, generation: u64, source: Option<(i64, String)>) {
    let Some((id, label)) = source else { return std::future::pending().await };
    let mut progress = services::translate::subscribe_progress();
    while progress.changed().await.is_ok() {
        let p = *progress.borrow_and_update();
        if p.total == 0 { continue; }
        let (w, label) = (w.clone(), label.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade().filter(|_| coord_current(generation)) else { return };
            if p.done >= p.total {
                if TRANSLATING.get() == generation { translation_done(&ui); }
            } else {
                TRANSLATING.set(generation);
                translation_progress(&ui, id, p.done, p.total, &label);
            }
        });
    }
}

/// Lives inside the coordinator's task: whatever ends that (finished,
/// cancelled, replaced), its counter goes with it.
struct TranslationShown(slint::Weak<MainWindow>, u64);

impl Drop for TranslationShown {
    fn drop(&mut self) {
        let (w, generation) = (self.0.clone(), self.1);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade().filter(|_| TRANSLATING.get() == generation) { translation_done(&ui); }
        });
    }
}

/// Lives as long as a manual run does: one that ends without a result
/// (cancelled, new file) leaves no card that says "listening" for ever.
struct SyncShown(slint::Weak<MainWindow>, u64);

impl SyncShown {
    /// Runs `f` on the UI thread while the card is still this run's.
    fn with(w: slint::Weak<MainWindow>, generation: u64, f: impl FnOnce(&MainWindow) + Send + 'static) {
        let _ = slint::invoke_from_event_loop(move || {
            let mine = SYNC_CARD.with_borrow(|c| c.as_ref().is_some_and(|c| c.generation == generation));
            if let Some(ui) = w.upgrade().filter(|ui| mine && sync_running(ui)) { f(&ui); }
        });
    }
}

impl Drop for SyncShown {
    fn drop(&mut self) {
        Self::with(self.0.clone(), self.1, sync_clear);
    }
}

/// The same subtitle, also after mpv reloaded it under another id.
fn same_track(a: &TrackInfo, b: &TrackInfo) -> bool {
    a.external == b.external
        && if a.external { normalized(&a.external_filename) == normalized(&b.external_filename) }
        else { a.id == b.id && a.ff_index == b.ff_index }
}

/// A result, or a run not yet selecting its copy, belongs to one track.
fn sync_card_follows(ui: &MainWindow, m: &MpvPlayer) {
    if matches!(ui.get_sub_sync_phase().as_str(), "" | "provisional") { return; }
    let now = TracksService::get_all(m).into_iter().find(|t| t.track_type == "sub" && t.selected);
    let same = SYNC_CARD.with_borrow(|c| c.as_ref().zip(now.as_ref()).is_some_and(|(c, t)| same_track(&c.track, t)));
    if !same { sync_clear(ui); }
}

/// A manual check ends a running translation; once it is over (or stopped)
/// the translation goes on from the lines it already has.
fn resume_translation(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>) {
    let source = SYNC_CARD.with_borrow_mut(|c| c.as_mut().and_then(|c| c.resume.take()));
    if let Some(id) = source { start(ui, ms, app, true, true, Some(id)); }
}

/// The track a click on its "文A" translates, or why it cannot be.
fn translation_pin(tracks: &[TrackInfo], id: i64) -> Result<i64, &'static str> {
    let Some(t) = independent(tracks).into_iter().find(|t| t.id == id) else {
        return Err("Bu iz çevrilemez.");
    };
    if is_bitmap_sub_codec(&t.codec) {
        Err("Görüntü tabanlı altyazı (PGS, VobSub) çevrilemez.")
    } else if is_full_tr(&t) {
        Err("Bu altyazı zaten Türkçe.")
    } else if t.forced_only() {
        Err("Bu iz yalnız zorunlu satırları içeriyor.")
    } else if is_translatable_track(&t) {
        Ok(id)
    } else {
        Err("Bu iz metin olarak okunamıyor.")
    }
}

// ---------------------------------------------------------------------------
// Manual sync of any text track
// ---------------------------------------------------------------------------

const EMBEDDED_UNREAD: &str = "altyazı izi okunamadı";
const MANUAL_EMBEDDED_LIMIT: Duration = Duration::from_secs(20);

/// Where a manual check reads the lines of the selected track.
#[derive(Debug, PartialEq)]
enum ManualSource {
    /// A file of its own; our translation is one too.
    File(PathBuf),
    /// Inside the video.
    Embedded,
}

fn manual_source(t: &TrackInfo) -> Result<ManualSource, &'static str> {
    if is_bitmap_sub_codec(&t.codec) {
        return Err("Görüntü tabanlı altyazı (PGS, VobSub) sesle eşitlenemez. Gecikmeyi elle ayarlayabilirsiniz.");
    }
    if t.external {
        return if t.external_filename.is_empty() { Err("Altyazı dosyası bulunamadı.") }
            else { Ok(ManualSource::File(PathBuf::from(&t.external_filename))) };
    }
    if is_text_sub_codec(&t.codec) && t.ff_index.is_some_and(|i| i >= 0) {
        Ok(ManualSource::Embedded)
    } else {
        Err("Bu iz metin olarak okunamıyor.")
    }
}

/// A document holding only the timing of `spans`.
#[allow(clippy::format_collect)]
fn timing_doc(spans: &[(f64, f64)]) -> Option<services::subtitle_extract::SubDoc> {
    let clock = |s: f64| {
        let ms = (s.max(0.0) * 1000.0).round() as u64;
        format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
    };
    let srt: String = spans.iter().enumerate()
        .map(|(i, &(a, b))| format!("{}\n{} --> {}\nsatır {i}\n\n", i + 1, clock(a), clock(b)))
        .collect();
    services::subtitle_extract::SubDoc::parse_bytes(srt.as_bytes(), Some("srt"), "", true).ok()
}

/// The lines of embedded track `t`, and whether they are all of them. A
/// local file is read whole. Of a remote one only bounded windows are, like
/// the sampled reference: near playback and spread over the film, else what
/// the player's own buffer holds. Parts carry a constant shift, never a copy.
async fn embedded_manual_doc(
    mpv: &Arc<MpvPlayer>,
    t: &TrackInfo,
    video_path: &str,
    stream_http: Option<&HttpCtx>,
    duration_s: f64,
    gate: &(dyn Fn() -> bool + Send + Sync),
    alive: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(services::subtitle_extract::SubDoc, bool), String> {
    let index = t.ff_index.filter(|i| *i >= 0).ok_or(EMBEDDED_UNREAD)?;
    let fmt = match t.codec.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => "ass",
        "webvtt" | "vtt" => "vtt",
        _ => "srt",
    };
    let remote = video_path.contains("://");
    let cancel = coord_cancel_rx_shared();
    if !remote {
        let read = services::subtitle_extract::extract_doc_from_video(video_path, t.id, t.ff_index, fmt == "ass", None, Some(cancel.clone()));
        if let Ok(Ok(doc)) = tokio::time::timeout(MANUAL_EMBEDDED_LIMIT, read).await { return Ok((doc, true)); }
        // A large file on a slow disk: parts of it will do.
        if !alive() { return Err("iptal edildi".into()); }
    }
    let ctx = sync_source(video_path, stream_http, None).ctx;
    let readable = !remote || ctx.is_http()
        && playback::refresh_cap(mpv) != crate::services::stream_caps::Seek::CacheOnly
        && crate::services::stream_caps::file_options(&ctx.url).is_none()
        && !live::http_window_failed(video_path);
    let spread = three_spread(&sub_sync::reference_starts(duration_s, &crate::bridge::smartskip::known_ranges()));
    let len = if remote { 60.0 } else { 120.0 };
    let mut starts: Vec<f64> = mpv.get::<f64>("time-pos").ok().filter(|p| p.is_finite())
        .map(|p| (p - len / 2.0).clamp(0.0, (duration_s - len).max(0.0))).into_iter().collect();
    for s in spread.iter().copied() {
        if starts.iter().all(|k| (k - s).abs() >= len) { starts.push(s); }
    }
    let mut spans: Vec<(f64, f64)> = Vec::new();
    if readable {
        wait_turn(gate, alive, std::time::Instant::now() + REMOTE_EMBEDDED_GATE_WAIT).await;
        for s in starts {
            if !gate() { break; }
            let read = services::subtitle_extract::window(video_path, index, &t.codec, fmt, s, len, Some(&ctx), cancel.clone());
            let Some(doc) = tokio::time::timeout(MANUAL_EMBEDDED_LIMIT, read).await.ok().flatten() else {
                // The other windows of this link would fail the same way.
                if remote && gate() && !*cancel.borrow() { live::note_http_window_failed(video_path); }
                break;
            };
            spans.extend(sub_sync::dialogue_spans(&doc));
        }
    }
    if !alive() { return Err("iptal edildi".into()); }
    if remote && spans.len() < 12 {
        let tracks = TracksService::get_all(mpv);
        if let Some((_, held)) = remote_embedded_cache_dump(mpv, video_path, t, fmt, &tracks, &spread).await {
            if held.len() > spans.len() { spans = held; }
        }
        if !alive() { return Err("iptal edildi".into()); }
    }
    if spans.is_empty() { return Err(EMBEDDED_UNREAD.into()); }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    timing_doc(&spans).map(|doc| (doc, false)).ok_or_else(|| EMBEDDED_UNREAD.into())
}

/// The lines of embedded track `t` that the player already holds, on its clock.
async fn cached_embedded_doc(mpv: &Arc<MpvPlayer>, video_path: &str, t: &TrackInfo) -> Option<services::subtitle_extract::SubDoc> {
    let fmt = match t.codec.to_ascii_lowercase().as_str() {
        "ass" | "ssa" => "ass",
        "webvtt" | "vtt" => "vtt",
        _ => "srt",
    };
    let back = (mpv.get::<f64>("time-pos").ok().filter(|p| p.is_finite())? - 90.).max(0.);
    let tracks = TracksService::get_all(mpv);
    let from = [back];
    let read = remote_embedded_cache_dump(mpv, video_path, t, fmt, &tracks, &from);
    let (_, spans) = tokio::time::timeout(MANUAL_EMBEDDED_LIMIT, read).await.ok().flatten()?;
    timing_doc(&spans)
}

/// "Sesle Eşitle": checks the selected text track against the audio,
/// whether it is a file, inside the video or our own translation.
pub(crate) fn sync_active_subtitle(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let Ok(mpv) = mpv_state.get().map(Arc::clone) else { return };
    let tracks = TracksService::get_all(&mpv);
    let Some(active) = tracks.into_iter().find(|t| t.track_type == "sub" && t.selected) else {
        ui.set_toast("Senkronize edilecek aktif altyazı yok".into());
        return;
    };
    let source = match manual_source(&active) {
        Ok(source) => source,
        Err(reason) => {
            ui.set_toast(reason.into());
            return;
        }
    };
    let video_path = mpv.get_property_string("path").unwrap_or_default();
    let dur = mpv.get::<f64>("duration").unwrap_or(0.0);
    if video_path.is_empty() || dur < 60.0 {
        ui.set_toast("Senkron için video süresi yetersiz".into());
        return;
    }
    let hint = search_hint().unwrap_or_default();
    let sub_file = PathBuf::from(&active.external_filename);
    let lang = if active.lang.is_empty() { "tr".to_string() } else { active.lang.clone() };
    let title = if active.title.is_empty() { "Altyazı".to_string() } else { active.title.clone() };
    let (w, mpv_s, app_s) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
    // A translation still being written is only paused: see `SyncCard::resume`.
    // Pressed again during a check, the one that check paused is kept.
    let resume = AUTO_SESSION.get()
        .filter(|s| !s.settled && generated(&active) && (auto_running() || s.resume.is_finite()))
        .and_then(|s| s.source)
        .or_else(|| SYNC_CARD.with_borrow(|c| {
            c.as_ref().filter(|c| sync_running(ui) && same_track(&c.track, &active)).and_then(|c| c.resume)
        }));
    let unfinished = resume.is_some();
    // A new manual run supersedes any running one.
    let generation = user_edit();
    let delay_at_start = mpv.get::<f64>("sub-delay").unwrap_or(f64::NAN);
    let epoch = crate::mpv::events::media_epoch();
    SYNC_CARD.set(Some(SyncCard { generation, track: active.clone(), resume }));
    sync_clear(ui);
    sync_listening(ui, 0.0, 0.0);
    let shown = SyncShown(ui.as_weak(), generation);

    spawn_file_task(async move {
        let t = std::time::Instant::now();
        let admitted = sync_gate(mpv.clone(), video_path.clone(), generation, Helper::Fusion);
        let gate = || epoch == crate::mpv::events::media_epoch() && admitted();
        let alive = || epoch == crate::mpv::events::media_epoch() && SYNC_GEN.load(Ordering::SeqCst) == generation && mpv.get_property_string("path").unwrap_or_default() == video_path;
        // The player's own buffer first: no manifest, no HTTP. Only a locked
        // match ends the run here, anything else goes the full way.
        let cached = match &source {
            ManualSource::File(path) => services::subtitle_extract::extract_doc_from_file(&path.to_string_lossy(), "", true).ok(),
            ManualSource::Embedded if video_path.contains("://") => cached_embedded_doc(&mpv, &video_path, &active).await,
            ManualSource::Embedded => None,
        };
        if let Some(doc) = cached.filter(|_| mpv.get::<f64>("sub-speed").map_or(true, |v| (v - 1.).abs() < 1e-6)) {
            let preview = PreviewDelay(generation);
            let (card, player) = (w.clone(), mpv.clone());
            let mut progress = move |p: sub_sync::SyncProgress| {
                use sub_sync::SyncPhase::{Listening, Matching, Preview};
                match p.phase {
                    Listening | Matching => SyncShown::with(card.clone(), generation, move |ui| sync_listening(ui, p.analyzed_secs, p.progress)),
                    Preview => {
                        if let Some(offset) = p.offset_secs { PreviewDelay::hold(&player, offset, delay_at_start); }
                        SyncShown::with(card.clone(), generation, move |ui| sync_provisional(ui, p.offset_secs));
                    }
                    // Applied below, after the run's own checks; an unproven
                    // buffer is not yet a failed run.
                    sub_sync::SyncPhase::Locked | sub_sync::SyncPhase::Unverified => {}
                }
            };
            let listened = partial::align_from_cache_live(&doc, &mpv, &video_path, &alive, &mut progress).await;
            drop(preview);
            if !alive() { return; }
            if let Some(offset) = listened.filter(|h| h.locked).and_then(|h| h.offset_secs) {
                tracing::info!(ms = t.elapsed().as_millis() as u64, offset, "sub_sync: locked from the buffer");
                let _ = slint::invoke_from_event_loop(move || {
                    let _shown = shown;
                    let Some(ui) = w.upgrade() else { return };
                    if epoch != crate::mpv::events::media_epoch() || SYNC_GEN.load(Ordering::SeqCst) != generation { return; }
                    let Ok(m) = mpv_s.get() else { return };
                    if m.get_property_string("path").unwrap_or_default() != video_path { return; }
                    let selected = TracksService::get_all(m).iter().any(|t| t.track_type == "sub" && t.selected && t.id == active.id && same_track(t, &active));
                    let untouched = (m.get::<f64>("sub-delay").unwrap_or(f64::NAN) - delay_at_start).abs() < 1e-3;
                    let text = if !selected || !untouched {
                        sync_clear(&ui);
                        "Altyazıyı veya gecikmeyi değiştirdiğiniz için sonuç uygulanmadı.".to_owned()
                    } else if let Err(e) = TracksService::set_subtitle_delay(m, offset) {
                        sync_failed(&ui, "Gecikme ayarlanamadı");
                        format!("Senkron hatası: {e}")
                    } else {
                        super::tracks::subtitle_timing_changed(m);
                        sync_done(&ui, Some(offset));
                        "Altyazı senkronize edildi.".to_owned()
                    };
                    ui.set_toast(text.into());
                    refresh_panel(&ui, &mpv_s, &app_s, "sub");
                    resume_translation(&ui, &mpv_s, &app_s);
                });
                return;
            }
        }
        let read = match &source {
            ManualSource::File(path) => services::subtitle_extract::extract_doc_from_file(&path.to_string_lossy(), "", true).map(|doc| (doc, !unfinished)),
            ManualSource::Embedded => embedded_manual_doc(&mpv, &active, &video_path, hint.stream_http.as_ref(), dur, &gate, &alive).await,
        };
        let card = w.clone();
        let mut refs = TextReferences {
            provisional: Some(Box::new(move |offset| SyncShown::with(card.clone(), generation, move |ui| sync_provisional(ui, Some(offset))))),
            ..Default::default()
        };
        let outcome = match read {
            Ok((doc, whole)) => match align_doc(&doc, &mpv, &video_path, hint.stream_http.as_ref(), dur, &gate, &alive, &mut refs, true, &sub_file).await {
                Err(e) if e == "iptal edildi" => return,
                Err(e) => Err(e),
                Ok((plan, basis)) => Ok((doc, whole, plan, basis)),
            },
            Err(e) if e == "iptal edildi" => return,
            Err(e) => Err(e),
        };
        tracing::info!(ms = t.elapsed().as_millis() as u64, success = outcome.is_ok(), embedded = !active.external, "sub_sync: manual result");
        let _ = slint::invoke_from_event_loop(move || {
            let shown = shown;
            let Some(ui) = w.upgrade() else { return };
            if epoch != crate::mpv::events::media_epoch() || SYNC_GEN.load(Ordering::SeqCst) != generation {
                return;
            }
            let Ok(m) = mpv_s.get() else { return };
            if m.get_property_string("path").unwrap_or_default() != video_path {
                return;
            }
            let (mut doc, whole, plan, basis) = match outcome {
                Ok(r) => r,
                Err(e) => {
                    let note = sync_failure_note(&e);
                    ui.set_sub_note(note.into());
                    ui.set_toast(format!("Senkron hatası: {e}").into());
                    sync_failed(&ui, note);
                    resume_translation(&ui, &mpv_s, &app_s);
                    return;
                }
            };
            tracing::debug!(%basis, "subtitle: manual timing reference");
            let still_selected = TracksService::get_all(m).iter().any(|t| t.track_type == "sub" && t.selected && t.id == active.id && same_track(t, &active));
            let delay_now = m.get::<f64>("sub-delay").unwrap_or(f64::NAN);
            let action = manual_action(&plan, whole, still_selected, delay_at_start, delay_now);
            tracing::info!(?action, delay_at_start, delay_now, "sub_sync: manual apply");
            let text = match action {
                ManualAction::Dropped => {
                    sync_clear(&ui);
                    "Altyazıyı veya gecikmeyi değiştirdiğiniz için sonuç uygulanmadı.".to_string()
                }
                ManualAction::Keep if plan.verified() => {
                    super::tracks::subtitle_timing_changed(m);
                    sync_done(&ui, Some(delay_now));
                    "Altyazı zaten senkronize.".to_owned()
                }
                ManualAction::Keep => {
                    let note = plan.unverified_reason().map_or(SYNC_NOTE_LOW_CONF, sync_reason_note);
                    ui.set_sub_note(note.into());
                    sync_failed(&ui, note);
                    format!("{note}. Gecikmeyi elle ayarlayabilirsiniz.")
                }
                ManualAction::NoCopy => {
                    let note = "Kayma video boyunca değişiyor; tek gecikmeyle düzeltilemez";
                    ui.set_sub_note(note.into());
                    sync_failed(&ui, note);
                    format!("{note}.")
                }
                // The same track stays selected; the delay is the whole
                // correction (it replaces, not adds to, the earlier delay).
                ManualAction::Delay(d) => match TracksService::set_subtitle_delay(m, d) {
                    Ok(()) => {
                        super::tracks::subtitle_timing_changed(m);
                        sync_done(&ui, Some(d));
                        "Altyazı senkronize edildi.".to_owned()
                    }
                    Err(e) => {
                        sync_failed(&ui, "Gecikme ayarlanamadı");
                        format!("Senkron hatası: {e}")
                    }
                },
                // Rate or cut: an aligned copy of the same track; the copy
                // carries the whole correction, a delay kept on top would
                // shift it twice.
                ManualAction::Copy => {
                    sync_provisional(&ui, None);
                    let owner = live::Owner::new(&ui,&mpv_s,&app_s,m.clone(),generation);
                    let out = subfiles::cache_dir().join(format!("synced_{}.{}", super::sources::digest((&video_path,&sub_file,active.ff_index,generation)), doc.format.ext()));
                    let label = format!("{title} · Senkron");
                    spawn_file_task(async move {
                        let success = plan.apply(&mut doc) && doc.write_atomic(&out).is_ok()
                            && owner.clone().activate(Target::Online(out),label,lang).await;
                        owner.post(move |ui,owner| {
                            let _shown = shown;
                            let text = if !success { "Eşitlenmiş iz seçilemedi." }
                            else if delay_at_start.abs() < 1e-3 { "Altyazı senkronize edildi." }
                            else if TracksService::set_subtitle_delay(&owner.m,0.).is_ok() {
                                "Altyazı senkronize edildi. Elle ayarlanan gecikme sıfırlandı."
                            } else { "Gecikme sıfırlanamadı." };
                            if success {
                                // The card now speaks of the copy.
                                let copy = TracksService::get_all(&owner.m).into_iter().find(|t| t.track_type == "sub" && t.selected);
                                SYNC_CARD.with_borrow_mut(|c| if let Some((c, t)) = c.as_mut().zip(copy) { c.track = t; });
                                super::tracks::subtitle_timing_changed(&owner.m);
                                sync_done(ui, None);
                            } else {
                                sync_failed(ui, text);
                            }
                            ui.set_toast(text.into());
                        });
                    });
                    return;
                }
            };
            ui.set_toast(text.into());
            refresh_panel(&ui, &mpv_s, &app_s, "sub");
            resume_translation(&ui, &mpv_s, &app_s);
        });
    });
}

/// What a finished manual run does to the track it was asked for.
#[derive(Debug, PartialEq)]
enum ManualAction {
    /// Set the subtitle delay to this total (a constant shift: the selected
    /// track stays, with its name).
    Delay(f64),
    /// Add and select an aligned copy (rate change or cut).
    Copy,
    /// A copy is needed, but only parts of the track were read.
    NoCopy,
    /// Nothing to change, or no verified result.
    Keep,
    /// The user changed the track or the delay meanwhile: theirs wins.
    Dropped,
}

/// The plan was computed on the file's own timing, so a constant shift is
/// the total delay, never added to one set before. A delay already that
/// close is kept. `whole`: the plan saw every line of the track, so a copy
/// of it can be written.
fn manual_action(plan: &sub_sync::SyncPlan, whole: bool, still_selected: bool, delay_at_start: f64, delay_now: f64) -> ManualAction {
    if !still_selected || !delay_at_start.is_finite() || !delay_now.is_finite() || (delay_now - delay_at_start).abs() >= 1e-3 {
        return ManualAction::Dropped;
    }
    match plan {
        sub_sync::SyncPlan::Offset { offset_s, .. } if (offset_s - delay_at_start).abs() < 0.05 => ManualAction::Keep,
        sub_sync::SyncPlan::Offset { offset_s, .. } => ManualAction::Delay(*offset_s),
        p if p.verified() && whole => ManualAction::Copy,
        p if p.verified() => ManualAction::NoCopy,
        _ => ManualAction::Keep,
    }
}

// ---------------------------------------------------------------------------
// Next-Episode Subtitle Pre-Preparation (hooked into `catalog::preload_next`)
// ---------------------------------------------------------------------------

/// Next-episode Turkish subtitles fetched ahead, by search query; the
/// coordinator takes the best and can verify two backups. Bounded and in memory.
fn preloaded() -> &'static Mutex<Vec<(String, PathBuf, String)>> {
    static P: OnceLock<Mutex<Vec<(String, PathBuf, String)>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(Vec::new()))
}

fn take_preloaded(query: &str) -> Option<(PathBuf, String)> {
    let mut g = preloaded().lock().ok()?;
    let i = g.iter().position(|(q, p, _)| q == query && p.is_file())?;
    let (_, p, provider) = g.remove(i);
    Some((p, provider))
}

/// Runs in the background near the end of an episode, inside the preload
/// network budget (`Helper::Preload`), checked before every read: fetches the
/// next episode's Turkish subtitle from OpenSubtitles. A plugin Turkish
/// subtitle needs nothing: it arrives with the links.
pub(crate) fn preload_next_subtitle(hint: SubHint, plugin_subs: Vec<SubItem>, app_state: Arc<AppState>, mpv_state: Arc<MpvState>) {
    let (enabled, auto_find) = app_state
        .with(|s, _| (s.smart_sub.preload_subs && wants_tr(s), s.smart_sub.auto_find_tr))
        .unwrap_or((false, false));
    if super::tracks::user_picked_sub() || !enabled || !auto_find || hint.query.is_empty() || hint.query.contains("://") || (hint.series && (hint.season == 0 || hint.episode == 0)) || plugin_subs.iter().any(|s| util::same_language(&s.lang, "tr")) {
        return;
    }
    let Ok(mpv) = mpv_state.get().map(Arc::clone) else { return };
    let path_now = mpv.get_property_string("path").unwrap_or_default();
    // Adjacent episodes commonly share FPS. Never reuse the playing file's
    // hash or byte count for the next episode.
    let fps = hint.fps.filter(|f| f.is_finite() && *f > 0.)
        .or_else(|| mpv.get::<f64>("container-fps").ok().filter(|f| f.is_finite() && *f > 0.))
        .unwrap_or_default();
    let may = move || {
        !super::tracks::user_picked_sub()
            && app_state.with(|s,_|s.smart_sub.auto_find_tr && s.smart_sub.preload_subs && wants_tr(s)).unwrap_or(false)
            && mpv.get_property_string("path").unwrap_or_default() == path_now && playback::may_read(&mpv, Helper::Preload)
    };

    spawn_file_task(async move {
        let dir = subfiles::cache_dir().join("preload");
        let fit = build_fit(&hint, &hint.title, fps, 0.0);
        if !may() { return; }
        let Ok(list) = Box::pin(services::opensubtitles::search(hint.hash.clone(), &hint.query, "tur", &fit)).await else { return };
        let Some(pick) = services::opensubtitles::pick_auto_tr_with_alternates(&list, &fit).filter(|p| !p.relaxed) else { return };
        let key = episode_key(&hint);
        let mut first = true;
        for candidate in std::iter::once(pick.best).chain(pick.alternates.into_iter().take(2)) {
            if !may() { break; }
            if let Ok(p) = services::opensubtitles::download_result(candidate, &dir, &fit).await {
                if !may() { break; }
                if services::subtitle_extract::extract_doc_from_file(&p.to_string_lossy(), "", true)
                    .is_ok_and(|doc| !doc.cues.is_empty()) && may() {
                    let Ok(mut g) = preloaded().lock() else { break };
                    if first { g.retain(|(q, _, _)| q != &key); first = false; }
                    if g.len() >= 12 { g.remove(0); }
                    g.push((key.clone(), p, candidate.provider.clone()));
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Shell Settings › Altyazı Sync
// ---------------------------------------------------------------------------

pub(crate) fn push_sub_settings_ui(ui: &MainWindow, app_state: &Arc<AppState>) {
    let Ok(s) = app_state.with(|s, _| s.smart_sub.clone()) else { return };
    let sh = ui.global::<Shell>();
    sh.set_sub_auto_find(s.auto_find_tr);
    sh.set_sub_find_choice(false);
    sh.set_sub_translate_choice(false);
    sh.set_sub_auto_translate(s.auto_translate_embedded);
    sh.set_sub_auto_sync(s.auto_sync);
    sh.set_sub_preload(s.preload_subs);
    sh.set_sub_share_filename(s.share_filename);
    SHARE_FILENAME.store(s.share_filename, Ordering::Relaxed);
    let w = ui.as_weak();
    runtime().spawn_blocking(move || {
        let mb = subfiles::cache_size_bytes() as f64 / (1024.0 * 1024.0);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_sub_cache_size(format!("{mb:.1} MB").into());
            }
        });
    });
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    push_sub_settings_ui(ui, app_state);
    dual::wire(ui, mpv_state, app_state);
    ui.on_caption_layout({
        let (w, ms, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || if let (Some(ui), Ok(m)) = (w.upgrade(), ms.get()) {
            caption_layout(&ui, m, &app);
        }
    });

    ui.on_apply_sub_style({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = ui_w.upgrade() {
                save_and_apply_sub_style(&ui, &mpv, &app);
            }
        }
    });
    ui.on_reset_sub_style({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let _ = app.with(|s, _| {
                s.subtitle_style = services::settings::SubtitleStyleSettings::default();
                s.save().log_err("save subtitle style");
            });
            if let Some(ui) = ui_w.upgrade() {
                push_sub_style(&ui, &app);
                if let Ok(m) = mpv.get() {
                    apply_sub_style(m, &app);
                }
            }
        }
    });
    ui.on_pick_color({
        let ui_w = ui.as_weak();
        move |which| {
            let Some(ui) = ui_w.upgrade() else { return };
            let cur = if which == "border" { ui.get_sub_border_color() } else { ui.get_sub_color() };
            let (h, s, v) = util::rgb_to_hsv(cur.red(), cur.green(), cur.blue());
            ui.set_cp_hue(h);
            ui.set_cp_sat(s);
            ui.set_cp_val(v);
            ui.set_cp_target(which);
        }
    });
    ui.on_reset_sub_color({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |which| {
            let Some(ui) = ui_w.upgrade() else { return };
            let d = services::settings::SubtitleStyleSettings::default();
            let hex = if which == "border" { d.border_color } else { d.color };
            let (r, g, b) = util::hex_to_rgb(&hex);
            let (h, sat, v) = util::rgb_to_hsv(r, g, b);
            ui.set_cp_hue(h);
            ui.set_cp_sat(sat);
            ui.set_cp_val(v);
            let c = slint::Color::from_rgb_u8(r, g, b);
            if which == "border" {
                ui.set_sub_border_color(c);
                ui.set_sub_border_color_hex(hex.into());
            } else {
                ui.set_sub_color(c);
                ui.set_sub_color_hex(hex.into());
            }
            save_and_apply_sub_style(&ui, &mpv, &app);
        }
    });
    ui.on_apply_picked_color({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |which, c| {
            let Some(ui) = ui_w.upgrade() else { return };
            let (r, g, b) = (c.red(), c.green(), c.blue());
            let hex = util::rgb_to_hex(r, g, b);
            if which == "border" {
                ui.set_sub_border_color(slint::Color::from_rgb_u8(r, g, b));
                ui.set_sub_border_color_hex(hex.into());
            } else {
                ui.set_sub_color(slint::Color::from_rgb_u8(r, g, b));
                ui.set_sub_color_hex(hex.into());
            }
            save_and_apply_sub_style(&ui, &mpv, &app);
        }
    });
    ui.on_sync_sub({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = ui_w.upgrade() {
                sync_active_subtitle(&ui, &mpv, &app);
            }
        }
    });
    ui.on_sub_sync_stop({
        let (ui_w, ms, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            // Over already: nothing to cancel, other work goes on.
            if !sync_running(&ui) { return; }
            user_edit();
            sync_clear(&ui);
            resume_translation(&ui, &ms, &app);
        }
    });
    ui.on_sub_sync_reset({
        let ui_w = ui.as_weak();
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            sync_clear(&ui);
            ui.set_sub_delay(0.0);
            // The same path as the delay row: remembered and told to the party.
            ui.invoke_set_sub_delay(0.0);
            ui.set_sub_note("Gecikme sıfırlandı.".into());
        }
    });
    ui.on_sub_translate_track({
        let (ui_w, ms, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |id| {
            let Some(ui) = ui_w.upgrade().filter(MainWindow::get_has_file) else { return };
            let Ok(m) = ms.get() else { return };
            if ui.get_sub_tr_active() && ui.get_sub_tr_track() == id { return; }
            match translation_pin(&TracksService::get_all(m), i64::from(id)) {
                Ok(pin) => {
                    super::tracks::mark_sub_pick();
                    start(&ui, &ms, &app, true, true, Some(pin));
                }
                Err(reason) => {
                    ui.set_sub_note(reason.into());
                    ui.set_toast(reason.into());
                }
            }
        }
    });
    ui.on_do_search({
        let (ui_w, app, mpv) = (ui.as_weak(), app_state.clone(), mpv_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let (query, lang) = (ui.get_search_query().to_string(), ui.get_search_lang().to_string());
            let hint = search_hint().unwrap_or_default();
            let default_q = default_search_query(Some(&hint));
            let fps = mpv.get().ok().and_then(|m| m.get::<f64>("container-fps").ok()).unwrap_or(0.0);
            let fit = fit_for_manual_search(
                build_fit(&hint, &ui.get_media_title().to_string(), fps, f64::from(ui.get_duration())),
                &query,
                &default_q,
            );
            ui.set_searching(true);
            ui.set_has_searched(true);
            ui.set_search_error(String::new().into());
            let path = app.with(|_, f| f.clone()).ok().flatten();
            let w = ui.as_weak();
            let generation = next_search_generation();
            spawn_file_task(async move {
                let file_hash = file_hash(path.unwrap_or_default(), &hint).await;
                let res = services::opensubtitles::search_with_counts(file_hash, &query, &lang, &fit).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if SEARCH_GENERATION.with(Cell::get) != generation {
                        return;
                    }
                    let Some(ui) = w.upgrade() else { return };
                    ui.set_searching(false);
                    match res {
                        Ok(services::opensubtitles::SearchBundle { results: list, lang_counts }) => {
                            ui.set_sub_lang_counts(lang_counts_text(&lang_counts).into());
                            let rows: Vec<SubSearchRow> = list
                                .iter()
                                .map(|r| {
                                    let badge = if !r.provider.is_empty() {
                                        r.provider.clone()
                                    } else if r.matched_by == "moviehash" {
                                        "hash".into()
                                    } else {
                                        r.matched_by.clone()
                                    };
                                    SubSearchRow {
                                        name: r.name.clone().into(),
                                        lang: r.lang.clone().into(),
                                        downloads: util::fmt_downloads(&r.downloads).into(),
                                        matched: badge.into(),
                                    }
                                })
                                .collect();
                            ui.set_search_results(ModelRc::new(VecModel::from(rows)));
                            if let Ok(mut store) = search_store().lock() {
                                *store = list;
                            }
                        }
                        Err(e) => {
                            ui.set_sub_lang_counts(String::new().into());
                            ui.set_search_error(e.into());
                        }
                    }
                });
            });
        }
    });
    ui.on_download_sub({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |index| {
            let item = search_store().lock().ok().and_then(|v| v.get(index as usize).cloned());
            let (Some(item), Some(ui)) = (item, ui_w.upgrade()) else { return };
            ui.set_downloading_index(index);
            let hint = search_hint().unwrap_or_default();
            let fps = mpv.get().ok().and_then(|m| m.get::<f64>("container-fps").ok()).unwrap_or(0.0);
            let dur = f64::from(ui.get_duration());
            let fit = build_fit(&hint, &ui.get_media_title().to_string(), fps, dur);
            let auto_sync = app.with(|s, _| s.smart_sub.auto_sync).unwrap_or(true);
            let (w, mpv, app) = (ui.as_weak(), mpv.clone(), app.clone());
            super::tracks::mark_sub_pick();
            let generation = SEARCH_GENERATION.with(Cell::get);
            let edit = user_edit();
            let Ok(m) = mpv.get().map(Arc::clone) else { return };
            let owner = live::Owner::new(&ui,&mpv,&app,m.clone(),edit);
            let vp = m.get_property_string("path").unwrap_or_default();
            spawn_file_task(async move {
                let dir = subfiles::cache_dir().join("downloads");
                let result = services::opensubtitles::download_result(&item, &dir, &fit).await;
                let lang = util::lang_code(&item.lang).unwrap_or_else(|| item.lang.clone());
                let provider = if item.provider.is_empty() { "OpenSubtitles" } else { item.provider.as_str() };
                let title = format!("{} · {provider}", util::lang_label(&lang));
                let weak = w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade().filter(|_| SEARCH_GENERATION.get()==generation) {
                        ui.set_downloading_index(-1);
                    }
                });
                let Ok(path) = result else {
                    owner.post(|ui,_|ui.set_search_error("Altyazı indirilemedi.".into()));
                    return;
                };
                if !owner.clone().activate(Target::Online(path.clone()),title.clone(),lang.clone()).await {
                    owner.post(|ui,_|ui.set_search_error("İz etkinleştirilemedi.".into()));
                    return;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let (mpv_c, app_c) = (mpv.clone(), app.clone());
                owner.post(move |ui, o| {
                    super::tracks::mark_sub_pick();
                    let had_delay = o.m.get::<f64>("sub-delay").unwrap_or(0.0).abs() >= 1e-3;
                    let reset = had_delay && TracksService::set_subtitle_delay(&o.m, 0.0).is_ok();
                    ui.set_sub_note(if reset { "İz seçildi. Önceki gecikme sıfırlandı." } else { "İz seçildi." }.into());
                    ui.set_sub_page("main".into());
                    let fresh = live::Owner::new(ui, &mpv_c, &app_c, o.m.clone(), edit);
                    let _ = tx.send((reset, fresh));
                });
                let Ok((delay_reset, mut owner)) = rx.await else { return };
                if !auto_sync || dur < 90.0 { return; }
                owner.whole_file(true);
                let result = run_auto_sync_file(&path, m, &vp, hint.stream_http.as_ref(), dur, edit, &mut TextReferences::default()).await;
                owner.whole_file(false);
                let base_note = match result {
                    Ok(AutoSync::Synced(out)) if owner.clone().activate(Target::Replace(path,out.clone()),title,lang).await => "Eşitlenmiş iz seçildi.",
                    Ok(AutoSync::Synced(_)) => "Eşitlenmiş iz seçilemedi.",
                    Ok(AutoSync::InSync) => "Eşitleme doğrulandı.",
                    Ok(AutoSync::Unverified(note)) => note,
                    Err(e) if e == "iptal edildi" => return,
                    Err(e) => sync_failure_note(&e),
                };
                let final_note = if delay_reset {
                    format!("Önceki gecikme sıfırlandı · {base_note}")
                } else {
                    base_note.to_owned()
                };
                owner.post(move |ui,_|ui.set_sub_note(final_note.into()));
            });
        }
    });

    ui.on_set_sub_encoding({
        let (mpv, app) = (mpv_state.clone(), app_state.clone());
        move |code| {
            user_edit();
            let _ = app.with(|s, _| {
                s.subtitle_encoding = code.to_string();
                s.save().log_err("save subtitle encoding");
            });
            if let Ok(m) = mpv.get() {
                m.set::<&str>("sub-codepage", if code.is_empty() { "auto" } else { code.as_str() })
                    .log_err("set sub-codepage");
                m.command(&["sub-reload"]).log_err("sub-reload");
            }
        }
    });
    ui.on_toggle_embedded_styles({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let on = ui.get_apply_embedded_styles();
            let _ = app.with(|s, _| {
                s.apply_embedded_styles = on;
                s.save().log_err("save embedded styles toggle");
            });
            if let Ok(m) = mpv.get() {
                m.set::<&str>("sub-ass-override", if on { "no" } else { "force" })
                    .log_err("set sub-ass-override");
            }
        }
    });

    // --- Shell › Settings › Altyazı callbacks ---
    let sh = ui.global::<Shell>();
    sh.on_sub_set_flag({
        let ms = mpv_state.clone();
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move |name, v| {
            let Some(ui) = ui_w.upgrade() else { return };
            if name == "find-now" {
                if ui.get_has_file() {
                    super::tracks::mark_sub_pick();
                    start(&ui, &ms, &app, true, false, None);
                }
                return;
            }
            if name == "translate-now" {
                if ui.get_has_file() {
                    super::tracks::mark_sub_pick();
                    // The track being watched, by its id; without a usable
                    // one the best source is looked for.
                    let pin = ms.get().ok().and_then(|m| {
                        let tracks = TracksService::get_all(m);
                        let id = tracks.iter().find(|t| t.track_type == "sub" && t.selected)?.id;
                        translation_pin(&tracks, id).ok()
                    });
                    start(&ui, &ms, &app, true, true, pin);
                }
                return;
            }
            if name == "resume-tr" { super::tracks::clear_sub_pick(); }
            let _ = app.with(|s, _| match name.as_str() {
                "resume-tr" => { s.preferred_subtitle_lang="tr".into(); s.remembered_sub_lang.clear(); }
                "auto-find" => { s.smart_sub.auto_find_tr = v; s.smart_sub.find_decided = true; }
                "auto-translate" => { s.smart_sub.auto_translate_embedded = v; s.smart_sub.translate_consent = v; s.smart_sub.translate_decided = true; }
                "auto-sync" => s.smart_sub.auto_sync = v,
                "preload" => s.smart_sub.preload_subs = v,
                "share-filename" => s.smart_sub.share_filename = v,
                _ => {}
            });
            persist::save_debounced(&app);
            push_sub_settings_ui(&ui,&app);
            if name == "resume-tr" {
                super::settings::push_settings(&ui,&app);
                if let Ok(m)=ms.get() { let _=m.set::<&str>("slang",&util::mpv_lang_list("tr")); }
            }
            if ui.get_has_file() && name != "preload" {
                coordinate_for_file(&ui,&ms,&app);
            }
        }
    });
    sh.on_sub_clear_cache({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || {
            let (w, app2) = (ui_w.clone(), app.clone());
            runtime().spawn_blocking(move || {
                subfiles::clear_cache();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = w.upgrade() {
                        push_sub_settings_ui(&ui, &app2);
                        ui.global::<Shell>().set_toast("Altyazı önbelleği temizlendi".into());
                    }
                });
            });
        }
    });
}

#[cfg(test)]
mod coord_tests {
    use super::*;
    use crate::services::tracks::TrackInfo;

    fn t(id: i64, lang: &str, title: &str, codec: &str) -> TrackInfo {
        serde_json::from_value(serde_json::json!({"id": id, "type": "sub", "lang": lang, "title": title, "codec": codec, "ff-index": id + 2})).unwrap()
    }

    #[test]
    fn preview_rollback_does_not_override_later_edits() {
        assert!(preview_owned(Some(3), 3, 1.5, 1.5));
        assert!(!preview_owned(Some(2), 3, 1.5, 1.5));
        assert!(!preview_owned(None, 3, 1.5, 0.5));
    }

    #[tokio::test]
    async fn rejected_mkv_cues_fall_through_to_audio() {
        let rejected = sub_sync::SyncPlan::unchanged(sub_sync::UnverifiedReason::LowConfidence, "uyuşmuyor");
        let next = text_first(false, false, async { Ok((rejected, "dosyanın altyazı dizini")) }).await.unwrap();
        assert!(next.is_none(), "VAD must get its turn");
        let accepted = sub_sync::SyncPlan::Offset { offset_s: 1.5, matched: 3, max_error_s: 0. };
        assert!(text_first(false, false, async { Ok((accepted, "dosyanın altyazı dizini")) }).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn force_audio_skips_all_text_even_verified() {
        assert!(text_first(true, true, async { panic!("text lookup was polled") }).await.unwrap().is_none());
    }

    #[test]
    fn op109b_native_late_forced_off_and_layout() {
        let mut tracks = vec![t(1, "tur", "", "ass")];
        tracks[0].forced = true;
        assert!(native_tr(&tracks).is_none());
        assert!(pick_translate_source(&tracks).is_none());
        tracks.push(t(2, "tr", "", "subrip"));
        assert!(!tracks[1].selected);
        assert_eq!(native_tr(&tracks).map(|v| v.id), Some(2));
        let mut settings = services::settings::PlayerSettings::default();
        settings.preferred_audio_lang = "tr".into();
        assert!(wants_tr(&settings));
        settings.remembered_sub_lang = "off".into();
        assert!(!wants_tr(&settings));
        // One foreign pick no longer disables Turkish for every later file.
        settings.remembered_sub_lang = "eng".into();
        assert!(wants_tr(&settings));
        settings.preferred_subtitle_lang = "eng".into();
        assert!(!wants_tr(&settings));
        settings.preferred_subtitle_lang = "tr".into();
        settings.remember_selections = false;
        assert!(wants_tr(&settings));
        assert_eq!(caption_position(98, 85, true), 85);
        assert_eq!(caption_position(98, 100, true), 98);
        assert_eq!(caption_position(98, 85, false), 98);
        let ui = include_str!("../../ui/app.slint");
        assert!(!ui.contains("caption-space"));
        assert!(ui.contains("panel-gap: Theme.panel-gap;"));
        assert!(!ui.contains("root.sub-active &&"));
    }

    #[test]
    fn bitmap_tracks_are_skipped_and_english_preferred() {
        let tracks = vec![t(1, "eng", "", "hdmv_pgs_subtitle"), t(2, "ger", "", "subrip"), t(3, "eng", "forced", "subrip"), t(4, "eng", "", "ass")];
        assert_eq!(pick_translate_source(&tracks).map(|x| x.id), Some(4));
        let only_bitmap = vec![t(1, "eng", "", "hdmv_pgs_subtitle"), t(2, "eng", "", "dvd_subtitle"), t(3, "eng", "", "dvb_subtitle")];
        assert!(pick_translate_source(&only_bitmap).is_none());
    }

    #[test]
    fn no_source_note_distinguishes_bitmap_from_missing_text() {
        let pgs = vec![t(1, "eng", "", "hdmv_pgs_subtitle")];
        assert_eq!(no_source_note(&pgs), "Yalnızca görsel (PGS) altyazı var; metin çevirisi yapılamaz.");
        let dvd = vec![t(1, "eng", "", "DVD_SUBTITLE")];
        assert_eq!(no_source_note(&dvd), "Yalnızca görsel (PGS) altyazı var; metin çevirisi yapılamaz.");
        let dvb = vec![t(1, "eng", "", "dvb_subtitle")];
        assert_eq!(no_source_note(&dvb), "Yalnızca görsel (PGS) altyazı var; metin çevirisi yapılamaz.");
        let empty: Vec<TrackInfo> = Vec::new();
        assert_eq!(no_source_note(&empty), "Çevrilebilir gömülü metin altyazı bulunamadı.");
        let forced_text = vec![t(1, "eng", "forced", "subrip")];
        assert_eq!(no_source_note(&forced_text), "Çevrilebilir gömülü metin altyazı bulunamadı.");
    }

    #[test]
    fn new_file_cancels_running_translation_and_bumps_generation() {
        let mut hint = SubHint { query: "Show".into(), season: 2, episode: 4, ..Default::default() };
        let prev = episode_key(&hint);
        hint.episode += 1;
        assert_ne!(prev, episode_key(&hint));
        let g = next_coord_generation();
        let mut rx = coord_cancel_rx();
        assert!(coord_current(g) && !*rx.borrow());
        let g2 = next_coord_generation();
        assert!(!coord_current(g) && coord_current(g2));
        assert!(rx.has_changed().unwrap_or(true) && *rx.borrow_and_update());
        AUTO_SESSION.set(Some(Session{native:None,source:Some(4),epoch:1,resume:90.,manual:false,translate_only:false,settled:false}));
        let edit=SYNC_GEN.load(Ordering::SeqCst);
        user_edit();
        assert_ne!(SYNC_GEN.load(Ordering::SeqCst),edit);
        assert!(AUTO_SESSION.get().is_none());
        assert!(!coord_current(g2));
    }

    fn a(id: i64, ff: Option<i64>, external: bool, lang: &str) -> TrackInfo {
        serde_json::from_value(serde_json::json!({"id": id, "type": "audio", "lang": lang, "external": external, "ff-index": ff})).unwrap()
    }

    #[test]
    fn op107_hls_budget_preserves_complete_distant_windows() {
        let segments: Vec<_> = (0..500).map(|i| services::subtitle_extract::HlsTimedSegment {
            url: String::new(), start_s: i as f64 * 2., dur_s: 2.,
        }).collect();
        let (indices, starts) = hls_sample(&segments, &[20., 320., 620., 920.]).unwrap();
        assert_eq!(starts, [20., 920.]);
        assert_eq!(indices.len(), 46);
        assert_eq!(indices[45], 482);
    }

    #[test]
    fn reference_audio_never_reads_the_dub_or_a_guessed_language() {
        // Multi-audio file: 0:1 Turkish dub (first), 0:2 English original.
        let multi = vec![a(1, Some(1), false, "tur"), a(2, Some(2), false, "eng")];
        assert_eq!(reference_audio_stream_with(&multi, Some(1), None, Some(1), Some("en")), Some(Some(2)));
        // Internal stream playing: that stream (not the first audio).
        assert_eq!(reference_audio_stream(&multi, Some(2), None), Some(Some(2)));
        // Fusion dub (external aid 3) replaced aid 2: read 0:2, never the dub.
        let mut with_dub = multi.clone();
        with_dub.push(a(3, Some(0), true, ""));
        assert_eq!(reference_audio_stream(&with_dub, Some(3), Some(2)), Some(Some(2)));
        // Fusion external audio active with unknown original_aid: default flag wins,
        // else original (non-TR/eng) language, else first internal track.
        assert_eq!(reference_audio_stream_with(&with_dub, Some(3), None, Some(1), None), Some(Some(1)));
        assert_eq!(reference_audio_stream(&with_dub, Some(3), None), Some(Some(2)));
        // A stale replaced id that is the dub itself falls back to original-language internal track.
        assert_eq!(reference_audio_stream(&with_dub, Some(3), Some(3)), Some(Some(2)));
        // All-Turkish multi-audio without default falls back to first internal track.
        let all_tr = vec![a(1, Some(1), false, "tur"), a(2, Some(2), false, "tr"), a(3, Some(0), true, "")];
        assert_eq!(reference_audio_stream(&all_tr, Some(3), None), Some(Some(1)));
        // Explicit fusion_orig with missing ff_index on multi-audio returns None.
        with_dub[1].ff_index = None;
        assert_eq!(reference_audio_stream(&with_dub, Some(3), Some(2)), None);
        // Single internal stream: safe without Fusion's answer.
        let single = vec![a(1, Some(1), false, "eng"), a(2, Some(0), true, "")];
        assert_eq!(reference_audio_stream(&single, Some(2), None), Some(Some(1)));
    }

    #[test]
    fn user_choice_wins_every_race_with_automatic_alignment() {
        let p = std::path::Path::new(r"C:\c\auto_tr\x.srt");
        let mine = Some(r"C:\c\auto_tr\x.srt");
        assert!(auto_replace_allowed(mine, p, 0.0, 0.0, false));
        // The user picked another track meanwhile (manual selection race).
        assert!(!auto_replace_allowed(Some(r"C:\c\other.srt"), p, 0.0, 0.0, false));
        assert!(!auto_replace_allowed(None, p, 0.0, 0.0, false));
        assert!(!auto_replace_allowed(mine, p, 0.0, 0.0, true));
        // The user set a delay during the run, or before it: theirs stays.
        assert!(!auto_replace_allowed(mine, p, 0.0, 1.5, false));
        assert!(!auto_replace_allowed(mine, p, -0.8, -0.8, false));
    }

    #[test]
    fn embedded_reference_is_full_dialogue_inside_the_file() {
        let mut ext = t(5, "eng", "", "subrip");
        ext.external = true;
        let tracks = vec![t(1, "eng", "Forced", "subrip"), t(2, "eng", "SDH", "subrip"), t(3, "eng", "", "hdmv_pgs_subtitle"), t(4, "eng", "Commentary", "ass"), ext.clone(), t(6, "ger", "", "ass")];
        assert_eq!(pick_reference_sub(&tracks).map(|x| x.id), Some(6));
        assert_eq!(pick_reference_sub(&tracks[..3]).map(|x| x.id), Some(2));
        assert!(pick_reference_sub(&[t(1, "eng", "forced", "subrip"), ext]).is_none());
    }

    #[test]
    fn manual_sync_sets_the_total_delay_once() {
        use sub_sync::SyncPlan;
        let off = |o: f64| SyncPlan::Offset { offset_s: o, matched: 3, max_error_s: 0.05 };
        // Computed on the file's timing: the offset is the total delay, the
        // earlier delay is replaced, never added to.
        assert_eq!(manual_action(&off(-4.0), true, true, 0.0, 0.0), ManualAction::Delay(-4.0));
        assert_eq!(manual_action(&off(-4.0), true, true, 2.5, 2.5), ManualAction::Delay(-4.0));
        // Already right (pressed twice): nothing changes.
        assert_eq!(manual_action(&off(-4.0), true, true, -4.0, -4.0), ManualAction::Keep);
        assert_eq!(manual_action(&off(0.02), true, true, 0.0, 0.0), ManualAction::Keep);
        // The user moved the delay or the track meanwhile: theirs wins.
        assert_eq!(manual_action(&off(-4.0), true, true, 0.0, 0.5), ManualAction::Dropped);
        assert_eq!(manual_action(&off(-4.0), true, true, 0.0, f64::NAN), ManualAction::Dropped);
        assert_eq!(manual_action(&off(-4.0), true, false, 0.0, 0.0), ManualAction::Dropped);
        // Drift or cut: an aligned copy; unverified: no change.
        assert_eq!(manual_action(&SyncPlan::Affine { rate: 0.959, offset_s: 0.0, matched: 3, max_error_s: 0.1 }, true, true, 0.0, 0.0), ManualAction::Copy);
        assert_eq!(manual_action(&SyncPlan::unchanged(sub_sync::UnverifiedReason::LowConfidence, ""), true, true, 0.0, 0.0), ManualAction::Keep);
    }

    #[test]
    fn every_text_track_can_be_checked_by_hand() {
        // Inside the video: refused until 0.6.0.
        assert_eq!(manual_source(&t(1, "eng", "", "subrip")), Ok(ManualSource::Embedded));
        assert_eq!(manual_source(&t(2, "eng", "", "ass")), Ok(ManualSource::Embedded));
        // A file of its own, our translation in its work folder among them.
        let work = std::env::temp_dir().join("turkostream-subtitle-x").join("current.srt");
        let mut translated = t(3, "tur", "", "subrip");
        translated.external = true;
        translated.external_filename = work.to_string_lossy().into_owned();
        assert_eq!(manual_source(&translated), Ok(ManualSource::File(work)));
        // Pictures have no lines to time; a track without a place in the file cannot be read.
        assert!(manual_source(&t(4, "eng", "", "hdmv_pgs_subtitle")).is_err());
        let mut lost = t(5, "eng", "", "subrip");
        lost.ff_index = None;
        assert!(manual_source(&lost).is_err());
        translated.external_filename.clear();
        assert!(manual_source(&translated).is_err());
    }

    #[test]
    fn parts_of_a_track_never_become_a_copy() {
        use sub_sync::SyncPlan;
        let drift = SyncPlan::Affine { rate: 0.959, offset_s: 0.0, matched: 3, max_error_s: 0.1 };
        assert_eq!(manual_action(&drift, true, true, 0.0, 0.0), ManualAction::Copy);
        assert_eq!(manual_action(&drift, false, true, 0.0, 0.0), ManualAction::NoCopy);
        let off = SyncPlan::Offset { offset_s: 1.5, matched: 3, max_error_s: 0.05 };
        assert_eq!(manual_action(&off, false, true, 0.0, 0.0), ManualAction::Delay(1.5));
    }

    #[test]
    fn sampled_timing_survives_as_a_document() {
        let spans = [(1.25, 2.5), (3.0, 4.75), (3661.001, 3662.5)];
        let doc = timing_doc(&spans).unwrap();
        let back = sub_sync::dialogue_spans(&doc);
        assert_eq!(back.len(), spans.len());
        for (a, b) in back.iter().zip(&spans) {
            assert!((a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002, "{a:?} {b:?}");
        }
    }

    #[test]
    fn the_clicked_track_is_the_one_translated() {
        let mut tracks = vec![t(1, "eng", "", "subrip"), t(2, "ger", "", "ass"), t(3, "tur", "", "subrip"),
            t(4, "eng", "", "hdmv_pgs_subtitle"), t(5, "eng", "forced", "subrip")];
        tracks[0].selected = true;
        // English is selected and would be the best source: the click wins.
        assert_eq!(pick_selected_or_translate_source(&tracks).map(|t| t.id), Some(1));
        assert_eq!(translation_pin(&tracks, 2), Ok(2));
        assert_eq!(translation_pin(&tracks, 1), Ok(1));
        for refused in [3, 4, 5, 9] {
            assert!(translation_pin(&tracks, refused).is_err(), "{refused}");
        }
        assert_eq!(translation_label(&tracks[0]), "İngilizce → Türkçe");
        assert_eq!(translation_label(&tracks[1]), "Almanca → Türkçe");
        assert_eq!(translation_label(&t(6, "", "", "subrip")), "Özgün dil → Türkçe");
    }

    #[test]
    fn card_texts() {
        assert_eq!(heard_text(89.9), "1:29");
        assert_eq!(heard_text(0.0), "0:00");
        assert_eq!(heard_text(3723.0), "1:02:03");
        assert_eq!(heard_text(f64::NAN), "0:00");
        assert_eq!(offset_text(0.12), "+0,1 sn");
        assert_eq!(offset_text(-2.44), "-2,4 sn");
        assert_eq!(offset_text(-0.04), "0,0 sn");
        let counts = [("eng", 9), ("tur", 6), ("ger", 2), ("fre", 2)].map(|(l, n)| (l.to_owned(), n)).into();
        assert_eq!(lang_counts_text(&counts), "Türkçe (6) · İngilizce (9) · Almanca (2) · Fransızca (2)");
        assert_eq!(lang_counts_text(&std::collections::HashMap::new()), "");
    }

    #[test]
    fn manual_search_clears_imdb_and_year_only_when_query_differs() {
        let base = Fit {
            imdb_id: "tt0903747".into(),
            year: 2008,
            season: 2,
            episode: 5,
            series: true,
            ..Default::default()
        };
        // Same query (case/spacing normalized): keep IMDb ID & year.
        let same = fit_for_manual_search(base.clone(), "  breaking   bad  ", "Breaking Bad");
        assert_eq!(same.imdb_id, "tt0903747");
        assert_eq!(same.year, 2008);
        assert_eq!((same.season, same.episode, same.series), (2, 5, true));

        // Different query: clear IMDb ID & year, keep season/episode/series.
        let diff = fit_for_manual_search(base.clone(), "Better Call Saul", "Breaking Bad");
        assert!(diff.imdb_id.is_empty());
        assert_eq!(diff.year, 0);
        assert_eq!((diff.season, diff.episode, diff.series), (2, 5, true));

        // Empty query: leave fit untouched.
        let empty = fit_for_manual_search(base, "   ", "Breaking Bad");
        assert_eq!(empty.imdb_id, "tt0903747");
        assert_eq!(empty.year, 2008);
    }

    #[test]
    fn sync_reason_note_maps_typed_unverified_reasons() {
        use sub_sync::UnverifiedReason;
        assert_eq!(sync_reason_note(UnverifiedReason::InsufficientBuffer), SYNC_NOTE_BUFFER);
        assert_eq!(sync_reason_note(UnverifiedReason::ReadFailed), SYNC_NOTE_READ_FAILED);
        assert_eq!(sync_reason_note(UnverifiedReason::Timeout), SYNC_NOTE_TIMEOUT);
        assert_eq!(sync_reason_note(UnverifiedReason::LowConfidence), SYNC_NOTE_LOW_CONF);
        assert_eq!(sync_reason_note(UnverifiedReason::NoReference), SYNC_NOTE_NO_REF);
    }

    #[test]
    fn sync_failure_note_maps_to_three_user_categories() {
        assert_eq!(sync_failure_note("okuma bütçesi açılmadı"), SYNC_NOTE_BUFFER);
        assert_eq!(sync_failure_note("İptal edildi veya oynatma önceliği"), SYNC_NOTE_BUFFER);
        assert_eq!(sync_failure_note("pencere önbellekten okunamadı"), SYNC_NOTE_BUFFER);
        assert_eq!(sync_failure_note("Ses penceresi okunamadı"), SYNC_NOTE_BUFFER);

        assert_eq!(sync_failure_note("özgün ses izi belirsiz"), SYNC_NOTE_NO_REF);
        assert_eq!(sync_failure_note("Gömülü referans yetersiz"), SYNC_NOTE_NO_REF);
        assert_eq!(sync_failure_note("Yeterli diyalog veya süre yok"), SYNC_NOTE_NO_REF);
        assert_eq!(sync_failure_note("Sesle karşılaştırılacak diyalog bölgesi yok"), SYNC_NOTE_NO_REF);

        assert_eq!(
            sync_failure_note("Belirgin senkron farkı doğrulanamadı (güvenli koruma)"),
            SYNC_NOTE_LOW_CONF
        );
        assert_eq!(sync_failure_note(""), SYNC_NOTE_LOW_CONF);
    }

    #[test]
    fn pick_external_reference_prefers_remote_non_sdh_text_tracks() {
        let ext = |id: i64, lang: &str, title: &str, codec: &str, url: &str| {
            let mut tr = t(id, lang, title, codec);
            tr.external = true;
            tr.external_filename = url.into();
            tr
        };
        let local_ext = ext(1, "eng", "", "subrip", r"C:\subs\movie.srt");
        let bitmap_ext = ext(2, "eng", "", "hdmv_pgs_subtitle", "https://cdn.example/x.sup");
        let embedded = t(3, "eng", "", "subrip");
        let mut forced_ext = ext(4, "eng", "", "subrip", "https://cdn.example/forced.srt");
        forced_ext.forced = true;
        let sdh_ext = ext(5, "eng", "SDH", "subrip", "https://moviesdrives.com/sdh.srt");
        let good_ext = ext(6, "eng", "", "subrip", "https://moviesdrives.com/x.srt");

        // None of local, bitmap, embedded, or forced are selected.
        assert!(pick_external_reference(&[
            local_ext.clone(),
            bitmap_ext.clone(),
            embedded.clone(),
            forced_ext.clone(),
        ])
        .is_none());

        // Remote non-SDH text track beats SDH even with higher id.
        let all = vec![local_ext, bitmap_ext, embedded, forced_ext, sdh_ext.clone(), good_ext];
        assert_eq!(pick_external_reference(&all).map(|x| x.id), Some(6));

        // SDH is chosen as second preference when no non-SDH remote text track exists.
        assert_eq!(pick_external_reference(&[sdh_ext]).map(|x| x.id), Some(5));
    }

    /// Plugin `.srt` (wrong release, short span) shown first, the correct
    /// `.vtt` arriving later: the span-aware native pick moves to the `.vtt`,
    /// the session re-runs, and mpv's primary subtitle is the single `.vtt`.
    #[test]
    fn plugin_vtt_with_right_span_replaces_wrong_span_srt_as_single_track() {
        let dir = std::env::temp_dir().join(format!("ts-subpick-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cues = |end_s: u64, sep: char| -> String {
            let fmt = |sec: u64| format!("{:02}:{:02}:{:02}{sep}000", sec / 3600, (sec % 3600) / 60, sec % 60);
            (1..=15u64).map(|i| { let st = i * end_s / 15; format!("{i}\n{} --> {}\nSatır {i}\n\n", fmt(st), fmt(st + 2)) }).collect()
        };
        let srt = dir.join("3376896c42293d88.srt");
        let vtt = dir.join("72d77e40b35d78a2.vtt");
        std::fs::write(&srt, cues(1500, ',')).unwrap();
        std::fs::write(&vtt, format!("WEBVTT\n\n{}", cues(2600, '.'))).unwrap();
        let mk = |id: i64, path: &std::path::Path, codec: &str| {
            let mut tr = t(id, "tr", "", codec);
            tr.external = true;
            tr.ff_index = None;
            tr.external_filename = path.to_string_lossy().into_owned();
            tr
        };
        let mut s_trk = mk(1, &srt, "subrip");
        s_trk.selected = true;
        let session = Session { native: Some(1), source: None, epoch: 1, resume: f64::INFINITY, manual: false, translate_only: false, settled: true };
        let dur = 2700.0;
        assert_eq!(native_tr_by(&[s_trk.clone()], span_bad_for(dur)).map(|t| t.id), Some(1), "only track stays the fallback");
        let mut tracks = vec![s_trk, mk(2, &vtt, "webvtt")];
        // The old ranking kept the selected wrong-span `.srt` and never re-ran.
        assert_eq!(native_tr(&tracks).map(|t| t.id), Some(1));
        assert!(!session.reconsider(&tracks, |_| false));
        assert_eq!(native_tr_by(&tracks, span_bad_for(dur)).map(|t| t.id), Some(2));
        assert!(session.reconsider(&tracks, span_bad_for(dur)));
        // Unknown or short duration: span gate off, nothing changes.
        assert_eq!(native_tr_by(&tracks, span_bad_for(0.0)).map(|t| t.id), Some(1));
        crate::services::tracks::primary_subtitle(&mut tracks, Some(2));
        let shown: Vec<i64> = tracks.iter().filter(|t| t.selected).map(|t| t.id).collect();
        assert_eq!(shown, [2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subtitle_span_and_plugin_local_reference_reject_wrong_duration_and_outside_dir() {
        let dir = std::env::temp_dir().join(format!("ts-subspan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let make_srt = |end_s: u64| -> String {
            let mut s = String::new();
            for i in 1..=15u64 {
                let st = (i * end_s) / 15;
                let en = st + 2;
                let fmt = |sec: u64| format!("{:02}:{:02}:{:02},000", sec / 3600, (sec % 3600) / 60, sec % 60);
                s.push_str(&format!("{i}\n{} --> {}\nLine {i}\n\n", fmt(st), fmt(en)));
            }
            s
        };
        let short_p = dir.join("short.srt");
        let full_en_p = dir.join("full_en.vtt");
        let full_tr_p = dir.join("full_tr.vtt");
        let outside_p = std::env::temp_dir().join(format!("ts-subspan-out-{}.srt", std::process::id()));
        std::fs::write(&short_p, make_srt(2760)).unwrap();
        std::fs::write(&full_en_p, format!("WEBVTT\n\n{}", make_srt(8600).replace(',', "."))).unwrap();
        std::fs::write(&full_tr_p, format!("WEBVTT\n\n{}", make_srt(8600).replace(',', "."))).unwrap();
        std::fs::write(&outside_p, make_srt(8600)).unwrap();

        assert!(!subtitle_span_ok(&short_p, 8700.0), "46-min sub must fail on 145-min movie");
        assert!(subtitle_span_ok(&full_en_p, 8700.0), "145-min sub must pass on 145-min movie");
        assert!(subtitle_span_ok(&short_p, 300.0), "short videos skip span gate");

        let mk = |id: i64, lang: &str, path: &std::path::Path| -> TrackInfo {
            let mut tr = t(id, lang, "", "webvtt");
            tr.external = true;
            tr.external_filename = path.to_string_lossy().into_owned();
            tr
        };
        let tracks = vec![
            mk(1, "tr", &full_tr_p),
            mk(2, "en", &outside_p),
            mk(3, "en", &short_p),
            mk(4, "en", &full_en_p),
        ];
        assert_eq!(
            pick_plugin_local_reference(&tracks, &dir, 8700.0).map(|x| x.id),
            Some(4),
            "must pick full-duration English file inside tmp/subs/"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&outside_p);
    }

    #[test]
    fn sub_to_sub_sync_recovers_shift_from_synthetic_reference() {
        // Irregular dialogue across 3600 s so every window has a unique correlation peak.
        let mut reference = Vec::new();
        let mut cur = 20.0_f64;
        let mut i = 0u64;
        while cur < 3560.0 {
            let dur = 1.6 + ((i.wrapping_mul(5) + 1) % 5) as f64 * 0.35;
            reference.push((cur, cur + dur));
            let gap = 5.0 + ((i.wrapping_mul(11) + 3) % 13) as f64 * 1.1;
            cur += dur + gap;
            i += 1;
        }
        assert!(reference.len() >= 40);
        let shifted: Vec<(f64, f64)> = reference.iter().map(|&(a, b)| (a + 2.5, b + 2.5)).collect();
        let plan = sub_sync::sync_to_reference(&shifted, &reference, 3600.0, &[]);
        assert!(plan.verified(), "expected verified plan, got {plan:?}");
        match plan {
            sub_sync::SyncPlan::Offset { offset_s, .. } => {
                assert!((offset_s + 2.5).abs() <= 0.1, "expected offset ≈ -2.5, got {offset_s}");
            }
            other => panic!("expected Offset plan, got {other:?}"),
        }
    }

    #[test]
    fn three_spread_picks_first_middle_last_or_all_when_short() {
        let eight = [10., 20., 30., 40., 50., 60., 70., 80.];
        assert_eq!(three_spread(&eight), vec![10., 50., 80.]);
        let two = [15., 45.];
        assert_eq!(three_spread(&two), vec![15., 45.]);
    }

    #[test]
    fn cache_slices_split_one_long_range_into_two_windows() {
        // One 120 s buffered stretch, sample points elsewhere: one dump, two
        // adjacent non-overlapping 45 s windows -> usable on its own.
        let plan = plan_cache_slices(&[(600., 720.)], &[100., 1300., 2500.], None);
        assert_eq!(plan, vec![(600., 690.5, vec![600., 645.5])]);
        assert_eq!(slice_windows(&plan), 2);
        let (w0, w1) = (plan[0].2[0], plan[0].2[1]);
        assert!(w0 + sub_sync::WIN_S < w1, "windows overlap");
        // Shorter than two windows: one 60 s slice as before.
        assert_eq!(plan_cache_slices(&[(600., 680.)], &[], None), vec![(600., 660., vec![600.])]);
        // Too short to read.
        assert!(plan_cache_slices(&[(600., 610.)], &[], None).is_empty());
    }

    #[test]
    fn cache_slices_skip_packets_cached_before_the_pin_and_overlaps() {
        // The reference was pinned at 650: video cached from 500, its cues only from 650.
        assert_eq!(plan_cache_slices(&[(500., 760.)], &[], Some(650.)), vec![(650., 740.5, vec![650., 695.5])]);
        // Nothing after the pin yet.
        assert!(plan_cache_slices(&[(500., 655.)], &[], Some(650.)).is_empty());
        // Two sample points inside one range: no second, overlapping slice.
        let plan = plan_cache_slices(&[(0., 400.)], &[100., 130.], None);
        assert_eq!(plan, vec![(100., 190.5, vec![100., 145.5])]);
        // Sample points in separate ranges keep their own slices (max 3).
        let plan = plan_cache_slices(&[(0., 80.), (900., 960.), (1800., 1900.), (2500., 2600.)], &[10., 900., 1800., 2500.], None);
        assert_eq!(plan.len(), 3);
        assert_eq!(slice_windows(&plan), 4);
    }

    #[test]
    fn single_cached_stretch_times_a_shifted_subtitle_and_rejects_another() {
        // Dialogue every ~4 s; the reference is the file's embedded track, of
        // which only one 90 s cached stretch was read.
        let truth: Vec<(f64, f64)> = (0..600)
            .map(|i| {
                let t = 30.0 + f64::from(i) * 4.0 + f64::from((i * 37) % 11) * 0.17;
                (t, t + 1.6 + f64::from((i * 13) % 7) * 0.2)
            })
            .collect();
        let plan = plan_cache_slices(&[(600., 720.)], &[], None);
        let starts: Vec<f64> = plan.iter().flat_map(|s| s.2.clone()).collect();
        let (a, b) = (plan[0].0, plan[0].1);
        let sampled: Vec<(f64, f64)> = truth.iter().copied().filter(|c| c.0 >= a && c.1 <= b).collect();
        assert!(sub_sync::sampled_reference_usable(&sampled, &starts));
        let subs: Vec<(f64, f64)> = truth.iter().map(|&(s, e)| (s - 2.5, e - 2.5)).collect();
        let found = sub_sync::sync_to_sampled_reference(&subs, &sampled, &starts, 2600.0);
        assert!(matches!(found, sub_sync::SyncPlan::Offset { offset_s, .. } if (offset_s - 2.5).abs() < 0.1), "{found:?}");
        // The embedded track itself is no evidence.
        assert!(!sub_sync::sync_to_sampled_reference(&truth, &sampled, &starts, 2600.0).verified());
        // Another film's dialogue is not timed against it.
        let other: Vec<(f64, f64)> = (0..560)
            .map(|i| {
                let t = 31.0 + f64::from(i) * 4.3 + f64::from((i * 53) % 13) * 0.23;
                (t, t + 1.2 + f64::from((i * 29) % 5) * 0.3)
            })
            .collect();
        assert!(!sub_sync::sync_to_sampled_reference(&other, &sampled, &starts, 2600.0).verified());
    }
}
