//! Shell bridge: home, search, details, library, plugins and catalog playback.
//!
//! Engine and disk work runs on the tokio runtime; results are marshalled to the
//! UI thread, where the Slint models live. Nothing shown is invented: a field
//! the provider did not send stays empty and the UI hides it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};

use crate::bridge::app::{open_stream, StreamSpec};
use crate::bridge::episodes::{self, Ep};
use crate::bridge::health::{self, Health};
use crate::bridge::images::{self, Kind};
use crate::bridge::runtime;
use crate::services::{metadata, net_status};
use crate::HeroSlide;
use crate::bridge::sources;
use crate::bridge::subfiles::{self, SubItem};
use crate::catalog::database::{Database, InstalledRecord};
use crate::catalog::models::{PluginManifest, RepositoryEntry, RepositoryManifest, WatchHistoryItem, WatchlistItem};
use crate::catalog::identity;
use crate::catalog::plugins::{install_with_manifest_refresh, PluginManager};
use crate::catalog::registry::{self, Inst};
use crate::engine::Engine;
use crate::error::LogErr;
use crate::state::{set_pending_resume, AppState, MpvState};
mod detail_cache;
mod profiles;
mod source_choice;
mod pipeline;
pub(crate) use pipeline::stage as playback_stage;
mod remote;
mod remote_ui;
mod discover;
pub(crate) use source_choice::progress as source_progress;
use source_choice::ranged_of;
#[cfg(windows)]
pub(crate) mod scroll_trace;
pub(crate) mod downloads;
pub(crate) mod dub_next;
pub(crate) mod home_cache;
pub(crate) mod party;
pub(crate) mod sync;
pub(crate) mod plugin_settings;
#[path = "plugin_share.rs"]
mod plugin_share;

use crate::{CardRow, EpisodeItem, MainWindow, SeasonItem, MediaCard, PickItem, PluginItem, ProviderChip, RepoItem, Shell, SourceItem, Ts};

/// Home asks at most this many providers, this many sections each, at start.
const HOME_PROVIDERS: usize = 6;
const HOME_SECTIONS: usize = 3;
/// A provider that has not answered a listing/search by then is shown as failed;
/// the engine's own limit (for link extraction) is much longer.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Providers searched at once. One still unanswered after `SEARCH_HOLD` only
/// waits for its site and no longer counts.
const SEARCH_PARALLEL: usize = 16;
const SEARCH_HOLD: Duration = Duration::from_millis(1500);
/// Answers of a query kept for the next time it is asked, and how many.
const SEARCH_KEEP: Duration = Duration::from_secs(10 * 60);
const SEARCH_KEPT: usize = 400;
/// After this long a search that has results reads as usable, even though the
/// slowest providers are still being waited for.
const SEARCH_SOFT: Duration = Duration::from_secs(6);
/// How long a provider-list request waits for a plugin load, counted from the
/// load's start (a load already in flight that long is not waited for again). A
/// plugin that takes longer joins the list (and the open views) when its load ends.
const PROVIDERS_WAIT: Duration = Duration::from_secs(8);
/// Once loads have started answering, the list is built when none answers for
/// this long: the rest join live instead of holding back the ready ones.
const PROVIDERS_SETTLE: Duration = Duration::from_millis(1500);
/// Fusion discovery: one provider's search (its plugin load is timed apart).
const PER_PROVIDER: Duration = Duration::from_secs(70);
/// A provider still working after this long gives its pipeline to the next
/// one and goes on beside it: on a slow line nothing asked for is thrown away,
/// and a dead site holds nobody up.
const SLOW_PROVIDER: Duration = Duration::from_secs(12);
/// … at most this many at once.
const SLOW_PIPELINES: usize = 4;
/// Fusion discovery: provider searches running at once (one per plugin).
const DUB_PIPELINES: usize = 6;
/// Fusion discovery: head start of the two best-ranked providers.
const LEADER_LEAD: Duration = Duration::from_millis(350);
/// Decoded posters kept for reuse across pages (≈ 0.35 MB each at 1×).
const POSTER_CACHE: usize = 280;
const POSTER_CACHE_IN_PLAYER: usize = 96;

// ───────────────────────────── data ─────────────────────────────

#[derive(Clone, Default, PartialEq)]
struct Item {
    provider: String,
    url: String,
    title: String,
    poster: String,
    headers: Vec<(String, String)>,
    kind: String,
    year: Option<i64>,
    quality: String,
    episode: Option<(i32, i32)>,
    /// Continue-watching extras.
    sub: String,
    progress: f32,
}

/// One provider of one installed plugin. `name` is the provider *key* the rest of
/// the app stores (favourites, history, home choice); `engine` is the name the
/// engine knows it by. They differ only when two plugins register one name.
#[derive(Clone)]
struct Prov {
    name: String,
    engine: String,
    path: PathBuf,
    plugin: String,
    repo: String,
    lang: String,
    types: Vec<String>,
    has_main: bool,
    sections: Vec<String>,
}

impl Prov {
    /// Engine call parameters that pick exactly this provider, even when another
    /// plugin registered the same name.
    fn target(&self) -> Value {
        json!({ "provider": self.engine, "plugin": self.path.to_string_lossy() })
    }
    fn with(&self, extra: Value) -> Value {
        let mut t = self.target();
        if let (Some(a), Some(b)) = (t.as_object_mut(), extra.as_object()) {
            a.extend(b.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        t
    }
}

/// One row of the plugin manager: a plugin as one repository lists it, or an
/// installed plugin no repository lists.
#[derive(Clone)]
struct PEntry {
    m: PluginManifest,
    key: String,
    repo_url: String,
    repo_id: String,
    inst: Option<Inst>,
    /// installed | available | update
    status: &'static str,
}

#[derive(Default, Clone)]
struct Detail {
    item: Item,
    original_title: String,
    title: String,
    poster: String,
    series: bool,
    eps: Arc<[Ep]>,
    seasons: Vec<i64>,
    season_names: HashMap<i64, String>,
    season_idx: usize,
    /// (season, episode) → (completed, position ms, duration ms, watched at)
    history: HashMap<(i64, i64), (bool, i64, i64, i64)>,
    /// Public ids from the plugin's `syncIds` (IMDb/TMDB/MAL…), for SmartSkip.
    ids: crate::services::smartskip::online::Ids,
    /// Release year (detail page, else the list item), for the title → IMDb
    /// lookup when there are no ids.
    year: Option<i32>,
    anime: bool,
    /// Universal identity of the title (`media_id`): the work's clean name,
    /// a season-per-card provider's season, the year a label carries. What
    /// Audio Fusion, SmartSkip and the subtitle search ask about.
    canon: crate::bridge::media_id::Title,
    /// Its episodes are files on this disk (`downloads`), not a provider's.
    offline: bool,
    /// What a lobby plays, on another member's word (`party`): one episode,
    /// no page of its own.
    shared: Option<Arc<turkostream_party::LoadMedia>>,
}

impl Detail {
    /// Universal identity of episode `i` (`media_id::canonical_identity`):
    /// what Audio Fusion, SmartSkip and the subtitle search are given. The
    /// list position is already in `ep_key` (`episodes::parse`); specials and
    /// unseasoned entries get no invented season.
    fn identity(&self, i: usize) -> crate::bridge::media_id::Canonical {
        let (s, e) = self.ep_key(i);
        let name = self.eps.get(i).map_or("", |e| e.name.as_str());
        let mut c = if self.series {
            crate::bridge::media_id::canonical_identity(&self.title, self.year, Some(s), Some(e), name, None)
        } else {
            crate::bridge::media_id::canonical_identity(&self.title, self.year, None, None, "", None)
        };
        if !self.canon.name.is_empty() {
            c.title = self.canon.name.clone();
        }
        c
    }

    fn player_labels(&self, i: usize) -> (String, String) {
        let id = self.identity(i);
        let title = if id.title.is_empty() { detail_display_title(&self.title, &self.item.title) } else { id.title };
        let episode = match (id.season, id.episode) {
            (Some(s), Some(e)) if self.series && s > 0 && e > 0 => format!("S{s:02}E{e:02}"),
            (_, Some(e)) if self.series && e > 0 => format!("Bölüm {e}"),
            _ => String::new(),
        };
        (title, episode)
    }

    fn player_title(&self, i: usize) -> String {
        let (title, ep) = self.player_labels(i);
        if ep.is_empty() { title } else { format!("{title} · {ep}") }
    }

    fn ep_key(&self, i: usize) -> (i64, i64) {
        if !self.series {
            return (0, 0);
        }
        // An index kept from another title may lie past the end of this one.
        self.eps.get(i).map_or((0, 0), |e| (e.season, e.num))
    }
    fn season_label(&self, s: i64) -> String {
        episodes::season_label(s, &self.season_names)
    }
    /// "S2", or the name of a season without a number.
    fn season_mark(&self, i: usize) -> String {
        let (s, _) = self.ep_key(i);
        if s > 0 { format!("S{s}") } else { self.season_label(s) }
    }
    fn ep_label(&self, i: usize) -> String {
        let (s, n) = self.ep_key(i);
        let name = self.eps.get(i).map_or("", |e| e.name.as_str());
        let s = if s > 0 { format!("S{s}") } else { self.season_label(s) };
        if name.is_empty() { format!("{s} · B{n}") } else { format!("{s} · B{n} — {name}") }
    }
    fn next_ep(&self, i: usize) -> Option<usize> {
        if self.series { episodes::next(&self.eps, i) } else { None }
    }
    fn prev_ep(&self, i: usize) -> Option<usize> {
        if self.series { episodes::prev(&self.eps, i) } else { None }
    }
}

struct Playing {
    detail_ep: usize,
    links: Vec<Value>,
    subs: Vec<SubItem>,
    current: usize,
    url: String,
    /// Audio label per link (`true` = set by the user), see `sources`.
    labels: Vec<Option<(String, bool)>>,
    /// Links that failed to open or dropped in this episode: listed last,
    /// never tried again automatically (the user still can).
    failed: Vec<bool>,
    /// Automatic switches after a failure in this episode (bounded).
    retries: u8,
    /// What mpv itself reported for links that were opened (codec, size,
    /// audio): measured, unlike the provider's name.
    verified: HashMap<usize, String>,
    /// Whether each opened link served byte ranges, as mpv measured it in this
    /// episode. A measured value overrides the brief HTTP probe.
    seek_ok: HashMap<usize, bool>,
    last_family: Option<String>,
    start_order: Vec<usize>,
    /// The show's title, left out of source names (display only).
    show: String,
    /// Who started it: progress is saved for this profile.
    profile: String,
}

impl Playing {
    fn fallback(&self, pos: f64) -> Option<usize> {
        sources::fallback_ranked(&self.links, &self.labels, self.current, &self.failed,
            &self.ranged(), pos, &source_choice::health(&self.links), &self.start_order)
    }

    fn ranged(&self) -> Vec<Option<bool>> {
        let mut r = ranged_of(&self.links);
        for (i, ok) in &self.seek_ok {
            if let Some(v) = r.get_mut(*i) {
                *v = Some(*ok);
            }
        }
        r
    }
}

/// Automatic source switches per episode after a failure.
const MAX_FAILOVERS: u8 = 3;



/// Maximum catalog items retained in memory; unreferenced entries from older
/// searches/reloads are evicted once this ceiling is crossed.
const ITEM_CAP: usize = 2048;

#[derive(Default)]
struct ItemStore {
    next_key: i32,
    by_key: HashMap<i32, Item>,
    /// `(provider, url, has_progress)` → key: deduplicates repeated home reloads,
    /// searches and continue-watching refreshes without mixing progress badges
    /// into plain home cards.
    by_id: HashMap<(String, String, bool), i32>,
    order: VecDeque<i32>,
}

impl ItemStore {
    fn insert(&mut self, it: Item) -> i32 {
        let id = (it.provider.clone(), it.url.clone(), !it.sub.is_empty() || it.progress > 0.0);
        if let Some(&k) = self.by_id.get(&id) {
            self.by_key.insert(k, it);
            return k;
        }
        let k = self.next_key;
        self.next_key = self.next_key.wrapping_add(1);
        self.by_key.insert(k, it);
        self.by_id.insert(id, k);
        self.order.push_back(k);
        k
    }

    fn get(&self, key: i32) -> Option<&Item> {
        self.by_key.get(&key)
    }

    fn prune(&mut self, keep: &HashSet<i32>) {
        if self.by_key.len() <= ITEM_CAP {
            return;
        }
        let mut checked = 0usize;
        let len = self.order.len();
        while self.by_key.len() > ITEM_CAP && checked < len {
            checked += 1;
            let Some(k) = self.order.pop_front() else { break };
            if keep.contains(&k) {
                self.order.push_back(k);
                continue;
            }
            if let Some(it) = self.by_key.remove(&k) {
                let id = (it.provider, it.url, !it.sub.is_empty() || it.progress > 0.0);
                if self.by_id.get(&id) == Some(&k) {
                    self.by_id.remove(&id);
                }
            }
        }
    }
}

#[derive(Default)]
struct St {
    items: ItemStore,
    /// Built from `infos`; dropped whenever `infos` changes.
    providers: Option<Vec<Prov>>,
    // Late additions require a rebuild, but known providers are still usable.
    providers_dirty: bool,
    /// The engine's `plugin_info` answer per plugin file (`None` = failed to
    /// load): the one source the provider list is built from.
    infos: HashMap<PathBuf, Option<Value>>,
    /// Plugin files whose load is in flight (since when); never requested twice at once.
    loading: HashMap<PathBuf, std::time::Instant>,
    /// Bumped with every `invalidate_providers`: an answer from an older
    /// generation is not kept (it may come from a stopped engine).
    infos_gen: u64,
    /// Providers the current home generation has requested rows from.
    home_provs: HashSet<String>,
    home_gen: u64,
    search_gen: u64,
    search_task: Option<tokio::task::AbortHandle>,
    explore_task: Option<tokio::task::AbortHandle>,
    explore_gen: u64,
    explore_keys: Vec<i32>,
    featured_urls: Vec<(String, String, String, bool)>,
    featured_loads: HashSet<usize>,
    detail_gen: u64,
    detail_task: Option<tokio::task::AbortHandle>,
    detail_refresh: Option<tokio::task::AbortHandle>,
    play_task: Option<tokio::task::AbortHandle>,
    late_task: Option<tokio::task::AbortHandle>,
    warm: Option<pipeline::Warm>,
    /// Addons or accounts changed since the home page was built.
    home_stale: bool,
    detail_ready: Option<std::time::Instant>,
    // One shared lookup per season, even when several visible stills miss together.
    still_lookup: HashMap<i64, Arc<tokio::sync::OnceCell<Option<metadata::Record>>>>,
    /// (provider index, key) in arrival order.
    results: Vec<(usize, i32)>,
    /// (provider order, section order, title, provider, keys, error)
    home_rows: Vec<(usize, usize, String, String, Vec<i32>, String)>,
    /// Rows restored from `home_rows.json`; shown until a fresh row of the same
    /// (provider, section) arrives, dropped when the load completes.
    home_cached: Vec<(usize, usize, String, String, Vec<i32>, String)>,
    /// The disk snapshot is used once per launch.
    home_cache_tried: bool,
    /// Providers chosen for the home screen (`None` = default), and the one the
    /// home is narrowed to right now (`""` = all chosen).
    home_sel: Option<Vec<String>>,
    home_only: String,
    /// Providers left out of the search, every provider the filter last listed,
    /// and the clock of the last search status (elapsed, last answer with results).
    search_off: HashSet<String>,
    search_known: Vec<String>,
    /// Providers whose answers come first, in the order pinned, and the kind of
    /// source asked (`of_source`); neither touches `search_off`.
    search_pins: Vec<String>,
    search_source: u8,
    search_clock: (Duration, Option<Duration>),
    continue_keys: Vec<i32>,
    continue_gen: u64,
    library_gen: u64,
    favorite_count: usize,
    library_pending: bool,
    plugin_view_gen: u64,
    /// Cards on screen outside the home rows: the Library (favourites,
    /// history) and the hero. Kept through `ItemStore` pruning so a click on
    /// them still opens the title.
    lib_keys: Vec<i32>,
    hero_key: Option<i32>,
    slides: Vec<(i32, HeroCache)>,
    slide_request: u64,
    slide_task: Option<tokio::task::AbortHandle>,
    preload_task: Option<tokio::task::AbortHandle>,
    hero_ambient: Option<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, slint::Color, slint::Color)>,
    /// Set while a hero is shown or being chosen for this `home_gen`; shared by
    /// every row job, including providers added later.
    hero_done: Arc<AtomicBool>,
    /// True once all initial `mainPage` jobs for this `home_gen` have finished.
    home_complete: bool,
    /// Items already tried for the hero in this `home_gen`.
    hero_tried: HashSet<i32>,
    detail: Detail,
    playing: Option<Playing>,
    plugins: Arc<Vec<PEntry>>,
    resolving: bool,
    /// Query of the search still running (a repeated Enter must not re-ask every provider).
    search_busy: Option<String>,
    search_memory: SearchMemory,
    /// Validated `load` answers, newest last: (provider, url, stored at, answer).
    detail_cache: Vec<(String, String, std::time::Instant, Arc<Value>)>,
}

/// Detail answers kept for reuse, and for how long. Episode lists change slowly;
/// ten minutes keeps back-and-forth browsing instant without going stale.
const DETAIL_CACHE: usize = 24;
const DETAIL_TTL: Duration = Duration::from_secs(600);

impl St {
    fn recent_detail(&mut self, provider: &str, url: &str) -> Option<Arc<Value>> {
        let i = self.detail_cache.iter().position(|(p, u, at, _)|
            p == provider && u == url && at.elapsed() < DETAIL_TTL)?;
        let hit = self.detail_cache.remove(i);
        let answer = hit.3.clone();
        self.detail_cache.push(hit); // promote without extending the TTL
        Some(answer)
    }

    /// `d` becomes the open title; the one before it is handed back. What was
    /// in the player points into that one's episodes, so it goes with it.
    fn swap_detail(&mut self, d: Detail) -> Detail {
        self.playing = None;
        self.detail_gen += 1;
        self.detail_ready = None;
        std::mem::replace(&mut self.detail, d)
    }

    /// The player's title and its episode, in one step: an episode is never
    /// there beside the list of another title.
    fn put_playing(&mut self, d: &Detail, p: Playing) {
        let (now, i) = (&self.detail, p.detail_ep);
        let same = now.item.provider == d.item.provider && now.item.url == d.item.url && i < now.eps.len() && now.ep_key(i) == d.ep_key(i);
        if !same { self.swap_detail(d.clone()); }
        self.playing = Some(p);
    }
}

fn prune_items(st: &mut St, extra: Option<i32>) {
    if st.items.by_key.len() > ITEM_CAP {
        let mut keep: HashSet<i32> = st.continue_keys.iter().copied().collect();
        keep.extend(st.results.iter().map(|(_, k)| *k));
        keep.extend(st.explore_keys.iter().copied());
        keep.extend(st.lib_keys.iter().copied());
        keep.extend(st.hero_key);
        keep.extend(st.slides.iter().map(|x| x.0));
        for r in st.home_rows.iter().chain(&st.home_cached) {
            keep.extend(r.4.iter().copied());
        }
        keep.extend(extra);
        st.items.prune(&keep);
    }
}

const REPO_MANIFEST_TTL: Duration = Duration::from_secs(300);

fn manifest_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    match last {
        None => true,
        Some(t) => now.saturating_duration_since(t) >= REPO_MANIFEST_TTL,
    }
}

pub struct Ctx {
    pub engine: Arc<Engine>,
    pm: PluginManager,
    db: Database,
    st: Mutex<St>,
    prov_lock: tokio::sync::Mutex<()>,
    /// Woken whenever a plugin load ends.
    loads_done: tokio::sync::Notify,
    /// The window, for views to follow a plugin that finished loading late.
    ui: Mutex<Option<Weak<MainWindow>>>,
    /// Last health report per plugin key (`plugin_health.json`).
    health: Mutex<health::Store>,
    /// Probes hold it shared; installs that stop the engine (update, remove,
    /// toggle) take it alone, so a probe is never cut off and blamed for it.
    health_gate: tokio::sync::RwLock<()>,
    health_running: AtomicBool,
    /// Plugins the running scan still has to take on. `health_running` is only
    /// set and cleared under this lock, so none is left behind.
    health_queue: Mutex<Vec<String>>,
    repo_fetched: Mutex<HashMap<String, std::time::Instant>>,
    /// Stremio addons and TorBox.
    remote: Arc<remote::Remote>,
    /// The home page of its own titles and where they are played from.
    discover: discover::Discover,
}

pub fn app_data_dir() -> PathBuf {
    crate::brand::data_dir()
}

/// Forward playback state to the engine for playback-aware Deep Sleep without
/// forcing catalog/engine initialization when the user only opened a local file.
/// A Deep Sleep lease on the engine for a Fusion session that will search
/// other plugins (`None` before the catalog exists: nothing to keep awake).
pub(crate) fn engine_hold() -> Option<crate::engine::EngineHold> {
    CTX.get().map(|ctx| ctx.engine.hold())
}

pub fn on_playing(playing: bool) {
    if let Some(ctx) = CTX.get() {
        ctx.engine.set_playing(playing);
    }
}

/// Cleanly stop the sandboxed JVM engine before process exit.
pub fn shutdown_on_exit() {
    if let Some(ctx) = CTX.get() {
        // Drain commands already accepted by the UI within the existing
        // shutdown window. Never block a live frame on SQLite.
        runtime().block_on(async {
            let budget = Duration::from_millis(500);
            let flush = async {
                if let Some(tx) = HISTORY_WRITER.get() {
                    let (done, ack) = tokio::sync::oneshot::channel();
                    if tx.send(History::Flush(done)).is_ok() {
                        let _ = tokio::time::timeout(budget, ack).await;
                    }
                }
            };
            tokio::join!(ctx.engine.shutdown_bounded(budget), flush);
        });
    }
}

/// Fingerprint of a `.cs3` plugin file (`size:mtime_ns:sha256`) used to
/// validate cached `plugin_info` metadata without starting the JVM.
fn plugin_file_sig(path: &Path, sha256: &str) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let mt = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}:{mt}:{sha256}", m.len()))
}

/// Persists the provider keys `build_provs` assigned. `rec` is the snapshot
/// `providers()` took before the loads, so its `info_json`/`info_sig` are the
/// old (often empty) values: only the keys may be written, never the record,
/// or the metadata cache `start_load` just saved is wiped.
fn save_provider_keys(db: &Database, rec: &InstalledRecord) {
    db.update_provider_keys(&rec.key, &rec.provider_keys).log_err("save provider keys");
}

fn cached_plugin_info(rec: &InstalledRecord, path: &Path) -> Option<Value> {
    let (json, sig) = (rec.info_json.as_deref()?, rec.info_sig.as_deref()?);
    if plugin_file_sig(path, &rec.sha256).as_deref() != Some(sig) {
        return None;
    }
    serde_json::from_str::<Value>(json).ok()
}

static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();
/// Bumped when the user backs out while the links are still being fetched, so
/// the fetch that finishes afterwards does not start a stream nobody wants.
static PREP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn kind_tr(k: &str) -> &'static str {
    match k {
        "Movie" => "Film",
        "AnimeMovie" => "Anime film",
        "TvSeries" => "Dizi",
        "Anime" => "Anime",
        "OVA" => "OVA",
        "Cartoon" => "Çizgi film",
        "Documentary" => "Belgesel",
        "AsianDrama" => "Asya dizisi",
        "Live" => "Canlı",
        "Torrent" => "Torrent",
        "NSFW" => "Yetişkin",
        _ => "",
    }
}

fn is_film(k: &str) -> bool {
    matches!(k, "Movie" | "AnimeMovie")
}
fn is_series(k: &str) -> bool {
    matches!(k, "TvSeries" | "Anime" | "OVA" | "Cartoon" | "AsianDrama")
}

fn quality_label(v: Option<&Value>) -> String {
    let q = match v {
        Some(Value::String(s)) => s.as_str(),
        _ => return String::new(),
    };
    match q {
        "FourK" | "UHD" => "4K",
        "HD" => "HD",
        "SD" => "SD",
        "Cam" | "CamRip" | "HdCam" | "Telesync" | "TeleCine" | "Telecine" | "HDTS" => "CAM",
        "BlueRay" => "BluRay",
        "WebRip" | "WEBRip" => "WEB",
        "DVD" => "DVD",
        _ => "",
    }
    .to_string()
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn score_badge(v: &Value) -> Option<String> {
    let score = v["score"].as_f64().filter(|s| *s > 0.0 && *s <= 100.0)?;
    let score = if score > 10.0 { score / 10.0 } else { score };
    Some(format!("★ {score:.1}"))
}

fn item_of(v: &Value, provider: &str) -> Option<Item> {
    let url = v.get("url").and_then(Value::as_str)?.to_string();
    let title = s(v, "name");
    if title.is_empty() {
        return None;
    }
    Some(Item {
        provider: provider.to_string(),
        url,
        title,
        poster: s(v, "posterUrl"),
        headers: images::headers_of(v.get("posterHeaders")),
        kind: s(v, "type"),
        year: v.get("year").and_then(Value::as_i64).filter(|y| *y > 1800),
        quality: match quality_label(v.get("quality")) {
            q if q.is_empty() => score_badge(v).unwrap_or_default(),
            q => q,
        },
        ..Default::default()
    })
}

impl Ctx {
    fn new() -> Result<Arc<Self>, String> {
        Self::at(&app_data_dir())
    }

    fn at(dir: &Path) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let db = Database::new(dir.join("catalog.db")).map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            engine: Engine::new(dir),
            remote: Arc::new(remote::Remote::new(db.clone())),
            discover: discover::Discover::default(),
            pm: PluginManager::new(dir.to_path_buf()),
            db,
            st: Mutex::new(St::default()),
            prov_lock: tokio::sync::Mutex::new(()),
            loads_done: tokio::sync::Notify::new(),
            ui: Mutex::new(None),
            health: Mutex::new(health::load_store(dir)),
            health_gate: tokio::sync::RwLock::new(()),
            health_running: AtomicBool::new(false),
            health_queue: Mutex::default(),
            repo_fetched: Default::default(),
        }))
    }

    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn health(&self) -> std::sync::MutexGuard<'_, health::Store> {
        self.health.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn health_queue(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.health_queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(&self, it: Item) -> i32 {
        let mut st = self.st();
        let k = st.items.insert(it);
        prune_items(&mut st, Some(k));
        k
    }

    fn item(&self, key: i32) -> Option<Item> {
        self.st().items.get(key).cloned()
    }

    /// Installed plugins (files ⨝ database). Adopts unrecorded files on first sight.
    fn installed(&self) -> Vec<Inst> {
        registry::sync(&self.pm, &self.db)
    }

    /// Every plugin of every repository, keyed by (repo, plugin), plus installed
    /// plugins no repository lists. Two repos listing one name stay two entries.
    fn plugin_list(&self) -> Vec<PEntry> {
        self.plugin_list_with().0
    }

    /// `plugin_list` plus the repository manifests it was built from (read once).
    fn plugin_list_with(&self) -> (Vec<PEntry>, Vec<(crate::catalog::models::RepositoryEntry, crate::catalog::models::RepositoryManifest)>) {
        let insts = self.installed();
        self.seed_cached_infos(&insts.iter().collect::<Vec<_>>());
        let manifests = self.db.get_repository_manifests().unwrap_or_default();
        let mut out: Vec<PEntry> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for (repo, m) in &manifests {
            let rid = identity::repo_id(&repo.url);
            for p in &m.plugins {
                let key = identity::plugin_key(&rid, p.internal_name.as_deref().unwrap_or(&p.name));
                if !seen.insert(key.clone()) {
                    continue;
                }
                let inst = insts.iter().find(|i| i.rec.key == key).cloned();
                let status = match &inst {
                    Some(i) if p.version > i.rec.version => "update",
                    Some(_) => "installed",
                    None => "available",
                };
                let mut pm = p.clone();
                pm.id = key.clone();
                pm.repository_url = Some(repo.url.clone());
                out.push(PEntry { m: pm, key, repo_url: repo.url.clone(), repo_id: rid.clone(), inst, status });
            }
        }
        for i in insts {
            if seen.contains(&i.rec.key) {
                continue;
            }
            // The repo that listed it is gone (or it never had one): keep it
            // reachable under the local group, never hide an installed plugin.
            let (repo_url, repo_id) = match manifests.iter().find(|(r, _)| r.url == i.rec.repo_url) {
                Some((r, _)) => (r.url.clone(), identity::repo_id(&r.url)),
                None => (identity::LOCAL_REPO.to_string(), identity::LOCAL_REPO.to_string()),
            };
            let mut pm = i.manifest.clone();
            pm.id = i.rec.key.clone();
            pm.version = i.rec.version;
            out.push(PEntry { m: pm, key: i.rec.key.clone(), repo_url, repo_id, inst: Some(i), status: "installed" });
        }
        (out, manifests)
    }

    /// Plugins changed on disk or in the engine: every answer is asked again.
    /// Loads still in flight are kept (and not requested twice): an operation
    /// that replaces a file stops the engine first, which ends them.
    fn invalidate_providers(&self) {
        let mut st = self.st();
        st.providers = None;
        st.providers_dirty = false;
        st.infos.clear();
        st.infos_gen += 1;
        st.detail_cache.clear();
        st.warm = None;
        st.detail_ready = None;
    }

    /// Clears persisted `plugin_info` metadata for one plugin (e.g. after
    /// dynamic provider settings changed) and rebuilds the provider list.
    fn invalidate_plugin_meta(&self, path: &Path) {
        if let Some(inst) = self.installed().into_iter().find(|i| i.path == path) {
            self.db.clear_plugin_info(&inst.rec.key).log_err("clear plugin info cache");
        }
        self.invalidate_providers();
    }

    /// Populates `st.infos` from persisted SQLite `plugin_info` cache for every
    /// unchanged plugin file so the JVM does not have to start just to list providers.
    fn seed_cached_infos(&self, items: &[&Inst]) -> usize {
        // Filesystem metadata and JSON decoding can block. Keep them out
        // of the state mutex used by the Slint thread.
        let gen = self.st().infos_gen;
        let mut hits = 0usize;
        for i in items {
            if self.st().infos.contains_key(&i.path) { continue; }
            if let Some(v) = cached_plugin_info(&i.rec, &i.path) {
                let mut st = self.st();
                if st.infos_gen != gen { break; }
                st.infos.entry(i.path.clone()).or_insert(Some(v));
                hits += 1;
            }
        }
        hits
    }

    /// A still-fresh validated `load` answer for (provider, url).
    fn detail_cached(&self, provider: &str, url: &str) -> Option<Value> {
        let answer = self.st().recent_detail(provider, url)?;
        Some((*answer).clone())
    }

    fn detail_store(&self, provider: &str, url: &str, d: &Value) {
        let value = Arc::new(d.clone());
        let mut st = self.st();
        st.detail_cache.retain(|(p, u, at, _)| !(p == provider && u == url) && at.elapsed() < DETAIL_TTL);
        if st.detail_cache.len() >= DETAIL_CACHE {
            st.detail_cache.remove(0);
        }
        st.detail_cache.push((provider.to_string(), url.to_string(), std::time::Instant::now(), value));
    }

    /// Every enabled plugin's providers. Each plugin is loaded on its own and its
    /// answer kept in `infos`; the list waits for loads in flight (each at most
    /// `PROVIDERS_WAIT` from its start, and no longer than `PROVIDERS_SETTLE`
    /// after the last answer) and is built from whatever has answered, so one slow or broken
    /// plugin never holds back the rest. A load that ends later drops the built
    /// list and tells the open views (`providers_grew`). Each provider gets a
    /// stable key (see `identity::provider_key`); the engine is always addressed
    /// by (plugin file, provider name), so same-named providers of different
    /// plugins stay separate.
    async fn providers(self: &Arc<Self>) -> Vec<Prov> {
        self.providers_for(None).await
    }

    /// `providers`, but on a cold cache it waits only for the plugins owning the
    /// `home` providers (when known); every other plugin loads in the background
    /// and joins through `providers_grew`.
    async fn providers_for(self: &Arc<Self>, home: Option<&[String]>) -> Vec<Prov> {
        if home.is_some_and(|h| h.len() == 1 && h[0] == discover::NAME) { return vec![discover::prov()]; }
        // Addons and TorBox are known without asking anyone. A home made only
        // of them does not wait for the plugins.
        let extra = self.remote.provs();
        let own = home.is_some_and(|h| !h.is_empty() && h.iter().all(|n| extra.iter().any(|p| p.name == *n)));
        let mut all = if own { self.st().providers.clone().unwrap_or_default() } else { self.plugin_provs(home).await };
        all.extend(extra);
        all
    }

    async fn plugin_provs(self: &Arc<Self>, home: Option<&[String]>) -> Vec<Prov> {
        let _g = self.prov_lock.lock().await;
        {
            let st = self.st();
            if !st.providers_dirty {
                if let Some(p) = &st.providers { return p.clone(); }
            }
        }
        let all = self.installed();
        let mut active: Vec<&Inst> = all.iter().filter(|i| i.rec.enabled).collect();
        if let Some(sel) = home.filter(|s| !s.is_empty()) {
            active.sort_by_key(|i| {
                i.rec
                    .provider_keys
                    .values()
                    .filter_map(|k| sel.iter().position(|h| h == k))
                    .min()
                    .unwrap_or(usize::MAX)
            });
        }
        let watch = wait_set(&active, home);
        let t0 = std::time::Instant::now();
        let cache_hits = self.seed_cached_infos(&active);
        // Cached home providers can render immediately. Late providers have
        // their own providers_grew path and must not hold up cached rows.
        let ready = home.is_some_and(|sel| {
            let st = self.st();
            watch.iter().any(|i| st.infos.get(&i.path).and_then(Option::as_ref)
                .and_then(|info| info["providers"].as_array()).is_some_and(|ps| ps.iter().any(|p|
                    p["hasMainPage"] == true && p.get("error").is_none()
                    && (sel.is_empty() || p["name"].as_str().and_then(|n| i.rec.provider_keys.get(n)).is_some_and(|k| sel.contains(k))))))
        });
        let mut settle: Option<tokio::time::Instant> = None;
        loop {
            let woke = self.loads_done.notified();
            tokio::pin!(woke);
            woke.as_mut().enable();
            // Again after every wake: a load of an older generation that ended
            // left no answer, so it is asked anew. Plugins satisfied from the
            // SQLite metadata cache are already in `st.infos` and stay unloaded
            // in the JVM until actually queried on demand.
            for i in &active {
                self.start_load(&i.path, &i.rec.key, &i.rec.name, &i.rec.sha256);
            }
            if ready { break; }
            let newest = {
                let st = self.st();
                watch.iter().filter_map(|i| st.loading.get(&i.path)).max().copied()
            };
            let Some(newest) = newest else { break };
            let until = tokio::time::Instant::from_std(newest + PROVIDERS_WAIT);
            if tokio::time::timeout_at(settle.map_or(until, |s| s.min(until)), woke).await.is_err() {
                break;
            }
            settle = Some(tokio::time::Instant::now() + PROVIDERS_SETTLE);
        }
        let repos = self.db.get_repositories().unwrap_or_default();
        let recs: Vec<(InstalledRecord, PathBuf)> = active.iter().map(|i| (i.rec.clone(), i.path.clone())).collect();
        let mut taken: HashSet<String> = all.iter().flat_map(|i| i.rec.provider_keys.values().cloned()).chain(remote::names()).chain([discover::NAME.to_owned()]).collect();
        let (out, changed, pending) = {
            // Built and stored under one lock: a load ending meanwhile either
            // is in this list or marks it dirty afterwards, never in between.
            let mut st = self.st();
            let (out, changed) = build_provs(&recs, &st.infos, |url| repos.iter().find(|r| r.url == url).map(|r| repo_title(&r.name, &r.url)).unwrap_or_default(), &mut taken);
            let pending = recs.iter().filter(|(_, p)| st.loading.contains_key(p)).count();
            st.providers = Some(out.clone());
            st.providers_dirty = false;
            (out, changed, pending)
        };
        for rec in changed {
            save_provider_keys(&self.db, &rec);
        }
        tracing::info!(plugins = recs.len(), cached = cache_hits, pending, ms = t0.elapsed().as_millis() as u64, "perf: plugins loaded");
        out
    }

    fn plugins_loading(&self) -> bool {
        !self.st().loading.is_empty()
    }

    /// The providers once another plugin finished loading.
    async fn grown_plugin_provs(self: &Arc<Self>) -> Vec<Prov> {
        loop {
            let woke = self.loads_done.notified();
            tokio::pin!(woke);
            woke.as_mut().enable();
            {
                let st = self.st();
                if st.providers_dirty || st.providers.is_none() || st.loading.is_empty() { break; }
            }
            woke.await;
        }
        self.plugin_provs(None).await
    }

    /// Plugins that gave no answer are asked again; whether there were any.
    fn forget_failed_plugins(&self) -> bool {
        let mut st = self.st();
        let known = st.infos.len();
        st.infos.retain(|_, info| info.is_some());
        let some = st.infos.len() != known;
        st.providers_dirty |= some;
        some
    }

    /// Ask the engine for one plugin unless its answer is known or on its way.
    fn start_load(self: &Arc<Self>, path: &Path, key: &str, name: &str, sha256: &str) {
        let gen = {
            let mut st = self.st();
            if st.infos.contains_key(path) || st.loading.contains_key(path) {
                return;
            }
            st.loading.insert(path.to_path_buf(), std::time::Instant::now());
            st.infos_gen
        };
        let (me, path, key, name, sha256) = (self.clone(), path.to_path_buf(), key.to_string(), name.to_string(), sha256.to_string());
        runtime().spawn(async move {
            let t0 = std::time::Instant::now();
            // No known answer: this is the file's first load.
            let r = me.engine.plugin_info_cold(&path).await;
            let ms = t0.elapsed().as_millis() as u64;
            let info = match r {
                Ok(v) => {
                    tracing::debug!(plugin = %name, ms, "plugin loaded");
                    if let (Ok(json), Some(sig)) = (serde_json::to_string(&v), plugin_file_sig(&path, &sha256)) {
                        me.db.save_plugin_info(&key, &json, &sig).log_err("save plugin info cache");
                    }
                    Some(v)
                }
                Err(e) => {
                    tracing::warn!("plugin {name} failed to load ({ms} ms): {e}");
                    None
                }
            };
            let ok = info.is_some();
            let (late, last) = {
                let mut st = me.st();
                st.loading.remove(&path);
                let current = st.infos_gen == gen;
                if current {
                    st.infos.insert(path.clone(), info);
                }
                // A list built without this plugin is stale now; after an older
                // generation's load the plugin still has to be asked again.
                let rebuild = (ok || !current) && st.providers.is_some();
                st.providers_dirty |= rebuild;
                (rebuild, st.loading.is_empty())
            };
            me.loads_done.notify_waiters();
            let w = me.ui.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            let Some(w) = w else { return };
            if late {
                providers_grew(&me, &w, path);
            }
            // Once, with every late provider at hand, not once per plugin.
            if last {
                widen_search(&me, &w);
            }
        });
    }

    async fn prov(self: &Arc<Self>, name: &str) -> Option<Prov> {
        if remote::names().iter().any(|n| n == name) {
            return self.remote.prov(name);
        }
        if let Some(p) = discover::named_prov(name) { return Some(p); }
        if let Some(p) = self.st().providers.as_ref().and_then(|ps| ps.iter().find(|p| p.name == name)).cloned() {
            return Some(p);
        }
        self.providers().await.into_iter().find(|p| p.name == name)
    }

    fn mark_repo_fetched(&self, url: &str) {
        self.repo_fetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(url.to_string(), std::time::Instant::now());
    }

    fn repo_refresh_due(&self, url: &str) -> bool {
        let last = self
            .repo_fetched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(url)
            .copied();
        manifest_due(last, std::time::Instant::now())
    }

    async fn refresh_repo_manifest(&self, url: &str) -> Result<RepositoryManifest, String> {
        let m = self.pm.fetch_repository(url).await.map_err(|e| e.to_string())?;
        let json = serde_json::to_string(&m).map_err(|e| e.to_string())?;
        let entry = RepositoryEntry {
            name: m.name.clone(),
            url: m.url.clone(),
            icon_url: m.icon_url.clone(),
            manifest_version: m.manifest_version,
            plugin_count: m.plugins.len(),
            added_at: self.db.get_repositories().ok().and_then(|v| v.into_iter().find(|r| r.url == m.url)).map_or_else(|| chrono::Utc::now().timestamp(), |r| r.added_at),
            is_default: None,
        };
        self.db.save_repository(&entry, &json).map_err(|e| e.to_string())?;
        self.mark_repo_fetched(url);
        if m.url != url {
            self.mark_repo_fetched(&m.url);
        }
        Ok(m)
    }

    async fn add_repo(&self, url: &str) -> Result<(String, usize), String> {
        let m = self.refresh_repo_manifest(url).await?;
        Ok((repo_title(&m.name, &m.url), m.plugins.len()))
    }
}

// ───────────────────────────── UI-thread state ─────────────────────────────

// Coarse physical-width buckets so nearby DPI/layout widths share one LRU entry.
const POSTER_BUCKETS: [u32; 5] = [185, 280, 380, 520, 780];
type PosterKey = (String, u32);

fn poster_bucket(px: u32) -> u32 {
    POSTER_BUCKETS.into_iter().find(|&b| b >= px).unwrap_or(POSTER_BUCKETS[POSTER_BUCKETS.len() - 1])
}

fn poster_width(logical: f32, scale: f32) -> u32 {
    let raw = (logical * scale).ceil().clamp(160.0, 780.0) as u32;
    poster_bucket(raw)
}

thread_local! {
    static INDEX_ADDED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // One weak address per occurrence. Applying one delivery touches one row.
    static POSTER_INDEX: RefCell<HashMap<i32, (std::rc::Weak<VecModel<MediaCard>>, usize, i32)>> = RefCell::default();
    static IMGS: RefCell<(HashMap<PosterKey, Image>, VecDeque<PosterKey>)> = RefCell::new((HashMap::new(), VecDeque::new()));
    static INFLIGHT: RefCell<HashMap<PosterKey, VecDeque<i32>>> = RefCell::default();
    static IMMEDIATE_HITS: RefCell<VecDeque<(PosterKey, i32, Image)>> = const { RefCell::new(VecDeque::new()) };
    static IMMEDIATE_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Keep decoded full-size stills bounded for shows with hundreds of episodes.
    static EPISODE_ART: RefCell<VecDeque<usize>> = const { RefCell::new(VecDeque::new()) };
    static RESULTS: RefCell<Option<Rc<VecModel<MediaCard>>>> = const { RefCell::new(None) };
    static HOME_DIRTY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static HOME: RefCell<Option<(Rc<VecModel<CardRow>>, Vec<HomeSig>)>> = const { RefCell::new(None) };
    /// Urls in the favourites list, so cards can show the state without a query each.
    static FAVS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static PROGRESS_TIMER: slint::Timer = slint::Timer::default();
    static OPEN_GUARD: slint::Timer = slint::Timer::default();
    /// The window while it shows that another episode is being prepared.
    static EP_SWITCH: RefCell<Option<Weak<MainWindow>>> = const { RefCell::new(None) };
    /// Poster requests made while a repeater builds its rows; handled on the
    /// next loop turn, since writing to a model the repeater is reading panics.
    static POSTERS: RefCell<PosterQueue> = RefCell::default();
}

// Keep the existing image pipeline busy without spawning a task for every
// card crossed during a fling. A finished decode still owns its slot until
// the UI consumes it. There is no wakeup while waiting for network or decode.
const POSTER_JOBS: usize = 28;
/// Slots one server may hold, so a silent one leaves room for the others.
const POSTER_HOST_JOBS: usize = 12;
const POSTER_BATCH_IDLE: usize = 10;
const POSTER_BATCH_SCROLL: usize = 4;
const POSTER_BUDGET_IDLE_US: u64 = 2500;
const POSTER_BUDGET_SCROLL_US: u64 = 650;
const SCROLL_ACTIVE_WINDOW: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PosterDispatch {
    ImmediateCacheHit,
    QueueAfterRender,
}

fn poster_dispatch(is_ram_hit: bool) -> PosterDispatch {
    if is_ram_hit {
        PosterDispatch::ImmediateCacheHit
    } else {
        PosterDispatch::QueueAfterRender
    }
}

fn poster_pump_limits(scrolling: bool) -> (usize, Duration) {
    if scrolling {
        (POSTER_BATCH_SCROLL, Duration::from_micros(POSTER_BUDGET_SCROLL_US))
    } else {
        (POSTER_BATCH_IDLE, Duration::from_micros(POSTER_BUDGET_IDLE_US))
    }
}

/// The server of an image address, as a borrowed slice.
fn poster_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// Which servers may start another poster job right now.
struct PosterRoom {
    free: bool,
    full: Vec<String>,
}

impl PosterRoom {
    fn of<'a>(urls: impl ExactSizeIterator<Item = &'a str>) -> Self {
        let free = urls.len() < POSTER_JOBS;
        let mut hosts: HashMap<&str, usize> = HashMap::new();
        for url in urls { *hosts.entry(poster_host(url)).or_default() += 1; }
        let full = hosts.into_iter().filter(|h| h.1 >= POSTER_HOST_JOBS).map(|h| h.0.to_owned()).collect();
        Self { free, full }
    }

    fn now() -> Self {
        INFLIGHT.with(|f| Self::of(f.borrow().keys().map(|k| k.0.as_str())))
    }

    fn admits(&self, host: &str) -> bool {
        self.free && !self.full.iter().any(|h| h == host)
    }
}

/// A poster request held back until its server may start another job.
struct WaitingPoster {
    request: (i32, i32, f32),
    host: String,
}

struct PosterResult {
    key: PosterKey,
    image: Option<Image>,
    cached: bool,
}

thread_local! {
    static FRAME_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static NEXT_FRAME: RefCell<Option<(Arc<Ctx>, Weak<MainWindow>)>> = const { RefCell::new(None) };
}

#[cfg(windows)]
pub(crate) fn enable_frame_pump() {
    FRAME_HOOK.with(|flag| flag.set(true));
}

// The rendering notifier may not change Slint models. Defer work until the
// renderer has released its borrows, at most one batch per rendered frame.
#[cfg(windows)]
pub(crate) fn posters_after_render() {
    if let Some((ctx, weak)) = NEXT_FRAME.with(|next| next.take()) {
        slint::Timer::single_shot(Duration::ZERO, move || pump_posters(ctx, weak));
    }
}

#[derive(Default)]
struct PosterQueue {
    pending: VecDeque<(i32, i32, f32)>,
    waiting: VecDeque<WaitingPoster>,
    ready: VecDeque<PosterResult>,
    stills: VecDeque<Box<dyn FnOnce(&MainWindow)>>,
    priority: HashSet<i32>,
    scheduled: bool,
    last_scroll: Option<std::time::Instant>,
}

impl PosterQueue {
    fn note_scroll(&mut self, now: std::time::Instant) {
        self.last_scroll = Some(now);
    }

    fn is_scrolling(&self, now: std::time::Instant) -> bool {
        self.last_scroll.is_some_and(|t| now.saturating_duration_since(t) < SCROLL_ACTIVE_WINDOW)
    }

    fn request(&mut self, key: i32, slot: i32, width: f32) {
        self.waiting.retain(|e| e.request.1 != slot);
        if let Some(entry) = self.pending.iter_mut().find(|e| e.1 == slot) {
            *entry = (key, slot, width);
        } else {
            self.pending.push_back((key, slot, width));
        }
    }

    fn cancel(&mut self, slot: i32) {
        self.priority.remove(&slot);
        self.pending.retain(|e| e.1 != slot);
        self.waiting.retain(|e| e.request.1 != slot);
    }

    fn next(&mut self, room: &PosterRoom) -> Option<(i32, i32, f32)> {
        if let Some(i) = self.pending.iter().position(|r| self.priority.contains(&r.1)) {
            return self.pending.remove(i);
        }
        let admitted = |w: &WaitingPoster| room.admits(&w.host);
        if let Some(i) = self.waiting.iter().position(|w| self.priority.contains(&w.request.1) && admitted(w))
            .or_else(|| self.waiting.iter().position(admitted))
        {
            return self.waiting.remove(i).map(|w| w.request);
        }
        self.pending.pop_front()
    }

    fn arm(&mut self, room: &PosterRoom) -> bool {
        let blocked = !self.waiting.iter().any(|w| room.admits(&w.host));
        if self.scheduled || (self.ready.is_empty() && self.stills.is_empty() && self.pending.is_empty() && blocked) {
            return false;
        }
        self.scheduled = true;
        true
    }
}

fn schedule_posters(ctx: &Arc<Ctx>, weak: &Weak<MainWindow>) {
    let room = PosterRoom::now();
    if !POSTERS.with(|p| p.borrow_mut().arm(&room)) { return; }
    let (ctx, weak) = (ctx.clone(), weak.clone());
    if FRAME_HOOK.with(|flag| flag.get()) {
        NEXT_FRAME.with(|next| next.replace(Some((ctx, weak.clone()))));
        // A request originating in a repeater can be made during rendering.
        let _ = weak.upgrade_in_event_loop(|ui| {
            if NEXT_FRAME.with(|next| next.borrow().is_some()) { ui.window().request_redraw(); }
        });
    } else {
        // Other backends and windows without a notifier still make progress.
        slint::Timer::single_shot(Duration::from_millis(1), move || pump_posters(ctx, weak));
    }
}

fn take_poster_slot(key: &PosterKey) -> Option<(i32, bool)> {
    INFLIGHT.with(|f| {
        let mut f = f.borrow_mut();
        let slots = f.get_mut(key)?;
        let slot = slots.pop_front()?;
        let more = !slots.is_empty();
        if !more { f.remove(key); }
        Some((slot, more))
    })
}

fn drain_immediate_hits() {
    IMMEDIATE_ARMED.with(|a| a.set(false));
    loop {
        let next = IMMEDIATE_HITS.with(|q| q.borrow_mut().pop_front());
        let Some((cache_key, slot, img)) = next else { break };
        images::stats::MEM.fetch_add(1, Ordering::Relaxed);
        apply_poster(&cache_key, slot, PosterUpdate::Cached(&img));
    }
}

fn try_immediate_poster_hit(ctx: &Arc<Ctx>, ui: &MainWindow, key: i32, slot: i32, logical_w: f32) -> bool {
    let w = poster_width(logical_w, ui.window().scale_factor());
    let cache_key = {
        let st = ctx.st();
        let Some(it) = st.items.get(key) else { return false };
        if !it.sub.is_empty() && st.continue_keys.contains(&key) {
            return false;
        }
        (it.poster.clone(), w)
    };
    let hit = cached(&cache_key);
    if poster_dispatch(hit.is_some()) != PosterDispatch::ImmediateCacheHit {
        return false;
    }
    let Some(img) = hit else { return false };
    POSTERS.with(|p| p.borrow_mut().cancel(slot));
    let arm = IMMEDIATE_HITS.with(|q| {
        let mut q = q.borrow_mut();
        q.retain(|e| e.1 != slot);
        q.push_back((cache_key, slot, img));
        !IMMEDIATE_ARMED.with(|a| a.replace(true))
    });
    if arm {
        slint::Timer::single_shot(Duration::ZERO, drain_immediate_hits);
    }
    true
}

fn pump_posters(ctx: Arc<Ctx>, weak: Weak<MainWindow>) {
    let Some(ui) = weak.upgrade() else {
        POSTERS.with(|p| *p.borrow_mut() = PosterQueue::default());
        INFLIGHT.with(|f| f.borrow_mut().clear());
        IMMEDIATE_HITS.with(|q| q.borrow_mut().clear());
        return;
    };
    let started = std::time::Instant::now();
    let scrolling = POSTERS.with(|p| p.borrow().is_scrolling(started));
    let (batch_limit, time_budget) = poster_pump_limits(scrolling);
    let mut processed = 0usize;
    while processed < batch_limit {
        // Never hold a queue borrow across a model notification.
        if let Some(apply) = POSTERS.with(|p| p.borrow_mut().stills.pop_front()) {
            apply(&ui);
            processed += 1;
        } else if let Some(mut result) = POSTERS.with(|p| p.borrow_mut().ready.pop_front()) {
            let Some((slot, more)) = take_poster_slot(&result.key) else { continue };
            if apply_poster(&result.key, slot, PosterUpdate::Decoded(result.image.as_ref())) && !result.cached {
                if let Some(img) = &result.image {
                    cache_put(result.key.clone(), img.clone());
                    result.cached = true;
                    if ui.get_has_file() { trim_poster_cache_for_playback(); }
                }
            }
            if more { POSTERS.with(|p| p.borrow_mut().ready.push_back(result)); }
            processed += 1;
        } else {
            let room = PosterRoom::now();
            let Some((key, slot, width)) = POSTERS.with(|p| p.borrow_mut().next(&room)) else { break };
            let was_ram_hit = want_poster(&ctx, &ui, key, slot, width);
            POSTERS.with(|p| {
                let mut p = p.borrow_mut();
                if !p.waiting.back().is_some_and(|w| w.request.1 == slot) { p.priority.remove(&slot); }
            });
            if !was_ram_hit {
                processed += 1;
            }
        }
        if started.elapsed() >= time_budget { break; }
    }
    POSTERS.with(|p| p.borrow_mut().scheduled = false);
    schedule_posters(&ctx, &weak);
}

fn ui_do(w: &Weak<MainWindow>, f: impl FnOnce(&MainWindow) + Send + 'static) {
    let w = w.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = w.upgrade() {
            f(&ui);
        }
    });
}

fn toast(w: &Weak<MainWindow>, m: impl Into<String>) {
    let m: SharedString = m.into().into();
    ui_do(w, move |ui| crate::bridge::playback::notify(ui, m));
}

fn lru_touch<T: PartialEq<Q>, Q: ?Sized>(order: &mut VecDeque<T>, url: &Q) {
    if let Some(pos) = order.iter().position(|u| u == url) {
        if let Some(u) = order.remove(pos) {
            order.push_back(u);
        }
    }
}

fn cached(url: &PosterKey) -> Option<Image> {
    let key = (url.0.clone(), poster_bucket(url.1));
    IMGS.with(|c| {
        let mut c = c.borrow_mut();
        let img = c.0.get(&key).cloned()?;
        lru_touch(&mut c.1, &key);
        Some(img)
    })
}

fn trim_poster_cache_for_playback() {
    IMGS.with(|c| {
        let mut c = c.borrow_mut();
        while c.1.len() > POSTER_CACHE_IN_PLAYER {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
    });
}

pub(crate) fn sync_glass_env(ui: &MainWindow) {
    #[cfg(windows)]
    crate::sync_motion(ui);
    let ts = ui.global::<Ts>();
    crate::liquid_glass::sync_environment(ts.get_dark(), ts.get_low_effects(), ts.get_reduce_motion(), ui.get_overlay_idle());
}

fn cache_put(url: PosterKey, img: Image) {
    let url = (url.0, poster_bucket(url.1));
    IMGS.with(|c| {
        let mut c = c.borrow_mut();
        if c.0.insert(url.clone(), img).is_none() {
            c.1.push_back(url);
        } else {
            lru_touch(&mut c.1, &url);
        }
        while c.1.len() > POSTER_CACHE {
            if let Some(old) = c.1.pop_front() {
                c.0.remove(&old);
            }
        }
    });
}

/// A Turkish dub only when the title says so itself ("Türkçe Dublaj", "TR
/// Dub"): a provider's name or a bare "Dublaj" proves nothing.
fn names_turkish_dub(title: &str) -> bool {
    use crate::services::fusion::{excludes_dub, Lang};
    title.replace('İ', "i").to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "dublaj" | "dub" | "dublajlı"))
        && Lang::of("", title).named_turkish()
        && !excludes_dub(title, false)
}

fn card(key: i32, it: &Item) -> MediaCard {
    let mut meta = Vec::new();
    if let Some(y) = it.year {
        meta.push(y.to_string());
    }
    let k = kind_tr(&it.kind);
    if !k.is_empty() {
        meta.push(k.to_string());
    }
    // Providers without a quality put the rating in its place.
    let rated = it.quality.starts_with('★');
    static NEXT_SLOT: AtomicUsize = AtomicUsize::new(1);
    MediaCard {
        key,
        title: it.title.clone().into(),
        meta: meta.join(" · ").into(),
        quality: if rated { SharedString::new() } else { it.quality.clone().into() },
        rating: if rated { it.quality.clone().into() } else { SharedString::new() },
        dub: names_turkish_dub(&it.title),
        poster_slot: NEXT_SLOT.fetch_add(1, Ordering::Relaxed) as i32,
        poster_px: 0,
        pstate: if it.poster.is_empty() { 3 } else { 0 },
        poster: Image::default(),
        poster_url: it.poster.clone().into(),
        provider: identity::provider_display(&it.provider).into(),
        repo: SharedString::new(),
        progress: it.progress,
        sub: it.sub.clone().into(),
        fav: FAVS.with(|f| f.borrow().contains(&it.url)),
    }
}

fn model_rc(m: &Rc<VecModel<MediaCard>>) -> ModelRc<MediaCard> {
    index_posters(m, 0);
    ModelRc::from(m.clone())
}

fn index_posters(m: &Rc<VecModel<MediaCard>>, start: usize) {
    POSTER_INDEX.with(|idx| {
        let mut idx = idx.borrow_mut();
        // Sweep by newly inserted slots. A large live catalog used to
        // rescan the entire index on every subsequent shelf insertion.
        INDEX_ADDED.with(|count| {
            let added = count.get() + m.row_count().saturating_sub(start);
            if added >= POSTER_CACHE * 4 {
                idx.retain(|_, (w, _, _)| w.strong_count() > 0);
                count.set(0);
            } else {
                count.set(added);
            }
        });
        let weak = Rc::downgrade(m);
        for i in start..m.row_count() {
            if let Some(c) = m.row_data(i) {
                idx.insert(c.poster_slot, (weak.clone(), i, c.key));
            }
        }
    });
}

fn cards(ctx: &Ctx, keys: &[i32], repo_of: &HashMap<String, String>) -> ModelRc<MediaCard> {
    model_rc(&card_model(ctx, keys, repo_of))
}

fn card_model(ctx: &Ctx, keys: &[i32], repo_of: &HashMap<String, String>) -> Rc<VecModel<MediaCard>> {
    let st = ctx.st();
    let v: Vec<MediaCard> = keys
        .iter()
        .filter_map(|k| {
            let it = st.items.get(*k)?;
            let mut c = card(*k, it);
            if let Some(r) = repo_of.get(&it.provider) {
                c.repo = r.clone().into();
            }
            Some(c)
        })
        .collect();
    drop(st);
    Rc::new(VecModel::from(v))
}

/// Each occurrence has its own slot, even when the same item appears in
/// multiple grids. A late decode must not replace a newer DPI request.
enum PosterUpdate<'a> {
    Loading,
    Cached(&'a Image),
    Decoded(Option<&'a Image>),
}

fn apply_poster(key: &PosterKey, slot: i32, update: PosterUpdate<'_>) -> bool {
    let Some((m, i)) = POSTER_INDEX.with(|idx| {
        let idx = idx.borrow();
        let (model, i, _) = idx.get(&slot)?;
        Some((model.upgrade()?, *i))
    }) else { return false };
    let Some(mut c) = m.row_data(i) else { return false };
    if c.poster_slot != slot || c.poster_url.as_str() != key.0 { return false; }
    let same = c.poster_px == key.1 as i32;
    match update {
        PosterUpdate::Decoded(_) if !same => return false,
        PosterUpdate::Loading if same => return false,
        PosterUpdate::Cached(_) if same && c.pstate == 2 => return false,
        PosterUpdate::Cached(img) | PosterUpdate::Decoded(Some(img)) => {
            c.poster = img.clone();
            c.pstate = 2;
        }
        // A resize keeps the previous texture until the new one is ready.
        PosterUpdate::Loading => if c.pstate != 2 { c.pstate = 1; },
        PosterUpdate::Decoded(None) if c.pstate == 2 => return false,
        PosterUpdate::Decoded(None) => c.pstate = 3,
    }
    c.poster_px = key.1 as i32;
    m.set_row_data(i, c);
    #[cfg(windows)]
    scroll_trace::poster_write();
    true
}

fn want_poster(ctx: &Arc<Ctx>, ui: &MainWindow, key: i32, slot: i32, logical_w: f32) -> bool {
    let w = poster_width(logical_w, ui.window().scale_factor());
    let cache_key = {
        let st = ctx.st();
        let Some(it) = st.items.get(key) else { return false };
        if !it.sub.is_empty() && st.continue_keys.contains(&key) {
            let it = it.clone();
            drop(st);
            want_still(ctx, ui, key, slot, w, it);
            return false;
        }
        (it.poster.clone(), w)
    };
    if let Some(img) = cached(&cache_key) {
        images::stats::MEM.fetch_add(1, Ordering::Relaxed);
        apply_poster(&cache_key, slot, PosterUpdate::Cached(&img));
        return true;
    }
    // New cache hits and subscribers must not wait behind slow downloads.
    let host = poster_host(&cache_key.0);
    if !INFLIGHT.with(|f| f.borrow().contains_key(&cache_key)) && !PosterRoom::now().admits(host) {
        let waiting = WaitingPoster { request: (key, slot, logical_w), host: host.to_owned() };
        POSTERS.with(|p| p.borrow_mut().waiting.push_back(waiting));
        return false;
    }
    if !apply_poster(&cache_key, slot, PosterUpdate::Loading) {
        return false;
    }
    if INFLIGHT.with(|f| {
        let mut f = f.borrow_mut();
        let exists = f.contains_key(&cache_key);
        let slots = f.entry(cache_key.clone()).or_default();
        if !slots.contains(&slot) { slots.push_back(slot); }
        exists
    }) {
        images::stats::DEDUP.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let (headers, wide) = {
        let st = ctx.st();
        // The cards of "İzlemeye devam et" lie on their side themselves.
        (st.items.get(key).map(|it| it.headers.clone()).unwrap_or_default(), st.continue_keys.contains(&key))
    };
    let (ctx, weak) = (ctx.clone(), ui.as_weak());
    runtime().spawn(async move {
        let result = if wide { images::load(cache_key.0.clone(), headers, Kind::Fit(w)).await } else { images::load_poster(cache_key.0.clone(), headers, w).await }.ok()
            .filter(|buf| usable_cover(buf.width(), buf.height()));
        let _ = slint::invoke_from_event_loop(move || {
            POSTERS.with(|p| p.borrow_mut().ready.push_back(PosterResult { key: cache_key, image: result.map(Image::from_rgba8), cached: false }));
            schedule_posters(&ctx, &weak);
        });
    });
    false
}

// History has no release year of its own. Use validated provider details
// rather than guessing a remake by title. Never forward plugin headers to CDNs.
fn want_still(ctx: &Arc<Ctx>, ui: &MainWindow, key: i32, slot: i32, width: u32, it: Item) {
    let model = ui.global::<Shell>().get_continue_items();
    let Some((i, mut card)) = model.iter().enumerate().find(|(_, c)| c.poster_slot == slot) else { return };
    if card.poster_px == width as i32 { return; }
    card.poster_px = width as i32;
    if card.pstate != 2 { card.pstate = 1; }
    model.set_row_data(i, card);
    #[cfg(windows)]
    scroll_trace::poster_write();
    let (ctx, weak) = (ctx.clone(), ui.as_weak());
    runtime().spawn(async move {
        let d = if let Some(d) = ctx.detail_cached(&it.provider, &it.url) { d } else {
            let (provider, url) = (it.provider.clone(), it.url.clone());
            tokio::task::spawn_blocking(move || detail_cache::get(&detail_cache::dir(), &provider, &url, home_cache::now_secs()))
                .await.ok().flatten().unwrap_or_default()
        };
        let (season, ep) = it.episode.unwrap_or_default();
        let ids = sync_ids(&d);
        let series = ep > 0 || is_series(&s(&d, "type"));
        let year = d["year"].as_i64().or_else(|| {
            let st = ctx.st();
            st.home_rows.iter().chain(st.home_cached.iter()).flat_map(|r| r.4.iter())
                .filter_map(|k| st.items.get(*k)).find(|x| x.url == it.url && x.provider == it.provider)?.year
        }).unwrap_or_default();
        let mut urls = Vec::new();
        if let Some(record) = metadata::lookup(&it.title, year, series, ids.imdb.as_deref(), ids.tmdb.as_deref(), series.then_some(season)).await {
            if let Some(still) = record.still(season, ep) { urls.push(still.to_owned()); }
            urls.push(record.backdrop);
        }
        if let Some(e) = episodes::parse(&d).into_iter().find(|e| (e.season, e.num) == (season.into(), ep.into())) {
            urls.insert(usize::from(urls.len() > 1), e.still);
        }
        urls.push(s(&d, "backgroundPosterUrl"));
        urls.push(it.poster);
        let mut result = None;
        for url in urls.into_iter().filter(|u| u.starts_with("https://")) {
            if let Ok(buf) = images::load(url, vec![], Kind::Fit(width)).await { result = Some(buf); break; }
        }
        let _ = slint::invoke_from_event_loop(move || {
            POSTERS.with(|p| p.borrow_mut().stills.push_back(Box::new(move |ui| {
                let model = ui.global::<Shell>().get_continue_items();
                let Some(mut c) = model.row_data(i) else { return };
                if c.key != key || c.poster_slot != slot || c.poster_px != width as i32 { return; }
                if let Some(buf) = result { c.poster = Image::from_rgba8(buf); c.pstate = 2; }
                else { c.pstate = 3; }
                model.set_row_data(i, c);
                #[cfg(windows)]
                scroll_trace::poster_write();
            })));
            schedule_posters(&ctx, &weak);
        });
    });
}

fn repo_title(name: &str, url: &str) -> String {
    let clean = name.split(['?', '#']).next().unwrap_or_default().trim();
    if !clean.is_empty() && !clean.contains('/') && !clean.to_ascii_lowercase().ends_with(".json") {
        return clean.to_owned();
    }
    let Ok(parsed) = reqwest::Url::parse(url) else { return "Eklenti deposu".into() };
    let host = parsed.host_str().unwrap_or("Eklenti deposu");
    let mut path = parsed.path_segments().into_iter().flatten().filter(|s| !s.is_empty());
    if matches!(host, "github.com" | "raw.githubusercontent.com" | "cdn.jsdelivr.net") {
        if host == "cdn.jsdelivr.net" { path.next(); }
        if let (Some(owner), Some(repo)) = (path.next(), path.next()) {
            return format!("{owner} / {}", repo.split('@').next().unwrap_or(repo));
        }
    }
    host.to_owned()
}

fn repo_map(ctx: &Ctx) -> HashMap<String, String> {
    ctx.st()
        .providers
        .as_ref()
        .map(|p| p.iter().filter(|p| !p.repo.is_empty()).map(|p| (p.name.clone(), p.repo.clone())).collect())
        .unwrap_or_default()
}

type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

struct Horizons(Pixels, Pixels);

impl Horizons {
    fn new(buf: &Pixels) -> Self {
        Self(images::horizon(buf, true), images::horizon(buf, false))
    }

    fn home(self, sh: &Shell) {
        sh.set_hero_dark(Image::from_rgba8(self.0));
        sh.set_hero_light(Image::from_rgba8(self.1));
    }
}

fn set_ambient(ui: &MainWindow, buf: slint::SharedPixelBuffer<slint::Rgba8Pixel>, dark: slint::Color, light: slint::Color) {
    let sh = ui.global::<Shell>();
    let img = Image::from_rgba8(buf);
    sh.set_ambient(img);
    sh.set_tint_dark(dark);
    sh.set_tint_light(light);
    sh.set_has_ambient(true);
}

/// Show an ambient wash (kept for the home page when it belongs to the hero).
fn show_ambient(w: &Weak<MainWindow>, buf: slint::SharedPixelBuffer<slint::Rgba8Pixel>, for_hero: Option<Arc<Ctx>>) {
    let dark = images::ambient_tint(&buf, true);
    let light = images::ambient_tint(&buf, false);
    if let Some(ctx) = &for_hero {
        ctx.st().hero_ambient = Some((buf.clone(), dark, light));
    }
    ui_do(w, move |ui| {
        let page = ui.global::<Shell>().get_page();
        if for_hero.is_some() && page != "home" {
            return;
        }
        set_ambient(ui, buf, dark, light);
    });
}

// ───────────────────────────── home ─────────────────────────────

fn continue_items(ctx: &Ctx) -> Vec<Item> {
    let hist = ctx.db.get_watch_history(120).unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for h in hist {
        if !seen.insert(h.media_id.clone()) {
            continue;
        }
        if h.is_completed || h.duration_ms <= 0 {
            continue;
        }
        let sub = match (h.season_num, h.episode_num) {
            (Some(s), Some(e)) if s > 0 || e > 0 => match episode_title_rest(h.episode_name.as_deref().unwrap_or("")) {
                Some(n) => format!("S{s} · B{e} — {n}"),
                None => format!("S{s} · B{e}"),
            },
            _ => format!("{} kaldı", fmt_left(h.duration_ms - h.position_ms)),
        };
        out.push(Item {
            provider: h.provider_id,
            url: h.media_id,
            title: h.title,
            poster: h.poster_url.unwrap_or_default(),
            episode: h.season_num.zip(h.episode_num),
            sub: if h.episode_num.is_some_and(|n| n > 0) { format!("{sub} · {} kaldı", fmt_left(h.duration_ms - h.position_ms)) } else { sub },
            progress: (h.position_ms as f32 / h.duration_ms as f32).clamp(0.0, 1.0),
            ..Default::default()
        });
        if out.len() >= 20 {
            break;
        }
    }
    out
}

/// An episode's own title, without the season/episode numbering providers put in
/// front of it ("1. Sezon 3. Bölüm", "S1:E3 Pilot", "Bölüm 3 - Pilot"): the card
/// already prints `S1 · B3`, so repeating it read as "S1 · B3 — 1. Sezon 3. Bölüm".
/// `None` when nothing but numbering is left.
fn episode_title_rest(name: &str) -> Option<String> {
    fn redundant(tok: &str) -> bool {
        let t: String = tok.trim_matches(|c: char| ".:-—–·|,()[]".contains(c)).to_lowercase();
        if t.is_empty() {
            return true;
        }
        if matches!(t.as_str(), "sezon" | "bölüm" | "bolum" | "season" | "episode" | "ep" | "e" | "s" | "b" | "x") {
            return true;
        }
        // "s1e3", "s01:e03", "3x05", "b3": digits mixed only with numbering letters.
        t.chars().any(|c| c.is_ascii_digit()) && t.chars().all(|c| c.is_ascii_digit() || "sebx:-".contains(c))
    }
    let toks: Vec<&str> = name.split_whitespace().collect();
    let start = toks.iter().position(|t| !redundant(t)).unwrap_or(toks.len());
    let rest = toks[start..].join(" ");
    let rest = rest.trim_matches(|c: char| " -—–·:|".contains(c)).to_string();
    (!rest.is_empty()).then_some(rest)
}

fn fmt_left(ms: i64) -> String {
    let m = (ms.max(0) / 60_000).max(1);
    if m >= 60 { format!("{} sa {} dk", m / 60, m % 60) } else { format!("{m} dk") }
}

fn matches_items(store: &ItemStore, keys: &[i32], items: &[Item]) -> bool {
    keys.len() == items.len() && keys.iter().zip(items).all(|(k, item)| store.get(*k) == Some(item))
}

fn refresh_continue(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let gen = { let mut st = ctx.st(); st.continue_gen += 1; st.continue_gen };
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn_blocking(move || {
        let items = continue_items(&ctx);
        ui_do(&w, move |ui| {
            {
                let st = ctx.st();
                if st.continue_gen != gen || matches_items(&st.items, &st.continue_keys, &items) { return; }
            }
            let keys: Vec<i32> = items.into_iter().map(|i| ctx.register(i)).collect();
            ctx.st().continue_keys.clone_from(&keys);
            ui.global::<Shell>().set_continue_items(cards(&ctx, &keys, &HashMap::new()));
        });
    });
}

/// The plugins a cold provider list waits for: those whose known provider keys
/// intersect the selected home providers; all of them when nothing is selected
/// or nothing matches (unknown before the first load).
fn wait_set<'a>(active: &[&'a Inst], home: Option<&[String]>) -> Vec<&'a Inst> {
    let Some(sel) = home.filter(|s| !s.is_empty()) else { return active.to_vec() };
    let m: Vec<&Inst> = active.iter().copied().filter(|i| i.rec.provider_keys.values().any(|k| sel.contains(k))).collect();
    if m.is_empty() { active.to_vec() } else { m }
}

/// Delay before a home provider's `mainPage` calls start: the first
/// `HOME_FIRST_WAVE` providers go at once, the rest a moment later so the cold
/// JVM load lock is not hit by every plugin together.
const HOME_FIRST_WAVE: usize = 2;
const HOME_WAVE_DELAY: Duration = Duration::from_millis(300);
fn wave_delay(rank: usize) -> Duration {
    if rank < HOME_FIRST_WAVE { Duration::ZERO } else { HOME_WAVE_DELAY }
}

type HomeRow = (usize, usize, String, String, Vec<i32>, String);

/// Fresh rows, plus the cached rows no fresh row of the same (provider, section) replaced.
fn overlay_rows(fresh: &[HomeRow], cached: &[HomeRow]) -> Vec<HomeRow> {
    let mut out = fresh.to_vec();
    out.extend(cached.iter().filter(|c| !fresh.iter().any(|f| f.3 == c.3 && f.1 == c.1)).cloned());
    out
}

fn cached_item(c: &home_cache::CItem) -> Item {
    Item { provider: c.provider.clone(), url: c.url.clone(), title: c.title.clone(), poster: c.poster.clone(), kind: c.kind.clone(), year: c.year, quality: c.quality.clone(), ..Default::default() }
}

/// Snapshot of the fresh rows (card metadata only, see `home_cache`).
fn snapshot_rows(ctx: &Ctx) -> home_cache::Snapshot {
    let st = ctx.st();
    let mut rows: Vec<&HomeRow> = st.home_rows.iter().filter(|r| !r.4.is_empty()).collect();
    rows.sort_by_key(|r| (r.0, r.1));
    let rows = rows
        .into_iter()
        .map(|r| home_cache::CRow {
            pi: r.0,
            ord: r.1,
            title: r.2.clone(),
            provider: r.3.clone(),
            items: r
                .4
                .iter()
                .filter_map(|k| st.items.get(*k))
                .filter_map(|it| {
                    let c = home_cache::CItem { provider: it.provider.clone(), url: it.url.clone(), title: it.title.clone(), poster: it.poster.clone(), kind: it.kind.clone(), year: it.year, quality: it.quality.clone() };
                    home_cache::clean(c, !it.headers.is_empty())
                })
                .collect(),
        })
        .collect();
    home_cache::build(rows, home_cache::now_secs())
}

/// Fill the home rows from `home_rows.json` before any engine call. Only rows
/// of enabled plugins (and of the chosen providers) are shown. Returns whether
/// anything was shown.
async fn restore_cached_rows(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, insts: &[Inst]) -> bool {
    {
        let mut st = ctx.st();
        if st.home_cache_tried {
            return false;
        }
        st.home_cache_tried = true;
    }
    let Some(snap) = tokio::task::spawn_blocking(|| home_cache::read(&home_cache::path(), home_cache::now_secs())).await.ok().flatten() else {
        return false;
    };
    let live: HashSet<String> = insts.iter().filter(|i| i.rec.enabled).flat_map(|i| i.rec.provider_keys.values().cloned()).chain(ctx.remote.provs().into_iter().map(|p| p.name)).chain([discover::NAME.to_owned()]).collect();
    let sel = home_scope(ctx);
    let rows: Vec<home_cache::CRow> = snap.rows.into_iter().filter(|r| live.contains(&r.provider) && sel.as_ref().map_or(true, |s| s.contains(&r.provider))).collect();
    if rows.is_empty() {
        return false;
    }
    let reg: Vec<HomeRow> = rows.iter().map(|r| (r.pi, r.ord, r.title.clone(), r.provider.clone(), r.items.iter().map(|i| ctx.register(cached_item(i))).collect(), String::new())).collect();
    {
        let mut st = ctx.st();
        if st.home_gen != gen || !st.home_rows.is_empty() {
            return false;
        }
        st.home_cached = reg;
    }
    let ctx2 = ctx.clone();
    ui_do(w, move |ui| {
        if ctx2.st().home_gen != gen {
            return;
        }
        queue_home_rows(&ctx2, ui, gen);
        ui.global::<Shell>().set_home_state(2);
    });
    true
}

/// What a home row shows: title, provider line, item keys, error.
type HomeSig = (String, String, Vec<i32>, String);

// Provider responses may arrive in a burst. Publish the latest snapshot
// once, and leave hidden shelves alone until the page comes back.
fn queue_home_rows(ctx: &Arc<Ctx>, ui: &MainWindow, gen: u64) {
    if HOME_DIRTY.with(|dirty| dirty.replace(Some(gen))).is_some() { return; }
    let (ctx, w) = (ctx.clone(), ui.as_weak());
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = w.upgrade() { flush_home_rows(&ctx, &ui); }
    });
}

fn flush_home_rows(ctx: &Arc<Ctx>, ui: &MainWindow) {
    if ui.get_has_file() || ui.global::<Shell>().get_page() != "home" { return; }
    if let Some(gen) = HOME_DIRTY.with(|dirty| dirty.take()) {
        if ctx.st().home_gen == gen { push_home_rows(ctx, ui); }
    }
}

fn push_home_rows(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let filter = sh.get_home_filter();
    let repos = repo_map(ctx);
    let st = ctx.st();
    let mut rows = overlay_rows(&st.home_rows, &st.home_cached);
    let only = &st.home_only;
    rows.retain(|r| only.is_empty() || &r.3 == only);
    rows.sort_by_key(|r| (r.0, r.1));
    let sigs: Vec<HomeSig> = rows
        .into_iter()
        .filter_map(|(_, _, t, p, keys, err)| {
            let mut keys = keys;
            keys.retain(|k| st.items.get(*k).is_some_and(|it| match filter {
                1 => is_film(&it.kind),
                2 => is_series(&it.kind),
                _ => true,
            }));
            let sub = match repos.get(&p) {
                Some(r) => format!("{p} · {r}"),
                None => p,
            };
            (!keys.is_empty() || (filter == 0 && !err.is_empty())).then_some((t, sub, keys, err))
        })
        .collect();
    drop(st);
    let build = |s: &HomeSig| CardRow { title: s.0.clone().into(), provider: s.1.clone().into(), items: cards(ctx, &s.2, &repos), error: s.3.clone().into() };
    HOME.with(|h| {
        let mut h = h.borrow_mut();
        match h.as_mut() {
            Some((model, old)) => sync_rows(model, old, &sigs, build),
            None => {
                let model = Rc::new(VecModel::from(sigs.iter().map(build).collect::<Vec<_>>()));
                sh.set_home_rows(ModelRc::from(model.clone()));
                *h = Some((model, sigs));
            }
        }
    });
}

/// Bring `model` (built from `old`) to `new` with the fewest row changes: an
/// unchanged row keeps its card model (and loaded posters), a new row is
/// inserted, a vanished one removed, a changed one rebuilt in place.
fn sync_rows<T: Clone + 'static, S: PartialEq + Clone>(model: &VecModel<T>, old: &mut Vec<S>, new: &[S], build: impl Fn(&S) -> T) {
    let mut i = 0;
    for (n, s) in new.iter().enumerate() {
        if i < old.len() && old[i] == *s {
            // unchanged
        } else if let Some(off) = old[i..].iter().position(|o| o == s) {
            for _ in 0..off {
                model.remove(i);
                old.remove(i);
            }
        } else if i < old.len() && !new[n + 1..].contains(&old[i]) {
            model.set_row_data(i, build(s));
            old[i] = s.clone();
        } else {
            model.insert(i, build(s));
            old.insert(i, s.clone());
        }
        i += 1;
    }
    while old.len() > i {
        model.remove(i);
        old.pop();
    }
}

/// Empty the home rows (the next push builds a fresh model).
fn clear_home_rows(sh: &Shell) {
    HOME_DIRTY.with(|dirty| dirty.set(None));
    HOME.with(|h| *h.borrow_mut() = None);
    sh.set_home_rows(ModelRc::default());
}

/// The connection went or came back (`net_status`). Offline the home page leads
/// with the finished downloads; back online it is loaded again, once, unless
/// it was the home page itself that got an answer.
fn net_changed(ctx: &Arc<Ctx>, ui: &MainWindow, by_system: bool) {
    let sh = ui.global::<Shell>();
    let offline = net_status::offline();
    if sh.get_net_offline() == offline { return; }
    tracing::info!(offline, by_system, "network status");
    sh.set_net_offline(offline);
    if offline {
        downloads::shelf(ui);
        return;
    }
    let failed = { let st = ctx.st(); st.home_complete && !st.home_rows.iter().any(|r| !r.4.is_empty()) };
    if !by_system && !failed { return; }
    if sh.get_page() == "home" && !ui.get_has_file() {
        sh.invoke_reload_home();
    } else {
        ctx.st().home_stale = true;
    }
}

fn load_home(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, recs: bool) {
    let t0 = std::time::Instant::now();
    refresh_continue(ctx, w);
    let gen = {
        let mut st = ctx.st();
        st.home_gen += 1;
        st.home_rows.clear();
        st.home_cached.clear();
        st.home_provs.clear();
        st.hero_done = Arc::new(AtomicBool::new(false));
        st.home_complete = false;
        st.hero_tried.clear();
        st.slides.clear();
        if let Some(task) = st.slide_task.take() { task.abort(); }
        st.slide_request += 1;
        st.home_gen
    };
    let reset = ctx.clone();
    ui_do(w, move |ui| {
        if reset.st().home_gen == gen {
            if ui.global::<Shell>().get_net_offline() { downloads::shelf(ui); }
            ui.global::<Shell>().set_hero_slides(ModelRc::default());
            ui.global::<Shell>().set_hero_busy(false);
        }
    });
    if !recs {
        ctx.st().hero_key = None;
        let ctx2 = ctx.clone();
        ui_do(w, move |ui| {
            if ctx2.st().home_gen != gen {
                return;
            }
            let sh = ui.global::<Shell>();
            sh.set_home_state(3);
            sh.set_hero_show(false);
            sh.set_hero_pending(false);
            clear_home_rows(&sh);
        });
        return;
    }
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        // Kept secrets/dependencies first: the first mainPage calls see them.
        // (Plugin file scan is cached; the first call runs off the UI thread.)
        let c = ctx.clone();
        let insts = tokio::task::spawn_blocking(move || {
            plugin_settings::sync(&c);
            c.installed()
        })
        .await
        .unwrap_or_default();
        // Nothing of the chosen kind is installed.
        let blank = match ctx.discover.view() {
            discover::View::Discover => None,
            discover::View::CloudStream => (!insts.iter().any(|i| i.rec.enabled)).then_some(0),
            discover::View::Stremio => ctx.remote.provs().is_empty().then_some(6),
        };
        if let Some(state) = blank {
            ctx.st().hero_key = None;
            let ctx2 = ctx.clone();
            ui_do(&w, move |ui| {
                if ctx2.st().home_gen != gen {
                    return;
                }
                let sh = ui.global::<Shell>();
                sh.set_home_state(state);
                sh.set_hero_show(false);
                sh.set_hero_pending(false);
                clear_home_rows(&sh);
            });
            return;
        }
        // First frame: last session's rows, before any plugin is loaded.
        let rows = restore_cached_rows(&ctx, &w, gen, &insts);
        let sel = home_scope(&ctx);
        let enabled = insts.iter().filter(|i| i.rec.enabled)
            .flat_map(|i| i.rec.provider_keys.values().cloned()).chain(ctx.remote.provs().into_iter().map(|p| p.name)).chain([discover::NAME.to_owned()])
            .filter(|p| sel.as_ref().is_none_or(|v| v.contains(p))).collect();
        let needs_restore = ctx.st().hero_key.is_none();
        let (restored, cached_shown, all) = tokio::join!(rows, async {
            needs_restore && restore_cached_hero(&ctx, &w, gen, &enabled).await
        }, ctx.providers_for(Some(sel.as_deref().unwrap_or_default())));
        if ctx.st().home_gen != gen { return; }
        let provs = effective_home(&all, &sel);
        if provs.is_empty() {
            let none_picked = sel.as_ref().is_some_and(Vec::is_empty);
            {
                let mut st = ctx.st();
                st.hero_key = None;
                st.home_cached.clear();
            }
            let ctx2 = ctx.clone();
            ui_do(&w, move |ui| {
                if ctx2.st().home_gen != gen {
                    return;
                }
                let sh = ui.global::<Shell>();
                sh.set_home_state(if none_picked { 5 } else { 4 });
                sh.set_hero_show(false);
                sh.set_hero_pending(false);
                clear_home_rows(&sh);
            });
            return;
        }
        // Claim the providers for this generation; one a late plugin load
        // already added (`providers_grew`) is not asked twice.
        let provs: Vec<(usize, Prov)> = {
            let mut st = ctx.st();
            if st.home_gen != gen {
                return;
            }
            let provs: Vec<(usize, Prov)> = provs.into_iter().filter(|(_, p)| !st.home_provs.contains(&p.name)).collect();
            st.home_provs.extend(provs.iter().map(|(_, p)| p.name.clone()));
            provs
        };
        if provs.is_empty() {
            return;
        }
        let cached_shown = if !cached_shown && ctx.st().hero_key.is_none() {
            restore_cached_hero(&ctx, &w, gen, &all.iter().map(|p| p.name.clone()).collect()).await
        } else { cached_shown };
        let ctx2 = ctx.clone();
        ui_do(&w, move |ui| {
            if ctx2.st().home_gen != gen {
                return;
            }
            let sh = ui.global::<Shell>();
            if !restored {
                sh.set_home_state(1);
            }
            if !cached_shown && !sh.get_hero_show() {
                sh.set_hero_pending(true);
            }
        });
        let jobs = home_jobs(&provs);
        let left = Arc::new(AtomicUsize::new(jobs.len()));
        let hero_done = ctx.st().hero_done.clone();
        // Every job runs on its own: a slow provider only delays its own rows.
        // Two waves: the first visible providers now, the rest ~300 ms later,
        // so a cold JVM's load lock is not hit by every plugin at once.
        let mut rank: HashMap<usize, usize> = HashMap::new();
        for (pi, ..) in &jobs {
            let n = rank.len();
            rank.entry(*pi).or_insert(n);
        }
        for (pi, si, p, section) in jobs {
            let delay = wave_delay(rank[&pi]);
            if delay.is_zero() {
                spawn_home_job(&ctx, &w, gen, pi, si, p, section, hero_done.clone(), Some((left.clone(), t0)));
            } else {
                let (ctx, w, hero_done, left) = (ctx.clone(), w.clone(), hero_done.clone(), left.clone());
                runtime().spawn(async move {
                    tokio::time::sleep(delay).await;
                    if ctx.st().home_gen == gen {
                        spawn_home_job(&ctx, &w, gen, pi, si, p, section, hero_done, Some((left, t0)));
                    }
                });
            }
        }
    });
}

/// The providers of the chosen home page (`Discover::scope`).
fn home_scope(ctx: &Ctx) -> Option<Vec<String>> {
    let sel = ctx.st().home_sel.clone();
    ctx.discover.scope(sel.as_deref())
}

/// The providers the home screen draws from, with their position among all
/// providers (the order rows keep). Only providers that have a home page; by
/// default the first `.cs3` ones.
fn effective_home(all: &[Prov], sel: &Option<Vec<String>>) -> Vec<(usize, Prov)> {
    let main = all.iter().cloned().enumerate().filter(|(_, p)| p.has_main);
    match sel {
        Some(list) => main.filter(|(_, p)| list.iter().any(|n| n == &p.name)).collect(),
        None => main.filter(|(_, p)| !remote::handles(p)).take(HOME_PROVIDERS).collect(),
    }
}

/// The provider list of the given enabled plugins (in their order), from the
/// answers known so far; a plugin without one is left out for now. Keys new to
/// a plugin are assigned from `taken` and the changed records returned to be
/// saved.
fn build_provs(active: &[(InstalledRecord, PathBuf)], infos: &HashMap<PathBuf, Option<Value>>, repo_name: impl Fn(&str) -> String, taken: &mut HashSet<String>) -> (Vec<Prov>, Vec<InstalledRecord>) {
    let mut out: Vec<Prov> = Vec::new();
    let mut changed_recs = Vec::new();
    for (rec, path) in active {
        let Some(Some(info)) = infos.get(path) else { continue };
        let repo = repo_name(&rec.repo_url);
        let mut rec = rec.clone();
        let mut changed = false;
        for pr in info.get("providers").and_then(Value::as_array).into_iter().flatten() {
            let engine_name = s(pr, "name");
            if engine_name.is_empty() || pr.get("error").is_some() {
                continue;
            }
            let key = match rec.provider_keys.get(&engine_name) {
                Some(k) => k.clone(),
                None => {
                    let k = identity::provider_key(&engine_name, &rec.repo_id, taken);
                    taken.insert(k.clone());
                    rec.provider_keys.insert(engine_name.clone(), k.clone());
                    changed = true;
                    k
                }
            };
            if out.iter().any(|o| o.name == key) {
                continue;
            }
            out.push(Prov {
                name: key,
                engine: engine_name,
                path: path.clone(),
                plugin: rec.name.clone(),
                repo: repo.clone(),
                lang: s(pr, "lang"),
                types: pr
                    .get("types")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
                has_main: pr.get("hasMainPage").and_then(Value::as_bool).unwrap_or(false),
                sections: pr
                    .get("sections")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
            });
        }
        if changed {
            changed_recs.push(rec);
        }
    }
    (out, changed_recs)
}

/// A plugin finished loading after the provider list was built without it:
/// redraw the pickers on screen, and add rows for its providers that the
/// home shows but has not asked yet (the rest of the home stays as it is).
fn providers_grew(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, path: PathBuf) {
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let all = ctx.providers().await;
        let ctx2 = ctx.clone();
        let w2 = w.clone();
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            refresh_open_picks(&ctx2, ui);
            if !sh.get_home_recs() {
                return;
            }
            let (gen, jobs, hero_done) = {
                let mut st = ctx2.st();
                let sel = ctx2.discover.scope(st.home_sel.as_deref());
                let new: Vec<(usize, Prov)> = effective_home(&all, &sel).into_iter().filter(|(_, p)| p.path == path && !st.home_provs.contains(&p.name)).collect();
                for (_, p) in &new {
                    st.home_provs.insert(p.name.clone());
                }
                (st.home_gen, home_jobs(&new), st.hero_done.clone())
            };
            if jobs.is_empty() {
                return;
            }
            for (pi, si, p, section) in jobs {
                spawn_home_job(&ctx2, &w2, gen, pi, si, p, section, hero_done.clone(), None);
            }
        });
    });
}

/// One `mainPage` request per provider section (or one per provider).
fn home_jobs(provs: &[(usize, Prov)]) -> Vec<(usize, usize, Prov, Option<String>)> {
    provs
        .iter()
        .flat_map(|(pi, p)| {
            if p.sections.is_empty() {
                vec![(*pi, 0, p.clone(), None)]
            } else {
                p.sections.iter().take(HOME_SECTIONS).enumerate().map(|(si, s)| (*pi, si, p.clone(), Some(s.clone()))).collect()
            }
        })
        .collect()
}

/// One `mainPage` request (a provider section) and its rows. `left` counts the
/// jobs of a full load; a single provider added later passes `None`.
#[allow(clippy::too_many_arguments)]
fn spawn_home_job(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, pi: usize, si: usize, p: Prov, section: Option<String>, hero_done: Arc<AtomicBool>, left: Option<(Arc<AtomicUsize>, std::time::Instant)>) {
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let mut params = json!({ "page": 1 });
        if let Some(s) = &section {
            params["section"] = json!(s);
        }
        let flight = pipeline::request(&ctx, &p, None, "mainPage", params);
        let r = tokio::time::timeout(LIST_TIMEOUT, flight.result()).await.unwrap_or_else(|_| Err("zaman aşımı".into()));
        if ctx.st().home_gen != gen {
            return;
        }
        match r {
            Ok(v) => {
                // The showcase may answer from its cache; the others ask.
                if p.name != discover::NAME && v.get("sections").and_then(Value::as_array).is_some_and(|l| l.iter().any(|s| s["items"].as_array().is_some_and(|i| !i.is_empty()))) {
                    net_status::answered();
                }
                for (k, sec) in v.get("sections").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let name = s(sec, "name");
                    let err = s(sec, "error");
                    let keys: Vec<i32> = sec
                        .get("items")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|x| item_of(x, &p.name)).map(|it| ctx.register(it)).collect())
                        .unwrap_or_default();
                    if keys.is_empty() && err.is_empty() {
                        continue;
                    }
                    let candidates: Vec<i32> = {
                        let st = ctx.st();
                        let budget = (3 * HERO_CANDIDATES).saturating_sub(st.hero_tried.len());
                        keys.iter().copied().filter(|k| !st.hero_tried.contains(k)).take(budget.min(HERO_CANDIDATES)).collect()
                    };
                    ctx.st().home_rows.push((pi, si * 100 + k, name, p.name.clone(), keys, err));
                    if !candidates.is_empty() && !hero_done.swap(true, Ordering::SeqCst) {
                        load_hero(&ctx, &w, gen, candidates, p.clone(), hero_done.clone());
                    }
                }
            }
            Err(e) => {
                tracing::warn!("mainPage {} failed: {e}", p.name);
            }
        }
        let last = left.as_ref().map_or(true, |(l, _)| l.fetch_sub(1, Ordering::SeqCst) == 1);
        let started = left.map(|(_, t)| t);
        if last && started.is_some() && !ctx.st().home_rows.iter().any(|r| !r.4.is_empty()) {
            net_status::home_failed();
        }
        // Offline the rows of the last session stay: there is nothing newer.
        let keep = net_status::offline();
        let clear_pending = if last && started.is_some() {
            let mut st = ctx.st();
            if st.home_gen == gen {
                st.home_complete = true;
                if !keep { st.home_cached.clear(); }
                st.hero_key.is_none() && !hero_done.load(Ordering::SeqCst)
            } else {
                false
            }
        } else {
            false
        };
        if last && started.is_some() && ctx.st().home_gen == gen {
            // Next launch fills the first frame from this (see `home_cache`).
            let snap = snapshot_rows(&ctx);
            if !snap.rows.is_empty() {
                tokio::task::spawn_blocking(move || home_cache::write(&home_cache::path(), &snap));
            }
        }
        let ctx2 = ctx.clone();
        ui_do(&w, move |ui| {
            if ctx2.st().home_gen != gen {
                return;
            }
            queue_home_rows(&ctx2, ui, gen);
            if last {
                let any = { let st = ctx2.st(); st.home_rows.iter().chain(&st.home_cached).any(|r| !r.4.is_empty()) };
                if let Some(t) = started {
                    let rows = ctx2.st().home_rows.iter().filter(|r| !r.4.is_empty()).count();
                    tracing::info!(rows, ms = t.elapsed().as_millis() as u64, "perf: home complete");
                }
                let sh = ui.global::<Shell>();
                sh.set_home_state(if any { 2 } else { 4 });
                if clear_pending && ctx2.st().hero_key.is_none() && !sh.get_hero_show() {
                    sh.set_hero_pending(false);
                }
            }
        });
    });
}

// ───────────────────────── home customisation ─────────────────────────

/// Rebuild the picker's list from the loaded providers (loading them first when
/// a plugin change dropped the cache), filtered by the search box.
fn refresh_picks(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let all = ctx.plugin_provs(None).await;
        ui_do(&w, move |ui| {
            // Read the selection here, on the UI thread, so a slower earlier
            // refresh can never draw an older choice over a newer one.
            let sel = ctx.st().home_sel.clone();
            let sh = ui.global::<Shell>();
            let (list, count, total) = pick_items(&all, &sel, &sh.get_pick_query());
            sh.set_pick_count(count as i32);
            sh.set_pick_total(total as i32);
            sh.set_home_picks(ModelRc::new(VecModel::from(list)));
        });
    });
}

/// Both provider pickers, as far as they are on screen (each is rebuilt anyway
/// when its page or panel opens).
fn refresh_open_picks(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let (sh, w) = (ui.global::<Shell>(), ui.as_weak());
    if sh.get_pick_open() {
        refresh_picks(ctx, &w);
    }
    if sh.get_page() == "search" {
        refresh_search_picks(ctx, &w);
    }
}

fn pick_matches(p: &Prov, q: &str) -> bool {
    q.is_empty()
        || p.name.to_lowercase().contains(q)
        || p.plugin.to_lowercase().contains(q)
        || p.repo.to_lowercase().contains(q)
}

/// The picker rows for every loaded provider matching `query` (the selection
/// only sets the ticks, it never hides a row), the number chosen and the number
/// that can be chosen (those with a home page).
fn pick_items(all: &[Prov], sel: &Option<Vec<String>>, query: &str) -> (Vec<PickItem>, usize, usize) {
    let chosen: HashSet<String> = effective_home(all, sel).into_iter().map(|(_, p)| p.name).collect();
    let q = query.to_lowercase();
    let list = all
        .iter()
        .filter(|p| pick_matches(p, &q))
        .map(|p| PickItem {
            key: p.name.clone().into(),
            name: identity::provider_display(&p.name).into(),
            sub: if p.repo.is_empty() { p.plugin.clone() } else { format!("{} · {}", p.plugin, p.repo) }.into(),
            selected: chosen.contains(&p.name),
            supported: p.has_main,
        })
        .collect();
    (list, chosen.len(), all.iter().filter(|p| p.has_main).count())
}

/// Persist the choice and keep the in-memory copy the loaders read.
fn store_home_sel(ctx: &Arc<Ctx>, app: &Arc<AppState>, sel: Option<Vec<String>>) {
    ctx.st().home_sel = sel.clone();
    let _ = app.with(|s, _| s.home_providers = sel);
    crate::bridge::persist::save_debounced(app);
}

/// Flip one provider key in a choice list (no duplicates, every copy removed).
fn toggle_key(cur: &mut Vec<String>, key: &str) {
    if cur.iter().any(|n| n == key) {
        cur.retain(|n| n != key);
    } else {
        cur.push(key.to_string());
    }
}

/// The edited choice, restricted to providers that still exist (a removed
/// plugin's key drops out) and without repeats; the order of `all` is kept.
fn edited_choice(all: &[Prov], sel: &Option<Vec<String>>, edit: impl FnOnce(&mut Vec<String>)) -> (Vec<String>, Vec<String>) {
    let before: Vec<String> = effective_home(all, sel).into_iter().map(|(_, p)| p.name).collect();
    let mut cur = before.clone();
    edit(&mut cur);
    let after = all.iter().filter(|p| cur.iter().any(|n| *n == p.name)).map(|p| p.name.clone()).collect();
    (before, after)
}

/// Change the selection with `edit`, persist it and redraw both the picker and
/// the home rows (which request only the providers that remain chosen). The
/// read-edit-store step runs on the UI thread, so quick successive clicks apply
/// one after another instead of overwriting each other.
fn change_home_sel(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, edit: impl FnOnce(&mut Vec<String>) + Send + 'static) {
    change_home_sel_with(ctx, w, app, move |_, cur| edit(cur));
}

fn change_home_sel_with(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, edit: impl FnOnce(&[Prov], &mut Vec<String>) + Send + 'static) {
    let (ctx, w, app) = (ctx.clone(), w.clone(), app.clone());
    runtime().spawn(async move {
        let all = ctx.plugin_provs(None).await;
        let ctx2 = ctx.clone();
        let w2 = w.clone();
        ui_do(&w, move |ui| {
            let sel = ctx2.st().home_sel.clone();
            let (before, after) = edited_choice(&all, &sel, |cur| edit(&all, cur));
            if !ctx2.st().home_only.is_empty() && !after.contains(&ctx2.st().home_only) {
                ctx2.st().home_only.clear();
                ui.global::<Shell>().set_home_only("".into());
            }
            // Choosing providers is choosing their page.
            let switched = discover::show(&ctx2, &app, ui, discover::View::CloudStream);
            if sel.is_some() && before == after && !switched {
                refresh_picks(&ctx2, &w2);
                return;
            }
            store_home_sel(&ctx2, &app, Some(after));
            let recs = ui.global::<Shell>().get_home_recs();
            load_home(&ctx2, &w2, recs);
            refresh_picks(&ctx2, &w2);
        });
    });
}

async fn hero_width(w: &Weak<MainWindow>) -> u32 {
    let (tx, rx) = tokio::sync::oneshot::channel();
    ui_do(w, move |ui| {
        let _ = tx.send(ui.window().size().width.clamp(1280, 2560));
    });
    rx.await.unwrap_or(1280)
}

const HERO_MIN_W: u32 = 1000;

/// Whether artwork of this native size can fill the hero without being upscaled
/// into a blur: landscape and wide enough.
fn hero_backdrop_ok(w: u32, h: u32) -> bool {
    w >= HERO_MIN_W && w * 10 >= h * 12
}

/// Items of a row tried for the hero, in order.
const HERO_CANDIDATES: usize = 8;

/// Artwork a hero can be made of, best first. CS3 has one landscape artwork
/// field (`backgroundPosterUrl`, the backdrop/fanart); an episode still is the
/// next landscape source; a poster only when it is large enough to be cropped
/// without upscaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum HeroArt {
    Backdrop,
    Still,
    PosterCrop,
}

impl HeroArt {
    fn as_str(self) -> &'static str {
        match self {
            HeroArt::Backdrop => "backdrop",
            HeroArt::Still => "still",
            HeroArt::PosterCrop => "poster-crop",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "backdrop" => Some(HeroArt::Backdrop),
            "still" => Some(HeroArt::Still),
            "poster-crop" => Some(HeroArt::PosterCrop),
            _ => None,
        }
    }
}

/// Last shown home hero, persisted as `hero.json` so the next launch fills the
/// fixed-size hero slot immediately without waiting for provider calls.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HeroCache {
    provider: String,
    url: String,
    item_title: String,
    poster: String,
    headers: Vec<(String, String)>,
    kind: String,
    year: Option<i64>,
    title: String,
    plot: String,
    meta: String,
    provider_display: String,
    logo_digest: String,
    art_url: String,
    art_kind: String,
    crop_top: bool,
}

impl HeroCache {
    fn safe(&self) -> bool {
        home_cache::hero_safe(&self.url, &self.poster, &self.art_url, &self.headers)
            && [&self.title, &self.plot, &self.meta, &self.item_title, &self.provider, &self.provider_display]
                .iter().all(|s| !s.contains("://") && !home_cache::sensitive(s))
    }

    fn to_item(&self) -> Item {
        Item {
            provider: self.provider.clone(),
            url: self.url.clone(),
            title: self.item_title.clone(),
            poster: self.poster.clone(),
            headers: self.headers.clone(),
            kind: self.kind.clone(),
            year: self.year,
            ..Default::default()
        }
    }
}

fn hero_cache_path() -> PathBuf {
    crate::brand::data_dir().join(if metadata::kids::on() { "hero-kids.json" } else { "hero.json" })
}

/// Read and parse `hero.json`; missing, incomplete, or corrupt files yield `None`.
fn read_hero_cache(path: &Path) -> Option<HeroCache> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!("hero cache read failed: {e}");
            }
            return None;
        }
    };
    match serde_json::from_slice::<HeroCache>(&bytes) {
        Ok(c) if c.safe() && !c.provider.is_empty() && !c.url.is_empty() && !c.title.is_empty() && !c.art_url.is_empty() && HeroArt::from_str(&c.art_kind).is_some() => Some(c),
        Ok(_) => {
            tracing::debug!("hero cache ignored: incomplete fields");
            None
        }
        Err(e) => {
            tracing::debug!("hero cache parse failed: {e}");
            None
        }
    }
}

/// Persist the hero cache atomically via `hero.json.part` then rename.
fn write_hero_cache(path: &Path, cache: &HeroCache) {
    if !cache.safe() { return; }
    let Ok(bytes) = serde_json::to_vec(cache) else { return };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::debug!("hero cache dir create failed: {e}");
            return;
        }
    }
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let part = path.with_extension("json.part");
    if let Err(e) = std::fs::write(&part, &bytes) {
        tracing::debug!("hero cache write failed: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&part, path) {
        let _ = std::fs::remove_file(path);
        if let Err(e2) = std::fs::rename(&part, path) {
            tracing::debug!("hero cache rename failed: {e}; retry: {e2}");
            let _ = std::fs::remove_file(&part);
        }
    }
}

/// Restore the last hero from `hero.json` before engine calls; returns `true`
/// if a cached hero was shown in the hero slot.
async fn restore_cached_hero(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, enabled: &HashSet<String>) -> bool {
    let Some((cache, preview, logo)) = tokio::task::spawn_blocking(|| {
        let cache = read_hero_cache(&hero_cache_path())?;
        let logo = images::cached_logo(&cache.logo_digest)?;
        let preview = images::cached_underlay(&cache.art_url);
        Some((cache, preview, logo))
    }).await.ok().flatten() else {
        return false;
    };
    if !enabled.contains(&cache.provider) {
        return false;
    }
    let Some(art_kind) = HeroArt::from_str(&cache.art_kind) else {
        return false;
    };
    if ctx.st().home_gen != gen {
        return false;
    }
    let key = ctx.register(cache.to_item());
    {
        let mut st = ctx.st();
        if st.home_gen != gen || st.hero_key.is_some() {
            return false;
        }
        st.hero_key = Some(key);
    }
    let (art_url, headers, crop_top) = (cache.art_url, cache.headers, cache.crop_top);
    apply_hero_ui(ctx, w, gen, key, cache.title, cache.plot, cache.meta, cache.provider_display, preview, logo, crop_top);
    let (ctx_art, w_art) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let width = hero_width(&w_art).await;
        if let Ok(a) = images::load_art(art_url, headers, width, hero_accept(art_kind), true).await {
            let still_same = {
                let st = ctx_art.st();
                st.home_gen == gen && st.hero_key == Some(key) && st.slides.is_empty()
            };
            if !still_same {
                return;
            }
            apply_hero_art(&ctx_art, &w_art, gen, key, a, crop_top);
        }
    });
    true
}

fn hero_poster_ok(w: u32, h: u32) -> bool {
    w >= HERO_MIN_W && h >= HERO_MIN_W / 2
}

/// Header-size check for a hero artwork kind (run before any pixel decode).
fn hero_accept(art: HeroArt) -> fn(u32, u32) -> bool {
    match art {
        HeroArt::Backdrop | HeroArt::Still => hero_backdrop_ok,
        HeroArt::PosterCrop => hero_poster_ok,
    }
}

/// `load` requests in flight for the hero at once, and how long one may take.
const HERO_PARALLEL: usize = 3;
const HERO_LOAD_TIMEOUT: Duration = Duration::from_secs(8);

/// Artwork URLs of a `load` answer (and the listing's poster), best first.
fn hero_sources(d: &Value, it: &Item) -> Vec<(HeroArt, String)> {
    let mut v = Vec::new();
    let back = s(d, "backgroundPosterUrl");
    if !back.is_empty() {
        v.push((HeroArt::Backdrop, back));
    }
    if let Some(still) = d.get("episodes").and_then(Value::as_array).and_then(|a| a.iter().map(|e| s(e, "posterUrl")).find(|u| !u.is_empty())) {
        v.push((HeroArt::Still, still));
    }
    let poster = Some(s(d, "posterUrl")).filter(|x| !x.is_empty()).unwrap_or_else(|| it.poster.clone());
    if !poster.is_empty() {
        v.push((HeroArt::PosterCrop, poster));
    }
    v
}

/// Strip release metadata only at an explicit year/season boundary. Keep
/// sequel numbers and title years (e.g. Blade Runner 2049) intact.
fn hero_lookup_title(title: &str, year: i64) -> &str {
    if !(1900..=2100).contains(&year) { return title; }
    let lower = title.to_ascii_lowercase();
    let year_tag = format!(" ({year})");
    let date = format!(" {year} [");
    let end = [year_tag.as_str(), date.as_str(), " (season ", " (sezon "]
        .iter().filter_map(|tag| lower.find(tag)).min().unwrap_or(title.len());
    let clean = title[..end].trim();
    if clean.is_empty() { title } else { clean }
}

/// Register only slides with verified artwork. Decode the first at
/// display resolution and the rest as previews.
fn load_hero(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, keys: Vec<i32>, p: Prov, hero_done: Arc<AtomicBool>) {
    let (ctx, w) = (ctx.clone(), w.clone());
    ctx.st().hero_tried.extend(keys.iter().copied());
    runtime().spawn(async move {
        let t0 = std::time::Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let permits = Arc::new(tokio::sync::Semaphore::new(HERO_PARALLEL));
        for key in keys {
            let Some(it) = ctx.item(key) else { continue };
            let (ctx, p, tx, permits) = (ctx.clone(), p.clone(), tx.clone(), permits.clone());
            // Detached: an answer that arrives after the hero is chosen still
            // fills the detail cache (opening that title is then instant).
            runtime().spawn(async move {
                let d = match ctx.detail_cached(&p.name, &it.url) {
                    Some(d) => Some(d),
                    None => {
                        let _permit = permits.acquire().await.ok();
                        if ctx.st().home_gen != gen {
                            return;
                        }
                        let call = pipeline::detail(&ctx, &p, &it.url);
                        match tokio::time::timeout(HERO_LOAD_TIMEOUT, call).await {
                            Ok(Ok(d)) if !d.is_null() && crate::bridge::detail_check::detail_matches(&it.url, &it.title, &s(&d, "url"), &s(&d, "name")) => {
                                // Reused when the hero is opened: one `load`, not two.
                                ctx.detail_store(&p.name, &it.url, &d);
                                Some(d)
                            }
                            Ok(Ok(_)) => None,
                            Ok(Err(_)) => {
                                tracing::debug!("hero load failed");
                                None
                            }
                            Err(_) => {
                                tracing::debug!("hero load timed out");
                                None
                            }
                        }
                    }
                };
                let Some(d) = d else { return };
                let ids = sync_ids(&d);
                let year = d["year"].as_i64().or(it.year).filter(|y| *y > 0)
                    .or_else(|| crate::bridge::detail_check::title_year(&it.title)).unwrap_or_default();
                let lookup = metadata::lookup(hero_lookup_title(&it.title, year), year, is_series(&it.kind), ids.imdb.as_deref(), ids.tmdb.as_deref(), None);
                let record = tokio::time::timeout(Duration::from_secs(8), lookup)
                    .await.ok().flatten().unwrap_or_default();
                if ctx.st().home_gen != gen { return; }
                let plugin_logo = s(&d, "logoUrl");
                let logo = match images::hero_logo(&record.logo, &[]).await {
                    Some(logo) => logo,
                    None => {
                        let Some(logo) = images::hero_logo(&plugin_logo, &it.headers).await else { return };
                        logo
                    }
                };
                let _ = tx.send((key, it, d, record, logo));
            });
        }
        drop(tx);
        while let Some((key, it, d, record, logo)) = rx.recv().await {
            if ctx.st().home_gen != gen { return; }
            let mut sources = hero_sources(&d, &it);
            if !record.backdrop.is_empty() {
                sources.insert(0, (HeroArt::Backdrop, record.backdrop.clone()));
            }
            for (art, url) in sources {
                let headers = if url == record.backdrop { vec![] } else { it.headers.clone() };
                if !url.starts_with("https://") { continue; }
                let first = ctx.st().slides.is_empty();
                let width = if first { hero_width(&w).await } else { 342 };
                if let Ok(a) = images::load_art(url.clone(), headers.clone(), width, hero_accept(art), true).await {
                    if ctx.st().home_gen != gen { return; }
                    tracing::debug!(art = ?art, w = a.width, h = a.height, "hero artwork ready");
                    show_hero(&ctx, &w, gen, key, &it, &d, &p, a, art, url, headers, record, logo);
                    break;
                }
            }
            if ctx.st().slides.len() >= HERO_CANDIDATES { return; }
        }
        let next = {
            let st = ctx.st();
            if st.home_gen != gen || st.slides.len() == HERO_CANDIDATES { return; }
            let remaining = (HERO_CANDIDATES - st.slides.len()).min((3 * HERO_CANDIDATES).saturating_sub(st.hero_tried.len()));
            st.home_rows
                .iter()
                .find_map(|(pi, _, _, pname, keys, _)| {
                    let cand: Vec<i32> = keys.iter().copied().filter(|k| !st.hero_tried.contains(k)).take(remaining).collect();
                    (!cand.is_empty()).then(|| (*pi, pname.clone(), cand))
                })
        };
        let prov = next.as_ref().and_then(|(_, pname, _)| {
            let plugin = ctx.st().providers.as_ref().and_then(|v| v.iter().find(|x| &x.name == pname).cloned());
            plugin.or_else(|| ctx.remote.prov(pname)).or_else(|| discover::named_prov(pname))
        });
        if let (Some((_, _, cand)), Some(prov)) = (next, prov) {
            tracing::debug!(provider = %p.name, "hero: filling from {}", prov.name);
            load_hero(&ctx, &w, gen, cand, prov, hero_done);
            return;
        }
        if !ctx.st().slides.is_empty() { return; }
        tracing::info!(provider = %p.name, ms = t0.elapsed().as_millis() as u64, "hero: no candidate with sharp artwork; hidden");
        hero_done.store(false, Ordering::SeqCst);
        let clear_pending = {
            let st = ctx.st();
            st.home_gen == gen && st.home_complete && st.hero_key.is_none()
        };
        if clear_pending {
            let ctx2 = ctx.clone();
            ui_do(&w, move |ui| {
                if ctx2.st().home_gen != gen {
                    return;
                }
                let sh = ui.global::<Shell>();
                if !sh.get_hero_show() {
                    sh.set_hero_pending(false);
                }
            });
        }
    });
}

/// First decoded hero image assigned to Slint, including the cached startup path.
fn mark_hero_ready() {
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| {
        if let Some(start) = crate::STARTED.get() {
            tracing::info!(ms = start.elapsed().as_millis() as u64, "perf: hero chosen");
        }
    });
}

/// Update hero texts/key (and optionally artwork + ambient) on the UI thread.
#[allow(clippy::too_many_arguments)]
fn apply_hero_ui(
    ctx: &Arc<Ctx>,
    w: &Weak<MainWindow>,
    gen: u64,
    key: i32,
    title: String,
    plot: String,
    meta: String,
    provider_display: String,
    buf: Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>,
    logo: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    crop_top: bool,
) {
    let ctx2 = ctx.clone();
    ui_do(w, move |ui| {
        if ctx2.st().home_gen != gen {
            return;
        }
        let sh = ui.global::<Shell>();
        sh.set_hero_key(key);
        sh.set_hero_fav(ctx2.item(key).is_some_and(|it| FAVS.with(|f| f.borrow().contains(&it.url))));
        sh.set_hero_title(title.into());
        sh.set_hero_logo(Image::from_rgba8(logo));
        sh.set_hero_plot(plot.into());
        sh.set_hero_meta(meta.into());
        sh.set_hero_provider(provider_display.into());
        if let Some(buf) = buf {
            sh.set_hero_underlay(Image::from_rgba8(buf.clone()));
            sh.set_hero_image(Image::from_rgba8(buf));
            sh.set_hero_poster_crop(crop_top);
            sh.set_has_hero_image(true);
            mark_hero_ready();
        }
        sh.set_hero_show(true);
        sh.set_hero_pending(false);
    });
}

/// Apply decoded hero artwork and ambient wash for a cached hero once loaded.
fn apply_hero_art(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, key: i32, a: images::Art, crop_top: bool) {
    let images::Art { fit: buf, ambient, .. } = a;
    let horizon = Horizons::new(&ambient);
    let underlay = ambient.clone();
    let ctx2 = ctx.clone();
    ui_do(w, move |ui| {
        let st = ctx2.st();
        if st.home_gen != gen || st.hero_key != Some(key) || !st.slides.is_empty() {
            return;
        }
        drop(st);
        let sh = ui.global::<Shell>();
        horizon.home(&sh);
        sh.set_hero_underlay(Image::from_rgba8(underlay));
        sh.set_hero_image(Image::from_rgba8(buf));
        sh.set_hero_poster_crop(crop_top);
        sh.set_has_hero_image(true);
        mark_hero_ready();
    });
    show_ambient(w, ambient, Some(ctx.clone()));
}

#[allow(clippy::too_many_arguments)]
fn preferred_plot<'a>(provider: &'a str, record: &'a metadata::Record) -> &'a str {
    let provider = provider.trim();
    let plot = record.plot.trim();
    if plot.is_empty() { return provider; }
    if provider.is_empty() { return plot; }
    // Some providers return English even for a Turkish listing.
    let turkish = |s: &str| s.contains(['ğ', 'Ğ', 'ı', 'İ', 'ş', 'Ş', 'ç', 'Ç'])
        || s.split_whitespace().any(|w| matches!(w, "bir" | "ve" | "ile" | "için"));
    if turkish(provider) && !turkish(plot) { return provider; }
    if record.localized_plot || turkish(plot) && !turkish(provider) { plot } else { provider }
}

fn show_hero(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, gen: u64, key: i32, it: &Item, d: &Value, p: &Prov, a: images::Art, art: HeroArt, art_url: String, headers: Vec<(String,String)>, record: metadata::Record, (logo_digest, logo): (String, slint::SharedPixelBuffer<slint::Rgba8Pixel>)) {
    let plot = preferred_plot(&s(d, "plot"), &record).to_owned();
    let mut meta = Vec::new();
    if !record.rating.is_empty() { meta.push(format!("★ {}", record.rating)); }
    else if let Some(score) = score_badge(d) { meta.push(score); }
    if let Some(y) = d["year"].as_i64().or(it.year).or((record.year > 0).then_some(record.year)) { meta.push(y.to_string()); }
    if record.genres.is_empty() {
        let k = kind_tr(&it.kind);
        if !k.is_empty() { meta.push(k.to_owned()); }
    } else { meta.extend(record.genres.into_iter().take(2)); }
    if !it.quality.is_empty() && !it.quality.starts_with('★') { meta.push(it.quality.clone()); }
    let title = Some(s(d, "name")).filter(|x| !x.is_empty()).unwrap_or(it.title.clone());
    let provider = if p.repo.is_empty() { p.name.clone() } else { format!("{} · {}", p.name, p.repo) };
    let provider_display = identity::provider_display(&provider).to_uppercase();
    let meta = meta.join(" · ");
    // A "poster" that is itself wide landscape art fills the hero like a backdrop.
    let crop_top = art == HeroArt::PosterCrop && a.fit.width() * 10 < a.fit.height() * 12;
    let cache = HeroCache {
        logo_digest,
        provider: it.provider.clone(),
        url: it.url.clone(),
        item_title: it.title.clone(),
        poster: it.poster.clone(),
        headers,
        kind: it.kind.clone(),
        year: it.year,
        title: title.clone(),
        plot: plot.clone(),
        meta: meta.clone(),
        provider_display: provider_display.clone(),
        art_url,
        art_kind: art.as_str().to_string(),
        crop_top,
    };
    let first = {
        let mut st = ctx.st();
        if st.home_gen != gen || !can_append_slide(&st.slides, key) { return; }
        let first = st.slides.is_empty();
        st.slides.push((key, cache.clone()));
        if first { st.hero_key = Some(key); }
        first
    };
    let ctx2 = ctx.clone();
    let horizon = Horizons::new(&a.ambient);
    let underlay = first.then(|| a.ambient.clone());
    if first {
        show_ambient(w, a.ambient.clone(), Some(ctx.clone()));
        let preview = a.ambient.clone();
        runtime().spawn_blocking(move || {
            if cache.safe() {
                images::save_underlay(&cache.art_url, &preview);
                write_hero_cache(&hero_cache_path(), &cache);
            }
        });
    }
    ui_do(w, move |ui| {
        if ctx2.st().home_gen != gen { return; }
        let sh = ui.global::<Shell>();
        let mut slides: Vec<_> = sh.get_hero_slides().iter().collect();
        let art = Image::from_rgba8(a.fit);
        slides.push(HeroSlide {
            key, title: title.into(), logo: Image::from_rgba8(logo),
            dark: Image::from_rgba8(horizon.0), light: Image::from_rgba8(horizon.1),
            ..Default::default()
        });
        sh.set_hero_slides(ModelRc::new(VecModel::from(slides)));
        if let Some(underlay) = underlay {
            present_slide(&ctx2, ui, 0, art, Image::from_rgba8(underlay));
        }
    });
}

fn can_append_slide(slides: &[(i32, HeroCache)], key: i32) -> bool {
    slides.len() < HERO_CANDIDATES && !slides.iter().any(|x| x.0 == key)
}

fn present_slide(ctx: &Ctx, ui: &MainWindow, index: usize, art: Image, underlay: Image) {
    let Some((key, cache)) = ctx.st().slides.get(index).cloned() else { return };
    ctx.st().hero_key = Some(key);
    let sh = ui.global::<Shell>();
    if sh.get_has_hero_image() {
        sh.set_hero_curr(sh.get_hero_image());
        sh.set_hero_curr_far(sh.get_hero_underlay());
    }
    sh.set_hero_underlay(underlay);
    sh.set_hero_image(art);
    sh.set_hero_key(key);
    sh.set_hero_index(index as i32);
    if let Some(slide) = sh.get_hero_slides().row_data(index) {
        sh.set_hero_prev_dark(sh.get_hero_dark());
        sh.set_hero_prev_light(sh.get_hero_light());
        sh.set_hero_dark(slide.dark);
        sh.set_hero_light(slide.light);
        sh.set_hero_logo(slide.logo);
    }
    sh.set_hero_title(cache.title.into());
    sh.set_hero_plot(cache.plot.into());
    sh.set_hero_provider(cache.provider_display.into());
    sh.set_hero_meta(cache.meta.into());
    sh.set_hero_poster_crop(cache.crop_top);
    sh.set_hero_fav(FAVS.with(|f| f.borrow().contains(&cache.url)));
    sh.set_hero_show(true);
    sh.set_hero_pending(false);
    sh.set_hero_busy(false);
    sh.set_hero_sequence(sh.get_hero_sequence().wrapping_add(1));
    sh.set_has_hero_image(true);
    mark_hero_ready();
}

fn select_slide(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, index: usize) {
    let (gen, request, cache) = {
        let mut st = ctx.st();
        let Some((_, cache)) = st.slides.get(index).cloned() else {
            drop(st);
            if let Some(ui) = w.upgrade() { ui.global::<Shell>().set_hero_busy(false); }
            return;
        };
        if let Some(task) = st.slide_task.take() { task.abort(); }
        st.slide_request += 1;
        (st.home_gen, st.slide_request, cache)
    };
    let owner = ctx;
    let (ctx, w) = (ctx.clone(), w.clone());
    let task = runtime().spawn(async move {
        let Some(kind) = HeroArt::from_str(&cache.art_kind) else { return };
        let result = images::load_art(cache.art_url.clone(), cache.headers.clone(), hero_width(&w).await, hero_accept(kind), true).await
            .map(|a| {
                let dark = images::ambient_tint(&a.ambient, true);
                let light = images::ambient_tint(&a.ambient, false);
                (a, dark, light)
            });
        ui_do(&w, move |ui| {
            let st = ctx.st();
            if st.home_gen != gen || st.slide_request != request { return; }
            drop(st);
            if let Ok((a, dark, light)) = result {
                ctx.st().hero_ambient = Some((a.ambient.clone(), dark, light));
                if ui.global::<Shell>().get_page() == "home" {
                    set_ambient(ui, a.ambient.clone(), dark, light);
                }
                present_slide(&ctx, ui, index, Image::from_rgba8(a.fit), Image::from_rgba8(a.ambient.clone()));
                runtime().spawn_blocking(move || {
                    if cache.safe() {
                        images::save_underlay(&cache.art_url, &a.ambient);
                        write_hero_cache(&hero_cache_path(), &cache);
                    }
                });
            } else {
                ui.global::<Shell>().set_hero_busy(false);
            }
        });
    });
    let mut st = owner.st();
    if st.home_gen == gen && st.slide_request == request {
        st.slide_task = Some(task.abort_handle());
    } else {
        task.abort();
    }
}

// ───────────────────────────── search ─────────────────────────────

type HistorySender = tokio::sync::mpsc::UnboundedSender<History>;
static HISTORY_WRITER: OnceLock<HistorySender> = OnceLock::new();

enum History {
    Flush(tokio::sync::oneshot::Sender<()>),
    Favorite(WatchlistItem, bool),
    RemoveWatched(Option<String>),
    /// Switch to this profile, after what was asked before it.
    Profile(String, Arc<AppState>, Arc<MpvState>),
    Load,
    Add(String),
    Remove(String),
    Clear,
}

fn history_worker(ctx: Arc<Ctx>, w: Weak<MainWindow>) -> tokio::sync::mpsc::UnboundedSender<History> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    runtime().spawn(async move {
        while let Some(action) = rx.recv().await {
            match action {
                History::Flush(done) => { let _ = done.send(()); continue; }
                History::Favorite(item, on) => {
                    // Serialize rapid toggles in input order, outside the UI thread.
                    let result = if on { ctx.db.set_watchlist_item(&item) }
                        else { ctx.db.remove_from_watchlist(&item.media_id) };
                    let failed = result.is_err();
                    result.log_err("update favourite");
                    let owner = ctx.clone();
                    ui_do(&w, move |ui| {
                        let sh = ui.global::<Shell>();
                        if failed { sh.set_toast("Favoriler kaydedilemedi".into()); }
                        if sh.get_page() == "library" { refresh_library(&owner, ui); }
                    });
                    continue;
                }
                History::RemoveWatched(url) => {
                    let result = match &url {
                        Some(url) => ctx.db.remove_watch_history_item(url),
                        None => ctx.db.clear_watch_history(),
                    };
                    if result.is_err() {
                        toast(&w, "İzleme geçmişi güncellenemedi");
                        continue;
                    }
                    let owner = ctx.clone();
                    ui_do(&w, move |ui| {
                        refresh_library(&owner, ui);
                        refresh_continue(&owner, &ui.as_weak());
                        if url.is_none() { ui.global::<Shell>().set_toast("İzleme geçmişi temizlendi".into()); }
                    });
                    continue;
                }
                History::Profile(id, app, mpv) => {
                    let owner = ctx.clone();
                    let read = tokio::task::spawn_blocking(move || {
                        let p = owner.db.use_profile(&id)?;
                        let likes = owner.db.get_watchlist()?.into_iter().map(|x| x.media_id).collect();
                        anyhow::Ok((p, likes))
                    });
                    let Ok(Ok((p, likes))) = read.await else {
                        toast(&w, "Profil açılamadı");
                        continue;
                    };
                    let owner = ctx.clone();
                    ui_do(&w, move |ui| profiles::entered(&owner, &app, &mpv, ui, &p, likes));
                    continue;
                }
                History::Load => {}
                History::Add(q) => {
                    if q.len() > 240 || q.contains("://") || q.contains('?') || q.to_lowercase().contains("bearer ") { continue; }
                    let item = crate::catalog::models::SearchHistoryItem {
                        id: None, key: q.to_lowercase(), search_text: q,
                        searched_at: chrono::Utc::now().timestamp_millis(), types: vec![],
                    };
                    ctx.db.add_search_history(&item).log_err("save search");
                }
                History::Remove(key) => ctx.db.remove_search_history_item(&key).log_err("remove search"),
                History::Clear => ctx.db.clear_search_history().log_err("clear searches"),
            }
            let rows = ctx.db.get_search_history(16).unwrap_or_default();
            let values = rows.into_iter().map(|r| SharedString::from(r.search_text)).collect::<Vec<_>>();
            ui_do(&w, move |ui| ui.global::<Shell>().set_recent(ModelRc::new(VecModel::from(values))));
        }
    });
    let _ = tx.send(History::Load);
    tx
}

fn local_items(st: &St, series: bool) -> Vec<Item> {
    let mut seen = HashSet::new();
    st.home_rows.iter().chain(&st.home_cached)
        .filter(|row| st.providers.iter().flatten().any(|p| p.name == row.3 && p.lang.eq_ignore_ascii_case("tr")))
        .flat_map(|row| &row.4).filter_map(|k| st.items.get(*k))
        .filter(|it| !it.poster.is_empty() && (if series { is_series(&it.kind) } else { is_film(&it.kind) })
            && seen.insert(it.title.to_lowercase()))
        .take(20).cloned().collect()
}

fn explore(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, tab: i32, local: bool, genre: i32, week: bool) {
    let kind = match tab { 1 => "series", 2 => "anime", _ => "movie" };
    let gen = {
        let mut st = ctx.st();
        if let Some(task) = st.explore_task.take() { task.abort(); }
        st.explore_gen += 1;
        st.featured_loads.clear();
        st.featured_urls.clear();
        st.explore_gen
    };
    let (owner, w) = (ctx.clone(), w.clone());
    let task = runtime().spawn(async move {
        let ctx = owner;
        let (rank, pop) = metadata::explore(kind, local, genre as usize, week).await;
        let fallback = rank.is_empty();
        let top = if fallback { &pop } else { &rank };
        let art: Vec<_> = top.iter().filter(|r| !r.backdrop.is_empty()).take(5)
            .map(|r| (r.title.clone(), (r.backdrop.clone(), r.logo.clone(), r.id.clone(), kind == "series"))).collect();
        let to_key = |r: &metadata::Record| ctx.register(Item {
            url: format!("discover:{kind}:{}", r.poster), title: r.title.clone(), poster: r.poster.clone(),
            quality: if r.rating.is_empty() { String::new() } else { format!("★ {}", r.rating) },
            year: (r.year > 0).then_some(r.year), ..Default::default()
        });
        let ranked: Vec<_> = top.iter().take(10).map(to_key).collect();
        let mut popular: Vec<_> = pop.iter().skip(if fallback { 10 } else { 0 }).map(to_key).collect();
        // Nothing is known about the age these are for.
        if local && genre == 0 && !metadata::kids::on() {
            let items = local_items(&ctx.st(), tab == 1);
            for it in items {
                if top.iter().chain(&pop).any(|r| r.title.eq_ignore_ascii_case(&it.title)) { continue; }
                popular.push(ctx.register(it));
            }
        }
        {
            let mut st = ctx.st();
            if st.explore_gen != gen { return; }
            st.explore_keys.clear();
            st.explore_keys.extend(ranked.iter().chain(&popular).copied());
            st.featured_urls = art.iter().map(|(_, url)| url.clone()).collect();
        }
        let slides: Vec<_> = art.iter().map(|(title,_)| title.clone()).collect();
        let owner = ctx.clone();
        ui_do(&w, move |ui| {
            if owner.st().explore_gen != gen { return; }
            let sh = ui.global::<Shell>();
            let repos = HashMap::new();
            sh.set_ranked(cards(&owner, &ranked, &repos));
            sh.set_popular(cards(&owner, &popular, &repos));
            sh.set_rank_fallback(fallback);
            sh.set_featured(ModelRc::new(VecModel::from(slides.into_iter().map(|title| HeroSlide {
                title: title.into(), ..Default::default()
            }).collect::<Vec<_>>())));
            sh.set_featured_revision(sh.get_featured_revision().wrapping_add(1));
            sh.set_exploring(false);
        });
    });
    ctx.st().explore_task = Some(task.abort_handle());
}

// The search banner has no autoplay. Only decode a selected slide.
fn load_featured(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, i: usize) {
    let (gen, (url, logo, id, series)) = {
        let mut st = ctx.st();
        let Some(url) = st.featured_urls.get(i).cloned() else { return };
        if !st.featured_loads.insert(i) { return; }
        (st.explore_gen, url)
    };
    let (owner, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let result = images::load(url, vec![], Kind::Fit(1280)).await;
        if owner.st().explore_gen != gen { return; }
        let target = owner.clone();
        ui_do(&w, move |ui| {
            if target.st().explore_gen != gen { return; }
            let model = ui.global::<Shell>().get_featured();
            if let (Ok(buf), Some(mut slide)) = (result, model.row_data(i)) {
                slide.thumb = Image::from_rgba8(buf);
                model.set_row_data(i, slide);
            }
        });
        let logo = if logo.is_empty() {
            metadata::cached_tm_logo(series, &id).await.unwrap_or_default()
        } else { logo };
        if owner.st().explore_gen != gen { return; }
        let brand = images::hero_logo(&logo, &[]).await;
        ui_do(&w, move |ui| {
            {
                let mut st = owner.st();
                if st.explore_gen != gen { return; }
                st.featured_loads.remove(&i);
            }
            let model = ui.global::<Shell>().get_featured();
            if let (Some((_, buf)), Some(mut slide)) = (brand, model.row_data(i)) {
                slide.logo = Image::from_rgba8(buf);
                model.set_row_data(i, slide);
            }
        });
    });
}

/// Whether the provider `name` is of the chosen kind of source: 0 all, 1 the
/// addons and TorBox (`remote::handles`), 2 the CloudStream plugins.
fn of_source(source: u8, name: &str) -> bool {
    let remote = remote::names().iter().any(|n| n == name);
    match source {
        1 => remote,
        2 => !remote,
        _ => true,
    }
}

/// Place of a provider among the pinned ones; the rest share the last place.
fn pin_rank(pins: &[String], name: &str) -> usize {
    pins.iter().position(|p| p == name).unwrap_or(usize::MAX)
}

/// Per asked provider of the current search: does the filter still show it?
fn shown_chips(ctx: &Ctx, sh: &Shell) -> Vec<bool> {
    let st = ctx.st();
    sh.get_chips().iter().map(|c| st.search_shows(&c.name)).collect()
}

/// The answers on show, by provider: the pinned ones first, then by arrival.
fn search_groups(ctx: &Ctx, sh: &Shell) -> Vec<(usize, Vec<i32>)> {
    let shown = shown_chips(ctx, sh);
    let st = ctx.st();
    let ranks: Vec<usize> = sh.get_chips().iter().map(|c| pin_rank(&st.search_pins, &c.name)).collect();
    shown_groups(&st.results, &shown, &ranks)
}

/// Answers by provider without the hidden providers: by `ranks` (one per
/// provider), those of the same rank in arrival order.
fn shown_groups(results: &[(usize, i32)], shown: &[bool], ranks: &[usize]) -> Vec<(usize, Vec<i32>)> {
    let mut groups: Vec<(usize, Vec<i32>)> = Vec::new();
    for &(pi, key) in results.iter().filter(|(pi, _)| shown.get(*pi) == Some(&true)) {
        match groups.iter_mut().find(|g| g.0 == pi) {
            Some(g) => g.1.push(key),
            None => groups.push((pi, vec![key])),
        }
    }
    groups.sort_by_key(|g| ranks.get(g.0).copied().unwrap_or(usize::MAX));
    groups
}

/// Redraw the answers already here after the filter changed, asking no one again.
fn refilter_search(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let chips = sh.get_chips();
    if chips.row_count() == 0 { return; }
    push_results(ctx, ui);
    let groups = search_groups(ctx, &sh);
    let repos = repo_map(ctx);
    let rows: Vec<CardRow> = groups.into_iter().filter_map(|(pi, keys)| Some(CardRow {
        title: chips.row_data(pi)?.name,
        items: model_rc(&card_model(ctx, &keys, &repos)),
        ..Default::default()
    })).collect();
    sh.set_groups(ModelRc::new(VecModel::from(rows)));
    let (elapsed, last_hit) = ctx.st().search_clock;
    show_search_status(ctx, ui, elapsed, last_hit);
}

/// The filter list: every provider of the chosen kind matching its search box,
/// pinned ones first, ticked unless left out, with what it answered to the
/// current search when it already did.
fn refresh_search_picks(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let mut all = ctx.providers().await;
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            let q = sh.get_search_pick_query().to_lowercase();
            let answers: HashMap<String, ProviderChip> = sh.get_chips().iter().map(|c| (c.name.to_string(), c)).collect();
            let mut st = ctx.st();
            all.retain(|p| of_source(st.search_source, &p.name));
            all.sort_by_key(|p| pin_rank(&st.search_pins, &p.name));
            st.search_known = all.iter().map(|p| p.name.clone()).collect();
            let pins: Vec<bool> = all.iter().filter(|p| pick_matches(p, &q)).map(|p| st.search_pins.contains(&p.name)).collect();
            let list: Vec<PickItem> = all.iter().filter(|p| pick_matches(p, &q)).map(|p| PickItem {
                key: p.name.clone().into(),
                name: identity::provider_display(&p.name).into(),
                sub: match answers.get(&p.name) {
                    Some(c) if c.state == 1 => format!("{} sonuç", c.count),
                    Some(c) if c.state == 2 => "yanıt vermedi".into(),
                    _ if p.repo.is_empty() => p.plugin.clone(),
                    _ => format!("{} · {}", p.plugin, p.repo),
                }.into(),
                selected: !st.search_off.contains(&p.name),
                supported: true,
            }).collect();
            let count = all.iter().filter(|p| !st.search_off.contains(&p.name)).count();
            drop(st);
            sh.set_search_pick_count(count as i32);
            sh.set_search_pick_total(all.len() as i32);
            sh.set_search_pin_count(pins.iter().filter(|p| **p).count() as i32);
            sh.set_search_pick_pins(ModelRc::new(VecModel::from(pins)));
            sh.set_search_picks(ModelRc::new(VecModel::from(list)));
        });
    });
}

fn change_search_off(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, edit: impl FnOnce(&mut HashSet<String>, &[String])) {
    let Some(ui) = w.upgrade() else { return };
    let mut off = {
        let mut st = ctx.st();
        let known = st.search_known.clone();
        edit(&mut st.search_off, &known);
        st.search_off.iter().cloned().collect::<Vec<_>>()
    };
    off.sort();
    let _ = app.with(|s, _| s.search_off = off);
    crate::bridge::persist::save_debounced(app);
    refilter_search(ctx, &ui);
    refresh_search_picks(ctx, w);
}

/// Pin a provider to the top of the answers, or let it go again.
fn toggle_search_pin(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, name: &str) {
    let Some(ui) = w.upgrade() else { return };
    let pins = {
        let mut st = ctx.st();
        toggle_key(&mut st.search_pins, name);
        st.search_pins.clone()
    };
    let _ = app.with(|s, _| s.search_pins = pins);
    crate::bridge::persist::save_debounced(app);
    refilter_search(ctx, &ui);
    refresh_search_picks(ctx, w);
}

/// Put `moved` where `dest` stands; the pins between them close the gap.
/// Pins the list does not show keep their place among the others.
fn move_pin(pins: &mut Vec<String>, moved: &str, dest: &str) -> bool {
    let at = |name: &str| pins.iter().position(|p| p == name);
    let (Some(from), Some(to)) = (at(moved), at(dest)) else { return false };
    if from == to { return false; }
    let pin = pins.remove(from);
    pins.insert(to, pin);
    true
}

/// Move a pinned provider: `from` and `to` count the pinned rows on show. The
/// answers follow the same order at once.
fn reorder_search_pin(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, from: i32, to: i32) {
    let Some(ui) = w.upgrade() else { return };
    let sh = ui.global::<Shell>();
    let mut rows: Vec<PickItem> = sh.get_search_picks().iter().collect();
    let shown = usize::try_from(sh.get_search_pin_count()).unwrap_or(0).min(rows.len());
    let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else { return };
    if from >= shown || to >= shown { return; }
    let pins = {
        let mut st = ctx.st();
        if !move_pin(&mut st.search_pins, &rows[from].key, &rows[to].key) { return; }
        st.search_pins.clone()
    };
    // The refresh below asks the engine first; the rows must not jump back.
    let row = rows.remove(from);
    rows.insert(to, row);
    sh.set_search_picks(ModelRc::new(VecModel::from(rows)));
    let _ = app.with(|s, _| s.search_pins = pins);
    crate::bridge::persist::save_debounced(app);
    refilter_search(ctx, &ui);
    refresh_search_picks(ctx, w);
}

/// Search every source, only the addons and TorBox, or only the plugins. What
/// is here already is filtered at once; only providers not asked yet are asked.
fn set_search_source(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, app: &Arc<AppState>, source: i32) {
    let Some(ui) = w.upgrade() else { return };
    let source = u8::try_from(source).ok().filter(|s| *s <= 2).unwrap_or(0);
    ctx.st().search_source = source;
    ui.global::<Shell>().set_search_source(i32::from(source));
    let _ = app.with(|s, _| s.search_source = source);
    crate::bridge::persist::save_debounced(app);
    refilter_search(ctx, &ui);
    refresh_search_picks(ctx, w);
    widen_search(ctx, w);
}

/// Runs the open search again when it has not asked one of `names` that the
/// filter shows. Answers already here are remembered, so only the new ones are
/// waited for.
fn ask_missing(ctx: &Arc<Ctx>, ui: &MainWindow, names: &[String], live: bool) {
    let sh = ui.global::<Shell>();
    let q = sh.get_query().to_string();
    if q.trim().is_empty() || sh.get_search_state() == 0 { return; }
    let Some(history) = HISTORY_WRITER.get().cloned() else { return };
    let asked: HashSet<String> = sh.get_chips().iter().map(|c| c.name.to_string()).collect();
    {
        let mut st = ctx.st();
        // It has only just started and has yet to list whom it asks.
        if asked.is_empty() && st.search_busy.is_some() { return; }
        if !names.iter().any(|n| st.search_shows(n) && !asked.contains(n)) { return; }
        st.search_busy = None;
    }
    search(ctx, &ui.as_weak(), q, live, history);
}

/// More providers are known, or shown, than when the open search began.
fn widen_search(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let names: Vec<String> = ctx.providers().await.into_iter().map(|p| p.name).collect();
        ui_do(&w, move |ui| ask_missing(&ctx, ui, &names, true));
    });
}

/// "Yalnızca": leave out everyone else; a second time brings everyone back.
/// Providers not listed (`known`) keep their state.
fn only_search_pick(off: &mut HashSet<String>, known: &[String], name: &str) {
    let others: HashSet<String> = known.iter().filter(|n| *n != name).cloned().collect();
    let was_only = !off.contains(name) && others.iter().all(|n| off.contains(n));
    off.retain(|n| !known.contains(n));
    if !was_only { off.extend(others); }
}

fn push_results(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    // The same order as the shelves.
    let keys: Vec<i32> = search_groups(ctx, &sh).into_iter().flat_map(|g| g.1).collect();
    let model = card_model(ctx, &keys, &repo_map(ctx));
    sh.set_results(model_rc(&model));
    RESULTS.with(|slot| *slot.borrow_mut() = Some(model));
}

/// What earlier searches of this session leave to the next one.
#[derive(Default)]
struct SearchMemory {
    /// (query, provider) with results, oldest first.
    answers: Vec<(String, String, std::time::Instant, Vec<Item>)>,
    /// How long a provider's last answer took, and whether it had anything.
    pace: HashMap<String, (u64, bool)>,
}

impl SearchMemory {
    fn answer(&self, q: &str, provider: &str) -> Option<Vec<Item>> {
        let q = q.to_lowercase();
        self.answers.iter().find(|a| a.0 == q && a.1 == provider && a.2.elapsed() < SEARCH_KEEP).map(|a| a.3.clone())
    }

    fn keep(&mut self, q: &str, provider: &str, ms: u64, items: &[Item]) {
        self.pace.insert(provider.to_owned(), (ms, !items.is_empty()));
        // An empty answer may be a site that was down.
        if items.is_empty() { return; }
        let q = q.to_lowercase();
        self.answers.retain(|a| (a.0 != q || a.1 != provider) && a.2.elapsed() < SEARCH_KEEP);
        if self.answers.len() >= SEARCH_KEPT { self.answers.remove(0); }
        self.answers.push((q, provider.to_owned(), std::time::Instant::now(), items.to_vec()));
    }

    /// Place in the queue: quick ones that find things, then those not heard
    /// yet, then the empty and the slow.
    fn rank(&self, provider: &str) -> (u8, u64) {
        match self.pace.get(provider) {
            Some(&(ms, true)) if ms < SEARCH_SOFT.as_millis() as u64 => (0, ms),
            None => (1, 0),
            Some(&(ms, _)) => (2, ms),
        }
    }
}

/// One provider's answer: its cards, and 1 (answered) or 2 (failed).
async fn search_one(ctx: &Arc<Ctx>, p: &Prov, q: &str, permits: &tokio::sync::Semaphore) -> (Vec<Item>, i32) {
    let queued = tokio::time::Instant::now();
    let mut permit = permits.acquire().await.ok();
    let queued_ms = queued.elapsed().as_millis() as u64;
    let called = tokio::time::Instant::now();
    let params = p.with(json!({ "query": q, "page": 1 }));
    let call = tokio::time::timeout(LIST_TIMEOUT, async {
        if remote::handles(p) {
            return remote::call(ctx, p, "search", params, None).await;
        }
        ctx.engine.call(Some(&p.path), "search", params).await
    });
    tokio::pin!(call);
    let r = tokio::select! {
        r = &mut call => r,
        _ = tokio::time::sleep(SEARCH_HOLD) => {
            permit.take();
            call.await
        }
    };
    let r = r.ok().and_then(Result::ok);
    let ms = called.elapsed().as_millis() as u64;
    let items: Vec<_> = r.as_ref().and_then(|v| v["items"].as_array()).into_iter().flatten()
        .filter_map(|x| item_of(x, &p.name)).collect();
    if !items.is_empty() { net_status::answered(); }
    tracing::info!(provider = %p.name, ms, queued_ms, items = items.len(), ok = r.is_some(), "perf: search provider");
    ctx.st().search_memory.keep(q, &p.name, ms, &items);
    (items, if r.is_some() { 1 } else { 2 })
}

impl St {
    /// The user's filter and the chosen kind of source both let it through.
    fn search_shows(&self, name: &str) -> bool {
        !self.search_off.contains(name) && of_source(self.search_source, name)
    }

    fn reset_search(&mut self, q: &str) -> u64 {
        if let Some(task) = self.search_task.take() { task.abort(); }
        self.search_busy = (!q.is_empty()).then(|| q.to_owned());
        self.search_gen += 1;
        self.results.clear();
        self.search_gen
    }

    fn accept_search(&mut self, gen: u64, pi: usize, items: Vec<Item>) -> Option<Vec<i32>> {
        if self.search_gen != gen { return None; }
        let mut keys = Vec::with_capacity(items.len());
        for item in items {
            let key = self.items.insert(item);
            self.results.push((pi, key));
            keys.push(key);
        }
        if !keys.is_empty() {
            prune_items(self, None);
        }
        Some(keys)
    }
}

/// Cards for one provider's answer: the grouped shelf, appended as well to the
/// flat list when it is showing this provider. Each view gets cards of its own:
/// `POSTER_INDEX` holds one row per slot, so a copy of the shelf's cards would
/// take every poster away from the shelf.
fn shelf_and_list(make: impl Fn() -> Rc<VecModel<MediaCard>>, list: Option<&Rc<VecModel<MediaCard>>>) -> ModelRc<MediaCard> {
    let shelf = model_rc(&make());
    if let Some(list) = list {
        let start = list.row_count();
        for item in make().iter() { list.push(item); }
        index_posters(list, start);
    }
    shelf
}

/// Status line of a search that can be shown as settled; `None` keeps it
/// loading. The time is that of the last answer which brought results, so
/// waiting for dead providers does not inflate it.
fn search_status(total: usize, pending: usize, failed: usize, elapsed: Duration, last_hit: Option<Duration>) -> Option<String> {
    if pending > 0 && (total == 0 || elapsed < SEARCH_SOFT) { return None; }
    let mut msg = format!("{total} sonuç · {:.1} sn", last_hit.unwrap_or(elapsed).as_secs_f32());
    if pending > 0 {
        msg.push_str(&format!(" · {pending} sağlayıcı hâlâ aranıyor"));
    } else if failed > 0 {
        msg.push_str(&format!(" · {failed} sağlayıcı yanıt vermedi"));
    }
    Some(msg)
}

fn show_search_status(ctx: &Ctx, ui: &MainWindow, elapsed: Duration, last_hit: Option<Duration>) {
    let sh = ui.global::<Shell>();
    let shown = shown_chips(ctx, &sh);
    let total = {
        let mut st = ctx.st();
        st.search_clock = (elapsed, last_hit);
        st.results.iter().filter(|(pi, _)| shown.get(*pi) == Some(&true)).count()
    };
    if !shown.is_empty() && !shown.contains(&true) {
        sh.set_search_state(4);
        sh.set_search_msg(SharedString::new());
        return;
    }
    let states: Vec<i32> = sh.get_chips().iter().zip(&shown).filter(|(_, s)| **s).map(|(c, _)| c.state).collect();
    let count = |state| states.iter().filter(|s| **s == state).count();
    match search_status(total, count(0), count(2), elapsed, last_hit) {
        Some(msg) => {
            sh.set_search_state(2);
            sh.set_search_msg(msg.into());
        }
        // Only a changed filter gets here from a settled state.
        None => sh.set_search_state(1),
    }
}

fn search(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, q: String, live: bool, history: tokio::sync::mpsc::UnboundedSender<History>) {
    let Some(ui) = w.upgrade() else { return };
    let sh = ui.global::<Shell>();
    let q = q.trim().to_string();
    if !live && !q.is_empty() {
        let _ = history.send(History::Add(q.clone()));
        if ctx.st().search_busy.as_ref() == Some(&q) { return; }
    }
    let gen = ctx.st().reset_search(&q);
    push_results(ctx, &ui);
    sh.set_groups(ModelRc::new(VecModel::<CardRow>::default()));
    sh.set_chips(ModelRc::default());
    sh.set_answered(0);
    sh.set_search_state(if q.is_empty() { 0 } else { 1 });
    sh.set_search_msg(SharedString::new());
    if q.is_empty() { return; }

    let (owner, w) = (ctx.clone(), w.clone());
    let task = runtime().spawn(async move {
        let ctx = owner;
        if live { tokio::time::sleep(Duration::from_millis(300)).await; }
        let started = tokio::time::Instant::now();
        let mut provs = ctx.providers().await;
        let installed = !provs.is_empty();
        {
            let st = ctx.st();
            provs.retain(|p| st.search_shows(&p.name));
        }
        let names: Vec<_> = provs.iter().map(|p| p.name.clone()).collect();
        let repos: Arc<HashMap<String, String>> = Arc::new(
            provs.iter().filter(|p| !p.repo.is_empty()).map(|p| (p.name.clone(), p.repo.clone())).collect()
        );
        let owner = ctx.clone();
        ui_do(&w, move |ui| {
            let mut st = owner.st();
            if st.search_gen != gen { return; }
            let sh = ui.global::<Shell>();
            if names.is_empty() {
                st.search_busy = None;
                sh.set_search_state(if installed { 4 } else { 3 });
                return;
            }
            drop(st);
            let chips: Vec<_> = names.into_iter().map(|n| ProviderChip { name: n.into(), count: 0, state: 0 }).collect();
            sh.set_chips(ModelRc::new(VecModel::from(chips)));
        });
        // Nothing to ask: the soft timer must not overwrite that state.
        if provs.is_empty() { return; }
        // Dropping this generation drops the JoinSet, including queued work
        // and RPC tickets. Already dispatched JVM calls may still finish.
        let mut jobs = tokio::task::JoinSet::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(SEARCH_PARALLEL));
        // `pi` is the provider's chip; the queue has its own order.
        let mut queue: Vec<_> = provs.into_iter().enumerate().collect();
        {
            let st = ctx.st();
            queue.sort_by_key(|(_, p)| (pin_rank(&st.search_pins, &p.name), st.search_memory.rank(&p.name)));
        }
        for (pi, p) in queue {
            let (ctx, permits, q) = (ctx.clone(), permits.clone(), q.clone());
            let known = ctx.st().search_memory.answer(&q, &p.name);
            jobs.spawn(async move {
                let (items, state) = match known {
                    Some(items) => (items, 1),
                    None => search_one(&ctx, &p, &q, &permits).await,
                };
                (pi, items, state)
            });
        }
        // One timer, no polling: the status settles even if nothing else answers.
        let soft = tokio::time::sleep_until(started + SEARCH_SOFT);
        tokio::pin!(soft);
        let (mut softened, mut last_hit) = (false, None);
        loop {
            let reply = tokio::select! {
                reply = jobs.join_next() => reply,
                _ = &mut soft, if !softened => {
                    softened = true;
                    let owner = ctx.clone();
                    ui_do(&w, move |ui| {
                        if owner.st().search_gen == gen { show_search_status(&owner, ui, started.elapsed(), last_hit); }
                    });
                    continue;
                }
            };
            let Some(reply) = reply else { break };
            let Ok((pi, items, state)) = reply else { continue };
            if !items.is_empty() { last_hit = Some(started.elapsed()); }
            let (owner, history, query, repos) = (ctx.clone(), history.clone(), q.clone(), repos.clone());
            ui_do(&w, move |ui| {
                let Some(keys) = owner.st().accept_search(gen, pi, items) else { return };
                let sh = ui.global::<Shell>();
                let chips = sh.get_chips();
                if let Some(mut chip) = chips.row_data(pi) {
                    chip.count = keys.len() as i32;
                    chip.state = state;
                    let shown = owner.st().search_shows(&chip.name);
                    if !keys.is_empty() && shown {
                        let order = search_groups(&owner, &sh);
                        let at = order.iter().position(|g| g.0 == pi).unwrap_or(order.len());
                        // A pinned provider can answer after others and still goes above them.
                        let at_end = at + 1 >= order.len();
                        let list = RESULTS.with(|slot| slot.borrow().clone()).filter(|_| at_end);
                        let items = shelf_and_list(|| card_model(&owner, &keys, &repos), list.as_ref());
                        let groups = sh.get_groups();
                        if let Some(rows) = groups.as_any().downcast_ref::<VecModel<CardRow>>() {
                            rows.insert(at.min(rows.row_count()), CardRow { title: chip.name.clone(), items, ..Default::default() });
                        }
                        if !at_end { push_results(&owner, ui); }
                    }
                    chips.set_row_data(pi, chip);
                }
                sh.set_answered(sh.get_answered() + 1);
                if sh.get_answered() as usize == chips.row_count() {
                    owner.st().search_busy = None;
                    if live { let _ = history.send(History::Add(query)); }
                }
                show_search_status(&owner, ui, started.elapsed(), last_hit);
            });
        }
    });
    ctx.st().search_task = Some(task.abort_handle());
}

#[cfg(test)]
#[test]
fn search_shelf_and_flat_list_both_receive_posters() {
    let item = Item { poster: "search-poster".into(), ..Default::default() };
    let list = Rc::new(VecModel::default());
    let shelf = shelf_and_list(|| Rc::new(VecModel::from(vec![card(0, &item), card(1, &item)])), Some(&list));
    let slots: HashSet<i32> = shelf.iter().chain(list.iter()).map(|c| c.poster_slot).collect();
    let (key, img) = ((item.poster.clone(), 180), Image::default());
    for &slot in &slots {
        apply_poster(&key, slot, PosterUpdate::Cached(&img));
    }
    assert!(shelf.iter().all(|c| c.pstate == 2), "shelf posters");
    assert!(list.iter().all(|c| c.pstate == 2), "flat list posters");
    assert_eq!(slots.len(), 4);
}

#[cfg(test)]
#[test]
fn search_filter_hides_providers_and_only_toggles_back() {
    let results = [(1, 10), (0, 20), (1, 11), (2, 30)];
    let none = [usize::MAX; 3];
    assert_eq!(shown_groups(&results, &[true, true, false], &none), vec![(1, vec![10, 11]), (0, vec![20])]);
    assert!(shown_groups(&results, &[false; 3], &none).is_empty());

    let known: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
    let mut off = HashSet::from(["b".to_string()]);
    only_search_pick(&mut off, &known, "b");
    assert_eq!(off, HashSet::from(["a".to_string(), "c".to_string()]));
    only_search_pick(&mut off, &known, "b");
    assert!(off.is_empty());
    // One the list does not show now keeps its state.
    off.insert("elsewhere".into());
    only_search_pick(&mut off, &known, "a");
    assert_eq!(off, HashSet::from(["b".to_string(), "c".to_string(), "elsewhere".to_string()]));
}

#[cfg(test)]
#[test]
fn pinned_providers_come_first_in_their_own_order() {
    let pins = vec!["c".to_string(), "a".to_string()];
    let ranks = ["a", "b", "c", "d"].map(|n| pin_rank(&pins, n));
    assert_eq!(ranks, [1, usize::MAX, 0, usize::MAX]);
    // Arrival: d, a, b, c.
    let results = [(3, 1), (0, 2), (1, 3), (2, 4), (0, 5)];
    let groups = shown_groups(&results, &[true; 4], &ranks);
    assert_eq!(groups, vec![(2, vec![4]), (0, vec![2, 5]), (3, vec![1]), (1, vec![3])]);
    // A hidden provider stays hidden when it is pinned.
    let groups = shown_groups(&results, &[true, true, false, true], &ranks);
    assert_eq!(groups.first().map(|g| g.0), Some(0));
}

#[cfg(test)]
#[test]
fn the_kind_of_source_leaves_the_users_filter_alone() {
    let addon = remote::names()[0].clone();
    let mut st = St { search_off: HashSet::from(["left out".to_string()]), ..Default::default() };
    let seen = |st: &St| [addon.as_str(), "plugin", "left out"].map(|n| st.search_shows(n));
    assert_eq!(seen(&st), [true, true, false]);
    st.search_source = 1;
    assert_eq!(seen(&st), [true, false, false]);
    st.search_source = 2;
    assert_eq!(seen(&st), [false, true, false]);
    st.search_source = 0;
    assert_eq!(seen(&st), [true, true, false]);
    assert_eq!(st.search_off.len(), 1);
}

#[cfg(test)]
#[test]
fn a_search_remembers_answers_and_who_is_quick() {
    let mut m = SearchMemory::default();
    let hit = [Item { title: "x".into(), ..Default::default() }];
    m.keep("Dune", "quick", 200, &hit);
    m.keep("Dune", "slower", 900, &hit);
    m.keep("Dune", "empty", 100, &[]);
    m.keep("Dune", "stuck", 20_000, &hit);
    assert_eq!(m.answer("dune", "quick").unwrap().len(), 1);
    assert!(m.answer("dune", "empty").is_none(), "an empty answer is asked again");
    assert!(m.answer("dune 2", "quick").is_none());
    let mut order = ["stuck", "empty", "new", "slower", "quick"];
    order.sort_by_key(|p| m.rank(p));
    assert_eq!(order, ["quick", "slower", "new", "empty", "stuck"]);
    for i in 0..SEARCH_KEPT + 5 { m.keep(&i.to_string(), "quick", 200, &hit); }
    assert!(m.answers.len() <= SEARCH_KEPT && m.answer("dune", "quick").is_none());
}

/// Live: every installed provider asked for one title, `TURKOSTREAM_LIVE="title|parallel"`.
#[cfg(test)]
#[test]
#[ignore = "live plugins and hosts, in an explicitly isolated verification profile"]
fn live_search_pace() {
    let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
    assert!(data.join("op1011-isolated").is_file() && app_data_dir() == data);
    let spec = std::env::var("TURKOSTREAM_LIVE").unwrap();
    let (q, parallel) = spec.split_once('|').unwrap();
    let ctx = Ctx::new().unwrap();
    runtime().block_on(async {
        let provs = ctx.providers().await;
        for round in 0..2 {
            let permits = Arc::new(tokio::sync::Semaphore::new(parallel.parse().unwrap()));
            let started = std::time::Instant::now();
            let mut queue = provs.clone();
            queue.sort_by_key(|p| ctx.st().search_memory.rank(&p.name));
            let mut jobs = tokio::task::JoinSet::new();
            for p in queue {
                let (ctx, permits, q) = (ctx.clone(), permits.clone(), if round == 0 { q.to_owned() } else { format!("{q} 2") });
                jobs.spawn(async move { let (items, _) = search_one(&ctx, &p, &q, &permits).await; (items.len(), started.elapsed().as_millis()) });
            }
            let mut hits = Vec::new();
            while let Some(r) = jobs.join_next().await { let (n, at) = r.unwrap(); if n > 0 { hits.push(at); } }
            println!("tur={round} paralel={parallel} saglayici={} sonuclu={} ilk={} yarisi={} sonuncu={} bitis={}", provs.len(), hits.len(), hits.first().unwrap_or(&0), hits.get(hits.len() / 2).unwrap_or(&0), hits.last().unwrap_or(&0), started.elapsed().as_millis());
        }
    });
}

#[cfg(test)]
#[test]
fn search_status_is_honest_about_slow_and_failed_providers() {
    let s = Duration::from_secs;
    // Before the soft deadline, and with nothing to show after it: still loading.
    assert_eq!(search_status(12, 3, 0, s(5), Some(s(2))), None);
    assert_eq!(search_status(0, 3, 1, s(9), None), None);
    assert_eq!(search_status(12, 3, 1, SEARCH_SOFT, Some(s(2))).unwrap(), "12 sonuç · 2.0 sn · 3 sağlayıcı hâlâ aranıyor");
    // Finished: the time of the last answer with results, not of the last timeout.
    assert_eq!(search_status(12, 0, 0, s(22), Some(s(4))).unwrap(), "12 sonuç · 4.0 sn");
    assert_eq!(search_status(12, 0, 2, s(30), Some(s(4))).unwrap(), "12 sonuç · 4.0 sn · 2 sağlayıcı yanıt vermedi");
    assert_eq!(search_status(0, 0, 0, s(3), None).unwrap(), "0 sonuç · 3.0 sn");
    assert_eq!(search_status(0, 0, 1, s(30), None).unwrap(), "0 sonuç · 30.0 sn · 1 sağlayıcı yanıt vermedi");
}

#[cfg(test)]
#[test]
fn cancelled_search_cannot_append_to_new_results() {
    let mut st = St::default();
    let item = |id: &str| Item { url: id.into(), ..Default::default() };
    let old = st.reset_search("old");
    assert!(st.accept_search(old, 2, vec![item("old")]).is_some());
    let new = st.reset_search("new");
    let keys = st.accept_search(new, 1, vec![item("a"), item("b")]).unwrap();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    assert!(st.accept_search(old, 0, vec![item("stale")]).is_none());
    assert_eq!(st.items.by_key.len(), 3);
    assert_eq!(st.results, [(1, keys[0]), (1, keys[1])]);
    st.reset_search("");
    assert!(st.accept_search(new, 2, vec![item("after")]).is_none());
    assert!(st.results.is_empty());
}

#[test]
fn search_batch_keeps_new_cards_when_store_is_full() {
    let mut st = St::default();
    let gen = st.reset_search("batch");
    let item = |n: usize| Item { url: n.to_string(), ..Default::default() };
    for n in 0..ITEM_CAP {
        st.lib_keys.push(st.items.insert(item(n)));
    }
    // Visible library cards and the entire incoming batch must survive pruning.
    let incoming = (ITEM_CAP..ITEM_CAP + 100).map(item).collect();
    let keys = st.accept_search(gen, 3, incoming).unwrap();
    assert_eq!(keys.len(), 100);
    assert!(keys.iter().chain(&st.lib_keys).all(|k| st.items.get(*k).is_some()));
    st.reset_search("");
    prune_items(&mut st, None);
    assert_eq!(st.items.by_key.len(), ITEM_CAP);
    assert!(st.lib_keys.iter().all(|k| st.items.get(*k).is_some()));
}

// ───────────────────────────── detail ─────────────────────────────

fn bind_episode_reveal(ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let w = ui.as_weak();
    sh.on_reveal_episode(move |row| {
        let Some(ui) = w.upgrade() else { return };
        let model = ui.global::<Shell>().get_d_episodes();
        if let Some(mut ep) = model.row_data(row as usize) {
            ep.revealed = true;
            model.set_row_data(row as usize, ep);
        }
    });
}

fn episode_art(ctx: &Arc<Ctx>, ui: &MainWindow, row: usize, rev: i32, hidden: bool) {
    let sh = ui.global::<Shell>();
    if sh.get_d_episode_rev() != rev || sh.get_page() != "detail" || ui.get_has_file() { return; }
    let model = sh.get_d_episodes();
    let Some(mut card) = model.row_data(row) else { return };
    if hidden {
        if card.veil_requested { return; }
        card.veil_requested = true;
    } else {
        if card.art_requested { return; }
        card.art_requested = true;
    }
    let (ep, title, year, ids, headers, cell, gen) = {
        let mut st = ctx.st();
        let d = &st.detail;
        let Some(ep) = d.eps.get(card.idx as usize).cloned() else { return };
        let (title, year, ids, headers) = (d.title.clone(), d.year.unwrap_or_default(), d.ids.clone(), d.item.headers.clone());
        let cell = st.still_lookup.entry(ep.season).or_default().clone();
        (ep, title, year, ids, headers, cell, st.detail_gen)
    };
    model.set_row_data(row, card);
    let (ctx, w) = (ctx.clone(), ui.as_weak());
    runtime().spawn(async move {
        let kind = if hidden { Kind::SpoilerBlur } else { Kind::Fit(780) };
        let mut art = if ep.still.is_empty() { None } else { images::load(ep.still, headers, kind).await.ok() };
        if art.is_none() && ctx.st().detail_gen == gen {
            let season = ep.season as i32;
            let record = cell.get_or_init(|| metadata::lookup(&title, i64::from(year), true,
                ids.imdb.as_deref(), ids.tmdb.as_deref(), Some(season))).await;
            if let Some(url) = record.as_ref().and_then(|r| r.still(season, ep.num as i32)) {
                art = images::load(url.to_owned(), vec![], kind).await.ok();
            }
        }
        let Some(buf) = art else { return };
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            if sh.get_d_episode_rev() != rev || ctx.st().detail_gen != gen { return; }
            let model = sh.get_d_episodes();
            if let Some(mut ep) = model.row_data(row) {
                let img = Image::from_rgba8(buf);
                if hidden {
                    ep.veil = img;
                } else {
                    ep.art = img;
                    let evict = EPISODE_ART.with(|q| {
                        let mut q = q.borrow_mut();
                        lru_touch(&mut q, &row);
                        q.push_back(row);
                        (q.len() > 36).then(|| q.pop_front()).flatten()
                    });
                    if let Some(old) = evict {
                        if let Some(mut stale) = model.row_data(old) {
                            stale.art = Image::default();
                            stale.art_requested = false;
                            model.set_row_data(old, stale);
                        }
                    }
                }
                model.set_row_data(row, ep);
            }
        });
    });
}

fn push_episodes(ui: &MainWindow, d: &Detail, current: i32) {
    let sh = ui.global::<Shell>();
    let season = d.seasons.get(d.season_idx).copied().unwrap_or(0);
    let mut v = Vec::new();
    for (i, e) in d.eps.iter().enumerate() {
        if d.series && e.season != season {
            continue;
        }
        let key = d.ep_key(i);
        let h = d.history.get(&key);
        let title = if e.name.is_empty() {
            if d.series { format!("{}. Bölüm", key.1) } else { d.title.clone() }
        } else {
            e.name.clone()
        };
        v.push(EpisodeItem {
            idx: i as i32,
            code: short_ep(d, i).into(),
            num: if d.series { key.1.to_string().into() } else { SharedString::new() },
            title: title.into(),
            desc: e.desc.clone().into(),
            meta: e.meta.clone().into(),
            watched: h.is_some_and(|h| h.0),
            progress: h.filter(|h| !h.0 && h.2 > 0).map_or(0.0, |h| (h.1 as f32 / h.2 as f32).clamp(0.0, 1.0)),
            ..Default::default()
        });
    }
    let target = main_target(d).0 as i32;
    sh.set_d_up_next(v.iter().position(|ep| ep.idx == target).unwrap_or(0) as i32);
    EPISODE_ART.with(|q| q.borrow_mut().clear());
    sh.set_d_episode_rev(sh.get_d_episode_rev().wrapping_add(1));
    sh.set_d_episodes(ModelRc::new(VecModel::from(v)));
    push_seasons(ui, d);
    sh.set_d_season(d.season_idx as i32);
    sh.set_d_current_ep(current);
}

fn season_totals(d: &Detail) -> HashMap<i64, (i32, i32)> {
    let mut counts = HashMap::with_capacity(d.seasons.len());
    for e in d.eps.iter() {
        let entry = counts.entry(e.season).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += i32::from(d.history.get(&(e.season, e.num)).is_some_and(|h| h.0));
    }
    counts
}

/// Season pills (with episode and watched counts), the provider's totals and a
/// warning for gaps in its list. Rows are updated in place when the seasons are
/// the same, so the bar keeps its scroll position and animates the selection.
fn push_seasons(ui: &MainWindow, d: &Detail) {
    let sh = ui.global::<Shell>();
    if !d.series {
        sh.set_d_seasons(ModelRc::default());
        sh.set_d_season_info(SharedString::new());
        sh.set_d_season_warn(SharedString::new());
        return;
    }
    let totals = season_totals(d);
    let items: Vec<SeasonItem> = d
        .seasons
        .iter()
        .map(|&s| {
            let (count, watched) = totals.get(&s).copied().unwrap_or_default();
            SeasonItem { label: d.season_label(s).into(), count, watched }
        })
        .collect();
    let model = sh.get_d_seasons();
    if model.row_count() == items.len() && model.iter().zip(&items).all(|(a, b)| a.label == b.label) {
        for (i, it) in items.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&it) {
                model.set_row_data(i, it);
            }
        }
    } else {
        sh.set_d_season_labels(ModelRc::new(VecModel::from(items.iter().map(|s| s.label.clone()).collect::<Vec<_>>())));
        sh.set_d_seasons(ModelRc::new(VecModel::from(items)));
    }
    let regular = d.seasons.iter().filter(|s| **s > 0).count();
    let mut info = vec![];
    if regular > 0 {
        info.push(format!("{regular} sezon"));
    }
    info.push(format!("{} bölüm", episodes::episode_count(&d.eps)));
    sh.set_d_season_info(info.join(" · ").into());
    let missing = episodes::missing_seasons(&d.seasons);
    sh.set_d_season_warn(
        if missing.is_empty() {
            String::new()
        } else {
            let list = missing.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
            format!(
                "“{}” sağlayıcısı bu dizinin {list}. sezonunu listelemedi. Bu eklentinin eksiğidir; uygulama eksik bölümleri uydurmaz. Diğer sağlayıcılarda tam liste olabilir.",
                identity::provider_display(&d.item.provider)
            )
        }
        .into(),
    );
}

/// Which episode the main button starts, and what it says: the unfinished one
/// watched last ("S2 B4'ten devam et · 18 dk kaldı"), else the one after the
/// last finished, else the first.
fn main_target(d: &Detail) -> (usize, String) {
    let fresh = || String::from("Şimdi İzle");
    if d.eps.is_empty() {
        return (0, fresh());
    }
    let latest = d.history.iter().max_by_key(|(_, h)| h.3);
    if let Some((k, h)) = latest {
        if let Some(i) = (0..d.eps.len()).find(|i| d.ep_key(*i) == *k) {
            if !h.0 && h.1 > 15_000 {
                return (i, resume_label(d.series.then(|| (d.season_mark(i), k.1)), h.1, h.2));
            }
            if h.0 {
                if let Some(n) = d.next_ep(i) {
                    return (n, fresh());
                }
            }
        }
    }
    (0, fresh())
}

/// The main button of a title left half-way. Without a known length it names
/// no time.
fn resume_label(episode: Option<(String, i64)>, position_ms: i64, duration_ms: i64) -> String {
    let mut label = match episode {
        Some((season, n)) => format!("{season} B{n}'{} devam et", from_suffix(n)),
        None => "Devam et".into(),
    };
    if duration_ms > position_ms {
        label.push_str(&format!(" · {} kaldı", fmt_left(duration_ms - position_ms)));
    }
    label
}

/// The Turkish "from" ending a number takes when read aloud: 4'ten, 6'dan.
const fn from_suffix(n: i64) -> &'static str {
    match (n, n % 100, n % 10) {
        (_, 40 | 60, _) => "tan",
        (_, 70, _) | (_, _, 3..=5) => "ten",
        (0, ..) | (_, 10 | 30 | 90, _) | (_, _, 6 | 9) => "dan",
        _ => "den",
    }
}

/// "S2 B5", or "Özel B1" for a special.
fn short_ep(d: &Detail, i: usize) -> String {
    let (s, n) = d.ep_key(i);
    if s > 0 { format!("S{s} · B{n}") } else { format!("{} B{n}", d.season_label(s)) }
}

fn history_of(ctx: &Ctx, url: &str, title: &str) -> HashMap<(i64, i64), (bool, i64, i64, i64)> {
    ctx.db
        .get_media_watch_history(url, Some(title))
        .unwrap_or_default()
        .into_iter()
        .filter(|h| h.media_id == url)
        .map(|h| {
            (
                (i64::from(h.season_num.unwrap_or(0)), i64::from(h.episode_num.unwrap_or(0))),
                (h.is_completed, h.position_ms, h.duration_ms, h.last_watched_at),
            )
        })
        .collect()
}

fn detail_display_title(name: &str, card: &str) -> String {
    let is_format = |word: &str| matches!(word.to_ascii_lowercase().as_str(), "480p" | "720p" | "1080p" | "2160p" | "4k");
    if name.contains('|') && name.split_whitespace().filter(|w| is_format(w)).take(2).count() == 2 {
        let source = if is_format(name.split_whitespace().next().unwrap_or_default()) { card } else { name };
        let clean = crate::bridge::media_id::parse_title(source).name;
        if !clean.is_empty() { return clean; }
    }
    name.to_owned()
}

// Bound the wait, not the shared image flight. Late workers can fill the
// disk cache but have no UI handle and cannot patch a presented title.
async fn within<T: Send + 'static>(ms: u64, job: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    tokio::time::timeout(Duration::from_millis(ms), job).await.ok()
}

fn usable_cover(w: u32, h: u32) -> bool {
    w >= 64 && h >= 64 && w <= h * 3 && h <= w * 4
}

async fn detail_art(url: String, headers: Vec<(String, String)>, width: u32) -> Option<images::Art> {
    if url.is_empty() { return None; }
    within(3200, async move { images::load_art(url, headers, width, usable_cover, false).await.ok() }).await.flatten()
}

/// How long a loaded detail page may stay closed for its banner and title art.
const ART_WAIT: Duration = Duration::from_millis(800);

/// A page that already has its banner from the hero opens at once, and so does
/// one opened only to start playing.
const fn art_wait(from_hero: bool, autoplay: bool) -> Duration {
    if from_hero || autoplay { Duration::ZERO } else { ART_WAIT }
}

/// Runs `art` to its end and calls `reveal` once: when the art is there, or
/// when `cap` is over, whichever comes first.
async fn reveal_within<T>(cap: Duration, art: impl std::future::Future<Output = T>, reveal: impl Fn()) -> T {
    tokio::pin!(art);
    if let Ok(done) = tokio::time::timeout(cap, &mut art).await {
        reveal();
        return done;
    }
    reveal();
    art.await
}

fn cancel_detail(ctx: &Ctx) {
    let mut st = ctx.st();
    if st.detail_task.as_ref().is_some_and(|t| !t.is_finished()) {
        st.detail_ready = None;
    }
    for task in [st.detail_task.take(), st.detail_refresh.take()] {
        if let Some(task) = task { task.abort(); }
    }
    if st.playing.is_none() {
        st.warm = None;
        if let Some(task) = st.play_task.take() { task.abort(); }
        if st.resolving {
            PREP_GEN.fetch_add(1, Ordering::SeqCst);
            st.resolving = false;
        }
        st.detail_gen += 1;
    }
}

fn year_of(it: &Item, d: &Value) -> Option<i64> {
    d.get("year").and_then(Value::as_i64).filter(|y| *y > 1800).or(it.year)
}

/// The title of a card, from what its provider answered (`load`).
fn detail_from(ctx: &Ctx, it: &Item, d: &Value) -> Detail {
    let or = |k: &str, card: &String| Some(s(d, k)).filter(|x| !x.is_empty()).unwrap_or_else(|| card.clone());
    let (title, kind) = (or("name", &it.title), or("type", &it.kind));
    let mut eps = episodes::parse(d);
    let series = !eps.is_empty() && !is_film(&kind);
    if eps.is_empty() {
        eps.push(Ep { season: 0, num: 0, name: String::new(), data: or("dataUrl", &it.url), desc: String::new(), meta: String::new(), still: String::new() });
    }
    let canon = crate::bridge::media_id::parse_title(&detail_display_title(&title, &it.title));
    Detail {
        original_title: ["originalTitle", "originalName", "original_title", "original_name"]
            .iter().map(|key| s(d, key)).find(|t| metadata::dub::valid(t)).unwrap_or_default(),
        poster: or("posterUrl", &it.poster),
        series,
        seasons: episodes::seasons(&eps),
        season_names: episodes::season_names(d),
        eps: eps.into(),
        season_idx: 0,
        history: history_of(ctx, &it.url, &title),
        ids: sync_ids(d),
        year: year_of(it, d).and_then(|y| i32::try_from(y).ok()).or(canon.year),
        anime: matches!(kind.as_str(), "Anime" | "AnimeMovie" | "OVA"),
        item: Item { kind, ..it.clone() },
        title,
        canon,
        offline: false,
        shared: None,
    }
}

fn open_detail(ctx: &Arc<Ctx>, app: &Arc<AppState>, ui: &MainWindow, key: i32, autoplay: bool) {
    let Some(it) = ctx.item(key) else { return };
    let times = pipeline::Times::detail();
    let sh = ui.global::<Shell>();
    let from = sh.get_page();
    if from != "detail" {
        sh.set_detail_from(from);
    }
    let reuse = {
        let st = ctx.st();
        st.detail.item.url == it.url && st.detail.item.provider == it.provider
            && st.detail_ready.is_some_and(|t| t.elapsed() < Duration::from_secs(120))
    };
    if reuse {
        sh.set_d_fav(FAVS.with(|f| f.borrow().contains(&it.url)));
        sh.set_page("detail".into());
        times.mark("detail_reused");
        if autoplay { sh.invoke_play_main(); }
        return;
    }
    cancel_detail(ctx);
    sh.set_d_resolving(false);
    sh.set_d_brand_pending(true);
    sh.set_d_loading(true);
    sh.set_d_dark(Image::default());
    sh.set_d_light(Image::default());
    sh.set_page("detail".into());
    sh.set_d_revision(sh.get_d_revision().wrapping_add(1));
    sh.set_d_logo(Image::default());
    sh.set_d_backdrop(Image::default());
    sh.set_d_poster(Image::default());
    sh.set_d_error(SharedString::new());
    sh.set_d_alt_query(SharedString::new());
    sh.set_d_status(SharedString::new());
    sh.set_d_title(it.title.clone().into());
    sh.set_d_plot(SharedString::new());
    sh.set_d_meta(SharedString::new());
    sh.set_d_facts(SharedString::new());
    sh.set_d_tags(SharedString::new());
    sh.set_d_score(SharedString::new());
    sh.set_d_provider(identity::provider_display(&it.provider).into());
    sh.set_d_source(if it.provider == discover::NAME { discover::first_label(ctx) } else { String::new() }.into());
    sh.set_d_sources_show(false);
    sh.set_d_sources(ModelRc::default());
    sh.set_d_plugin(SharedString::new());
    sh.set_d_repo(SharedString::new());
    sh.set_d_has_backdrop(false);
    sh.set_d_has_poster(false);
    sh.set_d_series(false);
    sh.set_d_seasons(ModelRc::default());
    sh.set_d_season(-1);
    sh.set_d_season_info(SharedString::new());
    sh.set_d_season_warn(SharedString::new());
    sh.set_d_episodes(ModelRc::default());
    sh.set_d_current_ep(-1);
    sh.set_d_fav(FAVS.with(|f| f.borrow().contains(&it.url)));
    let slot_w = sh.get_detail_poster_w();
    let pw = ((if slot_w > 0.0 { slot_w } else { 210.0 }) * ui.window().scale_factor()).ceil() as u32;
    // A shelf or grid can have a different DPI bucket from the detail artwork.
    let preview = IMGS.with(|cache| cache.borrow().0.iter()
        .filter(|((url,_),_)| url == &it.poster).max_by_key(|((_,width),_)| *width)
        .map(|(_, img)| img.clone()));
    // Continue tiles use episode stills, which do not enter the poster LRU.
    let preview = sh.get_continue_items().iter()
        .find(|card| card.key == key && card.pstate == 2)
        .map(|card| card.poster).or(preview);
    let hero = key == sh.get_hero_key() && sh.get_has_hero_image();
    if hero {
        sh.set_d_logo(sh.get_hero_logo());
        sh.set_d_backdrop(sh.get_hero_image());
        sh.set_d_has_backdrop(true);
    }
    sh.set_d_preview(if hero { sh.get_hero_image() } else { preview.clone().unwrap_or_default() });
    if let Some(img) = preview {
        sh.set_d_poster(img);
        sh.set_d_has_poster(true);
    }
    let gen = {
        let mut st = ctx.st();
        st.detail_gen += 1;
        st.detail_ready = None;
        st.still_lookup.clear();
        st.detail = Detail { item: it.clone(), ..Default::default() };
        st.detail_gen
    };
    let win_w = ui.window().size().width;
    let w = ui.as_weak();
    let (ctx, app) = (ctx.clone(), app.clone());
    let task_owner = ctx.clone();
    let (owner, window) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        ui_do(&window, move |ui| {
            let sh = ui.global::<Shell>();
            if owner.st().detail_gen == gen && sh.get_d_loading() && sh.get_page() == "detail" {
                cancel_detail(&owner);
                sh.set_d_brand_pending(false);
                sh.set_d_error("İçerik zamanında yüklenemedi.".into());
                sh.set_d_loading(false);
            }
        });
    });
    let task = runtime().spawn(async move {
        // A failure only reaches the screen if this is still the detail being
        // shown; a late error from an abandoned request must not overwrite it.
        let fail = |m: String, alt: String| {
            let ctx2 = ctx.clone();
            ui_do(&w, move |ui| {
                if ctx2.st().detail_gen != gen {
                    return;
                }
                let sh = ui.global::<Shell>();
                sh.set_d_brand_pending(false);
                sh.set_d_loading(false);
                sh.set_d_error(m.into());
                sh.set_d_alt_query(alt.into());
            });
        };
        let t0 = std::time::Instant::now();
        let cached = async {
            if let Some(value) = ctx.detail_cached(&it.provider, &it.url) { return (Some(value), false); }
            let (pn, u) = (it.provider.clone(), it.url.clone());
            let disk = tokio::task::spawn_blocking(move || detail_cache::get(&detail_cache::dir(), &pn, &u, home_cache::now_secs())).await.ok().flatten();
            (disk, true)
        };
        let (provider, (cached_answer, disk)) = tokio::join!(ctx.prov(&it.provider), cached);
        let Some(p) = provider else {
            return fail("Sağlayıcı artık yüklü değil.".into(), String::new());
        };
        if ctx.st().detail_gen != gen { return; }
        let cached_answer = cached_answer.filter(|d| crate::bridge::detail_check::detail_matches(&it.url, &it.title, &s(d, "url"), &s(d, "name")));
        let from_disk = cached_answer.as_ref().filter(|_| disk).map(detail_cache::episodes_sig);
        let hit = cached_answer.is_some();
        let d = match cached_answer {
            Some(d) => d,
            None => match pipeline::detail(&ctx, &p, &it.url).await {
                Ok(d) => d,
                Err(e) => return fail(format!("İçerik yüklenemedi: {e}"), String::new()),
            },
        };
        tracing::info!(provider = %p.name, cache = hit, disk = from_disk.is_some(), ms = t0.elapsed().as_millis() as u64, "perf: detail load");
        if ctx.st().detail_gen != gen {
            return;
        }
        if !hit {
            if !crate::bridge::detail_check::detail_matches(&it.url, &it.title, &s(&d, "url"), &s(&d, "name")) {
                tracing::warn!(provider = %p.name, "detail: provider answered for a different title");
                return fail(
                    format!(
                        "“{}” sağlayıcısı “{}” yerine “{}” içeriğini döndürdü; yanlış içerik göstermemek için açılmadı. Aynı yapımı başka bir sağlayıcıda arayabilirsiniz.",
                        p.name,
                        it.title,
                        s(&d, "name")
                    ),
                    it.title.clone(),
                );
            }
            ctx.detail_store(&p.name, &it.url, &d);
            disk_store(&p.name, &it.url, &d);
        }
        if from_disk.is_some() { ctx.detail_store(&p.name, &it.url, &d); }
        let mut det = detail_from(&ctx, &it, &d);
        let (poster, series) = (det.poster.clone(), det.series);
        let backdrop = s(&d, "backgroundPosterUrl");
        let mut meta = Vec::new();
        let year = year_of(&it, &d);
        if let Some(y) = year {
            meta.push(y.to_string());
        }
        // One line under the title; what is left over goes to "Ayrıntılar".
        let mut facts = Vec::new();
        if !kind_tr(&det.item.kind).is_empty() {
            facts.push(kind_tr(&det.item.kind).to_string());
        }
        let length = d.get("duration").and_then(Value::as_i64).filter(|m| *m > 0)
            .map(|m| if m >= 60 { format!("{} sa {} dk", m / 60, m % 60) } else { format!("{m} dk") });
        if series {
            let seasons = det.seasons.iter().filter(|s| **s > 0).count();
            if seasons > 0 { meta.push(format!("{seasons} Sezon")); }
            facts.extend(length);
        } else {
            meta.extend(length);
        }
        // The rating has its own place.
        if !it.quality.is_empty() && !it.quality.starts_with('★') { meta.push(it.quality.clone()); }
        if names_turkish_dub(&it.title) || names_turkish_dub(&s(&d, "name")) { meta.push("TR Dublaj".into()); }
        let cr = s(&d, "contentRating");
        if !cr.is_empty() {
            facts.push(cr);
        }
        match s(&d, "showStatus").as_str() {
            "Ongoing" => facts.push("Devam ediyor".into()),
            "Completed" => facts.push("Tamamlandı".into()),
            _ => {}
        }
        let score = d.get("score").and_then(Value::as_f64).filter(|v| *v > 0.0).map(|v| {
            let v = if v > 10.0 && v <= 100.0 { v / 10.0 } else { v };
            if v <= 10.0 { format!("{v:.1}") } else { String::new() }
        });
        let tags: Vec<String> = d
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).take(6).collect())
            .unwrap_or_default();

        tracing::info!(
            provider = %p.name,
            episodes = det.eps.len(),
            seasons = ?det.seasons,
            missing = ?episodes::missing_seasons(&det.seasons),
            "detail: episode list"
        );
        let display = detail_display_title(&det.title, &it.title);
        tracing::info!(provider = %p.name, season = ?det.canon.season, year = ?det.canon.year, "detail: identity");
        let (target, label) = main_target(&det);
        if det.series {
            let s = det.eps[target].season;
            det.season_idx = det.seasons.iter().position(|x| *x == s).unwrap_or(0);
        }
        {
            let mut st = ctx.st();
            if st.detail_gen != gen {
                return;
            }
            st.detail = det.clone();
        }
        if det.eps.get(target).is_some() { warm_names(query_for(&det, target)); }
        let plot = s(&d, "plot");
        let (pname, pplugin, prepo) = (p.name.clone(), p.plugin.clone(), p.repo.clone());
        let lookup_season = series.then(|| det.eps[target].season);
        let source = if pname == discover::NAME { Some(discover::label(&ctx, &det).await) } else { None };
        let (owner, name) = (ctx.clone(), display.clone());
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            if owner.st().detail_gen != gen || sh.get_page() != "detail" { return; }
            sh.set_d_title(name.into());
            sh.set_d_plot(plot.into());
            sh.set_d_meta(meta.join(" · ").into());
            sh.set_d_facts(facts.join(" · ").into());
            sh.set_d_tags(tags.join(" · ").into());
            sh.set_d_score(score.unwrap_or_default().into());
            sh.set_d_provider(identity::provider_display(&pname).into());
            if let Some(source) = source { sh.set_d_source(source.into()); }
            sh.set_d_plugin(pplugin.into());
            sh.set_d_repo(prepo.into());
            sh.set_d_series(det.series);
            sh.set_d_play_label(label.into());
            push_episodes(ui, &det, -1);
            owner.st().detail_ready = Some(std::time::Instant::now());
            times.mark("detail_ready");
            if autoplay { sh.invoke_play_main(); }
        });
        if let Some(old) = from_disk { refresh_detail(&ctx, &app, &w, &p, &it, key, gen, old); }
        let headers = it.headers.clone();
        let plugin_logo = s(&d, "logoUrl");

        let cell = {
            let mut st = ctx.st();
            if st.detail_gen != gen { return; }
            lookup_season.map(|season| st.still_lookup.entry(season).or_default().clone()).unwrap_or_default()
        };
        let ids = sync_ids(&d);
        // A provider can put only the release formats in the name field.
        // Keep the raw history/episode identity, but present the card title.
        let title = display;
        let lookup = within(2600, async move {
            cell.get_or_init(|| metadata::lookup(&title, year.unwrap_or_default(), series,
                ids.imdb.as_deref(), ids.tmdb.as_deref(), lookup_season.map(|s| s as i32))).await.clone()
        });
        let bw = win_w.clamp(1280, 2560);
        let intent = PREP_GEN.load(Ordering::SeqCst);
        let prime = async {
            if autoplay { return; }
            tokio::time::sleep(Duration::from_millis(450)).await;
            if PREP_GEN.load(Ordering::SeqCst) == intent {
                let Some(flight) = pipeline::warm(&ctx, &p, gen, target, false) else { return };
                source_choice::warm(&app, &ctx, gen, target, &flight).await;
            }
        };
        let brand = async {
            let r = lookup.await.flatten().unwrap_or_default();
            let plot = preferred_plot(&s(&d, "plot"), &r).to_owned();
            let target = ctx.clone();
            ui_do(&w, move |ui| {
                if target.st().detail_gen == gen && ui.global::<Shell>().get_page() == "detail" {
                    ui.global::<Shell>().set_d_plot(plot.into());
                }
            });
            let logo_url = r.logo.clone();
            let logo = within(2400, async move {
                for (url, hd) in [(logo_url, vec![]), (plugin_logo, headers.clone())] {
                    if url.is_empty() { continue; }
                    if let Some((_, buf)) = images::hero_logo(&url, &hd).await { return Some(buf); }
                }
                None
            }).await.flatten();
            let owner = ctx.clone();
            ui_do(&w, move |ui| {
                if owner.st().detail_gen != gen { return; }
                let sh = ui.global::<Shell>();
                if let Some(buf) = logo { sh.set_d_logo(Image::from_rgba8(buf)); }
                sh.set_d_brand_pending(false);
            });
            r
        };
        let poster_url = poster.clone();
        // The banner is handed over as soon as it is decoded, so a page opened
        // by the time limit has it even when the logo is still on its way.
        let show_banner = &|a: images::Art| {
            let Horizons(dark, light) = Horizons::new(&a.ambient);
            let owner = ctx.clone();
            ui_do(&w, move |ui| {
                if owner.st().detail_gen != gen { return; }
                let sh = ui.global::<Shell>();
                sh.set_d_backdrop(Image::from_rgba8(a.fit));
                sh.set_d_has_backdrop(true);
                sh.set_d_dark(Image::from_rgba8(dark));
                sh.set_d_light(Image::from_rgba8(light));
            });
        };
        let banner_from = |url: String, headers: Vec<(String, String)>| async move {
            let art = detail_art(url, headers, bw).await;
            let found = art.is_some();
            if let Some(a) = art { show_banner(a); }
            found
        };
        let art = async {
            let (r, primary, cover) = tokio::join!(brand, banner_from(backdrop, it.headers.clone()), detail_art(poster, it.headers.clone(), pw));
            if ctx.st().detail_gen != gen { return; }
            let (banner, poster) = tokio::join!(
                async { primary || banner_from(r.backdrop.clone(), vec![]).await },
                async {
                    if cover.as_ref().is_some_and(|a| a.width >= pw.min(240)) || r.poster.is_empty() || r.poster == poster_url {
                        return cover;
                    }
                    let alt = detail_art(r.poster.clone(), vec![], pw).await;
                    if alt.as_ref().map(|a| a.width) > cover.as_ref().map(|a| a.width) { alt } else { cover }
                }
            );
            let horizon = poster.as_ref().filter(|_| !banner).map(|a| Horizons::new(&a.ambient));
            // One event-loop transaction owns the remaining visible fields.
            let detail_ctx = ctx.clone();
            ui_do(&w, move |ui| {
                if detail_ctx.st().detail_gen != gen || ui.global::<Shell>().get_page() != "detail" {
                    return;
                }
                let sh = ui.global::<Shell>();
                if sh.get_d_score().is_empty() { sh.set_d_score(r.rating.into()); }
                if sh.get_d_tags().is_empty() { sh.set_d_tags(r.genres.join(" · ").into()); }
                if let Some(a) = poster {
                    sh.set_d_poster(Image::from_rgba8(a.fit));
                    sh.set_d_has_poster(true);
                }
                if let Some(Horizons(dark, light)) = horizon {
                    sh.set_d_dark(Image::from_rgba8(dark));
                    sh.set_d_light(Image::from_rgba8(light));
                }
            });
        };
        let reveal = || {
            let owner = ctx.clone();
            ui_do(&w, move |ui| {
                let sh = ui.global::<Shell>();
                if owner.st().detail_gen != gen || !sh.get_d_loading() { return; }
                sh.set_d_loading(false);
                times.mark("detail_shown");
            });
        };
        // Preparing the stream runs beside the art and never holds it back.
        tokio::join!(reveal_within(art_wait(hero, autoplay), art, reveal), prime);
    });
    task_owner.st().detail_task = Some(task.abort_handle());
}

fn disk_store(provider: &str, url: &str, d: &Value) {
    let (pn, u, d) = (provider.to_owned(), url.to_owned(), d.clone());
    runtime().spawn_blocking(move || {
        if !detail_cache::put(&detail_cache::dir(), &pn, &u, &d, home_cache::now_secs()) {
            tracing::debug!(provider = %pn, "detail cache: answer not kept (size or credentials)");
        }
    });
}

/// A detail shown from disk is loaded again behind it. The caches take the
/// fresh answer; the page is rebuilt only when its episode list changed and
/// the person is still on it with nothing starting or playing.
fn refresh_detail(ctx: &Arc<Ctx>, app: &Arc<AppState>, w: &slint::Weak<MainWindow>, p: &Prov, it: &Item, key: i32, gen: u64, old: (usize, String)) {
    let owner = ctx.clone();
    let (ctx, app, w, p, it) = (ctx.clone(), app.clone(), w.clone(), p.clone(), it.clone());
    let task = runtime().spawn(async move {
        let t = std::time::Instant::now();
        let Ok(d) = pipeline::detail(&ctx, &p, &it.url).await else { return };
        if !crate::bridge::detail_check::detail_matches(&it.url, &it.title, &s(&d, "url"), &s(&d, "name")) {
            return;
        }
        ctx.detail_store(&p.name, &it.url, &d);
        disk_store(&p.name, &it.url, &d);
        let changed = detail_cache::episodes_sig(&d) != old;
        tracing::info!(provider = %p.name, changed, ms = t.elapsed().as_millis() as u64, "detail cache: refreshed");
        if !changed {
            return;
        }
        let ctx2 = ctx.clone();
        ui_do(&w, move |ui| {
            let idle = {
                let st = ctx2.st();
                st.detail_gen == gen && st.playing.is_none() && !st.resolving
            };
            if idle && ui.global::<Shell>().get_page() == "detail" {
                ctx2.st().detail_ready = None;
                open_detail(&ctx2, &app, ui, key, false);
            }
        });
    });
    owner.st().detail_refresh = Some(task.abort_handle());
}

fn pick_season(ctx: &Arc<Ctx>, ui: &MainWindow, i: i32) {
    let d = {
        let mut st = ctx.st();
        let next = (i.max(0) as usize).min(st.detail.seasons.len().saturating_sub(1));
        if next == st.detail.season_idx { return; }
        st.detail.season_idx = next;
        st.detail.clone()
    };
    let cur = ui.global::<Shell>().get_d_current_ep();
    push_episodes(ui, &d, cur);
}

fn watch_item(it: &Item, title: &str, poster: &str) -> WatchlistItem {
    WatchlistItem {
        id: None,
        media_id: it.url.clone(),
        provider_id: it.provider.clone(),
        title: if title.is_empty() { it.title.clone() } else { title.to_string() },
        poster_url: Some(if poster.is_empty() { it.poster.clone() } else { poster.to_string() }).filter(|p| !p.is_empty() && !home_cache::sensitive(p)),
        tv_type: it.kind.clone(),
        status: "plan_to_watch".into(),
        score: None,
        added_at: chrono::Utc::now().timestamp(),
    }
}

/// Add the title to / remove it from the favourites, and make every place that
/// shows it agree at once: all cards, the detail page, and the library lists.
fn flip_fav(ctx: &Arc<Ctx>, ui: &MainWindow, item: WatchlistItem, history: &HistorySender) {
    let sh = ui.global::<Shell>();
    let url = item.media_id.clone();
    let on = !FAVS.with(|f| f.borrow().contains(&url));
    if history.send(History::Favorite(item, on)).is_err() { return; }
    if on {
        FAVS.with(|f| f.borrow_mut().insert(url.clone()));
    } else {
        FAVS.with(|f| f.borrow_mut().remove(&url));
    }
    {
        let st = ctx.st();
        let keys: HashSet<_> = st.items.by_key.iter().filter_map(|(k, it)| (it.url == url).then_some(*k)).collect();
        let hero = keys.contains(&sh.get_hero_key());
        let detail = st.detail.item.url == url;
        drop(st);
        let rows: Vec<_> = POSTER_INDEX.with(|idx| idx.borrow().values()
            .filter(|(_, _, key)| keys.contains(key)).cloned().collect());
        for (weak, i, key) in rows {
            let Some(m) = weak.upgrade() else { continue };
            let Some(mut c) = m.row_data(i) else { continue };
            if c.key == key && c.fav != on {
                c.fav = on;
                m.set_row_data(i, c);
            }
        }
        if hero { sh.set_hero_fav(on); }
        if detail { sh.set_d_fav(on); }
    }
    sh.set_toast(if on { "Favorilere eklendi" } else { "Favorilerden çıkarıldı" }.into());
}

fn toggle_fav(ctx: &Arc<Ctx>, ui: &MainWindow, history: &HistorySender) {
    let item = {
        let st = ctx.st();
        let d = &st.detail;
        if d.item.url.is_empty() { return; }
        watch_item(&d.item, &d.title, &d.poster)
    };
    flip_fav(ctx, ui, item, history);
}

fn toggle_fav_card(ctx: &Arc<Ctx>, ui: &MainWindow, key: i32, history: &HistorySender) {
    if let Some(it) = ctx.item(key) {
        if !it.url.is_empty() {
            flip_fav(ctx, ui, watch_item(&it, "", ""), history);
        }
    }
}

// ───────────────────────────── playback ─────────────────────────────

fn has_drm(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Number(_) => true,
    }
}

fn http_url_ok(u: &str) -> bool {
    let u = u.trim();
    let rest = if u.len() >= 8 && u[..8].eq_ignore_ascii_case("https://") {
        &u[8..]
    } else if u.len() >= 7 && u[..7].eq_ignore_ascii_case("http://") {
        &u[7..]
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !u.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn link_ok(l: &Value) -> bool {
    l.get("drm").is_none_or(|v| !has_drm(v))
        && !l.get("type").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("torrent") || t.eq_ignore_ascii_case("magnet"))
        && (sources::is_lazy(l) || l.get("url").and_then(Value::as_str).is_some_and(http_url_ok))
}

/// Stream for one link. Subtitles are not passed here: they are fetched with
/// their own headers and added with their language once the file is loaded
/// (see `begin_subs`).
/// `syncIds` of a `load` answer: values may be strings or numbers.
fn sync_ids(d: &Value) -> crate::services::smartskip::online::Ids {
    let get = |k: &str| {
        d.get("syncIds").and_then(|m| m.get(k)).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    };
    crate::services::smartskip::online::Ids { imdb: get("imdb"), tmdb: get("tmdb"), tvdb: get("tvdb"), mal: get("mal"), anilist: get("anilist") }.sanitized()
}

/// What SmartSkip needs to know about the episode about to play.
fn skip_ctx(d: &Detail, idx: usize, url: &str) -> crate::bridge::smartskip::CatalogCtx {
    let idx = idx.min(d.eps.len().saturating_sub(1));
    let id = d.identity(idx);
    let (season, ep) = (id.season.unwrap_or(0), id.episode.unwrap_or(0));
    let next = d.next_ep(idx);
    crate::bridge::smartskip::CatalogCtx {
        url: url.to_owned(),
        content: format!("cat|{}|{}|{season}x{ep}", d.item.provider, d.item.url),
        ids: d.ids.clone(),
        title: id.title,
        year: id.year,
        series: d.series,
        season: if d.series { u32::try_from(season).ok().filter(|s| *s > 0) } else { None },
        episode: if d.series { u32::try_from(ep).ok().filter(|e| *e > 0) } else { None },
        anime: d.anime,
        first_of_season: d.series && d.eps.get(idx).is_some_and(|cur| d.eps.iter().position(|e| e.season == cur.season) == Some(idx)),
        next_still: next.and_then(|n| d.eps.get(n)).map(|e| e.still.clone()).unwrap_or_default(),
        next_headers: d.item.headers.clone(),
    }
}

/// A link's url as mpv is given it (and reports it back as `path`): trimmed,
/// HTTP(S) scheme lowercased, raw spaces and the like escaped, see
/// `stream_caps::normalize_url`.
fn link_url(l: &Value) -> String {
    let raw = s(l, "url");
    let u = raw.trim();
    // A finished download: mpv is given, and reports, the path as it is.
    if !u.contains("://") && Path::new(u).is_absolute() { return u.to_owned(); }
    let norm_scheme: std::borrow::Cow<'_, str> = if u.len() >= 8 && u[..8].eq_ignore_ascii_case("https://") {
        if u.starts_with("https://") { u.into() } else { format!("https://{}", &u[8..]).into() }
    } else if u.len() >= 7 && u[..7].eq_ignore_ascii_case("http://") {
        if u.starts_with("http://") { u.into() } else { format!("http://{}", &u[7..]).into() }
    } else {
        u.into()
    };
    crate::services::stream_caps::normalize_url(&norm_scheme).into_owned()
}

/// Audio Fusion: the playing episode's other links, only while `url` is the
/// current one. Each keeps its own HTTP context.
pub(crate) fn fusion_links(url: &str) -> Vec<crate::bridge::fusion::LinkInfo> {
    let Some(ctx) = CTX.get() else { return Vec::new() };
    let st = ctx.st();
    let Some(p) = st.playing.as_ref().filter(|p| p.url == url) else { return Vec::new() };
    let ranged = p.ranged();
    p.links
        .iter()
        .enumerate()
        // A lazy link has no address until it plays.
        .filter(|(i, l)| *i != p.current && http_url_ok(&link_url(l)))
        .filter_map(|(i, l)| {
            let ctx = candidate_ctx(l)?;
            let manual = p.labels.get(i).cloned().flatten().filter(|(_, m)| *m).map(|(t, _)| t);
            Some(crate::bridge::fusion::LinkInfo {
                index: i,
                ctx,
                title: sources::title_of(l),
                label: sources::fusion_label_for(l, manual.as_deref(), Some(&st.detail.item.provider)),
                failed: p.failed.get(i).copied().unwrap_or(false),
                seek_ok: ranged.get(i).copied().flatten(),
            })
        })
        .collect()
}

/// A link's full HTTP context as an Audio Fusion candidate, or `None` when a
/// header it declares cannot be carried (its required context cannot be
/// given: it is never analysed).
fn candidate_ctx(l: &Value) -> Option<crate::services::fusion::HttpCtx> {
    // A header with no value (`null`, a list, an object) carries nothing to
    // send: it is skipped with a warning, not a reason to drop the link.
    let map = l.get("headers").and_then(Value::as_object).map(|m| {
        let (keep, skip): (serde_json::Map<String, Value>, serde_json::Map<String, Value>) =
            m.iter().map(|(k, v)| (k.clone(), v.clone())).partition(|(_, v)| matches!(v, Value::String(_) | Value::Number(_) | Value::Bool(_)));
        if !skip.is_empty() {
            tracing::warn!(names = ?skip.keys().collect::<Vec<_>>(), host = %crate::services::stream_caps::host_of(&s(l, "url")), "fusion: link headers without a value skipped");
        }
        keep
    });
    let h = crate::services::stream_caps::link_headers(map.as_ref(), &s(l, "referer"));
    if !h.rejected.is_empty() {
        tracing::info!(names = ?h.rejected, host = %crate::services::stream_caps::host_of(&s(l, "url")), "fusion: link with headers HTTP cannot carry left out");
        return None;
    }
    Some(crate::services::fusion::HttpCtx::from_lines(&link_url(l), &h.lines, h.referer.as_deref()))
}

/// Audio Fusion, other plugins: the work and episode that is playing.
#[derive(Clone, Debug)]
pub(crate) struct DubQuery {
    provider: String,
    title: String,
    /// The plugin's own title when it differs from the resolved one (often
    /// the local, e.g. Turkish, name): searched too.
    alts: Vec<String>,
    year: Option<i32>,
    series: bool,
    anime: bool,
    season: i64,
    episode: i64,
    ids: crate::services::smartskip::online::Ids,
}

/// One Turkish-dub hinted stream another plugin has for the same episode.
#[derive(Clone)]
pub(crate) struct DubLink {
    pub provider: String,
    pub title: String,
    pub ctx: crate::services::fusion::HttpCtx,
    pub label: Option<String>,
    /// A separate audio track (`audioTracks`), not a whole video.
    pub track: bool,
}

impl DubLink {
    pub fn lang(&self) -> crate::services::fusion::Lang {
        self.label.as_deref().map_or(crate::services::fusion::Lang::Unknown, |l| crate::services::fusion::Lang::of("", l))
    }

    /// `fusion::tier`: the order streams are sent and analysed in.
    pub fn tier(&self) -> u8 {
        crate::services::fusion::tier(&self.lang(), self.track)
    }
}

/// Provider performance memory for cross-plugin dub discovery. Kept across
/// sessions in `dub_perf.json`: provider names and numbers only (no URL,
/// title, header or token ever reaches it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct DubProvPerf {
    verified_wins: u32,
    dub_hits: u32,
    timeouts: u8,
    last_ms: Option<u64>,
    /// Verified dubs that played within `FAST_LOCK_MS` of the search start.
    fast_locks: u32,
    /// Running average (EMA) of the time to a verified dub.
    avg_lock_ms: Option<u64>,
    /// Consecutive candidates that did not verify (reset by a success).
    failures: u8,
    #[serde(skip)]
    retry_after: Option<std::time::Instant>,
}

const DUB_PERF_MAX: usize = 128;
const FAST_LOCK_MS: u64 = 15_000;
/// Consecutive failures that move a provider behind the others.
const DUB_FAIL_DEMOTE: u8 = 3;
static DUB_PERF: OnceLock<Mutex<HashMap<String, DubProvPerf>>> = OnceLock::new();

fn dub_perf_path() -> std::path::PathBuf {
    crate::brand::data_dir().join("dub_perf.json")
}

/// A provider name fit to persist: a plain name, never a URL or a query.
fn perf_name_ok(name: &str) -> bool {
    !name.is_empty() && name.len() <= 80 && !name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '=' | '&' | '@'))
}

fn load_dub_perf(path: &std::path::Path) -> HashMap<String, DubProvPerf> {
    let Ok(text) = std::fs::read_to_string(path) else { return HashMap::new() };
    let Ok(m) = serde_json::from_str::<HashMap<String, DubProvPerf>>(&text) else {
        tracing::info!("dub_perf.json unreadable, starting empty");
        return HashMap::new();
    };
    merge_perf_case(m.into_iter().filter(|(k, _)| perf_name_ok(k)))
}

/// One entry per provider regardless of case ("DiziLife" / "Dizilife" are
/// one site's plugin under two spellings): the evidence of both is summed,
/// the first spelling (sorted) is kept.
fn merge_perf_case(entries: impl Iterator<Item = (String, DubProvPerf)>) -> HashMap<String, DubProvPerf> {
    let mut sorted: Vec<(String, DubProvPerf)> = entries.collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out: HashMap<String, DubProvPerf> = HashMap::new();
    for (k, v) in sorted {
        if let Some(key) = out.keys().find(|e| e.eq_ignore_ascii_case(&k)).cloned() {
            let e = out.get_mut(&key).expect("present");
            e.verified_wins = e.verified_wins.saturating_add(v.verified_wins);
            e.dub_hits = e.dub_hits.saturating_add(v.dub_hits);
            e.timeouts = e.timeouts.saturating_add(v.timeouts);
            e.fast_locks = e.fast_locks.saturating_add(v.fast_locks);
            e.failures = e.failures.saturating_add(v.failures);
            e.last_ms = e.last_ms.into_iter().chain(v.last_ms).min();
            e.avg_lock_ms = e.avg_lock_ms.into_iter().chain(v.avg_lock_ms).max();
        } else if out.len() < DUB_PERF_MAX {
            out.insert(k, v);
        }
    }
    out
}

/// The stored key of `provider`, ignoring case.
fn perf_key<'a>(m: &'a HashMap<String, DubProvPerf>, provider: &str) -> Option<&'a String> {
    if let Some((k, _)) = m.get_key_value(provider) { return Some(k); }
    m.keys().find(|k| k.eq_ignore_ascii_case(provider))
}

fn perf_of(m: &HashMap<String, DubProvPerf>, provider: &str) -> Option<DubProvPerf> {
    perf_key(m, provider).and_then(|k| m.get(k)).copied()
}

/// Atomic write (temp file, then rename) of names and numbers only.
fn save_dub_perf(path: &std::path::Path, m: &HashMap<String, DubProvPerf>) -> std::io::Result<()> {
    let clean: std::collections::BTreeMap<&str, &DubProvPerf> = m.iter().filter(|(k, _)| perf_name_ok(k)).map(|(k, v)| (k.as_str(), v)).take(DUB_PERF_MAX).collect();
    let text = serde_json::to_string(&clean).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn dub_perf() -> &'static Mutex<HashMap<String, DubProvPerf>> {
    // Tests never touch the user's data folder.
    DUB_PERF.get_or_init(|| Mutex::new(if cfg!(test) { HashMap::new() } else { load_dub_perf(&dub_perf_path()) }))
}

// Provider jobs finish concurrently. Serialize writes to the same temporary
// file and coalesce updates before taking a snapshot on a blocking worker.
static DUB_WRITE_PENDING: AtomicBool = AtomicBool::new(false);
static DUB_WRITE: Mutex<()> = Mutex::new(());

fn flush_dub_perf() {
    let _writer = DUB_WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    DUB_WRITE_PENDING.store(false, Ordering::Release);
    let Ok(snapshot) = dub_perf().lock().map(|m| m.clone()) else { return };
    if let Err(e) = save_dub_perf(&dub_perf_path(), &snapshot) {
        tracing::info!(error = %e, "dub_perf.json not written");
    }
}

/// Updates `provider`'s entry and stores the table (not in tests).
fn update_dub_perf(provider: &str, f: impl FnOnce(&mut DubProvPerf)) {
    if !perf_name_ok(provider) {
        return;
    }
    {
        let Ok(mut m) = dub_perf().lock() else { return };
        let key = perf_key(&m, provider).cloned().unwrap_or_else(|| provider.to_owned());
        if m.len() >= DUB_PERF_MAX && !m.contains_key(&key) {
            // Drop the entry with the least evidence, not the whole table.
            if let Some(k) = m.iter().min_by_key(|(_, v)| (v.fast_locks, v.verified_wins, v.dub_hits)).map(|(k, _)| k.clone()) {
                m.remove(&k);
            }
        }
        let before = m.get(&key).copied();
        let e = m.entry(key).or_default();
        f(e);
        if before == Some(*e) {
            return;
        }
    }
    if cfg!(not(test)) && !DUB_WRITE_PENDING.swap(true, Ordering::AcqRel) {
        runtime().spawn_blocking(flush_dub_perf);
    }
}

fn record_dub_search(provider: &str, hinted: bool, timed_out: bool, ms: u64) {
    update_dub_perf(provider, |e| {
        if timed_out {
            e.timeouts = e.timeouts.saturating_add(1);
            if e.timeouts >= 2 { e.retry_after = Some(std::time::Instant::now() + Duration::from_secs(90)); }
        } else {
            e.timeouts = 0;
            if hinted {
                e.dub_hits = e.dub_hits.saturating_add(1);
                e.last_ms = Some(ms);
            }
        }
    });
}

fn note_verified(e: &mut DubProvPerf, lock_ms: u64) {
    e.verified_wins = e.verified_wins.saturating_add(1);
    e.timeouts = 0;
    e.failures = 0;
    e.retry_after = None;
    if lock_ms <= FAST_LOCK_MS {
        e.fast_locks = e.fast_locks.saturating_add(1);
    }
    e.avg_lock_ms = Some(e.avg_lock_ms.map_or(lock_ms, |a| a / 2 + lock_ms / 2));
}

/// Record that a provider's dub candidate succeeded and played in Audio
/// Fusion, `lock_ms` after the search started.
pub(crate) fn record_dub_verified(provider: &str, lock_ms: u64, work: &str) {
    if let Ok(mut cache) = dub_show_cache().lock() {
        // Only a provider preference survives a long episode, never the map.
        cache.last_win = Some((work.to_owned(), provider.to_owned()));
    }
    update_dub_perf(provider, |e| note_verified(e, lock_ms));
}

/// Record that a provider's dub candidate was analysed and did not verify.
pub(crate) fn record_dub_failed(provider: &str) {
    update_dub_perf(provider, |e| {
        e.failures = e.failures.saturating_add(1);
        if e.failures >= DUB_FAIL_DEMOTE { e.retry_after = Some(std::time::Instant::now() + Duration::from_secs(60)); }
    });
}

fn is_niche_anime_only(types: &[String]) -> bool {
    !types.is_empty()
        && types
            .iter()
            .all(|t| matches!(t.as_str(), "Anime" | "AnimeMovie" | "OVA" | "AsianDrama"))
}

fn dub_kind(types: &[String], series: bool) -> bool {
    types.is_empty() || types.iter().any(|t| t == "Documentary" || if series { is_series(t) } else { is_film(t) })
}

fn dub_kind_for(types: &[String], series: bool, anime: bool) -> bool {
    dub_kind(types, series) && (anime || !is_niche_anime_only(types))
}

fn dub_runtime(info: &Value, engine: &str, manifest_tr: bool, series: bool) -> bool {
    dub_runtime_for(info, engine, manifest_tr, series, true)
}

fn dub_runtime_for(info: &Value, engine: &str, manifest_tr: bool, series: bool, anime: bool) -> bool {
    let Some(providers) = info.get("providers").and_then(Value::as_array) else { return false };
    let mut matching = providers.iter().filter(|v| s(v, "name") == engine);
    let Some(pr) = matching.next() else { return false };
    if pr.get("error").is_some() || matching.next().is_some() { return false; }
    if pr.get("lang").is_some_and(|v| !v.is_string() && !v.is_null()) { return false; }
    if pr.get("types").is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|types| types.iter().any(|t| !t.is_string()))) { return false; }
    let lang = s(pr, "lang");
    let tr = crate::services::fusion::turkish_tag(&lang)
        || (lang.trim().is_empty() && manifest_tr && providers.len() == 1);
    let types: Vec<_> = pr.get("types").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    tr && dub_kind_for(&types, series, anime)
}

/// Never call providers_for(None) here. A cold JVM load requires positive
/// evidence from the file or its matching repository entry. The general
/// catalog must never receive a filtered list.
#[cfg(test)]
async fn fusion_providers(ctx: &Arc<Ctx>, series: bool) -> (Vec<Prov>, HashSet<PathBuf>) {
    fusion_subset_for(ctx, series, true, None).await
}

async fn fusion_subset(ctx: &Arc<Ctx>, series: bool, winner: Option<&str>) -> (Vec<Prov>, HashSet<PathBuf>) {
    fusion_subset_for(ctx, series, true, winner).await
}

async fn fusion_subset_for(ctx: &Arc<Ctx>, series: bool, anime: bool, winner: Option<&str>) -> (Vec<Prov>, HashSet<PathBuf>) {
    let mut scan = fusion_scan(ctx, series, anime, winner);
    let mut cold = ColdLoads::new(ctx, std::mem::take(&mut scan.cold));
    while let Some((path, info)) = cold.next().await {
        scan.infos.insert(path, info);
    }
    (scan.provs(series, anime), scan.trusted)
}

/// Enabled plugins for Fusion: those whose info is in memory or cached
/// (warm) and the Turkish ones still to load (cold).
struct FusionScan {
    active: Vec<(InstalledRecord, PathBuf)>,
    infos: HashMap<PathBuf, Option<Value>>,
    trusted: HashSet<PathBuf>,
    taken: HashSet<String>,
    cold: VecDeque<PathBuf>,
}

impl FusionScan {
    /// The providers of every plugin whose info is known.
    fn provs(&mut self, series: bool, anime: bool) -> Vec<Prov> {
        let (mut provs, _) = build_provs(&self.active, &self.infos, |_| String::new(), &mut self.taken);
        provs.retain_mut(|p| {
            let Some(Some(info)) = self.infos.get(&p.path) else { return false };
            if !dub_runtime_for(info, &p.engine, self.trusted.contains(&p.path), series, anime) { return false; }
            if p.lang.trim().is_empty() { p.lang = "tr".into(); }
            true
        });
        provs
    }

    /// One newly loaded plugin's providers (the others are not rebuilt).
    fn provs_of(&mut self, path: PathBuf, info: Option<Value>, series: bool, anime: bool) -> Vec<Prov> {
        let infos = HashMap::from([(path.clone(), info)]);
        let active: Vec<_> = self.active.iter().filter(|(_, p)| *p == path).cloned().collect();
        let (mut provs, _) = build_provs(&active, &infos, |_| String::new(), &mut self.taken);
        provs.retain_mut(|p| {
            let Some(Some(info)) = infos.get(&p.path) else { return false };
            if !dub_runtime_for(info, &p.engine, self.trusted.contains(&p.path), series, anime) { return false; }
            if p.lang.trim().is_empty() { p.lang = "tr".into(); }
            true
        });
        self.infos.extend(infos);
        provs
    }
}

/// Cold Turkish plugins loaded two at a time, each handed over as soon as it
/// is ready, until `COLD_LOADS_WAIT`. Dropping it aborts the loads.
const COLD_LOADS_WAIT: Duration = Duration::from_secs(25);

struct ColdLoads {
    engine: Arc<crate::engine::Engine>,
    queue: VecDeque<PathBuf>,
    loads: tokio::task::JoinSet<(PathBuf, Option<Value>)>,
    until: tokio::time::Instant,
}

impl ColdLoads {
    fn new(ctx: &Arc<Ctx>, queue: VecDeque<PathBuf>) -> Self {
        Self { engine: ctx.engine.clone(), queue, loads: tokio::task::JoinSet::new(), until: tokio::time::Instant::now() + COLD_LOADS_WAIT }
    }

    fn done(&self) -> bool {
        (self.queue.is_empty() && self.loads.is_empty()) || tokio::time::Instant::now() >= self.until
    }

    async fn next(&mut self) -> Option<(PathBuf, Option<Value>)> {
        while self.loads.len() < 2 {
            let Some(path) = self.queue.pop_front() else { break };
            let engine = self.engine.clone();
            self.loads.spawn(async move {
                let info = engine.fusion_plugin(&path).await.map(|(_, v)| v);
                (path, info)
            });
        }
        match tokio::time::timeout_at(self.until, self.loads.join_next()).await {
            Ok(Some(Ok(done))) => Some(done),
            _ => {
                self.queue.clear();
                self.loads.abort_all();
                None
            }
        }
    }
}

// Repository names only prioritize discovery. A plugin must still declare
// Turkish at runtime or in its own manifest before it can supply a dub.
fn dub_repo_hint(url: &str) -> bool {
    url.split(['/', '.', ':']).any(|part| {
        part.eq_ignore_ascii_case("bigbullapp") || part.eq_ignore_ascii_case("turksinema")
    })
}

#[test]
fn op13_repo_discovery() {
    assert!(dub_repo_hint("https://example.org/BigBullApp/plugins"));
    assert!(dub_repo_hint("https://TurkSinema.github.io/repo.json"));
    assert!(!dub_repo_hint("https://example.org/NotTurkSinema/plugins"));
}

fn fusion_scan(ctx: &Arc<Ctx>, series: bool, anime: bool, winner: Option<&str>) -> FusionScan {
    use crate::services::fusion::turkish_tag;
    let installed = ctx.installed();
    let taken = installed.iter().flat_map(|i| i.rec.provider_keys.values().cloned()).collect();
    let manifests = ctx.db.get_repository_manifests().unwrap_or_default();
    let mut infos = HashMap::new();
    let mut active = Vec::new();
    let mut trusted = HashSet::new();
    let mut cold = VecDeque::new();
    let mut cold_hint = VecDeque::new();
    let mut installed = installed;
    installed.sort_by_key(|i| !dub_repo_hint(&i.rec.repo_url));
    for i in installed.into_iter().filter(|i| i.rec.enabled) {
        let r = &i.rec;
        if winner.is_some_and(|name| !r.provider_keys.values().any(|k| k == name)) { continue; }
        let repo = manifests.iter().find(|(repo, _)| repo.url == r.repo_url)
            .and_then(|(_, m)| m.plugins.iter().find(|p| p.version == r.version
                && p.internal_name.as_deref().unwrap_or(&p.name) == r.internal_name
                && identity::plugin_key(&identity::repo_id(&r.repo_url), &r.internal_name) == r.key
                && p.file_hash.as_deref().filter(|h| !h.is_empty()).is_none_or(|h| h.eq_ignore_ascii_case(&r.sha256))));
        let manifest = if i.manifest.language.as_deref().is_some_and(|l| !l.trim().is_empty()) {
            Some(&i.manifest)
        } else { repo };
        let tr = manifest.is_some_and(|m| m.language.as_deref().is_some_and(turkish_tag) && dub_kind_for(&m.tv_types, series, anime));
        if tr { trusted.insert(i.path.clone()); }
        if let Some(info) = ctx.st().infos.get(&i.path).cloned().or_else(|| cached_plugin_info(r, &i.path).map(Some)) {
            infos.insert(i.path.clone(), info);
        } else if tr {
            cold.push_back(i.path.clone());
        } else if dub_repo_hint(&r.repo_url)
            && i.manifest.language.as_deref().is_none_or(|l| l.trim().is_empty())
            && repo.and_then(|p| p.language.as_deref()).is_none_or(|l| l.trim().is_empty())
            && dub_kind_for(&i.manifest.tv_types, series, anime)
        {
            cold_hint.push_back(i.path.clone());
        }
        active.push((i.rec, i.path));
    }
    cold.extend(cold_hint);
    FusionScan { active, infos, trusted, taken, cold }
}

/// Rank class: 0 proven fast lock (`verified_wins > 0`, `avg_lock_ms <= FAST_LOCK_MS`),
/// 1 proven slower lock (`verified_wins > 0`; always ahead of untried),
/// 2 untried (`verified_wins == 0`), 3 failing/timed out.
fn dub_perf_class(pf: &DubProvPerf) -> u8 {
    if pf.timeouts > 0 || pf.failures >= DUB_FAIL_DEMOTE {
        return 3;
    }
    if pf.verified_wins > 0 {
        return if pf.avg_lock_ms.is_some_and(|a| a <= FAST_LOCK_MS) { 0 } else { 1 };
    }
    2
}

/// A provider that has locked fast before (no need to race it).
pub(crate) fn dub_provider_fast(provider: &str) -> bool {
    dub_provider_rank(provider) == 0
}

/// A provider's standing from its history (`dub_perf_class`; 2 when unknown):
/// orders found dubs of one language tier, proven providers first and
/// always-failing ones last, never ruled out.
pub(crate) fn dub_provider_rank(provider: &str) -> u8 {
    dub_perf().lock().ok().and_then(|m| perf_of(&m, provider)).map_or(2, |pf| dub_perf_class(&pf))
}

fn rank_dub_providers(provs: &mut Vec<Prov>, series: bool, perf: &HashMap<String, DubProvPerf>) {
    let now = std::time::Instant::now();
    // A manual retry may have no other Turkish source. Keep cooling providers
    // last, while background next-episode preparation still respects the hold.
    provs.retain(|p| crate::services::fusion::turkish_tag(&p.lang) && dub_kind(&p.types, series));
    provs.sort_by_key(|p| {
        let pf = perf_of(perf, &p.name).unwrap_or_default();
        (
            pf.retry_after.is_some_and(|at| at > now),
            dub_perf_class(&pf),
            pf.verified_wins == 0,
            pf.avg_lock_ms.unwrap_or(u64::MAX),
            p.types.is_empty(),
            pf.dub_hits == 0,
            pf.last_ms.unwrap_or(u64::MAX),
        )
    });
}

/// Session-only, bounded TTL cache of `(provider, work_key) -> episode data map`
/// so consecutive episodes of the same series skip `search` + `load`. Memory only.
const DUB_CACHE_TTL: Duration = Duration::from_secs(20 * 60);
const DUB_CACHE_MAX: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedShow {
    item_title: String,
    /// The provider's page of it, to read again when an episode is missing.
    url: String,
    /// `(season, episode, data)`; films store a single `(0, 0, data)` entry.
    episodes: Vec<(i64, i64, String)>,
}

#[derive(Clone)]
struct DubShowEntry {
    stored: std::time::Instant,
    shows: Vec<CachedShow>,
}

#[derive(Default)]
struct DubShowCache {
    last_win: Option<(String, String)>,
    entries: HashMap<(String, String), DubShowEntry>,
}

impl DubShowCache {
    fn winner(&self, work: &str) -> Option<&str> {
        self.last_win.as_ref().filter(|(key, _)| key == work).map(|(_, name)| name.as_str())
    }

    fn refresh_for(&self, work: &str, next: (i64, i64)) -> Option<String> {
        let name = self.winner(work)?;
        let ready = self.entries.get(&(name.to_owned(), work.to_owned())).is_some_and(|e| {
            e.stored.elapsed() + PRELOAD_TTL < DUB_CACHE_TTL
                && e.shows.iter().any(|s| s.episodes.iter().any(|(a, b, _)| (*a, *b) == next))
        });
        (!ready).then(|| name.to_owned())
    }

    fn get(&mut self, provider: &str, work_key: &str, now: std::time::Instant) -> Option<Vec<CachedShow>> {
        let key = (provider.to_owned(), work_key.to_owned());
        let valid = self.entries.get(&key).is_some_and(|e| now.saturating_duration_since(e.stored) < DUB_CACHE_TTL);
        if !valid {
            self.entries.remove(&key);
            return None;
        }
        self.entries.get(&key).map(|e| e.shows.clone())
    }

    fn put(&mut self, provider: &str, work_key: &str, shows: Vec<CachedShow>, now: std::time::Instant) {
        if shows.is_empty() {
            return;
        }
        self.entries.retain(|_, e| now.saturating_duration_since(e.stored) < DUB_CACHE_TTL);
        let key = (provider.to_owned(), work_key.to_owned());
        if !self.entries.contains_key(&key) && self.entries.len() >= DUB_CACHE_MAX {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.stored).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, DubShowEntry { stored: now, shows });
    }

    fn remove(&mut self, provider: &str, work_key: &str) {
        self.entries.remove(&(provider.to_owned(), work_key.to_owned()));
    }
}

static DUB_SHOW_CACHE: OnceLock<Mutex<DubShowCache>> = OnceLock::new();

fn dub_show_cache() -> &'static Mutex<DubShowCache> {
    DUB_SHOW_CACHE.get_or_init(|| Mutex::new(DubShowCache::default()))
}

pub(crate) fn dub_work_key(q: &DubQuery) -> String {
    if let Some(id) = q.ids.imdb.as_deref().filter(|s| !s.is_empty()) {
        return format!("imdb:{id}");
    }
    if let Some(id) = q.ids.tmdb.as_deref().filter(|s| !s.is_empty()) {
        return format!("tmdb:{}:{id}", if q.series { "s" } else { "m" });
    }
    let norm: String = q.title.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    let kind = if q.series { 's' } else { 'm' };
    match q.year {
        Some(y) => format!("title:{norm}:{kind}:{y}"),
        None => format!("title:{norm}:{kind}"),
    }
}

/// The playing series' provider and work, for Fusion's per-series offset
/// memory (`fusion::DubOffsetCache`); `None` for a film.
pub(crate) fn dub_series_key(q: &DubQuery) -> Option<String> {
    q.series.then(|| format!("{}\u{1f}{}", q.provider, dub_work_key(q)))
}

/// The playing episode, while `url` is the one playing from the catalog.
pub(crate) fn dub_query(url: &str) -> Option<DubQuery> {
    let st = CTX.get()?.st();
    let p = st.playing.as_ref().filter(|p| p.url == url)?;
    let d = &st.detail;
    d.eps.get(p.detail_ep)?;
    let mut q = query_for(d, p.detail_ep);
    // The provider playing, not the page the title was opened from.
    if let Some(v) = p.links.get(p.current).and_then(discover::via) { q.provider = v.to_owned(); }
    Some(q)
}

fn query_for(d: &Detail, idx: usize) -> DubQuery {
    let id = d.identity(idx);
    let (season, episode) = if d.series { (id.season.unwrap_or(0), id.episode.unwrap_or(0)) } else { (0, 0) };
    let title = id.title;
    let mut alts = Vec::new();
    for raw in [&d.item.title, &d.original_title, &d.title] {
        let parsed = crate::bridge::media_id::parse_title(raw);
        if matches!((parsed.year,id.year), (Some(a),Some(b)) if a != b) { continue; }
        add_dub_name(&title, &mut alts, parsed.name);
    }
    DubQuery { provider: d.item.provider.clone(), title, alts, year: id.year, series: d.series, anime: d.anime, season, episode, ids: d.ids.clone() }
}

/// Whether a provider's ids contradict the playing work's (both known, differ).
/// Both name the same imdb or tmdb id.
fn ids_agree(a: &crate::services::smartskip::online::Ids, b: &crate::services::smartskip::online::Ids) -> bool {
    let same = |x: &Option<String>, y: &Option<String>| matches!((x, y), (Some(x), Some(y)) if x == y);
    same(&a.imdb, &b.imdb) || same(&a.tmdb, &b.tmdb)
}

fn dub_item_kind(kind: &str, series: bool) -> bool {
    kind.is_empty() || kind == "Documentary" || if series { is_series(kind) } else { is_film(kind) }
}

fn add_dub_name(title: &str, alts: &mut Vec<String>, name: String) {
    use metadata::dub::{fold, valid};
    let key = fold(&name);
    if valid(&name) && key != fold(title) && !alts.iter().any(|s| fold(s) == key) {
        alts.push(name);
    }
}

fn clean_dub_query(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn pick_dub_film_ep(eps: &[episodes::Ep]) -> Option<&episodes::Ep> {
    let mut matches = eps
        .iter()
        .filter(|e| crate::services::fusion::Lang::of("", &e.name).maybe_turkish());
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

fn episode_for(eps: &[episodes::Ep], season: i64, episode: i64) -> Option<&episodes::Ep> {
    eps.iter().filter(|e| {
        let target = (season, episode);
        let labels = [sxxeyy(&e.name), sxxeyy(&e.data)];
        labels.iter().flatten().all(|label| *label == target)
            && ((e.season, e.num) == target || (e.season <= 0 && labels.contains(&Some(target))))
            && !crate::services::fusion::excludes_dub(&e.name, false)
    }).min_by_key(|e| !crate::services::fusion::Lang::of("", &e.name).maybe_turkish())
}

/// The episodes of one show as `CachedShow` keeps them.
fn cached_episodes(eps: &[episodes::Ep]) -> Vec<(i64, i64, String)> {
    eps.iter().filter_map(|e| {
        let (s, n) = if e.season <= 0 {
            sxxeyy(&e.name).or_else(|| sxxeyy(&e.data)).unwrap_or((e.season, e.num))
        } else { (e.season, e.num) };
        episode_for(std::slice::from_ref(e), s, n).map(|_| (s, n, e.data.clone()))
    }).collect()
}

/// At most two search results to `load`. A season-per-card provider's cards
/// ("… Season 2 1080p") of another season are skipped; the card of the
/// playing season goes first, then titles naming no season.
#[cfg(test)]
fn season_cards_first(mut items: Vec<Item>, series: bool, season: i64) -> Vec<Item> {
    if series && season > 0 {
        let card = |it: &Item| crate::bridge::media_id::parse_title(&it.title).season;
        items.retain(|it| card(it).is_none_or(|s| s == season));
        items.sort_by_key(|it| card(it).is_none());
    }
    items.truncate(2);
    items
}

/// Stable-sort matched cards so exact title + year (and matching season for
/// series) appear before fallback cards, then truncate to at most 2.
fn prioritize_dub_cards(mut items: Vec<Item>, q: &DubQuery) -> Vec<Item> {
    let card_season = |it: &Item| crate::bridge::media_id::parse_title(&it.title).season;
    if q.series && q.season > 0 {
        items.retain(|it| card_season(it).is_none_or(|s| s == q.season));
    }
    let exact_title = |it: &Item| {
        std::iter::once(&q.title)
            .chain(&q.alts)
            .any(|t| crate::bridge::detail_check::detail_matches("", t, "", &it.title))
    };
    let card_year = |it: &Item| it.year.or_else(|| crate::bridge::detail_check::title_year(&it.title));
    let exact_year = |it: &Item| matches!((q.year, card_year(it)), (Some(a), Some(b)) if i64::from(a) == b);
    let close_year = |it: &Item| matches!((q.year, card_year(it)), (Some(a), Some(b)) if i64::from(a).abs_diff(b) <= 1);
    items.sort_by_key(|it| {
        let et = exact_title(it);
        let ey = exact_year(it);
        let cy = close_year(it);
        (
            q.series && q.season > 0 && card_season(it).is_none(),
            !crate::services::fusion::Lang::of("", &it.title).maybe_turkish(),
            !(et && ey),
            !(et && cy),
            !et,
            !ey,
        )
    });
    items.truncate(2);
    items
}

/// `S01E02`, `s1e2`, `1x02` anywhere in `t`.
fn sxxeyy(t: &str) -> Option<(i64, i64)> {
    let b = t.to_ascii_lowercase().into_bytes();
    let num = |i: usize| -> Option<(i64, usize)> {
        let n = b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 || n > 4 { return None }
        std::str::from_utf8(&b[i..i + n]).ok()?.parse::<i64>().ok().map(|v| (v, i + n))
    };
    for i in 0..b.len() {
        let boundary = i == 0 || !b[i - 1].is_ascii_alphanumeric();
        if !boundary { continue }
        if b[i] == b's' {
            if let Some((se, j)) = num(i + 1) {
                if b.get(j) == Some(&b'e') {
                    if let Some((ep, _)) = num(j + 1) { return Some((se, ep)); }
                }
            }
        } else if let Some((se, j)) = num(i) {
            if b.get(j) == Some(&b'x') {
                if let Some((ep, k)) = num(j + 1).filter(|_| se < 100) {
                    if b.get(k).is_none_or(|c| !c.is_ascii_alphanumeric()) { return Some((se, ep)); }
                }
            }
        }
    }
    None
}

fn ids_conflict(a: &crate::services::smartskip::online::Ids, b: &crate::services::smartskip::online::Ids) -> bool {
    let differ = |x: &Option<String>, y: &Option<String>| matches!((x, y), (Some(x), Some(y)) if x != y);
    differ(&a.imdb, &b.imdb) || differ(&a.tmdb, &b.tmdb)
}

fn other_dub_provider(name: &str, main: &str, preparing: Option<&str>) -> bool {
    name != main && !preparing.is_some_and(|winner| name.eq_ignore_ascii_case(winner))
}

#[test]
fn op1011f_dub_provider_is_searched_once() {
    let names = ["main", "Winner", "other"];
    let eligible = |preparing| names.into_iter().filter(|n| other_dub_provider(n, "main", preparing)).collect::<Vec<_>>();
    assert_eq!(eligible(Some("winner")), ["other"]);
    assert_eq!(eligible(None), ["Winner", "other"]);
}

/// Other enabled Turkish providers, searched for the same work (title, kind,
/// year, ids) and the same season/episode; dub-hinted streams are sent as they
/// are found, separate audio tracks first. Ranked by language/type metadata and
/// session history. A provider that fails
/// or is slow is skipped; dropping the receiver or aborting the task stops the rest.
pub(crate) async fn find_dubs(q: DubQuery, tx: tokio::sync::mpsc::Sender<DubLink>, preparing: Option<String>) {
    let Some(ctx) = CTX.get().cloned() else { return };
    // Keep Deep Sleep from stopping the JVM between sequential Fusion provider calls.
    let _hold = ctx.engine.hold();
    let t0 = std::time::Instant::now();
    let cold = ctx.engine.current_conn().await.is_none();
    // Warm (in memory or cached) plugins start now; cold Turkish ones are
    // loaded two at a time beside them and join the queue when ready.
    let mut scan = fusion_scan(&ctx, q.series, q.anime, None);
    let mut cold_loads = ColdLoads::new(&ctx, std::mem::take(&mut scan.cold));
    let mut cold_open = !cold_loads.done();
    let warm = scan.provs(q.series, q.anime);
    let providers_ms = t0.elapsed().as_millis() as u64;
    let perf = dub_perf().lock().map(|m| m.clone()).unwrap_or_default();
    let work_key = Arc::new(dub_work_key(&q));
    let winner = dub_show_cache().lock().ok().and_then(|c| c.winner(&work_key).map(str::to_owned));
    let rank = |queue: &mut Vec<Prov>| {
        queue.retain(|p| other_dub_provider(&p.name, &q.provider, preparing.as_deref()));
        rank_dub_providers(queue, q.series, &perf);
        let now = std::time::Instant::now();
        queue.sort_by_key(|p| winner.as_deref() != Some(p.name.as_str())
            || perf_of(&perf, &p.name).and_then(|pf| pf.retry_after).is_some_and(|at| at > now));
    };
    let mut queue = warm;
    rank(&mut queue);
    tracing::info!(providers = queue.len(), cold_plugins = cold_loads.queue.len(), series = q.series, cold_engine = cold, providers_ms, "fusion: searching other plugins");
    if queue.is_empty() && !cold_open { return; }
    let mut jobs = tokio::task::JoinSet::new();
    // No id from the plugin: the Identity Resolver's (cached) answer, so that
    // another work with the same title is told apart after `load`. Resolved
    // in the background: the providers' loads and searches do not wait for
    // it, only their match step does (bounded, `IDENTITY_WAIT` from here).
    let localized = Arc::new(DubNames::default());
    let identity = (q.ids.imdb.is_none() && q.ids.tmdb.is_none()).then(|| {
        let cell: Identity = Arc::new(tokio::sync::OnceCell::new());
        let (c, title, year, series) = (cell.clone(), q.title.clone(), q.year, q.series);
        jobs.spawn(async move {
            c.get_or_init(|| async move {
                let (imdb, src) = tokio::time::timeout(IDENTITY_WAIT, crate::services::smartskip::online::resolve_title(&title, year, series)).await.unwrap_or((None, "zaman aşımı".into()));
                tracing::debug!(found = imdb.is_some(), src = %src, ms = t0.elapsed().as_millis() as u64, "fusion: identity");
                imdb
            }).await;
        });
        cell
    });
    // The Turkish name is asked for now, not when the first provider misses,
    // and once more while the search runs if no service could answer.
    {
        let (names, q, identity) = (localized.clone(), q.clone(), identity.clone());
        jobs.spawn(async move {
            for _ in 0..4 {
                let found = names.metadata.get_or_try_init(|| local_titles(&q, identity.as_ref())).await;
                tracing::info!(state = match found { Ok(Some(_)) => "found", Ok(None) => "none", Err(_) => "unavailable" }, ms = t0.elapsed().as_millis() as u64, "fusion: Turkish title");
                if found.is_ok() { break; }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }
    let permits = Arc::new(tokio::sync::Semaphore::new(DUB_PIPELINES));
    let slow = Arc::new(tokio::sync::Semaphore::new(SLOW_PIPELINES));
    let mut plugins = HashMap::new();
    let mut started = 0usize;
    loop {
        if queue.is_empty() && !cold_open && jobs.is_empty() { break; }
        // Two leaders get a short head start; then up to `DUB_PIPELINES`,
        // one per plugin. A found dub no longer slows the rest down: the
        // first definitive lock aborts this task (and every search) at once.
        if started == 2 && !queue.is_empty() {
            started += 1;
            tokio::select! {
                () = tx.closed() => break,
                () = tokio::time::sleep(LEADER_LEAD) => {}
            }
        }
        // Acquire a permit before spawning so ranked order is preserved and
        // closing the receiver stops queuing lower-priority providers at once.
        let permit = tokio::select! {
            biased;
            () = tx.closed() => break,
            more = cold_loads.next(), if cold_open => {
                match more {
                    Some((path, info)) => {
                        queue.extend(scan.provs_of(path, info, q.series, q.anime));
                        rank(&mut queue);
                    }
                    None => cold_open = false,
                }
                continue;
            }
            res = permits.clone().acquire_owned(), if !queue.is_empty() => match res {
                Ok(permit) => permit,
                Err(_) => break,
            },
            _ = jobs.join_next(), if !jobs.is_empty() => continue,
        };
        let p = queue.remove(0);
        started += 1;
        let manifest_tr = scan.trusted.contains(&p.path);
        let gate = plugins.entry(p.path.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone();
        let localized = localized.clone();
        let (ctx, q, tx, work_key, identity) = (ctx.clone(), q.clone(), tx.clone(), work_key.clone(), identity.clone());
        let slow = slow.clone();
        jobs.spawn(async move {
            let mut permit = Some(permit);
            if tx.is_closed() {
                return;
            }
            // The plugin's load (a cold engine's start, dex/class loading,
            // `LOAD_TIMEOUT` for a hung one) is not the provider's search:
            // it is done first and timed apart, and never counted against
            // the provider's ranking (1.1: healthy Turkish providers were
            // ranked last after a cold start ate their 20 s `search`).
            let _plugin = gate.lock().await;
            if tx.is_closed() { return; }
            let t_load = std::time::Instant::now();
            let Some((cid, info)) = ctx.engine.fusion_plugin(&p.path).await else {
                tracing::info!(load_ms = t_load.elapsed().as_millis() as u64, "fusion: provider not loaded");
                return;
            };
            if !dub_runtime_for(&info, &p.engine, manifest_tr, q.series, q.anime) { return; }
            let load_ms = t_load.elapsed().as_millis() as u64;
            if tx.is_closed() {
                return;
            }
            let t1 = std::time::Instant::now();
            let search = tokio::time::timeout(PER_PROVIDER, dubs_of(&ctx, cid, &p, &q, &localized, identity.as_ref(), &work_key, Some(&tx)));
            tokio::pin!(search);
            let mut _slow = None;
            let res = tokio::select! {
                r = &mut search => r,
                () = tokio::time::sleep(SLOW_PROVIDER) => {
                    _slow = slow.try_acquire_owned().ok();
                    if _slow.is_some() { permit.take(); }
                    search.await
                }
            };
            let ms = t1.elapsed().as_millis() as u64;
            match res {
                Ok((sent, hinted, timed_out, cache_hit)) => {
                    record_dub_search(&p.name, hinted > 0, timed_out && sent == 0, ms);
                    tracing::info!(found = ?Some(sent), cache_hit, load_ms, ms, "fusion: provider searched");
                }
                Err(_) => {
                    record_dub_search(&p.name, false, true, ms);
                    tracing::info!(found = ?None::<usize>, cache_hit = false, load_ms, ms, "fusion: provider searched");
                }
            }
        });
    }
    // Dropping `jobs` (and `cold_loads`) aborts any remaining slow in-flight
    // provider tasks and plugin loads.
    drop(tx);
}

fn collect_dub_links(provider: &str, item_title: &str, links: &[Value]) -> Vec<DubLink> {
    // The item itself may be the dub ("… Türkçe Dublaj"): then all its links are.
    use crate::services::fusion::excludes_dub;
    if excludes_dub(item_title, false) { return Vec::new(); }
    let item_dub = crate::services::fusion::Lang::of("", item_title).maybe_turkish();
    let mut out: Vec<DubLink> = Vec::new();
    for l in links {
        let name = sources::title_of(l);
        if excludes_dub(&sources::hint_text(l, Some(provider)), true) { continue; }
        // Extra audio URLs carry no language in the plugin bridge. The
        // video's title cannot identify every alternate track.
        for t in crate::services::fusion::provider_tracks(l) {
            out.push(DubLink { provider: provider.to_owned(), title: format!("{provider} · {name} · ses izi"), ctx: t, label: None, track: true });
        }
        let label = sources::label_of_for(l, None, Some(provider)).map(|(t, _)| t);
        // The link's own SUBBED/ORIGINAL label outranks any free text (the
        // item's title, the server's name).
        let other = matches!(label.as_deref(), Some(sources::SUBBED | sources::ORIGINAL));
        let hinted = !other && (item_dub || label.as_deref().is_some_and(|t| crate::services::fusion::Lang::of("", t).maybe_turkish()) || crate::services::fusion::Lang::of("", &name).maybe_turkish());
        // Turkish sites rarely name the audio: an unnamed stream is a
        // candidate too (its tags and the analysis decide).
        if let Some(ctx) = (!other).then(|| candidate_ctx(l)).flatten() {
            out.push(DubLink {
                provider: provider.to_owned(),
                title: format!("{provider} · {name}"),
                ctx,
                // The explicit words first (link, then item): "Dublaj" alone hides them.
                label: if hinted {
                    sources::provider_turkish_for(l, Some(provider))
                        .or_else(|| crate::services::fusion::Lang::of("", item_title).named_turkish().then(|| item_title.to_owned()))
                        .or(label)
                        .or_else(|| Some(item_title.to_owned()))
                } else { None },
                track: false,
            });
        }
    }
    out.sort_by_key(DubLink::tier);
    out
}

/// The Identity Resolver's imdb id, resolved once per `find_dubs` in the background.
type Identity = Arc<tokio::sync::OnceCell<Option<String>>>;
const IDENTITY_WAIT: Duration = Duration::from_secs(8);
/// How long one provider waits for the Turkish name before it searches on without it.
const TITLE_WAIT: Duration = Duration::from_secs(14);

/// `q` with the resolved imdb id (waiting for the resolver, which bounds
/// itself to `IDENTITY_WAIT` from the search start).
async fn with_identity(q: &DubQuery, identity: Option<&Identity>) -> DubQuery {
    let mut q = q.clone();
    if let Some(cell) = identity {
        // Normally already set by the background task; if that task never
        // ran, this caller resolves it (same bound).
        let imdb = cell.get_or_init(|| async { tokio::time::timeout(IDENTITY_WAIT, crate::services::smartskip::online::resolve_title(&q.title, q.year, q.series)).await.map_or(None, |r| r.0) }).await;
        if q.ids.imdb.is_none() {
            q.ids.imdb = imdb.clone();
        }
    }
    q
}

/// The work's Turkish name: by title, year and the plugin's own ids first;
/// the resolver's IMDb id only when that gave nothing.
async fn local_titles(q: &DubQuery, identity: Option<&Identity>) -> Result<Option<metadata::dub::Titles>, metadata::dub::Unavailable> {
    let (tmdb, imdb) = (q.ids.tmdb.as_deref(), q.ids.imdb.as_deref());
    let first = metadata::dub::lookup(&q.title, q.year, q.series, tmdb, imdb).await;
    if matches!(first, Ok(Some(_))) || tmdb.is_some() || imdb.is_some() { return first; }
    match with_identity(q, identity).await.ids.imdb {
        Some(id) => metadata::dub::lookup(&q.title, q.year, q.series, None, Some(&id)).await,
        None => first,
    }
}

/// Opening a title already asks for its IMDb id and Turkish name (two small
/// answers, kept on disk): both are there when it is played.
fn warm_names(q: DubQuery) {
    runtime().spawn(async move {
        let identity: Option<Identity> = (q.ids.imdb.is_none() && q.ids.tmdb.is_none()).then(Identity::default);
        let _ = local_titles(&q, identity.as_ref()).await;
    });
}

/// A found dub waits this long for the others a plugin names with it.
const DUB_BURST: Duration = Duration::from_millis(300);

/// Shared only by providers searching the same work. A two-language card
/// can supply the missing local title even if its media server fails.
#[derive(Default)]
struct DubNames {
    metadata: tokio::sync::OnceCell<Option<metadata::dub::Titles>>,
    alias: tokio::sync::watch::Sender<Option<String>>,
}

fn bilingual_alias(title: &str, card: &str) -> Option<String> {
    for sep in [" - ", " | ", " / "] {
        let Some((a, b)) = card.split_once(sep) else { continue };
        for (original, local) in [(a.trim(), b.trim()), (b.trim(), a.trim())] {
            if metadata::dub::fold(original) == metadata::dub::fold(title)
                && metadata::dub::valid(local)
                && metadata::dub::fold(local) != metadata::dub::fold(title)
                && !crate::services::fusion::excludes_dub(local, false)
            {
                return Some(local.to_owned());
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn dubs_of(ctx: &Arc<Ctx>, cid: u64, p: &Prov, q: &DubQuery, localized: &DubNames, identity: Option<&Identity>, work_key: &str, tx: Option<&tokio::sync::mpsc::Sender<DubLink>>) -> (usize, usize, bool, bool) {
    // Each step bounded: dead sites fail fast on search/load while a provider
    // that found the work keeps full room to finish loadLinks. One quick
    // failure (a dropped connection, a busy site) is asked once more.
    let retried = AtomicBool::new(false);
    let retried = &retried;
    let call = |m: &'static str, v: Value| async move {
        let t = match m {
            "loadLinks" => Duration::from_secs(35),
            "load" => Duration::from_secs(18),
            _ => Duration::from_secs(16),
        };
        let started = std::time::Instant::now();
        if m == "loadLinks" {
            // A named dub is enough; the rest of a slow plugin's work is not waited for.
            let flight = pipeline::request(ctx, p, Some(cid), m, v);
            let hinted = |links: &[Value], _: Duration, quiet: Duration| {
                let links = links.iter().filter(|l| link_ok(l)).cloned().collect::<Vec<_>>();
                if !collect_dub_links(&p.name, "", &links).iter().any(|l| l.tier() < 3) { return pipeline::Enough::No; }
                let left = DUB_BURST.saturating_sub(quiet);
                if left.is_zero() { pipeline::Enough::Yes } else { pipeline::Enough::After(left) }
            };
            let answer = match tokio::time::timeout(t, flight.enough(hinted)).await {
                Ok(r) => r,
                // Out of time: what it did find is still worth trying.
                Err(_) => Some(flight.so_far()).filter(|v| v["links"].as_array().is_some_and(|a| a.iter().any(link_ok)))
                    .ok_or_else(|| "zaman aşımı".to_owned()),
            };
            tracing::info!(provider = %p.name, method = m, ms = started.elapsed().as_millis() as u64, ok = answer.is_ok(), "fusion: provider RPC");
            return answer;
        }
        let asked = std::time::Instant::now();
        let ask = |v: Value| async move {
            let request = pipeline::request(ctx, p, Some(cid), m, v);
            tokio::time::timeout(t.saturating_sub(asked.elapsed()), request.result()).await.unwrap_or_else(|_| Err("zaman aşımı".into()))
        };
        let mut result = ask(v.clone()).await;
        if let Err(e) = &result {
            let again = e != "zaman aşımı" && started.elapsed() < Duration::from_secs(4) && !retried.swap(true, Ordering::Relaxed);
            let why: String = crate::bridge::health::redact(e).chars().take(160).collect();
            tracing::info!(provider = %p.name, method = m, ms = started.elapsed().as_millis() as u64, again, why, "fusion: provider RPC failed");
            if again {
                tokio::time::sleep(Duration::from_millis(500)).await;
                result = ask(v).await;
            }
        }
        tracing::info!(method = m, ms = started.elapsed().as_millis() as u64, ok = result.is_ok(), "fusion: provider RPC");
        result
    };
    let mut timed_out = false;
    // Try the session episode-map cache first (skips `search` + `load`).
    let cached = tx.and_then(|_| dub_show_cache().lock().ok()?.get(&p.name, work_key, std::time::Instant::now()));
    if let (Some(tx), Some(shows)) = (tx, cached) {
        let mut sent = 0;
        let mut hinted = 0;
        let mut tried_link = false;
        for show in &shows {
            let data = if q.series {
                show.episodes.iter().find(|(s, e, _)| *s == q.season && *e == q.episode)
                    .map(|(_, _, d)| d.clone())
            } else {
                show.episodes.first().map(|(_, _, d)| d.clone())
            };
            let Some(data) = data else { continue };
            tried_link = true;
            let r = match call("loadLinks", json!({ "data": data, "timeoutMs": 30000 })).await {
                Ok(r) => r,
                Err(e) => {
                    if e == "zaman aşımı" { timed_out = true; }
                    continue;
                }
            };
            let links: Vec<Value> = dedupe_links(r.get("links").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(link_ok).collect());
            let out = collect_dub_links(&p.name, &show.item_title, &links);
            for d in out {
                let is_hinted = d.tier() < 3;
                if tx.send(d).await.is_err() {
                    return (sent, hinted, timed_out, true);
                }
                sent += 1;
                if is_hinted { hinted += 1; }
            }
            if hinted > 0 {
                return (sent, hinted, false, true);
            }
        }
        if sent > 0 {
            return (sent, hinted, timed_out, true);
        }
        // Cached episode data yielded no usable links (expired/missing episode):
        // evict and fall through to a fresh search + load once.
        if tried_link && !timed_out {
            if let Ok(mut c) = dub_show_cache().lock() {
                c.remove(&p.name, work_key);
            }
        } else if timed_out {
            return (0, 0, true, true);
        }
    }
    let mut base = q.clone();
    if let Ok(mut cache) = dub_show_cache().lock() {
        if let Some(winner) = cache.winner(work_key).map(str::to_owned) {
            if let Some(shows) = cache.get(&winner, work_key, std::time::Instant::now()) {
                for show in shows {
                    add_dub_name(&base.title, &mut base.alts, crate::bridge::media_id::parse_title(&show.item_title).name);
                }
            }
        }
    }
    let titles = async {
        // Bounded for this provider only: the name itself is still asked for
        // by the search, and a failure is not kept as "no Turkish name".
        tokio::time::timeout(TITLE_WAIT, localized.metadata.get_or_try_init(|| local_titles(q, identity)))
            .await.ok()?.ok()?.clone()
    };
    search_dubs(p, &base, identity, work_key, tx, call, titles, Some(localized)).await
}

#[allow(clippy::too_many_arguments)]
async fn search_dubs<F, R>(
    p: &Prov, base: &DubQuery, identity: Option<&Identity>, work_key: &str,
    tx: Option<&tokio::sync::mpsc::Sender<DubLink>>, call: F,
    titles: impl std::future::Future<Output = Option<metadata::dub::Titles>>,
    shared: Option<&DubNames>,
) -> (usize, usize, bool, bool)
where
    F: Fn(&'static str, Value) -> R,
    R: std::future::Future<Output = Result<Value, String>>,
{
    let mut timed_out = false;
    let mut resolved = base.clone();
    let mut loaded = HashSet::new();
    let mut deferred = None;
    tokio::pin!(titles);
    let mut names_ready = None;
    let mut fetched_titles = false;
    let mut waited_peer = false;
    let mut used_peer = false;
    let mut searchable = false;
    let mut distinct_local = false;
    let mut verified_tr_alts: Vec<String> = Vec::new();
    // A provider can return the right localized card only for the original
    // query. Keep that page until the verified local title is available.
    let mut first_page: Option<Vec<Value>> = None;
    let mut sent = 0;
    let mut hinted = 0;
    let mut to_cache: Vec<CachedShow> = Vec::new();

    let mut queue: VecDeque<String> = VecDeque::new();
    let mut tried: Vec<String> = Vec::new();
    let push_query = |queue: &mut VecDeque<String>, tried: &[String], raw: String| {
        let q = raw.trim().to_owned();
        if metadata::dub::valid(&q)
            && !tried.iter().any(|s| s.eq_ignore_ascii_case(&q))
            && !queue.iter().any(|s| s.eq_ignore_ascii_case(&q))
        {
            queue.push_back(q);
        }
    };
    let cleaned_orig = clean_dub_query(&resolved.title);
    if !cleaned_orig.eq_ignore_ascii_case(&resolved.title) {
        // Punctuation-stripped form first: WordPress/Turkish site search handles
        // space-separated words better than colons/hyphens ("Spider-Man: ...").
        push_query(&mut queue, &tried, cleaned_orig);
    }
    if queue.is_empty() { push_query(&mut queue, &tried, resolved.title.clone()); }
    for alt in &resolved.alts {
        push_query(&mut queue, &tried, alt.clone());
    }
    // A distinct localized spelling deserves a slot before a second
    // punctuation variant of the same English title.
    push_query(&mut queue, &tried, resolved.title.clone());
    // A verified Turkish name goes first in the queue, ahead of unverified alts.
    let push_first = |queue: &mut VecDeque<String>, tried: &[String], raw: String| {
        let q = raw.trim().to_owned();
        if metadata::dub::valid(&q) && !tried.iter().any(|s| s.eq_ignore_ascii_case(&q)) {
            queue.retain(|s| !s.eq_ignore_ascii_case(&q));
            queue.push_front(q);
        }
    };

    // At most 3 unique search queries. When detail gave no alt title, resolve
    // the verified Turkish title (TMDB/Wikidata) right after query #1 misses
    // so query #2 tries it directly; when detail already gave an alt, try that
    // before awaiting external metadata, reserving slot #3 for the tr-TR name.
    'search: loop {
        if loaded.len() >= 2 || tx.is_some_and(|t| t.is_closed()) { break; }
        let need_titles = queue.is_empty() || tried.len() == 2 || (tried.len() == 1
            && (resolved.alts.is_empty() || names_ready.is_some() || first_page.is_some()));
        if need_titles && tried.len() < 3 && !fetched_titles {
            fetched_titles = true;
            let names = match names_ready.take() {
                Some(names) => names,
                None => titles.as_mut().await,
            };
            if let Some(names) = names {
                if !names.id.is_empty() {
                    resolved.ids.tmdb = Some(names.id);
                }
                if names.year > 0 {
                    if let Ok(y) = i32::try_from(names.year) {
                        resolved.year = Some(y);
                    }
                }
                // Some metadata services return the original as the translation.
                // That provides no local query and must not hide a bilingual card.
                distinct_local = metadata::dub::valid(&names.local)
                    && metadata::dub::fold(&names.local) != metadata::dub::fold(&names.original);
                let local_clean = clean_dub_query(&names.local);
                if metadata::dub::valid(&names.local) {
                    verified_tr_alts.push(names.local.clone());
                }
                if metadata::dub::valid(&local_clean) && !local_clean.eq_ignore_ascii_case(&names.local) {
                    verified_tr_alts.push(local_clean.clone());
                }
                for name in [names.local.clone(), names.original.clone()] {
                    add_dub_name(&resolved.title, &mut resolved.alts, name);
                }
                let remaining = 3usize.saturating_sub(tried.len());
                let first = if remaining == 1 && !local_clean.is_empty() && !local_clean.eq_ignore_ascii_case(&names.local) {
                    vec![local_clean]
                } else {
                    vec![names.local, local_clean, names.original]
                };
                for name in first.into_iter().rev() {
                    push_first(&mut queue, &tried, name);
                }
            }
        }
        // Only wait on a miss. Another provider may still be validating a
        // bilingual card while this provider already returned its local half
        // or needs the peer alias for an actual query.
        let mut peer_replay = false;
        if fetched_titles && !used_peer && !distinct_local && !base.series {
            if let Some(shared) = shared {
                let mut rx = shared.alias.subscribe();
                if !waited_peer && searchable && tried.len() < 3
                    && rx.borrow().is_none()
                    && (queue.is_empty() || tried.len() >= 2)
                    && loaded.is_empty()
                {
                    waited_peer = true;
                    let _ = tokio::time::timeout(Duration::from_millis(2500), rx.changed()).await;
                }
                let alias = rx.borrow().clone();
                if let Some(alias) = alias {
                    // Peer names still require independent year or ID evidence
                    // on the receiving card. Never grant the metadata exemption.
                    add_dub_name(&resolved.title, &mut resolved.alts, alias.clone());
                    used_peer = true;
                    let alias_clean = clean_dub_query(&alias);
                    if tried.len() < 3 {
                        // Prefer the exact title when the provider requires punctuation.
                        push_first(&mut queue, &tried, alias_clean);
                        push_first(&mut queue, &tried, alias);
                    }
                    peer_replay = first_page.is_some();
                }
            }
        }
        let replay = if peer_replay || (fetched_titles && !verified_tr_alts.is_empty() && (distinct_local || base.series)) { first_page.take() } else { None };
        let replaying = replay.is_some();
        let next_query = if replay.is_none() && tried.len() < 3 { queue.pop_front() } else { None };
        let is_first = tried.is_empty();
        let r = if let Some(items) = replay {
            json!({"items": items})
        } else if let Some(title) = next_query {
            tried.push(title.clone());
            if tx.is_some_and(|t| t.is_closed()) { break; }
            let search = call("search", json!({ "query": title, "page": 1 }));
            tokio::pin!(search);
            let result = tokio::select! {
                biased;
                r = &mut search => r,
                names = &mut titles, if is_first => {
                    names_ready = Some(names);
                    search.await
                }
            };
            searchable |= result.is_ok();
            if is_first { resolved = with_identity(base, identity).await; }
            result.unwrap_or_else(|e| {
                timed_out |= e == "zaman aşımı";
                Value::Null
            })
        } else if deferred.is_some() && loaded.len() < 2 {
            Value::Null
        } else {
            break;
        };
        let q = &resolved;
        if is_first && !fetched_titles {
            first_page = r["items"].as_array().filter(|items| !items.is_empty())
                .map(|items| items.iter().take(64).cloned().collect());
        }
        let mut seen = HashSet::new();
        let items: Vec<Item> = r["items"].as_array().into_iter().flatten()
            .filter(|x| !ids_conflict(&q.ids, &sync_ids(x)))
            .filter_map(|x| item_of(x, &p.name))
            .filter(|it| !crate::services::fusion::excludes_dub(&it.title, false))
            .filter(|it| !loaded.contains(&it.url) && seen.insert(it.url.clone()))
            .filter(|it| !replaying || deferred.as_ref().is_none_or(|old: &Item| old.url != it.url))
            .collect();
        // A release title's own year ("… (2011) Season 1-8 1080p …") when the
        // plugin gives none.
        let year_of = |it: &Item| it.year.or_else(|| crate::bridge::detail_check::title_year(&it.title));
        let year_close = |a: Option<i32>, b: Option<i64>| matches!((a, b), (Some(a), Some(b)) if i64::from(a).abs_diff(b) <= 1);
        let year_conflict = |a: Option<i32>, b: Option<i64>| matches!((a, b), (Some(a), Some(b)) if i64::from(a).abs_diff(b) > 1);
        let year_agrees = |it: &Item| year_close(q.year, year_of(it));
        let same = |it: &Item| {
            // A two-language title ("Original - Turkish", "Title (Türkçe)") counts
            // with a year that agrees (±1), or with ids to check after `load`.
            // Some movie cards omit the year and join both full titles.
            // Allow a detail lookup only. The year/ID gates below still
            // apply before any media request, even for an exact half.
            let check_detail_year = !q.series && q.year.is_some() && year_of(it).is_none()
                && [" - ", " | ", " / "].iter().any(|sep| it.title.split_once(sep).is_some_and(|(a,b)| {
                    [a,b].iter().any(|half| crate::bridge::detail_check::detail_matches("", &q.title, "", half))
                }));
            let verified = check_detail_year || year_agrees(it) || q.ids.imdb.is_some() || q.ids.tmdb.is_some()
                || verified_tr_alts.iter().any(|t| crate::bridge::detail_check::detail_matches_verified("", t, "", &it.title, true));
            sxxeyy(&it.title).is_none_or(|se| q.series && se == (q.season, q.episode))
                && std::iter::once(&q.title).chain(&q.alts).any(|t| crate::bridge::detail_check::detail_matches_verified("", t, "", &it.title, verified))
                && dub_item_kind(&it.kind, q.series)
                && !year_conflict(q.year, year_of(it))
        };
        let mut matched = prioritize_dub_cards(items.iter().filter(|it| same(it)).cloned().collect(), q);
        // Replay can reveal a localized card even after the original matched.
        // Keep the deferred original for the next real query.
        // Two loads total. Keep a second original card as fallback if the local search misses.
        if is_first && matched.len() == 2 {
            deferred = matched.pop();
        } else if !is_first && !replaying {
            matched.extend(deferred.take());
        }
        tracing::debug!(items = items.len(), matched = matched.len(), "fusion: search");
        for it in matched {
            if loaded.len() >= 2 { break; }
            if !loaded.insert(it.url.clone()) { continue; }
            let d = match call("load", json!({ "url": it.url })).await {
                Ok(d) => d,
                Err(e) => {
                    if e == "zaman aşımı" { timed_out = true; }
                    tracing::debug!("fusion: load failed");
                    continue;
                }
            };
            let ids = sync_ids(&d);
            let kind = s(&d, "type");
            let name = s(&d, "name");
            let detail_year = d["year"].as_i64().filter(|y| *y > 1800)
                .or_else(|| crate::bridge::detail_check::title_year(&name));
            let year_ok = year_agrees(&it) || year_close(q.year, detail_year);
            let year_mismatch = year_conflict(q.year, year_of(&it)) || year_conflict(q.year, detail_year);
            let detail_verified = ids_agree(&q.ids, &ids) || year_ok;
            let verified_tr_alias = !crate::bridge::detail_check::detail_matches("", &q.title, "", &it.title)
                && verified_tr_alts.iter().any(|t| {
                    crate::bridge::detail_check::detail_matches_verified("", t, "", &it.title, true)
                        || (!name.is_empty() && crate::bridge::detail_check::detail_matches_verified("", t, "", &name, true))
                });
            if crate::services::fusion::excludes_dub(&name, false)
                || !dub_item_kind(&kind, q.series)
                || year_mismatch
                || sxxeyy(&name).is_some_and(|se| !q.series || se != (q.season, q.episode))
                || (!name.is_empty() && !std::iter::once(&q.title).chain(&q.alts).any(|t|
                    crate::bridge::detail_check::detail_matches_verified("", t, "", &name, detail_verified || (verified_tr_alias && !year_mismatch)))) {
                continue;
            }
            // Two-language names only with agreeing ids or year (±1); verified TR alias allowed when no year conflict.
            let plain = std::iter::once(&q.title).chain(&q.alts).any(|t| crate::bridge::detail_check::detail_matches("", t, "", &it.title));
            let alias = !crate::bridge::detail_check::detail_matches("", &q.title, "", &it.title);
            let alias_blocked = alias && !detail_verified && !(verified_tr_alias && !year_mismatch);
            let verified = detail_verified || (verified_tr_alias && !year_mismatch);
            if alias_blocked
                || ids_conflict(&q.ids, &ids)
                || !(plain || verified)
                || !crate::bridge::detail_check::detail_matches_verified(&it.url, &it.title, &s(&d, "url"), &s(&d, "name"), verified) {
                tracing::debug!("fusion: other work (ids/title)");
                continue;
            }
            if !q.series && detail_verified {
                if let Some(shared) = shared {
                    if let Some(other) = bilingual_alias(&q.title, &it.title).or_else(|| bilingual_alias(&q.title, &name)) {
                        shared.alias.send_if_modified(|slot| {
                            if slot.is_some() { return false; }
                            *slot = Some(other);
                            true
                        });
                    }
                }
            }
            let mut eps = episodes::parse(&d);
            // Keep the same preferred variant in the next-episode cache.
            eps.sort_by_key(|e| !crate::services::fusion::Lang::of("", &e.name).maybe_turkish());
            let mut evidence = it.title.clone();
            if crate::services::fusion::Lang::of("", &name).named_turkish() { evidence = name.clone(); }
            let data = if q.series {
                if !eps.is_empty() {
                    to_cache.push(CachedShow {
                        item_title: evidence.clone(),
                        url: it.url.clone(),
                        episodes: cached_episodes(&eps),
                    });
                }
                match episode_for(&eps, q.season, q.episode) {
                    Some(e) => {
                        if crate::services::fusion::Lang::of("", &e.name).named_turkish() { evidence = e.name.clone(); }
                        e.data.clone()
                    },
                    None => continue,
                }
            } else if eps.len() <= 1 {
                if let Some(ep) = eps.first() {
                    if crate::services::fusion::excludes_dub(&ep.name, false) { continue; }
                    if crate::services::fusion::Lang::of("", &ep.name).named_turkish() { evidence = ep.name.clone(); }
                }
                let d_url = eps.first().map(|e| e.data.clone()).or_else(|| Some(s(&d, "dataUrl")).filter(|x| !x.is_empty())).unwrap_or(it.url.clone());
                to_cache.push(CachedShow { item_title: evidence.clone(), url: it.url.clone(), episodes: vec![(0, 0, d_url.clone())] });
                d_url
            } else if let Some(ep) = pick_dub_film_ep(&eps) {
                if crate::services::fusion::Lang::of("", &ep.name).named_turkish() { evidence = ep.name.clone(); }
                let d_url = ep.data.clone();
                to_cache.push(CachedShow { item_title: evidence.clone(), url: it.url.clone(), episodes: vec![(0, 0, d_url.clone())] });
                d_url
            } else {
                tracing::debug!(eps = eps.len(), "fusion: film with several entries");
                continue;
            };
            // Background preparation stops at a matching episode. Media links
            // and per-request credentials must be resolved at playback time.
            let Some(tx) = tx else { break 'search };
            let r = match call("loadLinks", json!({ "data": data, "timeoutMs": 30000 })).await {
                Ok(r) => r,
                Err(e) => {
                    if e == "zaman aşımı" { timed_out = true; }
                    continue;
                }
            };
            let links: Vec<Value> = dedupe_links(r.get("links").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(link_ok).collect());
            let out = collect_dub_links(&p.name, &evidence, &links);
            #[cfg(test)]
            if std::env::var_os("TURKOSTREAM_TEST_EXE_DIR").is_some() {
                eprintln!("discovery links={} candidates={} original={}", links.len(), out.len(),
                    links.iter().filter(|l| sources::provider_hint_for(l, Some(&p.name)) == Some(sources::ORIGINAL)).count());
            }
            tracing::debug!(links = links.len(), dub = out.len(), "fusion: links");
            for d in out {
                let is_hinted = d.tier() < 3;
                if tx.send(d).await.is_err() {
                    if !to_cache.is_empty() {
                        if let Ok(mut c) = dub_show_cache().lock() {
                            c.put(&p.name, work_key, to_cache, std::time::Instant::now());
                        }
                    }
                    return (sent, hinted, timed_out, false);
                }
                sent += 1;
                if is_hinted { hinted += 1; }
            }
            // Untagged links may still pass the audio probe, but must not
            // suppress discovery of a labelled dub in the second detail slot.
            if hinted > 0 {
                to_cache.reverse();
                break 'search;
            }
        }
    }
    if !to_cache.is_empty() && (tx.is_some() || to_cache.iter().any(|s| s.episodes.iter().any(|(a,b,_)| (*a,*b) == (base.season,base.episode)))) {
        if let Ok(mut c) = dub_show_cache().lock() {
            c.put(&p.name, work_key, to_cache, std::time::Instant::now());
        }
    }
    (sent, hinted, timed_out, false)
}

fn spec_of(l: &Value, title: String) -> StreamSpec {
    let h = crate::services::stream_caps::link_headers(l.get("headers").and_then(Value::as_object), &s(l, "referer"));
    if !h.rejected.is_empty() {
        tracing::warn!(names = ?h.rejected, host = %crate::services::stream_caps::host_of(&s(l, "url")), "link: headers HTTP cannot carry left out");
    }
    StreamSpec {
        url: link_url(l),
        title,
        headers: h.lines,
        referer: h.referer,
        subtitles: Vec::new(),
        sub: crate::bridge::subtitle::SubHint {
            release: s(l, "name"),
            hash: l["videoHash"].as_str().zip(l["size"].as_u64().filter(|n| *n > 0)).map(|(h, n)| (h.to_owned(), n)),
            fps: l["fps"].as_f64().filter(|f| f.is_finite() && *f > 0.0),
            original_language: l["originalLanguage"].as_str().filter(|v| !v.is_empty()).map(str::to_owned),
            ..Default::default()
        },
        audio: crate::services::fusion::provider_tracks(l),
    }
}

/// What the subtitle search needs about episode `idx`: "Title S01E02". `file`:
/// what the link says of its own file (`spec_of`).
fn sub_hint(d: &Detail, idx: usize, file: crate::bridge::subtitle::SubHint) -> crate::bridge::subtitle::SubHint {
    let id = d.identity(idx);
    let (season, ep) = (id.season.unwrap_or(0), id.episode.unwrap_or(0));
    let numbered = d.series && season > 0 && ep > 0;
    crate::bridge::subtitle::SubHint {
        title: String::new(),
        query: if numbered { format!("{} S{season:02}E{ep:02}", id.title) } else { id.title.clone() },
        season: if numbered { season as u32 } else { 0 },
        episode: if numbered { ep as u32 } else { 0 },
        imdb_id: d.ids.imdb.clone().unwrap_or_default(),
        series: d.series,
        year: d.year.unwrap_or(0),
        ..file
    }
}

fn link_text_score(l: &Value) -> (u8, usize, usize) {
    let audio_rank = if sources::provider_turkish(l).is_some() {
        3
    } else if sources::provider_hint(l).is_some() {
        2
    } else if !sources::title_of(l).trim().is_empty() {
        1
    } else {
        0
    };
    (audio_rank, sources::tags_of(l).len(), s(l, "name").trim().len() + s(l, "source").trim().len())
}

fn merge_link(dst: &mut Value, src: Value) {
    let src_score = link_text_score(&src);
    let dst_score = link_text_score(dst);
    let (Some(d), Some(o)) = (dst.as_object_mut(), src.as_object()) else { return };
    if src_score > dst_score {
        let non_empty = |k: &str| o.get(k).filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()));
        if let Some(v) = non_empty("name") {
            d.insert("name".into(), v.clone());
        }
        if let Some(v) = non_empty("source") {
            d.insert("source".into(), v.clone());
        } else if d.contains_key("source") && link_text_score(&Value::Object(d.clone())) < src_score {
            d.remove("source");
        }
    } else {
        for k in ["name", "source"] {
            let empty = d.get(k).and_then(Value::as_str).is_none_or(|v| v.trim().is_empty());
            if empty {
                if let Some(v) = o.get(k).filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) {
                    d.insert(k.into(), v.clone());
                }
            }
        }
    }
    let dq = d.get("quality").and_then(Value::as_i64).unwrap_or(0);
    let oq = o.get("quality").and_then(Value::as_i64).unwrap_or(0);
    if oq > dq {
        d.insert("quality".into(), Value::from(oq));
    }
    if d.get("type").and_then(Value::as_str).is_none_or(|v| v.trim().is_empty()) {
        if let Some(v) = o.get("type").filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) {
            d.insert("type".into(), v.clone());
        }
    }
    if let Some(extra) = o.get("audioTracks").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        let entry = d.entry("audioTracks".to_owned()).or_insert_with(|| Value::Array(Vec::new()));
        if !entry.is_array() {
            *entry = Value::Array(Vec::new());
        }
        if let Some(arr) = entry.as_array_mut() {
            for t in extra {
                if !arr.contains(t) {
                    arr.push(t.clone());
                }
            }
        }
    }
}

/// Links that would open the same stream (same url, same headers) once, keeping
/// the richest audio/quality/track metadata on collisions.
fn dedupe_links(links: Vec<Value>) -> Vec<Value> {
    let key = |l: &Value| {
        if sources::is_lazy(l) { return sources::link_id(l); }
        let mut h: Vec<String> = l.get("headers").and_then(Value::as_object).map(|m| m.iter().map(|(k, v)| format!("{}:{}", k.to_lowercase(), v)).collect()).unwrap_or_default();
        h.sort();
        format!("{}|{}|{}", link_url(l), s(l, "referer").trim(), h.join(";"))
    };
    let mut out: Vec<Value> = Vec::new();
    let mut idx: HashMap<String, usize> = HashMap::new();
    for l in links {
        let k = key(&l);
        if let Some(&i) = idx.get(&k) {
            merge_link(&mut out[i], l);
        } else {
            idx.insert(k, out.len());
            out.push(l);
        }
    }
    out
}

fn quality_of(l: &Value) -> String {
    match l.get("quality").and_then(Value::as_i64) {
        Some(q) if q >= 2160 => "4K".into(),
        Some(q) if q > 0 => format!("{q}p"),
        _ => String::new(),
    }
}

/// Key of the per-series audio preference (`*` = the last pick for any series).
fn pref_key(provider: &str, series: &str) -> String {
    sources::digest((provider, series))
}

/// Audio label of every link: the user's own label first, then the provider's.
fn link_labels(app: &Arc<AppState>, d: &Detail, links: &[Value]) -> Vec<Option<(String, bool)>> {
    let tw = sources::twin_numbers(links);
    let saved = app.with(|s, _| s.source_labels.clone()).unwrap_or_default();
    links
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let key = sources::label_key(&d.item.provider, &d.item.url, &sources::title_of(l), tw[i].0);
            let old = format!("{}|{}|{}#{}", d.item.provider, d.item.url, sources::title_of(l), tw[i].0);
            sources::label_of_for(l, saved.get(&key).or_else(|| saved.get(&old)).map(String::as_str), Some(discover::via(l).unwrap_or(&d.item.provider)))
        })
        .collect()
}

fn saved_pref(app: &Arc<AppState>, d: &Detail) -> Option<String> {
    app.with(|s, _| s.source_audio_pref.get(&pref_key(&d.item.provider, &d.item.url)).or_else(|| s.source_audio_pref.get(&format!("{}|{}", d.item.provider, d.item.url))).or_else(|| s.source_audio_pref.get("*")).cloned()).ok().flatten()
}

/// Why the playing link changes. Only the user's own pick is the series'
/// preference; a failover or an accepted seek offer is for this time only and
/// must not overwrite it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PickBy {
    User,
    Failover,
    SeekOffer,
}

pub(super) fn learned_seek(ui: &MainWindow) {
    if !FILE_READY.load(Ordering::SeqCst) { return; }
    let Some(ctx) = CTX.get() else { return };
    if let Some(p) = ctx.st().playing.as_mut() {
        source_choice::measured_cap(p, true);
        push_sources(ui, p);
    }
}

fn push_sources(ui: &MainWindow, p: &Playing) {
    let tw = sources::twin_numbers(&p.links);
    let ranged = p.ranged();
    let mut bad = source_choice::health(&p.links);
    for (i, failed) in p.failed.iter().enumerate() { bad[i] |= failed; }
    let rows = sources::order(&p.links, &p.labels, &bad, &ranged);
    let last = p.last_family.as_ref().and_then(|family| rows.iter().find(|r| {
        let i = r.idx;
        sources::family(&p.links[i], p.labels[i].as_ref().map(|v| v.0.as_str())) == *family
    })).map(|r| r.idx);
    let v: Vec<SourceItem> = rows
        .iter()
        .map(|r| {
            let (i, l) = (r.idx, &p.links[r.idx]);
            let raw = sources::title_of(l);
            let lazy = sources::is_lazy(l);
            let (base, range, size) = if lazy { sources::facts(l) } else { (sources::display_title(l, Some(&p.show)), String::new(), String::new()) };
            // Sources that read the same are told apart by number (twins by raw name).
            let title = match tw[i] {
                (n, many) if many > 1 && base.contains(" · ") => format!("{base} · #{n}"),
                (n, many) if many > 1 => format!("{base} {n}"),
                _ => base,
            };
            let label = p.labels.get(i).cloned().flatten();
            let audio = label.as_ref().map(|(a, manual)| if *manual { format!("{a} (elle)") } else { a.clone() });
            let detail = sources::display_detail(l, audio.as_deref());
            // Technical details: the provider's raw name, when the row reads otherwise.
            let tags = if raw.trim() == title.trim() { String::new() } else { raw };
            let failed = p.failed.get(i).copied().unwrap_or(false);
            // Measured facts only: what mpv reported, how the host serves.
            let note = if failed {
                "Bu oturumda açılamadı / kesildi".to_string()
            } else if let Some(v) = p.verified.get(&i) {
                v.clone()
            } else {
                String::new()
            };
            SourceItem {
                idx: i as i32,
                name: title.into(),
                detail: detail.into(),
                quality: quality_of(l).into(),
                current: i == p.current,
                audio: label.as_ref().map(|(a, _)| a.clone()).unwrap_or_default().into(),
                manual: label.is_some_and(|(_, m)| m),
                header: r.header.clone().into(),
                tags: tags.into(),
                note: note.into(),
                warn: failed,
                seek: match ranged[i] { Some(true) => "Sarılabilir", Some(false) => "Sınırlı", None => "" }.into(),
                last: last == Some(i),
                range: range.into(),
                size: size.into(),
                cached: sources::is_cached(l),
                dim: sources::not_cached(l),
                mirrors: r.mirrors as i32,
                // The current link is always shown, even as another host's mirror.
                hidden: (r.folded || r.mirror_of.is_some()) && i != p.current && last != Some(i),
                badge: r.pick.into(),
            }
        })
        .collect();
    let sh = ui.global::<Shell>();
    // What is playing, for the top bar: source, quality, audio language.
    let cur = v.iter().find(|x| x.current);
    sh.set_p_src_name(cur.map(|x| x.name.clone()).unwrap_or_default());
    sh.set_p_src_quality(cur.map(|x| x.quality.clone()).unwrap_or_default());
    sh.set_p_src_audio(cur.map(|x| x.audio.clone()).unwrap_or_default());
    sh.set_sources_folded(v.iter().filter(|r| r.hidden).count() as i32);
    sh.set_sources(ModelRc::new(VecModel::from(v)));
    let g: Vec<SourceItem> = sources::groups_with(&p.links, &p.labels, p.current, &ranged, &bad)
        .into_iter()
        .map(|g| SourceItem {
            idx: g.best as i32,
            name: g.label.into(),
            detail: if g.count > 1 { format!("{} kaynak", g.count).into() } else { SharedString::new() },
            quality: quality_of(&p.links[g.best]).into(),
            current: g.current,
            ..SourceItem::default()
        })
        .collect();
    sh.set_audio_groups(ModelRc::new(VecModel::from(g)));
    sh.set_audio_unlabelled(p.labels.iter().filter(|l| l.is_none()).count() as i32);
}

fn save_progress(ctx: &Ctx, mpv_state: &Arc<MpvState>, finished: bool) {
    let Ok(mpv) = mpv_state.get() else { return };
    let dur = mpv.get::<f64>("duration").unwrap_or(0.0);
    let raw = mpv.get::<f64>("time-pos").unwrap_or(0.0);
    save_progress_with(ctx, raw, dur, finished);
}

fn save_progress_with(ctx: &Ctx, raw: f64, dur: f64, finished: bool) {
    let Some((profile, item)) = progress_row(&ctx.st(), raw, dur, finished) else { return };
    ctx.db.save_watch_progress_for(&profile, &item).log_err("save watch progress");
}

/// What the history keeps of the episode in the player, and for which profile.
fn progress_row(st: &St, raw: f64, dur: f64, finished: bool) -> Option<(String, WatchHistoryItem)> {
    let p = st.playing.as_ref()?;
    let d = &st.detail;
    // A lobby's title is only worth coming back to with the plugin it is from.
    if d.shared.is_some() && !party::can_return(st) { return None; }
    let watched = if finished { dur } else { crate::bridge::playback::watched_pos(raw, dur) };
    // Where to come back to keeps a resume not reached and never poisons
    // history with a duration snap from a faulty EOF; whether the episode is
    // done only ever follows what was really played.
    let pos = if finished { dur } else { crate::bridge::playback::recovery_pos(raw, dur) };
    if dur <= 0.0 || (pos < 5.0 && !finished) {
        return None;
    }
    // Not one of the open title's episodes: nothing to keep.
    let name = d.eps.get(p.detail_ep)?.name.clone();
    let (season, ep) = d.ep_key(p.detail_ep);
    let item = WatchHistoryItem {
        id: None,
        media_id: d.item.url.clone(),
        provider_id: d.item.provider.clone(),
        title: if d.title.is_empty() { d.item.title.clone() } else { d.title.clone() },
        poster_url: Some(if d.poster.is_empty() { d.item.poster.clone() } else { d.poster.clone() }).filter(|x| !x.is_empty() && !home_cache::sensitive(x)),
        episode_num: Some(ep as i32),
        season_num: Some(season as i32),
        episode_name: Some(name).filter(|x| !x.is_empty()),
        position_ms: (pos * 1000.0) as i64,
        duration_ms: (dur * 1000.0) as i64,
        last_watched_at: chrono::Utc::now().timestamp(),
        is_completed: completed(finished, watched, dur),
    };
    Some((p.profile.clone(), item))
}

/// Another title is about to take the open one's place: the episode in the
/// player is saved under its own title and let go. Its index and the progress
/// timer mean nothing for the next title.
fn leave_playing(ctx: &Ctx, mpv_state: &Arc<MpvState>) {
    ep_switch_done();
    if ctx.st().playing.is_none() { return; }
    save_progress(ctx, mpv_state, false);
    refresh_history(ctx);
    PROGRESS_TIMER.with(slint::Timer::stop);
    ctx.st().playing = None;
}

/// An episode counts as watched at its natural end or past 92 % of what was
/// really played: a resume asked for near the end (and refused or failed)
/// is a place to return to, never a finished episode.
fn completed(finished: bool, watched: f64, dur: f64) -> bool {
    finished || (dur > 0.0 && watched / dur > 0.92)
}

/// Hands the chosen link of `p` to the player: where to go on, titles, sources.
#[allow(clippy::too_many_arguments)]
fn begin_playing(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, d: &Detail, p: Playing, status: String, times: pipeline::Times) {
    let sh = ui.global::<Shell>();
    let idx = p.detail_ep;
    let (season, ep) = d.ep_key(idx);
    // Resume where this episode was left, unless it was nearly done.
    if let Some(h) = d.history.get(&(season, ep)) {
        if !h.0 && h.1 > 15_000 && (h.2 <= 0 || (h.1 as f64) < h.2 as f64 * 0.95) {
            set_pending_resume(h.1 as f64 / 1000.0);
        }
    }
    let title = d.player_title(idx);
    let mut spec = spec_of(&p.links[p.current], title);
    spec.sub = sub_hint(d, idx, std::mem::take(&mut spec.sub));
    let subs = p.subs.clone();
    push_sources(ui, &p);
    sh.set_p_catalog(true);
    sh.set_p_offline(d.offline);
    sh.set_p_title(d.player_labels(idx).0.into());
    sh.set_p_sub(d.player_labels(idx).1.into());
    sh.set_p_has_prev(d.prev_ep(idx).is_some());
    sh.set_p_has_next(d.next_ep(idx).is_some());
    sh.set_p_next_label(d.next_ep(idx).map(|n| d.ep_label(n)).unwrap_or_default().into());
    sh.set_d_status(status.into());
    ctx.st().put_playing(d, p);
    dub_next::bind(&spec);
    ui.set_has_file(true);
    crate::bridge::smartskip::set_catalog(skip_ctx(d, idx, &spec.url));
    times.mark("mpv_open");
    start_open(ui, mpv_state, app_state, &spec, subs);
    trim_poster_cache_for_playback();
    sync_glass_env(ui);
    if d.series {
        let mut st = ctx.st();
        let s_i = st.detail.seasons.iter().position(|x| *x == season).unwrap_or(0);
        st.detail.season_idx = s_i;
        let det = st.detail.clone();
        drop(st);
        push_episodes(ui, &det, idx as i32);
    } else {
        sh.set_d_current_ep(idx as i32);
    }
    start_progress_timer(ctx, mpv_state, app_state);
}

/// Episode switches that stopped the player: an answer about the file from
/// before one must not open it again.
static EP_SWITCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Names the episode being prepared, over the player, until `ep_switch_done`.
fn ep_switch_show(ui: &MainWindow, d: &Detail, idx: usize) {
    let (title, sub) = d.player_labels(idx);
    let sh = ui.global::<Shell>();
    sh.set_p_title(title.into());
    sh.set_p_sub(sub.into());
    let ps = ui.global::<crate::PlayerState>();
    ps.set_ep_switch_title(d.player_title(idx).into());
    ps.set_ep_switch_sub("Bölüm hazırlanıyor…".into());
    ps.set_ep_switching(true);
    EP_SWITCH.set(Some(ui.as_weak()));
}

/// Another episode was asked for inside the player: the old one stops now, and
/// its links are only looked for after that. Its progress is already saved.
/// `St::playing` keeps the old episode until the new one opens, so after a
/// failure "next" asks for the same one again.
fn ep_switch_begin(ui: &MainWindow, mpv_state: &Arc<MpvState>, d: &Detail, idx: usize) {
    let Ok(mpv) = mpv_state.get() else { return };
    ep_switch_show(ui, d, idx);
    for t in [&OPEN_GUARD, &STUCK, &PROGRESS_TIMER] { t.with(slint::Timer::stop); }
    EP_SWITCHES.fetch_add(1, Ordering::SeqCst);
    PICK.fetch_add(1, Ordering::SeqCst);
    // Whatever still comes from the old file is not about this episode
    // (`ours`, `stale`); `mark_opening` or `ep_switch_done` ends that.
    OPEN_ENTRY.store(i64::MAX, Ordering::SeqCst);
    FILE_READY.store(false, Ordering::SeqCst);
    crate::state::take_pending_resume();
    cancel_subs();
    SEEK_OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let sh = ui.global::<Shell>();
    sh.set_seek_offer(SharedString::new());
    sh.set_p_loading(false);
    sh.set_sources(ModelRc::default());
    crate::bridge::party::closed(ui);
    // As in `player_back`, not marked as replaced (`events::begin_open`): its
    // END_FILE runs the usual cleanup (Fusion, subtitles, Motion, Vision).
    mpv.command(&["stop"]).log_err("stop for episode switch");
    ui.set_current_time(0.0);
    ui.set_duration(0.0);
}

/// The new episode has its first picture, failed, or is not wanted any more.
/// `true`: the waiting screen was up. UI thread only.
fn ep_switch_done() -> bool {
    let Some(w) = EP_SWITCH.take() else { return false };
    let _ = OPEN_ENTRY.compare_exchange(i64::MAX, -1, Ordering::SeqCst, Ordering::SeqCst);
    if let Some(ui) = w.upgrade() { ui.global::<crate::PlayerState>().set_ep_switching(false); }
    true
}

/// A file or address of the user's own opens: an episode still being prepared
/// must not take its place later.
pub(crate) fn own_file() {
    let Some(ui) = EP_SWITCH.with_borrow(|w| w.as_ref().and_then(Weak::upgrade)) else { return };
    ep_switch_done();
    let Some(ctx) = CTX.get() else { return };
    let task = {
        let mut st = ctx.st();
        if !st.resolving { return; }
        st.resolving = false;
        st.warm = None;
        st.play_task.take()
    };
    PREP_GEN.fetch_add(1, Ordering::SeqCst);
    if let Some(t) = task { t.abort(); }
    dub_next::stop();
    let sh = ui.global::<Shell>();
    sh.set_d_resolving(false);
    sh.set_d_status(SharedString::new());
}

fn play_episode(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, idx: usize) {
    {
        let mut st = ctx.st();
        if st.resolving || idx >= st.detail.eps.len() || st.detail.shared.is_some() {
            return;
        }
        st.resolving = !st.detail.offline;
    }
    if ctx.st().detail.offline {
        // On the disk: opens in this same turn, so there is no wait to show.
        downloads::play_file(ctx, ui, mpv_state, app_state, idx);
        return;
    }
    let times = pipeline::Times::play();
    times.mark("play");
    pipeline::save_switch(ctx, mpv_state, idx);
    let sh = ui.global::<Shell>();
    sh.set_d_resolving(true);
    sh.set_d_status("Bağlantılar alınıyor…".into());
    sh.set_autonext_show(false);
    let (d, gen) = {
        let st = ctx.st();
        (st.detail.clone(), st.detail_gen)
    };
    {
        let mut st = ctx.st();
        if let Some(t) = st.preload_task.take() { t.abort(); }
        if let Some(t) = st.late_task.take() { t.abort(); }
    }
    dub_next::requested(ctx, mpv_state, &d, idx);
    let prep_gen = PREP_GEN.load(Ordering::SeqCst);
    // Coming from the shell: bring the player in now and fetch behind it. From
    // inside the player the old episode gives way at once.
    if ui.get_has_file() && ctx.st().playing.is_some() {
        ep_switch_begin(ui, mpv_state, &d, idx);
    } else if !ui.get_has_file() {
        sh.set_p_title(d.player_labels(idx).0.into());
        sh.set_p_sub(d.player_labels(idx).1.into());
        sh.set_p_prep(true);
    }
    let owner = ctx.clone();
    let (w, ctx, mpv_state, app_state) = (ui.as_weak(), ctx.clone(), mpv_state.clone(), app_state.clone());
    let task = runtime().spawn(async move {
        let _hold = ctx.engine.hold();
        let t = std::time::Instant::now();
        // Fetched and checked while the previous episode played (`preload_next`).
        // Early open: the engine tells each link as the plugin finds it. The
        // video starts with the first good ones (`pipeline::start_now`); the
        // same call goes on behind the player and its other links join the
        // source list (`late_links`).
        let mut more: Option<Arc<pipeline::Flight>> = None;
        let r = match take_preload(gen, idx) {
            Some(v) => { more = pipeline::take_more(&ctx, gen, idx, &v); Ok(v) },
            None => match ctx.prov(&d.item.provider).await {
                Some(p) => {
                    let (flight, reply) = pipeline::open_episode(&ctx, &p, &app_state, &d, gen, idx).await;
                    if PREP_GEN.load(Ordering::SeqCst) != prep_gen { return; }
                    if reply.as_ref().is_ok_and(|v| v["completed"] == false && v["error"].is_null()) { more = Some(flight); }
                    reply
                }
                None => Err("sağlayıcı yüklü değil".into()),
            },
        };
        let playable = |r: &Result<Value, String>| -> Vec<Value> {
            let all = r.as_ref().ok().and_then(|v| v["links"].as_array()).into_iter().flatten();
            dedupe_links(all.filter(|l| link_ok(l) && source_choice::matches_episode(&d, idx, l)).cloned().collect())
        };
        let mut r = r;
        let mut links = playable(&r);
        if !links.is_empty() { times.mark("first_playable_links"); }
        let alive = || PREP_GEN.load(Ordering::SeqCst) == prep_gen && ctx.st().detail_gen == gen;
        // Only a start that was cancelled ends here: nothing playable, or
        // another title opened, still goes on to clear the waiting screen.
        let stopped = || PREP_GEN.load(Ordering::SeqCst) != prep_gen;
        if !source_choice::went_on(&app_state, &d, idx, &links, alive, stopped).await { return; }
        // None of the early ones can be opened by anyone: the rest decides.
        if alive() && (source_choice::all_spent(&links) || links.iter().all(sources::not_cached)) {
            if let Some(flight) = more.take() {
                r = flight.result().await;
                links = playable(&r);
                if !source_choice::went_on(&app_state, &d, idx, &links, alive, stopped).await { return; }
            }
        }
        let mut subs: Vec<SubItem> = r.as_ref().ok().map(|v| subfiles::parse_subs(v.get("subtitles"))).unwrap_or_default();
        let mut err = match &r {
            Err(e) if e == discover::NO_SOURCE => Some(e.clone()),
            Err(e) => Some(format!("Bağlantı alınamadı: {e}")),
            Ok(_) if links.is_empty() => Some("Oynatılabilir bağlantı bulunamadı (DRM, torrent veya desteklenmeyen kaynak).".to_string()),
            Ok(_) if more.is_none() && source_choice::all_spent(&links) => Some("Bu kaynaktaki dosyalar silinmiş ya da günlük indirme kotası dolmuş. Başka bir sağlayıcı seç.".to_string()),
            Ok(_) => None,
        };
        tracing::info!(provider = %d.item.provider, links = links.len(), early = more.is_some(), ms = t.elapsed().as_millis() as u64, "perf: loadLinks");
        let mut labels = link_labels(&app_state, &d, &links);
        let (mut order, mut last_family) = source_choice::ranked_with_history(&app_state, &d, idx, &links, &labels);
        let mut failed = vec![false; links.len()];
        if err.is_none() && alive() {
            err = open_first(&ctx.remote, &mut links, &mut order, &mut failed, alive).await;
        }
        if err.is_some() && alive() {
            if let Some((flight, v)) = discover::instead(&ctx, &d, idx, &links).await {
                more = (v["completed"] == false).then_some(flight);
                subs = subfiles::parse_subs(v.get("subtitles"));
                links = playable(&Ok(v));
                if !source_choice::went_on(&app_state, &d, idx, &links, alive, stopped).await { return; }
                labels = link_labels(&app_state, &d, &links);
                (order, last_family) = source_choice::ranked_with_history(&app_state, &d, idx, &links, &labels);
                failed = vec![false; links.len()];
                err = open_first(&ctx.remote, &mut links, &mut order, &mut failed, alive).await;
            }
        }
        let (secs, partial) = (t.elapsed().as_secs_f32(), more.is_some());
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            // Backed out while fetching: the cancel already reset the state.
            if PREP_GEN.load(Ordering::SeqCst) != prep_gen {
                return;
            }
            ctx.st().resolving = false;
            sh.set_p_prep(false);
            sh.set_d_resolving(false);
            // The user moved on to another title while the links were being
            // fetched: starting this stream now would play something they left.
            if ctx.st().detail_gen != gen {
                sh.set_d_status(SharedString::new());
                if ep_switch_done() { ui.set_controls_visible(true); }
                return;
            }
            if let Some(e) = err {
                dub_next::stop();
                // Nothing plays any more: the way back and "next" have to show.
                if ep_switch_done() { ui.set_controls_visible(true); }
                sh.set_d_status(e.clone().into());
                if e == discover::NO_SOURCE {
                    sh.set_page("plugins".into());
                    sh.invoke_navigated("plugins".into());
                }
                sh.set_toast(e.into());
                return;
            }
            let Some(&best) = order.first() else {
                if ep_switch_done() { ui.set_controls_visible(true); }
                return;
            };
            times.mark("source_selected");
            if order.iter().any(|&i| sources::height_of(&links[i]) > sources::height_of(&links[best])) {
                crate::bridge::playback::notify(ui, format!("Otomatik kaynak · {}", quality_of(&links[best])));
            }
            let p = Playing { detail_ep: idx, url: link_url(&links[best]), links, subs, current: best, labels, failed, retries: 0, verified: HashMap::new(), seek_ok: HashMap::new(), last_family, start_order: order, show: d.title.clone(), profile: ctx.db.active_profile() };
            let status = if partial { format!("Bağlantı {secs:.1} sn'de hazırlandı · diğer kaynaklar arka planda") } else { format!("Bağlantı {secs:.1} sn'de hazırlandı") };
            begin_playing(&ctx, ui, &mpv_state, &app_state, &d, p, status, times);
            if let Some(flight) = more {
                late_links(&ctx, &ui.as_weak(), &mpv_state, &app_state, flight, gen, idx);
            }
        });
    });
    owner.st().play_task = Some(task.abort_handle());
}

/// Links opened on the user's account before an episode gives up.
const MAX_LAZY_OPENS: usize = 3;
const NOT_CACHED: &str = "TorBox önbelleğinde yok. İndirme başlatılmaz, başka bir kaynak seç.";

/// Gives a link of an addon or TorBox its address. Nothing else asks for one:
/// each question counts against the user's account.
async fn open_link(remote: &remote::Remote, l: &mut Value, renew: bool) -> Result<(), remote::Fail> {
    if sources::not_cached(l) {
        return Err(remote::Fail { text: NOT_CACHED.to_owned(), account: false });
    }
    match remote.open(&s(l, "lazy"), renew).await {
        Ok(r) => {
            source_choice::opened(l, Ok(r.seekable));
            crate::services::fusion::mark_private(r.url.expose());
            l["url"] = r.url.expose().into();
            if let Some(f) = r.file { chosen_file(l, &f); }
            l["headers"] = r.headers.iter().map(|(k, v)| (k.clone(), Value::from(v.expose()))).collect::<serde_json::Map<_, _>>().into();
            Ok(())
        }
        Err(e) => {
            if !e.account { source_choice::opened(l, Err(())); }
            Err(e)
        }
    }
}

/// What TorBox says of the file it chose, over what the addon said: an addon's
/// hash of a file of another size is of another file.
fn chosen_file(l: &mut Value, f: &turkostream_sources::torbox::File) {
    if f.size == 0 { return }
    if f.video_hash.is_some() || l["size"].as_u64().is_some_and(|n| n != f.size) {
        l["videoHash"] = f.video_hash.as_deref().into();
    }
    l["size"] = f.size.into();
}

/// Opens the first link of `order` when it is a lazy one, and the next only if
/// that fails. `Some` = why nothing can be played.
async fn open_first(remote: &remote::Remote, links: &mut [Value], order: &mut Vec<usize>, failed: &mut [bool], alive: impl Fn() -> bool) -> Option<String> {
    let mut why = links.iter().any(sources::not_cached).then(|| NOT_CACHED.to_owned());
    if order.is_empty() && why.is_none() { return Some("Uygun bölüm veya korumasız kaynak bulunamadı.".into()); }
    for _ in 0..MAX_LAZY_OPENS {
        let Some(&i) = order.first() else { break };
        if !sources::is_lazy(&links[i]) { return None; }
        match open_link(remote, &mut links[i], false).await {
            Ok(()) => return None,
            Err(e) => {
                why = Some(e.text);
                if e.account || !alive() { break; }
                failed[i] = true;
                order.remove(0);
            }
        }
    }
    why
}

/// What one `loadLinks` is asked to finish in.
const LINKS_MS: u64 = 30_000;
/// How long the start waits for a better source than the ones already found.
const EARLY_LINKS: Duration = Duration::from_secs(3);

/// The links (and subtitles) the plugin finds after the start join the list
/// as they come, in batches, so a failover has them before the plugin ends.
fn late_links(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, mpv_state: &Arc<MpvState>, app: &Arc<AppState>, flight: Arc<pipeline::Flight>, gen: u64, idx: usize) {
    let owner = ctx.clone();
    let (ctx, w, mpv_state, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app.clone());
    let task = runtime().spawn(async move {
        let _hold = ctx.engine.hold();
        let t = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + LOAD_LINKS_TIMEOUT;
        let mut seen = 0;
        loop {
            let Ok(now) = tokio::time::timeout_at(deadline, flight.more(seen)).await else { break };
            let last = flight.done();
            let answer = if last { flight.result().await.unwrap_or_else(|_| flight.so_far()) } else { flight.so_far() };
            let links: Vec<Value> = answer["links"].as_array().into_iter().flatten().filter(|l| link_ok(l)).cloned().collect();
            let subs = subfiles::parse_subs(answer.get("subtitles"));
            tracing::info!(links = links.len(), subs = subs.len(), last, ms = t.elapsed().as_millis() as u64, "perf: loadLinks (rest, behind the player)");
            if !links.is_empty() || !subs.is_empty() {
                let (ctx, mpv_state, app) = (ctx.clone(), mpv_state.clone(), app.clone());
                ui_do(&w, move |ui| merge_late_links(&ctx, ui, &mpv_state, &app, gen, idx, links, subs));
            }
            if last { break; }
            seen = now;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    owner.st().late_task = Some(task.abort_handle());
}

/// Links not already listed (by url), deduplicated among themselves.
fn new_links(known: &[Value], more: Vec<Value>) -> Vec<Value> {
    let id = |l: &Value| if sources::is_lazy(l) { sources::link_id(l) } else { link_url(l) };
    let have: HashSet<String> = known.iter().map(id).collect();
    dedupe_links(more.into_iter().filter(|l| !have.contains(&id(l))).collect())
}

fn merge_late_links(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app: &Arc<AppState>, gen: u64, idx: usize, more: Vec<Value>, more_subs: Vec<SubItem>) {
    let mut add_subs = Vec::new();
    {
        let mut st = ctx.st();
        if st.detail_gen != gen {
            return;
        }
        let d = st.detail.clone();
        let Some(p) = st.playing.as_mut().filter(|p| p.detail_ep == idx) else { return };
        if !more_subs.is_empty() {
            let have: HashSet<String> = p.subs.iter().map(|s| s.url.clone()).collect();
            for s in more_subs {
                if !have.contains(&s.url) {
                    p.subs.push(s.clone());
                    add_subs.push(s);
                }
            }
        }
        let add = new_links(&p.links, more.into_iter().filter(|l| source_choice::matches_episode(&d, idx, l)).collect());
        if !add.is_empty() {
            let n = add.len();
            p.links.extend(add);
            // Labels of the whole list (twin numbers can change with new names).
            p.labels = link_labels(app, &d, &p.links);
            p.start_order = source_choice::ranked(app, &d, idx, &p.links, &p.labels);
            p.failed.resize(p.links.len(), false);
            tracing::info!(added = n, total = p.links.len(), "sources: late links joined");
            push_sources(ui, p);
        }
    }
    if !add_subs.is_empty() {
        tracing::info!(added = add_subs.len(), "subtitles: late plugin subtitles joined");
        append_subs(ui, mpv_state, app, add_subs);
    }
}

fn start_progress_timer(ctx: &Arc<Ctx>, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let (ctx, mpv, app) = (ctx.clone(), mpv_state.clone(), app_state.clone());
    PROGRESS_TIMER.with(|t| {
        t.start(slint::TimerMode::Repeated, Duration::from_secs(30), move || {
            if ctx.st().playing.is_some() {
                save_progress(&ctx, &mpv, false);
                preload_next(&ctx, &mpv, &app);
                dub_next::tick(&ctx, &mpv, &app);
            }
        });
    });
}

/// The next episode's `loadLinks` answer, fetched near the end of the current
/// one: (`detail_gen`, episode index, when, answer).
struct Preload {
    main: crate::services::fusion::HttpCtx,
    gen: u64,
    idx: usize,
    at: std::time::Instant,
    answer: Value,
}

static PRELOAD: Mutex<Option<Preload>> = Mutex::new(None);
/// Outer bound on one `loadLinks` RPC (the plugin is asked for 30 s).
const LOAD_LINKS_TIMEOUT: Duration = Duration::from_secs(35);

static PRELOAD_BUSY: AtomicBool = AtomicBool::new(false);
struct PreloadGuard;
impl Drop for PreloadGuard {
    fn drop(&mut self) {
        PRELOAD_BUSY.store(false, Ordering::SeqCst);
    }
}
/// Last attempt (title, episode, when): one try per episode per TTL, even a failed one.
static PRELOAD_TRIED: Mutex<Option<(u64, usize, std::time::Instant)>> = Mutex::new(None);
/// Provider links carry short-lived tokens: an older answer is fetched again.
const PRELOAD_TTL: Duration = Duration::from_secs(10 * 60);

/// The preloaded answer for episode `idx` of the title `gen`, if still fresh.
fn take_preload(gen: u64, idx: usize) -> Option<Value> {
    let mut g = PRELOAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = g.take()?;
    (p.gen == gen && p.idx == idx && p.at.elapsed() < PRELOAD_TTL).then_some(p.answer)
}

/// The source changed: what was fetched from the old one is not played.
fn forget_preload() {
    *PRELOAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *PRELOAD_TRIED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Whether the next episode is fetched now: in the last 8 minutes, or the
/// last fifth of an episode shorter than 40 minutes. Always well inside
/// `PRELOAD_TTL` of the episode's end, so the answer is still fresh when used.
fn preload_due(pos: f64, dur: f64) -> bool {
    dur > 0.0 && (dur - pos <= 480.0 || (dur < 2400.0 && pos / dur >= 0.80))
}

/// Shared cap for parallel opening and next-episode probes.
const PRELOAD_LINK_TRIES: usize = 3;

// The existing next-episode job admits at most one additional provider.
// Never wake the all-provider catalog or resolve media for this preparation.
async fn prepare_next_dub(ctx: &Arc<Ctx>, ms: &Arc<MpvState>, gen: u64, cur: usize, next: usize, aid: i64) {
    let (url, ep) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref().filter(|p| st.detail_gen == gen && p.detail_ep == cur) else { return };
        if next >= st.detail.eps.len() { return; }
        (p.url.clone(), st.detail.ep_key(next))
    };
    let Some(mut q) = dub_query(&url).filter(|q| q.series) else { return };
    let work = dub_work_key(&q);
    let Some(name) = dub_show_cache().lock().ok().and_then(|c| c.refresh_for(&work, ep)) else { return };
    let Some(p) = ctx.st().providers.iter().flatten().find(|p| p.name == name
        && crate::services::fusion::turkish_tag(&p.lang) && dub_kind(&p.types, true)).cloned() else { return };
    if dub_perf().lock().is_ok_and(|perf| perf_of(&perf, &name).and_then(|e| e.retry_after).is_some_and(|t| t > std::time::Instant::now())) { return; }
    if !ctx.installed().iter().any(|i| i.rec.enabled && i.path == p.path) { return; }
    let allowed = || {
        let still = { let st = ctx.st(); st.detail_gen == gen && st.playing.as_ref().is_some_and(|p| p.detail_ep == cur && p.url == url) };
        still && ms.get().is_ok_and(|m| m.get::<i64>("aid").ok() == Some(aid)
            && crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Preload))
    };
    if !allowed() { return; }
    let Some((cid, info)) = ctx.engine.fusion_plugin(&p.path).await else { return };
    if !dub_runtime(&info, &p.engine, false, true) || !allowed() { return; }
    (q.season, q.episode) = ep;
    let localized = DubNames::default();
    let prep = dubs_of(ctx, cid, &p, &q, &localized, None, &work, None);
    tokio::pin!(prep);
    loop {
        tokio::select! {
            _ = &mut prep => break,
            _ = tokio::time::sleep(Duration::from_millis(500)) => if !allowed() { break; }
        }
    }
}

/// Near the end of an episode (see `preload_due`), resolves the
/// next episode's links through the same engine — no second JVM, no video
/// read beyond a one-byte check of the link that would be played. Runs from
/// the existing 30 s progress tick, once per episode; an answer that arrives
/// after the title or episode changed is dropped.
fn preload_next(ctx: &Arc<Ctx>, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let Ok(m) = mpv_state.get() else { return };
    let (pos, dur) = (m.get::<f64>("time-pos").unwrap_or(0.0), m.get::<f64>("duration").unwrap_or(0.0));
    if !preload_due(pos, dur) {
        return;
    }
    let (gen, cur, next, provider) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref().filter(|_| !st.detail.offline) else { return };
        let Some(next) = st.detail.next_ep(p.detail_ep) else { return };
        (st.detail_gen, p.detail_ep, next, st.detail.item.provider.clone())
    };
    // Last in the shared remote-read budget: not while the playing stream
    // needs its network (tried again at the next tick).
    if !crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Preload) {
        return;
    }
    {
        let mut tried = PRELOAD_TRIED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if tried.is_some_and(|(g, i, at)| g == gen && i == next && at.elapsed() < PRELOAD_TTL) || PRELOAD_BUSY.swap(true, Ordering::SeqCst) {
            return;
        }
        *tried = Some((gen, next, std::time::Instant::now()));
    }
    let dub = m.get::<i64>("aid").ok().filter(|id| dur-pos > 180.0 && crate::bridge::fusion::verified_label(*id, true).is_some());
    let owner = ctx;
    let busy = PreloadGuard;
    let (ctx, ms, app) = (ctx.clone(), mpv_state.clone(), app_state.clone());
    let task = runtime().spawn(async move {
        let _hold = ctx.engine.hold();
        let t = std::time::Instant::now();
        let still = || {
            let st = ctx.st();
            st.detail_gen == gen && st.playing.as_ref().is_some_and(|p| p.detail_ep == cur)
        };
        let Some(p) = ctx.prov(&provider).await else { return };
        if !still() { return; }
        let Some(flight) = pipeline::warm(&ctx, &p, gen, next, true) else { return };
        let ok = pipeline::preload_episode(&ctx, &p, &app, &ms, gen, next, &flight).await;
        let still = still();
        tracing::info!(ok, still, ms = t.elapsed().as_millis() as u64, "perf: preload next episode");
        drop(busy);
        if let Some(aid) = dub.filter(|_| ok && still) {
            let _ = tokio::time::timeout(Duration::from_secs(15), prepare_next_dub(&ctx, &ms, gen, cur, next, aid)).await;
        }
    });
    if let Some(old) = owner.st().preload_task.replace(task.abort_handle()) {
        old.abort();
    }
}

/// Switches the episode to link `i`, resuming at `resume` (the caller's one
/// decision: a failover's target, or where the user is); never re-read here,
/// so a failed file's playhead cannot overwrite it. A lazy link is opened
/// first, while what plays goes on.
fn pick_source(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, i: usize, resume: f64, by: PickBy) {
    let turn = PICK.fetch_add(1, Ordering::SeqCst) + 1;
    let (mut link, gen, ep) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        // The episode these links belong to has already been left.
        if st.resolving { return; }
        match p.links.get(i) {
            Some(l) if i != p.current && sources::is_lazy(l) => (l.clone(), st.detail_gen, p.detail_ep),
            _ => {
                drop(st);
                return pick_opened(ctx, ui, mpv_state, app_state, i, resume, by);
            }
        }
    };
    if sources::not_cached(&link) {
        crate::bridge::playback::notify(ui, NOT_CACHED);
        return;
    }
    if by == PickBy::User { crate::bridge::playback::notify(ui, "Kaynak açılıyor…"); }
    let (w, ctx, mpv_state, app_state) = (ui.as_weak(), ctx.clone(), mpv_state.clone(), app_state.clone());
    runtime().spawn(async move {
        let result = open_link(&ctx.remote, &mut link, false).await;
        ui_do(&w, move |ui| {
            {
                let mut st = ctx.st();
                // Another pick, episode or title came meanwhile.
                if PICK.load(Ordering::SeqCst) != turn || st.detail_gen != gen { return; }
                let Some(p) = st.playing.as_mut().filter(|p| p.detail_ep == ep) else { return };
                let Some(slot) = p.links.get_mut(i).filter(|l| sources::link_id(l) == sources::link_id(&link)) else { return };
                if result.is_ok() { *slot = link; } else { p.failed[i] = true; }
            }
            match result {
                Ok(()) => {
                    // What played went on while the link was being opened.
                    let resume = if by == PickBy::User && FILE_READY.load(Ordering::SeqCst) { failover_pos(ui) } else { resume };
                    pick_opened(&ctx, ui, &mpv_state, &app_state, i, resume, by);
                }
                Err(e) => lazy_failed(&ctx, ui, &mpv_state, &app_state, &e, resume, by == PickBy::Failover),
            }
        });
    });
}

/// Counts source picks: an answer that comes after a newer one is dropped.
static PICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A lazy link did not open. Nothing plays any more (`stopped`): the next
/// compatible one, unless the account itself is the reason.
fn lazy_failed(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, e: &remote::Fail, resume: f64, stopped: bool) {
    if let Some(p) = ctx.st().playing.as_ref() { push_sources(ui, p); }
    if stopped && !e.account && failover(ui, mpv_state, app_state, resume) { return; }
    let sh = ui.global::<Shell>();
    sh.set_toast(e.text.clone().into());
    if stopped {
        sh.set_p_loading(false);
        ep_switch_done();
        ui.set_controls_visible(true);
    }
}

/// The server refused an address that had worked: it is asked for once more
/// and the same file goes on at `pos`.
fn renew_current(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, pos: f64) -> bool {
    let turn = PICK.load(Ordering::SeqCst);
    let (mut link, gen, ep, cur) = {
        let mut st = ctx.st();
        let gen = st.detail_gen;
        let Some(p) = st.playing.as_mut() else { return false };
        let (ep, cur) = (p.detail_ep, p.current);
        let l = &mut p.links[cur];
        if !sources::is_lazy(l) || l["renewed"] == true || !matches!(crate::mpv::events::fault(), Some(crate::services::stream_caps::Fault::Http(401 | 403 | 404 | 410))) {
            return false;
        }
        l["renewed"] = true.into();
        (l.clone(), gen, ep, cur)
    };
    tracing::info!(pos = pos as u64, "source address refused: asking for a new one");
    let (w, ctx, mpv_state, app_state) = (ui.as_weak(), ctx.clone(), mpv_state.clone(), app_state.clone());
    runtime().spawn(async move {
        let result = open_link(&ctx.remote, &mut link, true).await;
        ui_do(&w, move |ui| {
            {
                let mut st = ctx.st();
                if PICK.load(Ordering::SeqCst) != turn || st.detail_gen != gen { return; }
                let Some(p) = st.playing.as_mut().filter(|p| p.detail_ep == ep && p.current == cur) else { return };
                if result.is_ok() {
                    p.url = link_url(&link);
                    p.links[cur] = link;
                }
            }
            match result {
                Ok(()) => reopen_current(&ctx, ui, &mpv_state, &app_state, pos),
                Err(e) => lazy_failed(&ctx, ui, &mpv_state, &app_state, &e, pos, true),
            }
        });
    });
    true
}

fn pick_opened(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, i: usize, resume: f64, by: PickBy) {
    let (spec, subs, chosen) = {
        let mut st = ctx.st();
        let d = st.detail.clone();
        let Some(p) = st.playing.as_mut() else { return };
        if i >= p.links.len() || i == p.current {
            return;
        }
        if sources::height_of(&p.links[p.current]) != sources::height_of(&p.links[i]) {
            crate::bridge::playback::notify(ui, format!("Kalite değişti · {}", quality_of(&p.links[i])));
        }
        if by == PickBy::Failover { p.failed[p.current] = true; }
        if by == PickBy::User { p.failed[i] = false; }
        p.current = i;
        p.url = link_url(&p.links[i]);
        let title = d.player_title(p.detail_ep);
        let key = pref_key(&d.item.provider, &d.item.url);
        let host = sources::family(&p.links[i], p.labels[i].as_ref().map(|v| v.0.as_str()));
        let fail_host = sources::failed_host_of(&p.links[i]);
        let pin = crate::services::settings::SourcePref { host: host.clone(), height: sources::height_of(&p.links[i]) };
        let chosen = (by == PickBy::User).then(|| (key, p.labels.get(i).cloned().flatten().map(|(a, _)| a), pin, fail_host));
        let mut spec = spec_of(&p.links[i], title);
        spec.sub = sub_hint(&d, p.detail_ep, std::mem::take(&mut spec.sub));
        (spec, p.subs.clone(), chosen)
    };
    // A source picked by hand is the series' choice: its host and height, and
    // its audio when known (an unlabelled one leaves the language alone). A
    // failover or a seek offer is for now only and writes nothing.
    tracing::info!(to = i, by = ?by, "source pick");
    if let Some((key, audio, pin, fail_host)) = chosen {
        sources::note_host_ok(&fail_host);
        let _ = app_state.with(|s, _| {
            if let Some(audio) = audio {
                s.source_audio_pref.insert(key.clone(), audio.clone());
                s.source_audio_pref.insert("*".into(), audio);
            }
            s.source_pref.insert(key, pin);
        });
        crate::bridge::persist::save_debounced(app_state);
    }
    if resume > 1.0 {
        set_pending_resume(resume);
    }
    if let Some(p) = ctx.st().playing.as_ref() {
        push_sources(ui, p);
    }
    let sk = {
        let st = ctx.st();
        skip_ctx(&st.detail, st.playing.as_ref().map_or(0, |p| p.detail_ep), &spec.url)
    };
    crate::bridge::smartskip::set_catalog(sk);
    if by == PickBy::Failover { dub_next::bind(&spec); }
    start_open(ui, mpv_state, app_state, &spec, subs);
}

/// The source and position a seek offer would move to (`offer_seekable`).
static SEEK_OFFER: Mutex<Option<(u64, usize, usize, f64)>> = Mutex::new(None);
/// The measured link of an offer about a slow source; `usize::MAX` = the offer
/// is about a seek target.
static SLOW_OFFER: AtomicUsize = AtomicUsize::new(usize::MAX);

/// A seek this source cannot serve (its server sends only from the start,
/// the target is outside the buffer): offers to keep `target` and move to
/// the compatible link `sources::fallback` would pick past the first 30 s —
/// never one known to serve from the start only, never a lower resolution
/// or another audio label. Nothing is switched without the user's answer,
/// and quality is never lowered. `false`: no such link (the caller notes
/// the limit as before).
pub(crate) fn offer_seekable(ui: &MainWindow, target: f64) -> bool {
    let Some(ctx) = CTX.get() else { return false };
    let st = ctx.st();
    let Some(p) = st.playing.as_ref() else { return false };
    let Some(i) = p.fallback(target.max(31.0)) else { return false };
    *SEEK_OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((st.detail_gen, p.detail_ep, p.current, target));
    SLOW_OFFER.store(usize::MAX, Ordering::SeqCst);
    let t = target.max(0.0) as u64;
    let at = if t >= 3600 { format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60) } else { format!("{}:{:02}", t / 60, t % 60) };
    drop(st);
    tracing::info!(to = i, target = t, "seek offer: target outside this source");
    ui.global::<Shell>().set_seek_offer(format!("{at} bu kaynakta açılamıyor (sunucu yalnızca baştan veriyor)").into());
    true
}

/// Buffer starvation of the playing entry: (entry, stall start, stalls, total
/// stalled time). Event-driven from `paused-for-cache`; nothing polls.
static STALLS: Mutex<(i64, Option<std::time::Instant>, u32, f64, bool)> = Mutex::new((-1, None, 0, 0.0, false));
/// Starvation that makes a source "slow": this many stalls, this many seconds
/// in all (a single seek-induced refill is not enough).
const SLOW_STALLS: u32 = 2;
const SLOW_SECS: f64 = 5.0;
/// One stall this long is enough by itself, judged while it still lasts.
const STUCK_WAIT: Duration = Duration::from_secs(10);
thread_local! {
    static STUCK: slint::Timer = slint::Timer::default();
}

/// The alternatives for `on_cache_stall`, best first, at the real playback
/// position `pos` (so `pos <= 30.0` can still pick a fast non-ranged mirror
/// such as HubCloud 10Gbps) and penalizes the stalling host in memory.
fn slow_stall_pick(links: &[Value], labels: &[Option<(String, bool)>], current: usize, failed: &[bool], ranged: &[Option<bool>], pos: f64) -> Vec<(usize, bool)> {
    let bad = source_choice::health(links);
    let mut out = failed.to_vec();
    out.resize(links.len(), false);
    let mut found = Vec::new();
    while found.len() < 4 {
        let Some((i, same)) = sources::slow_alternative(links, labels, current, &out, ranged, pos, &bad) else { break };
        out[i] = true;
        found.push((i, same));
    }
    if let Some(cur) = links.get(current) {
        // Later picks of this session rank the slow host after the others (for
        // HOST_TTL, in memory); the saved pin is not touched.
        sources::note_host_failed(&sources::failed_host_of(cur));
    }
    found
}

/// `paused-for-cache` changed. A source that keeps starving is replaced for
/// this time only (`PickBy::Failover`, nothing persisted, a hand-picked pin
/// stays), but only by one that was asked meanwhile and is clearly faster: a
/// slow picture is better than none. Certainly the same file → switched;
/// anything less certain → offered in the seek-offer bar. Never a lower
/// resolution or another audio label (`sources::slow_alternative`).
pub(crate) fn on_cache_stall(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, paused: bool) {
    let entry = crate::mpv::events::current_entry();
    let trip = {
        let mut s = STALLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if s.0 != entry {
            *s = (entry, None, 0, 0.0, false);
        }
        if paused {
            let since = *s.1.get_or_insert_with(std::time::Instant::now);
            let armed = !s.4;
            drop(s);
            if armed {
                let (weak, mpv_state, app_state) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
                STUCK.with(|t| t.start(slint::TimerMode::SingleShot, STUCK_WAIT, move || {
                    let Some(ui) = weak.upgrade() else { return };
                    {
                        let mut s = STALLS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if s.0 != crate::mpv::events::current_entry() || s.1 != Some(since) || s.4 || !FILE_READY.load(Ordering::SeqCst) {
                            return;
                        }
                        s.4 = true;
                    }
                    leave_slow_source(&ui, &mpv_state, &app_state);
                }));
            }
            return;
        } else if let Some(t) = s.1.take() {
            STUCK.with(slint::Timer::stop);
            s.2 += 1;
            s.3 += t.elapsed().as_secs_f64();
            let trip = !s.4 && s.2 >= SLOW_STALLS && s.3 >= SLOW_SECS;
            s.4 |= trip;
            trip
        } else {
            false
        }
    };
    if trip && FILE_READY.load(Ordering::SeqCst) {
        leave_slow_source(ui, mpv_state, app_state);
    }
}

fn leave_slow_source(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let Some(ctx) = CTX.get() else { return };
    let pos = failover_pos(ui);
    let (found, links, ep, cur, gen) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        (slow_stall_pick(&p.links, &p.labels, p.current, &p.failed, &p.ranged(), pos), p.links.clone(), p.detail_ep, p.current, st.detail_gen)
    };
    if found.is_empty() {
        tracing::info!(pos = pos as u64, "slow source: no compatible alternative");
        return;
    }
    let (w, ctx, mpv_state, app_state) = (ui.as_weak(), ctx.clone(), mpv_state.clone(), app_state.clone());
    let entry = crate::mpv::events::current_entry();
    runtime().spawn(async move {
        let now = mpv_state.get().ok().and_then(|m| m.get::<f64>("cache-speed").ok()).unwrap_or(0.0);
        let order: Vec<usize> = found.iter().map(|f| f.0).collect();
        let best = source_choice::faster(&links, &order, now).await;
        let Some(&(i, same)) = best.and_then(|b| found.iter().find(|f| f.0 == b)) else {
            tracing::info!(asked = order.len(), "slow source: nothing faster, staying");
            return;
        };
        ui_do(&w, move |ui| {
            let still = {
                let st = ctx.st();
                st.detail_gen == gen && entry == crate::mpv::events::current_entry()
                    && st.playing.as_ref().is_some_and(|p| p.detail_ep == ep && p.current == cur && p.links.get(i).is_some_and(|l| link_url(l) == link_url(&links[i])))
            };
            if !still || !FILE_READY.load(Ordering::SeqCst) {
                return;
            }
            let pos = failover_pos(ui);
            tracing::info!(to = i, same, pos = pos as u64, "slow source: alternative");
            if same {
                crate::bridge::playback::notify(ui, "Kaynak yavaş: aynı dosya başka sunucudan açılıyor…");
                pick_source(&ctx, ui, &mpv_state, &app_state, i, pos, PickBy::Failover);
            } else {
                *SEEK_OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((gen, ep, cur, pos));
                SLOW_OFFER.store(i, Ordering::SeqCst);
                ui.global::<Shell>().set_seek_offer("Bu kaynak yavaş; uygun başka bir sunucuya geçilsin mi?".into());
            }
        });
    });
}

/// The user took the offer: the same choice is made again now (the source
/// list may have changed meanwhile) and the target is the resume.
fn accept_seek_offer(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.global::<Shell>().set_seek_offer(SharedString::new());
    let Some((gen, ep, cur, target)) = SEEK_OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() else { return };
    // A slow source kept playing after the offer: go on from where it is now.
    let slow = Some(SLOW_OFFER.load(Ordering::SeqCst)).filter(|i| *i != usize::MAX);
    let target = if slow.is_some() && FILE_READY.load(Ordering::SeqCst) { failover_pos(ui) } else { target };
    let next = {
        let st = ctx.st();
        st.playing
            .as_ref()
            .filter(|p| st.detail_gen == gen && p.detail_ep == ep && p.current == cur)
            .and_then(|p| match slow {
                Some(i) => Some(i).filter(|&i| p.failed.get(i) == Some(&false)),
                None => p.fallback(target.max(31.0)),
            })
    };
    let Some(i) = next else { return };
    tracing::info!(to = i, target = target as u64, "seek offer taken");
    pick_source(ctx, ui, mpv_state, app_state, i, target, PickBy::SeekOffer);
}

/// Hands one link to mpv. A link whose HTTP context could not be set in full
/// was never loaded: it counts as failed like an open error (next compatible
/// source, or a message), at the resume the open had queued.
fn start_open(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, spec: &StreamSpec, subs: Vec<SubItem>) {
    mark_opening(ui, mpv_state, app_state);
    match open_stream(spec, mpv_state, app_state) {
        Ok(entry) => {
            opened(entry);
            begin_subs(ui, mpv_state, app_state, subs);
        }
        Err(e) => {
            opened(None);
            OPEN_GUARD.with(slint::Timer::stop);
            let pos = crate::state::take_pending_resume().unwrap_or(0.0);
            tracing::warn!(error = %crate::bridge::health::redact(&e), "source refused before load");
            if failover(ui, mpv_state, app_state, pos) {
                return;
            }
            let sh = ui.global::<Shell>();
            sh.set_p_loading(false);
            ep_switch_done();
            sh.set_toast("Kaynak açılamadı: bağlantı ayarları uygulanamadı".into());
            ui.set_controls_visible(true);
        }
    }
}

/// Cycle the audio label the user gives to source `i` (none → Dublaj → Orijinal
/// ses → Altyazılı → none). Only changes how it is listed; the stream stays.
fn label_source(ctx: &Arc<Ctx>, ui: &MainWindow, app_state: &Arc<AppState>, i: usize) {
    let (key, old) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        if i >= p.links.len() {
            return;
        }
        let tw = sources::twin_numbers(&p.links);
        let d = &st.detail;
        (sources::label_key(&d.item.provider, &d.item.url, &sources::title_of(&p.links[i]), tw[i].0),
            format!("{}|{}|{}#{}", d.item.provider, d.item.url, sources::title_of(&p.links[i]), tw[i].0))
    };
    let _ = app_state.with(|s, _| {
        let cur = s.source_labels.get(&key).cloned().or_else(|| s.source_labels.remove(&old));
        match sources::next_manual(cur.as_deref()) {
            Some(n) => s.source_labels.insert(key.clone(), n.to_string()),
            None => s.source_labels.remove(&key),
        };
    });
    crate::bridge::persist::save_debounced(app_state);
    let mut st = ctx.st();
    let d = st.detail.clone();
    if let Some(p) = st.playing.as_mut() {
        p.labels = link_labels(app_state, &d, &p.links);
        // Labelling the stream that is playing says what it is: that is the
        // language to keep.
        if let Some(Some((a, _))) = p.labels.get(p.current).cloned() {
            let _ = app_state.with(|s, _| {
                s.source_audio_pref.insert(pref_key(&d.item.provider, &d.item.url), a.clone());
                s.source_audio_pref.insert("*".into(), a);
            });
        }
        push_sources(ui, p);
    }
}

fn step_episode(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, delta: i64) {
    let target = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        let t = if delta > 0 { st.detail.next_ep(p.detail_ep) } else { st.detail.prev_ep(p.detail_ep) };
        let Some(t) = t else { return };
        t
    };
    play_episode(ctx, ui, mpv_state, app_state, target);
}

fn refresh_history(ctx: &Ctx) {
    let mut st = ctx.st();
    let (url, title) = (st.detail.item.url.clone(), st.detail.title.clone());
    drop(st);
    let h = history_of(ctx, &url, &title);
    st = ctx.st();
    st.detail.history = h;
}

/// The catalog title on screen, for the system media controls and Discord.
pub(super) fn now_playing() -> Option<crate::bridge::now_playing::Title> {
    let st = CTX.get()?.st();
    let i = st.playing.as_ref()?.detail_ep;
    let d = &st.detail;
    let id = d.identity(i);
    Some(crate::bridge::now_playing::Title {
        name: d.player_labels(i).0,
        series: d.series,
        episode: id.episode.map(|e| (id.season.unwrap_or(0), e)),
        poster: if d.poster.is_empty() { d.item.poster.clone() } else { d.poster.clone() },
        kind: d.item.kind.clone(),
    })
}

/// Leave the player for the shell. Saves where playback was and stops mpv.
fn player_back(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    dub_next::stop();
    ep_switch_done();
    PREP_GEN.fetch_add(1, Ordering::SeqCst);
    {
        let mut st = ctx.st();
        st.warm = None;
        st.resolving = false;
        if let Some(task) = st.play_task.take() { task.abort(); }
        if let Some(task) = st.late_task.take() { task.abort(); }
    }
    ui.global::<Shell>().set_d_resolving(false);
    if let Some(task) = ctx.st().preload_task.take() { task.abort(); }
    forget_preload();
    // Between two titles of a lobby nothing is in the player yet, but the page
    // underneath still has to come back.
    let catalog = ctx.st().playing.is_some() || party::here(ctx);
    if catalog {
        save_progress(ctx, mpv_state, false);
    }
    PROGRESS_TIMER.with(slint::Timer::stop);
    if let Ok(mpv) = mpv_state.get() {
        let pos = mpv.get::<f64>("time-pos").unwrap_or(0.0);
        let title = mpv.get_property_string("media-title").unwrap_or_default();
        let _ = app_state.with(|s, cur| {
            if let Some(prev) = cur.take() {
                if !catalog {
                    s.touch_recent(&prev, &title, pos);
                    s.save().log_err("save position");
                }
            }
        });
        mpv.command(&["stop"]).log_err("stop");
    }
    ctx.st().playing = None;
    // Preserve the user's window display mode (fullscreen / maximized / floating)
    // across player -> catalog transitions instead of forcing fullscreen exit.
    let sh = ui.global::<Shell>();
    sh.set_autonext_show(false);
    sh.set_p_catalog(false);
    sh.set_sources(ModelRc::default());
    ui.set_has_file(false);
    ui.set_playing(false);
    crate::bridge::now_playing::unready(ui);
    crate::bridge::party::closed(ui);
    sync_glass_env(ui);
    if catalog {
        refresh_history(ctx);
        if party::here(ctx) {
            party::left(ctx, ui);
            refresh_continue(ctx, &ui.as_weak());
            return;
        }
        let d = ctx.st().detail.clone();
        if d.offline {
            downloads::left(ctx, ui);
            refresh_continue(ctx, &ui.as_weak());
            return;
        }
        if sh.get_page() == "library" { downloads::show(ctx, ui); }
        let (_, label) = main_target(&d);
        sh.set_d_play_label(label.into());
        push_episodes(ui, &d, -1);
        if sh.get_page() != "detail" {
            sh.set_page("detail".into());
        }
    }
    refresh_continue(ctx, &ui.as_weak());
}

/// Whether a failure is worth a transport probe: only one a server that
/// refuses open-ended requests could cause (an HTTP 400/403/416, a wrong
/// range, a cut-short body) or one nothing was recorded for. A dead host
/// (`Net`), an HTML page (`NotMedia`), 404/410/5xx go straight to failover.
fn worth_probing(fault: Option<crate::services::stream_caps::Fault>) -> bool {
    use crate::services::stream_caps::Fault;
    matches!(fault, None | Some(Fault::Http(400 | 403 | 416) | Fault::BadRange | Fault::EarlyEof))
}

/// Before failing over from the link that just failed: if it was never
/// probed, asks its server how it serves the file (`probe_transport`, a few
/// small reads, nothing for links that never fail). A server that refuses
/// open-ended requests but serves bounded ranges gets the same link opened
/// once more at `pos` with bounded requests (`file_options`); any other
/// answer, or a link already probed, goes on to `failover` as before.
/// `true`: the probe took over (it ends in that reopen or in `failover`).
fn probe_then_failover(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, pos: f64, entry: i64) -> bool {
    // Links of an addon or TorBox are never probed.
    if ctx.st().playing.as_ref().is_some_and(|p| p.links.get(p.current).is_some_and(sources::is_lazy)) { return false; }
    let fault = crate::mpv::events::last_fault(entry).map(|f| f.0);
    if !worth_probing(fault) {
        tracing::info!(?fault, "failure needs no transport probe; failing over");
        return false;
    }
    let (gen, ep, cur, spec, links) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return false };
        let Some(l) = p.links.get(p.current) else { return false };
        (st.detail_gen, p.detail_ep, p.current, spec_of(l, String::new()), p.links.clone())
    };
    let u = spec.url.to_ascii_lowercase();
    if !(u.starts_with("http://") || u.starts_with("https://")) || crate::services::stream_caps::transport_probed(&spec.url) {
        return false;
    }
    let (w, ms, st8) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
    let ctx = ctx.clone();
    let switches = EP_SWITCHES.load(Ordering::SeqCst);
    runtime().spawn(async move {
        let t = std::time::Instant::now();
        // The next choice is asked meanwhile, so it is not another dead one.
        let mut rest = std::pin::pin!(source_choice::ask_rest(&links, cur));
        let mut probe = std::pin::pin!(crate::services::stream_caps::probe_transport(&spec.url, &spec.headers, spec.referer.as_deref(), fault));
        let mut asked = false;
        let tr = loop {
            tokio::select! {
                tr = &mut probe => break tr,
                () = &mut rest, if !asked => asked = true,
            }
        };
        let bounded = crate::services::stream_caps::note_transport(&spec.url, tr);
        if !bounded && !asked { rest.await; }
        tracing::info!(transport = ?tr, ms = t.elapsed().as_millis() as u64, host = %crate::services::stream_caps::host_of(&spec.url), "transport probe after failure");
        ui_do(&w, move |ui| {
            let same = {
                let st = ctx.st();
                EP_SWITCHES.load(Ordering::SeqCst) == switches
                    && st.detail_gen == gen && st.playing.as_ref().is_some_and(|p| p.detail_ep == ep && p.current == cur)
            };
            if !same {
                return;
            }
            if bounded {
                reopen_current(&ctx, ui, &ms, &st8, pos);
                return;
            }
            if failover(ui, &ms, &st8, pos) {
                return;
            }
            let sh = ui.global::<Shell>();
            sh.set_toast("Oynatma hatası: akış açılamadı veya kesildi".into());
            sh.set_p_loading(false);
            ep_switch_done();
            ui.set_controls_visible(true);
        });
    });
    true
}

/// Opens the current link again at `resume` (same spec as `pick_source`).
fn reopen_current(ctx: &Arc<Ctx>, ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, resume: f64) {
    let (spec, subs) = {
        let st = ctx.st();
        let d = st.detail.clone();
        let Some(p) = st.playing.as_ref() else { return };
        let Some(l) = p.links.get(p.current) else { return };
        let title = d.player_title(p.detail_ep);
        let mut spec = spec_of(l, title);
        spec.sub = sub_hint(&d, p.detail_ep, std::mem::take(&mut spec.sub));
        (spec, p.subs.clone())
    };
    tracing::info!(resume = resume as u64, "transport: reopening with bounded requests");
    if resume > 1.0 {
        set_pending_resume(resume);
    }
    start_open(ui, mpv_state, app_state, &spec, subs);
}

/// The file stopped without reaching its end: a failed open or a dropped
/// stream. Replacing or stopping it ourselves is not reported here as a
/// failure, and never counts as the episode finishing.
pub(crate) fn on_end_file(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, failed: bool, entry: i64) {
    if !failed {
        return;
    }
    // A file this open replaced failing says nothing about the link now
    // opening: no failover, no message.
    if stale(entry) {
        tracing::info!(entry, open = OPEN_ENTRY.load(Ordering::SeqCst), "end-file of a replaced entry ignored");
        return;
    }
    let sh = ui.global::<Shell>();
    sh.set_autonext_show(false);
    if let Some(ctx) = CTX.get() {
        // A newer file (opened outside the catalog) is not a catalog link.
        if ctx.st().playing.is_some() && ours(entry) {
            // Where to go on from: the playing position once the file had
            // loaded, else the resume an open that failed never consumed.
            let pos = failover_pos(ui);
            if probe_then_failover(ctx, ui, mpv_state, app_state, pos, entry) {
                return;
            }
            if failover(ui, mpv_state, app_state, pos) {
                return;
            }
            sh.set_toast("Oynatma hatası: akış açılamadı veya kesildi".into());
        }
    }
    sh.set_p_loading(false);
    ep_switch_done();
    ui.set_controls_visible(true);
}

/// The current link failed (open error or dropped stream) at `pos`: it is
/// marked failed for this episode and, within `MAX_FAILOVERS`, the stream
/// moves to a compatible link — same episode, same audio label, never a lower
/// resolution (`sources::fallback`) — resuming at `pos`. `false` = nothing
/// was switched; the user can still pick any source by hand.
fn failover(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, pos: f64) -> bool {
    let Some(ctx) = CTX.get() else { return false };
    // A file on the disk has no other server.
    if ctx.st().detail.offline { return false; }
    if renew_current(ctx, ui, mpv_state, app_state, pos) { return true; }
    let next = {
        let mut st = ctx.st();
        let Some(p) = st.playing.as_mut() else { return false };
        let cur = p.current;
        if let Some(f) = p.failed.get_mut(cur) {
            *f = true;
        }
        sources::note_host_fault(&sources::failed_host_of(&p.links[cur]), crate::mpv::events::fault());
        if let Some(url) = p.links[cur].get("url").and_then(Value::as_str) {
            crate::services::stream_caps::note_transport_failed(url);
        }
        let n = if p.retries < MAX_FAILOVERS { p.fallback(pos) } else { None }.filter(|&i| !source_choice::closed(&p.links[i]) && !sources::not_cached(&p.links[i]));
        if n.is_some() {
            p.retries += 1;
        }
        tracing::info!(from = cur, to = ?n, retries = p.retries, pos = pos as u64, "source failover");
        push_sources(ui, p);
        n
    };
    let Some(i) = next else { return party::look_up(ui, mpv_state, app_state, pos) };
    crate::bridge::playback::notify(ui, "Kaynak açılamadı/kesildi: aynı bölüm uyumlu başka sunucudan açılıyor…");
    pick_source(ctx, ui, mpv_state, app_state, i, pos, PickBy::Failover);
    true
}

/// End of file (`eof-reached`). Only a genuine end starts the next-episode
/// countdown; a transport fault, premature stop or seek/resume snap to
/// `duration` fails over at the preserved position and never marks the episode
/// completed.
pub(crate) fn on_eof(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, entry: i64) {
    let Some(ctx) = CTX.get() else { return };
    if ctx.st().playing.is_none() {
        return;
    }
    let cur = crate::mpv::events::current_entry();
    let eof_entry = if entry >= 0 { entry } else { cur };
    // `eof-reached` of a file already replaced: the new one has not ended.
    if !ours(eof_entry) || eof_entry != cur {
        tracing::info!(entry = eof_entry, cur, "eof of a replaced entry ignored");
        return;
    }
    let ui_w = ui.as_weak();
    let mpv_cont = mpv_state.clone();
    let app_cont = app_state.clone();
    // Read eof-reached/time-pos/duration off the UI thread so vo_libmpv cannot stall.
    crate::mpv::io::call(
        mpv_state,
        |m| {
            (
                m.get::<bool>("eof-reached").unwrap_or(false),
                m.get::<f64>("time-pos").unwrap_or(0.0),
                m.get::<f64>("duration").unwrap_or(0.0),
            )
        },
        move |(eof_reached, pos, dur)| {
            if crate::mpv::events::stale(eof_entry) {
                tracing::info!(entry = eof_entry, "eof completion of a replaced entry ignored");
                return;
            }
            let Some(ui) = ui_w.upgrade() else { return };
            let Some(ctx) = CTX.get() else { return };
            if ctx.st().playing.is_none() {
                return;
            }
            let cur = crate::mpv::events::current_entry();
            if !ours(eof_entry) || eof_entry != cur || !eof_reached {
                tracing::info!(entry = eof_entry, cur, "eof of a replaced entry ignored");
                return;
            }
            let sh = ui.global::<Shell>();
            sh.set_p_loading(false);
            ep_switch_done();
            let recent = crate::mpv::events::recent_fault(eof_entry, crate::bridge::playback::RECENT_FAULT_WINDOW);
            let any = crate::mpv::events::last_fault(eof_entry);
            match crate::bridge::playback::classify_eof(eof_entry, pos, dur, recent.as_ref().map(|(f, _)| *f), any.as_ref().map(|(f, _)| *f)) {
                crate::bridge::playback::EofOutcome::Faulty { recovery_pos, reason } => {
                    tracing::warn!(
                        entry = eof_entry,
                        pos = pos as u64,
                        dur = dur as u64,
                        recovery = recovery_pos as u64,
                        reason,
                        fault = ?any.as_ref().map(|(f, _)| *f),
                        detail = %any.as_ref().map_or("", |(_, d)| d.as_str()),
                        "eof: faulty end of stream"
                    );
                    save_progress_with(ctx, pos, dur, false);
                    if failover(&ui, &mpv_cont, &app_cont, recovery_pos) {
                        return;
                    }
                    sh.set_toast("Akış beklenenden önce kesildi".into());
                    ui.set_controls_visible(true);
                    return;
                }
                crate::bridge::playback::EofOutcome::Natural => {
                    tracing::info!(entry = eof_entry, pos = pos as u64, dur = dur as u64, "eof: natural end of file");
                }
            }
            save_progress_with(ctx, pos, dur, true);
            refresh_history(ctx);
            // SmartSkip already moved on from the credits: no second advance.
            if crate::bridge::smartskip::advanced() {
                return;
            }
            ui.set_controls_visible(true);
            // A countdown the user already cancelled at the credits stays cancelled.
            if sh.get_p_has_next() && sh.get_auto_next() && !crate::bridge::credits::dismissed() {
                sh.set_autonext_count(true);
                sh.set_autonext_secs(5);
                sh.set_autonext_show(true);
            } else if !sh.get_p_has_next() && ctx.st().detail.series && !party::here(ctx) {
                sh.set_toast("Son bölüme ulaşıldı".into());
            }
        },
    );
}

/// When the current stream was handed to mpv, for the open → first-frame timings.
static OPENED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// The playlist entry of the catalog open in progress (`-1`: not known, any
/// entry counts). Load, first frame and failure are this entry's only: mpv
/// numbers entries upward, so a lower one is a file this open replaced.
static OPEN_ENTRY: AtomicI64 = AtomicI64::new(-1);

fn opened(entry: Option<i64>) {
    OPEN_ENTRY.store(entry.unwrap_or(-1), Ordering::SeqCst);
}

/// Whether an event of `entry` is about the catalog open in progress. Never
/// one of a file replaced before the open's command (`events::begin_open`),
/// even while its own entry is not known yet.
fn ours(entry: i64) -> bool {
    let o = OPEN_ENTRY.load(Ordering::SeqCst);
    !crate::mpv::events::stale(entry) && (o < 0 || entry == o)
}

/// An event of a file the catalog open already replaced.
fn stale(entry: i64) -> bool {
    let o = OPEN_ENTRY.load(Ordering::SeqCst);
    crate::mpv::events::stale(entry) || (o >= 0 && entry >= 0 && entry < o)
}

/// How long an open may go without a first frame before the link counts as
/// failed. A stream still filling its cache gets `OPEN_GRACE` more each time,
/// up to `OPEN_MAX` in all: a slow 4K start is not a dead server.
const OPEN_WAIT: Duration = Duration::from_secs(9);
const OPEN_GRACE: Duration = Duration::from_secs(15);
const OPEN_MAX: Duration = Duration::from_secs(60);

/// Marks the switch to the player: shows the loading state until the first
/// frame. A stream that never shows one (a server that accepts the request
/// and sends nothing playable) is treated like a failed open: the next
/// compatible source is tried, or playback stops with a message, instead of
/// a black screen with no end.
fn mark_opening(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    OPEN_ENTRY.store(-1, Ordering::SeqCst);
    // The previous file's readiness says nothing about this open.
    FILE_READY.store(false, Ordering::SeqCst);
    *OPENED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    ui.global::<Shell>().set_p_loading(true);
    crate::bridge::party::opening(ui);
    arm_open_guard(ui, mpv_state, app_state, OPEN_WAIT, -1);
}

fn cache_fw_bytes(m: &crate::mpv::player::MpvPlayer) -> i64 {
    serde_json::from_str::<Value>(&m.get_property_string("demuxer-cache-state").unwrap_or_default())
        .ok()
        .and_then(|v| v.get("fw-bytes").and_then(Value::as_i64))
        .unwrap_or(-1)
}

fn arm_open_guard(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, wait: Duration, last_bytes: i64) {
    let (w, mpv_state, app_state) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
    OPEN_GUARD.with(|t| {
        t.start(slint::TimerMode::SingleShot, wait, move || {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if !sh.get_p_loading() {
                return;
            }
            let bytes = mpv_state.get().map_or(-1, |m| cache_fw_bytes(m));
            let elapsed = Duration::from_millis(opened_ms());
            if bytes > last_bytes.max(0) && elapsed + OPEN_GRACE <= OPEN_MAX {
                tracing::info!(ms = elapsed.as_millis() as u64, "open: no frame yet, cache still filling");
                arm_open_guard(&ui, &mpv_state, &app_state, OPEN_GRACE, bytes);
                return;
            }
            let why = mpv_state.get().map(|m| diagnosis(m)).unwrap_or_default();
            tracing::warn!(ms = elapsed.as_millis() as u64, entry = OPEN_ENTRY.load(Ordering::SeqCst), %why, "open: did not start, link given up");
            let pos = failover_pos(&ui);
            if failover(&ui, &mpv_state, &app_state, pos) {
                return;
            }
            if let Ok(m) = mpv_state.get() {
                m.command(&["stop"]).log_err("stop dead stream");
            }
            sh.set_p_loading(false);
            ep_switch_done();
            if party::here(CTX.get().expect("guard is armed by the catalog")) {
                crate::bridge::party::unopened(&ui, "Kaynak yanıt vermedi.");
            } else {
                sh.set_toast("Kaynak yanıt vermedi (sunucu görüntü göndermedi). Başka bir kaynak seçebilirsiniz.".into());
            }
            ui.set_controls_visible(true);
        });
    });
}

/// Where a failed link's replacement starts: the playing position once the
/// file had loaded (or a resume of it not reached yet), else the resume the
/// failed open never consumed.
fn failover_pos(ui: &MainWindow) -> f64 {
    if FILE_READY.load(Ordering::SeqCst) {
        crate::bridge::playback::recovery_pos(f64::from(ui.get_current_time()), f64::from(ui.get_duration()))
    } else {
        crate::state::take_pending_resume().unwrap_or(0.0)
    }
}

fn opened_ms() -> u64 {
    OPENED_AT.lock().unwrap_or_else(std::sync::PoisonError::into_inner).map_or(0, |t| t.elapsed().as_millis() as u64)
}

/// The entry whose `playback-restart` came last, and the clock then: a frame
/// on the output counts only after this entry's own restart, and playing
/// only once the clock moved past it.
static RESTARTED: Mutex<Option<(i64, f64)>> = Mutex::new(None);

/// Playback started after an open: the loading state ends only once a frame
/// of this entry has reached the output (or a real audio-only file started)
/// and the clock moves. `restart` is mpv's `playback-restart` for the current
/// entry (its id); the position updates call again with `None` until it is there.
pub(crate) fn on_playback_restart(ui: &MainWindow, mpv_state: &Arc<MpvState>, restart: Option<i64>) {
    let p_loading = ui.global::<Shell>().get_p_loading();
    if restart.is_none() && !p_loading {
        return;
    }
    let entry = restart.unwrap_or_else(crate::mpv::events::current_entry);
    let fusion_ms = mpv_state.clone();
    let weak = ui.as_weak();
    crate::mpv::io::call(
        mpv_state,
        move |m| {
            if crate::mpv::events::stale(entry) {
                return None;
            }
            // Live reads, but only once mpv has started this open's file: before
            // that the output still belongs to the file being replaced.
            if let Some(e) = restart {
                let pos = m.get::<f64>("time-pos").ok();
                *RESTARTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((e, pos.unwrap_or(0.0)));
                if let Some(pos) = pos {
                    let _ = slint::invoke_from_event_loop(move || crate::bridge::party::landed(e, pos));
                }
            }
            let cur = crate::mpv::events::current_entry();
            if p_loading && cur == entry && ours(cur) && startup_stage(m) == crate::services::stream_caps::Startup::Ready {
                Some(cur)
            } else {
                None
            }
        },
        move |ready_entry| {
            let Some(ready_entry) = ready_entry else { return };
            if crate::mpv::events::stale(ready_entry) || crate::mpv::events::current_entry() != ready_entry {
                return;
            }
            let Some(ui) = weak.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if sh.get_p_loading() && ours(ready_entry) {
                tracing::info!(ms = opened_ms(), entry = ready_entry, "perf: open_stream -> first frame");
                playback_stage("first_frame");
                sh.set_p_loading(false);
                ep_switch_done();
                OPEN_GUARD.with(slint::Timer::stop);
                dub_next::first_frame(&ui, &fusion_ms);
                crate::bridge::party::first_frame(&ui);
            }
        },
    );
}

/// How far the current entry got (`stream_caps::startup`), from live reads.
fn startup_stage(m: &crate::mpv::player::MpvPlayer) -> crate::services::stream_caps::Startup {
    let entry = crate::mpv::events::current_entry();
    let restart = RESTARTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).filter(|r| r.0 == entry).map(|r| r.1);
    let pts = m.get::<f64>("time-pos").ok();
    // Paused on purpose, the clock cannot move: the frame is enough.
    let paused = m.get_property_string("pause").is_ok_and(|v| v == "yes");
    let moved = paused || restart.zip(pts).is_some_and(|(r, p)| p > r + 0.04);
    let num = |p: &str| m.get::<f64>(p).unwrap_or(0.0);
    crate::services::stream_caps::startup(FILE_READY.load(Ordering::SeqCst), &m.get_property_string("track-list").unwrap_or_default(), num("video-params/w"), num("video-out-params/w"), restart.is_some(), moved)
}

/// One line for an open that never started: where it stopped, what the
/// transport said, and the buffer it had. All from mpv's state, no request.
fn diagnosis(m: &crate::mpv::player::MpvPlayer) -> String {
    let cache = serde_json::from_str::<Value>(&m.get_property_string("demuxer-cache-state").unwrap_or_default()).unwrap_or_default();
    let fw = cache.get("fw-bytes").and_then(Value::as_i64).unwrap_or(-1);
    let g = |p: &str| m.get_property_string(p).unwrap_or_else(|_| "-".into());
    // Host only: no path, query, header or token reaches the log.
    let host = m.get_property_string("path").ok().filter(|p| p.contains("://")).map_or_else(|| "local".to_owned(), |p| crate::services::stream_caps::host_of(&p));
    format!(
        "entry={} host={host} stage={:?} fault={:?} demuxer={} decoder={} hwdec={} vo={}x{} pts={} cache-speed={} idle={} fw-bytes={fw} cache-duration={} dropped={} decoder-dropped={}",
        crate::mpv::events::current_entry(),
        startup_stage(m),
        crate::mpv::events::fault(),
        g("current-demuxer"),
        g("video-codec"),
        g("hwdec-current"),
        g("video-out-params/w"),
        g("video-out-params/h"),
        g("time-pos"),
        g("cache-speed"),
        g("demuxer-cache-idle"),
        g("demuxer-cache-duration"),
        g("frame-drop-count"),
        g("decoder-frame-drop-count"),
    )
}

static SUB_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SUB_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn waiting_for_subs() -> bool { SUB_COUNT.load(Ordering::SeqCst) != 0 }
pub(super) async fn subs_ready() {
    while waiting_for_subs() { SUB_DONE.notified().await; }
}
pub(super) fn cancel_subs() {
    SUB_EPOCH.fetch_add(1, Ordering::SeqCst);
    SUB_COUNT.store(0, Ordering::SeqCst);
    SUB_DONE.notify_one();
}

fn sub_finished() {
    if SUB_COUNT.fetch_sub(1, Ordering::SeqCst) == 1 { SUB_DONE.notify_one(); }
}

static SUB_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FILE_READY: AtomicBool = AtomicBool::new(false);
/// Subtitles downloaded before mpv finished loading the stream.
static PENDING_SUBS: Mutex<Vec<(PathBuf, SubItem)>> = Mutex::new(Vec::new());

fn spawn_subs_for_epoch(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, subs: Vec<SubItem>, epoch: u64) {
    let dir = app_data_dir().join("tmp").join("subs");
    for item in subs {
        let (w, dir, mpv_state, app_state) = (ui.as_weak(), dir.clone(), mpv_state.clone(), app_state.clone());
        runtime().spawn(async move {
            let t0 = std::time::Instant::now();
            match subfiles::fetch(&item, &dir).await {
                Ok(path) => {
                    tracing::info!(lang = %item.lang, ms = t0.elapsed().as_millis() as u64, "perf: subtitle fetched");
                    ui_do(&w, move |ui| {
                        if SUB_EPOCH.load(Ordering::SeqCst) != epoch {
                            return;
                        }
                        if FILE_READY.load(Ordering::SeqCst) {
                            add_sub(ui, &mpv_state, &app_state, &path, &item);
                        } else {
                            PENDING_SUBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((path, item));
                        }
                        sub_finished();
                    });
                }
                Err(_) => ui_do(&w, move |_| {
                    if SUB_EPOCH.load(Ordering::SeqCst) == epoch { sub_finished(); }
                }),
            }
        });
    }
}

/// Downloads the provider's subtitles (each with only its own headers) and adds
/// them to the stream with their language as soon as the file is loaded.
fn begin_subs(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, subs: Vec<SubItem>) {
    let epoch = SUB_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    FILE_READY.store(false, Ordering::SeqCst);
    PENDING_SUBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    SUB_COUNT.store(subs.len(), Ordering::SeqCst);
    if subs.is_empty() { return; }
    spawn_subs_for_epoch(ui, mpv_state, app_state, subs, epoch);
}

/// Appends subtitles that arrived after the early `loadLinks` batch to the
/// currently playing stream (same `SUB_EPOCH`).
fn append_subs(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, subs: Vec<SubItem>) {
    if subs.is_empty() { return; }
    let epoch = SUB_EPOCH.load(Ordering::SeqCst);
    SUB_COUNT.fetch_add(subs.len(), Ordering::SeqCst);
    spawn_subs_for_epoch(ui, mpv_state, app_state, subs, epoch);
}

fn add_sub(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, path: &Path, item: &SubItem) {
    let Ok(mpv) = mpv_state.get() else { return };
    let lang = crate::util::lang_code(&item.lang).unwrap_or_else(|| item.lang.clone());
    let title = if item.name.is_empty() || crate::util::lang_code(&item.name).is_some() { String::new() } else { item.name.clone() };
    if let Err(e) = mpv.command(&["sub-add", &path.to_string_lossy(), "auto", &title, &lang]) {
        tracing::warn!(error = %e, "sub-add failed");
        ui.set_sub_note("Sağlayıcı altyazısı yüklenemedi.".into());
        return;
    }
    crate::bridge::tracks::apply_lang_prefs(mpv_state, app_state);
    let panel = ui.get_active_panel();
    if panel == "sub" {
        crate::bridge::panels::refresh_panel(ui, mpv_state, app_state, "sub");
    }
}

pub(crate) fn on_file_loaded(mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, ui: &MainWindow, entry: i64) {
    // A file the current open replaced: its load is not this source's.
    if stale(entry) {
        tracing::info!(entry, open = OPEN_ENTRY.load(Ordering::SeqCst), "file-loaded of a replaced entry ignored");
        return;
    }
    playback_stage("file_loaded");
    tracing::info!(ms = opened_ms(), entry, "perf: open_stream -> file loaded");
    ui.global::<Shell>().set_autonext_show(false);
    ui.global::<Shell>().set_seek_offer(SharedString::new());
    SEEK_OFFER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let Some(ctx) = CTX.get() else { return };
    let path = mpv_state.get().ok().and_then(|m| m.get_property_string("path").ok()).unwrap_or_default();
    let mut st = ctx.st();
    if st.playing.as_ref().is_some_and(|p| p.url != path) {
        // Something else (a local file) is playing now.
        st.playing = None;
        drop(st);
        ep_switch_done();
        PROGRESS_TIMER.with(slint::Timer::stop);
        let sh = ui.global::<Shell>();
        sh.set_p_catalog(false);
        sh.set_sources(ModelRc::default());
        return;
    }
    let (catalog_stream, offline) = (st.playing.is_some(), st.detail.offline);
    if let (Some(p), Ok(m)) = (st.playing.as_mut(), mpv_state.get()) {
        let bounded_active = m.get::<i64>("curl-max-request-size").unwrap_or(0) > 0;
        crate::services::stream_caps::note_transport_loaded(&path, bounded_active);
        p.verified.insert(p.current, measured(m));
        source_choice::measured_cap(p, crate::bridge::playback::seek_cap() == crate::services::stream_caps::Seek::Full);
        if !offline { source_choice::loaded(entry); }
        push_sources(ui, p);
    }
    drop(st);
    if catalog_stream {
        FILE_READY.store(true, Ordering::SeqCst);
        let pending: Vec<_> = std::mem::take(&mut *PENDING_SUBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        for (path, item) in pending {
            add_sub(ui, mpv_state, app_state, &path, &item);
        }
    }
}

/// What mpv reports about the open stream, for the source list: codec,
/// size, HDR transfer, audio — and a seek limit the server imposes.
fn measured(m: &crate::mpv::player::MpvPlayer) -> String {
    let g = |p: &str| m.get_property_string(p).unwrap_or_default();
    let codec = |c: String| {
        let c = c.to_lowercase();
        if c.contains("hevc") || c.contains("265") { "HEVC" } else if c.contains("av1") { "AV1" } else if c.contains("264") || c.contains("avc") { "AVC" } else if c.contains("vp9") { "VP9" } else { "" }.to_string()
    };
    let mut out = vec![];
    let v = codec(g("video-format"));
    let (w, h) = (g("video-params/w"), g("video-params/h"));
    let mut video = [v, if w.is_empty() { String::new() } else { format!("{w}×{h}") }].iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(" ");
    let gamma = g("video-params/gamma");
    if gamma == "pq" || gamma == "hlg" {
        video.push_str(if gamma == "pq" { " HDR" } else { " HLG" });
    }
    if !video.is_empty() {
        out.push(video);
    }
    let a = g("audio-codec-name").to_uppercase().replace("EAC3", "E-AC-3").replace("AC3", "AC-3");
    let ch = g("audio-params/channel-count");
    if !a.is_empty() {
        out.push(match ch.as_str() { "6" => format!("{a} 5.1"), "8" => format!("{a} 7.1"), "2" => format!("{a} 2.0"), _ => a });
    }
    if crate::bridge::playback::seek_cap() == crate::services::stream_caps::Seek::CacheOnly {
        out.push("sarma yüklenen kısımla sınırlı".into());
    }
    if out.is_empty() { String::new() } else { format!("Oynatıcı: {}", out.join(" · ")) }
}

// ───────────────────────────── library ─────────────────────────────

fn library_items(ctx: &Ctx) -> (Vec<Item>, Vec<Item>) {
    let favs: Vec<Item> = ctx
        .db
        .get_watchlist()
        .unwrap_or_default()
        .into_iter()
        .map(|f| {
            Item {
                provider: f.provider_id,
                url: f.media_id,
                title: f.title,
                poster: f.poster_url.unwrap_or_default(),
                kind: f.tv_type,
                ..Default::default()
            }
        })
        .collect();
    let mut seen = HashSet::new();
    let hist: Vec<Item> = ctx
        .db
        .get_watch_history(400)
        .unwrap_or_default()
        .into_iter()
        .filter(|h| seen.insert(h.media_id.clone()))
        .map(|h| {
            let sub = match (h.season_num, h.episode_num) {
                (Some(s), Some(e)) if s > 0 || e > 0 => format!("S{s} · B{e}{}", if h.is_completed { " · izlendi" } else { "" }),
                _ if h.is_completed => "İzlendi".into(),
                _ => format!("{} kaldı", fmt_left(h.duration_ms - h.position_ms)),
            };
            Item {
                provider: h.provider_id,
                url: h.media_id,
                title: h.title,
                poster: h.poster_url.unwrap_or_default(),
                sub,
                progress: if h.is_completed || h.duration_ms <= 0 { 0.0 } else { (h.position_ms as f32 / h.duration_ms as f32).clamp(0.0, 1.0) },
                ..Default::default()
            }
        })
        .collect();
    (favs, hist)
}

fn refresh_library(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let gen = { let mut st = ctx.st(); st.library_gen += 1; st.library_gen };
    let (ctx, w) = (ctx.clone(), ui.as_weak());
    runtime().spawn_blocking(move || {
        let (favs, hist) = library_items(&ctx);
        let split = favs.len();
        let keys = {
            let mut st = ctx.st();
            if st.library_gen != gen { return; }
            if !st.library_pending && st.favorite_count == split && st.lib_keys.len() >= split
                && matches_items(&st.items, &st.lib_keys[..split], &favs)
                && matches_items(&st.items, &st.lib_keys[split..], &hist) { return; }
            // Pin the whole replacement before pruning, including all history rows.
            let keys: Vec<_> = favs.into_iter().chain(hist).map(|it| st.items.insert(it)).collect();
            st.library_pending = true;
            st.favorite_count = split;
            st.lib_keys.clone_from(&keys);
            prune_items(&mut st, None);
            keys
        };
        ui_do(&w, move |ui| {
            { let mut st = ctx.st(); if st.library_gen != gen { return; } st.library_pending = false; }
            let sh = ui.global::<Shell>();
            let none = HashMap::new();
            sh.set_favorites(cards(&ctx, &keys[..split], &none));
            sh.set_history(cards(&ctx, &keys[split..], &none));
        });
    });
}

// ───────────────────────────── plugins ─────────────────────────────

/// Icons of repos and plugins, decoded small (≤ 96 px) and kept in a bounded map.
const ICON_CACHE: usize = 200;

thread_local! {
    static ICONS: RefCell<(HashMap<String, Image>, VecDeque<String>)> = RefCell::new((HashMap::new(), VecDeque::new()));
    static ICON_INFLIGHT: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

fn icon_cached(url: &str) -> Option<Image> {
    ICONS.with(|c| {
        let mut c = c.borrow_mut();
        let img = c.0.get(url).cloned()?;
        lru_touch(&mut c.1, url);
        Some(img)
    })
}

/// Ask for `url` once; when it arrives, every row showing it is updated. Uses the
/// same on-disk image cache (bounded, hashed names) as posters.
fn want_icon(w: &Weak<MainWindow>, url: &str, scale: f32) {
    if url.is_empty() || icon_cached(url).is_some() || !ICON_INFLIGHT.with(|f| f.borrow_mut().insert(url.to_string())) {
        return;
    }
    let (w, url) = (w.clone(), url.to_string());
    let px = (48.0 * scale).ceil() as u32 * 2;
    runtime().spawn(async move {
        let r = images::load(url.clone(), Vec::new(), Kind::Fit(px)).await;
        ui_do(&w, move |ui| {
            ICON_INFLIGHT.with(|f| f.borrow_mut().remove(&url));
            let Ok(buf) = r else { return };
            let img = Image::from_rgba8(buf);
            ICONS.with(|c| {
                let mut c = c.borrow_mut();
                if c.0.insert(url.clone(), img.clone()).is_none() {
                    c.1.push_back(url.clone());
                }
                while c.1.len() > ICON_CACHE {
                    if let Some(old) = c.1.pop_front() {
                        c.0.remove(&old);
                    }
                }
            });
            let sh = ui.global::<Shell>();
            let rp = sh.get_plugins();
            for i in 0..rp.row_count() {
                if let Some(mut p) = rp.row_data(i) {
                    if p.icon_url.as_str() == url {
                        p.icon = img.clone();
                        p.has_icon = true;
                        rp.set_row_data(i, p);
                    }
                }
            }
            let rr = sh.get_repos();
            for i in 0..rr.row_count() {
                if let Some(mut r) = rr.row_data(i) {
                    if r.icon_url.as_str() == url {
                        r.icon = img.clone();
                        r.has_icon = true;
                        rr.set_row_data(i, r);
                    }
                }
            }
        });
    });
}

fn mono_of(name: &str) -> SharedString {
    name.chars().find(|c| c.is_alphanumeric()).map_or_else(|| "?".to_string(), |c| c.to_uppercase().collect()).into()
}

struct PluginView {
    list: Arc<Vec<PEntry>>,
    repos: Vec<crate::catalog::models::RepositoryEntry>,
    manifests: Vec<(crate::catalog::models::RepositoryEntry, crate::catalog::models::RepositoryManifest)>,
    reports: HashMap<String, health::Report>,
}

thread_local! {
    static PLUGIN_VIEW: RefCell<Option<Rc<PluginView>>> = const { RefCell::new(None) };
}

fn published_repo_url(id: &str) -> Option<String> {
    PLUGIN_VIEW.with(|view| view.borrow().as_ref()?.repos.iter()
        .find(|r| identity::repo_id(&r.url) == id).map(|r| r.url.clone()))
}

fn refresh_plugins(ctx: &Arc<Ctx>, ui: &MainWindow) {
    refresh_plugins_async(ctx, &ui.as_weak());
}

fn refresh_plugins_async(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let gen = { let mut st = ctx.st(); st.plugin_view_gen += 1; st.plugin_view_gen };
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn_blocking(move || {
        let (list, manifests) = ctx.plugin_list_with();
        let repos = ctx.db.get_repositories().unwrap_or_default();
        let reports = ctx.health().reports.clone();
        let view = PluginView { list: Arc::new(list), repos, manifests, reports };
        ui_do(&w, move |ui| {
            let mut st = ctx.st();
            if st.plugin_view_gen != gen { return; }
            st.plugins = view.list.clone();
            drop(st);
            PLUGIN_VIEW.with(|v| v.replace(Some(Rc::new(view))));
            filter_plugins(&ctx, ui);
        });
    });
}

// Filter the published snapshot. Typing must not rescan plugin files or SQLite.
fn filter_plugins(ctx: &Arc<Ctx>, ui: &MainWindow) {
    let Some(view) = PLUGIN_VIEW.with(|v| v.borrow().clone()) else { return };
    let PluginView { list, repos, manifests, reports } = &*view;
    let sh = ui.global::<Shell>();
    let filter = sh.get_plugin_filter();
    let open = sh.get_plugin_repo().to_string();
    let query = sh.get_plugin_query().to_lowercase();
    let busy: HashSet<String> = sh.get_plugins().iter().filter(|p| p.busy).map(|p| p.key.to_string()).collect();
    let busy_repos: HashSet<String> = sh.get_repos().iter().filter(|r| r.busy).map(|r| r.id.to_string()).collect();
    let scale = ui.window().scale_factor();
    let w = ui.as_weak();

    let installed_total = list.iter().filter(|e| e.inst.is_some()).count();
    let health_of = |e: &PEntry| reports.get(&e.key).filter(|_| e.inst.is_some());
    let counts = |mine: &[&PEntry]| {
        let r: Vec<_> = mine.iter().filter_map(|e| health_of(e)).collect();
        (r.iter().filter(|r| r.health == Health::Healthy).count() as i32, r.iter().filter(|r| r.health == Health::Broken).count() as i32, r.len() as i32)
    };

    // Repo cards: each repository, then the local group when something lives there.
    let mut cards: Vec<RepoItem> = Vec::new();
    for r in repos {
        let id = identity::repo_id(&r.url);
        let icon_url = manifests.iter().find(|(x, _)| x.url == r.url).and_then(|(_, m)| m.icon_url.clone()).or_else(|| r.icon_url.clone()).unwrap_or_default();
        let mine: Vec<&PEntry> = list.iter().filter(|e| e.repo_id == id).collect();
        let icon = icon_cached(&icon_url);
        want_icon(&w, &icon_url, scale);
        let (healthy, broken, tested) = counts(&mine);
        let title = repo_title(&r.name, &r.url);
        cards.push(RepoItem {
            healthy,
            broken,
            tested,
            busy: busy_repos.contains(&id),
            id: id.into(),
            name: title.clone().into(),
            url: r.url.split(['?', '#']).next().unwrap_or_default().into(),
            mono: mono_of(&title),
            tint: images::tint_of(&title),
            has_icon: icon.is_some(),
            icon: icon.unwrap_or_default(),
            icon_url: icon_url.into(),
            total: manifests.iter().find(|(x, _)| x.url == r.url).map_or(r.plugin_count, |(_, m)| m.plugins.len()) as i32,
            installed: mine.iter().filter(|e| e.inst.is_some()).count() as i32,
            updates: mine.iter().filter(|e| e.status == "update").count() as i32,
            local: false,
        });
    }
    let locals: Vec<&PEntry> = list.iter().filter(|e| e.repo_id == identity::LOCAL_REPO).collect();
    if !locals.is_empty() {
        let (healthy, broken, tested) = counts(&locals);
        cards.push(RepoItem {
            healthy,
            broken,
            tested,
            id: identity::LOCAL_REPO.into(),
            name: identity::LOCAL_REPO_NAME.into(),
            url: SharedString::new(),
            mono: "Y".into(),
            tint: images::tint_of("local"),
            has_icon: false,
            icon: Image::default(),
            icon_url: SharedString::new(),
            total: locals.len() as i32,
            installed: locals.len() as i32,
            updates: 0,
            local: true,
            busy: false,
        });
    }
    // The open repo can vanish (removed): fall back to the list.
    let open = if cards.iter().any(|c| c.id.as_str() == open) { open } else { String::new() };
    let open_name = cards.iter().find(|c| c.id.as_str() == open).map(|c| c.name.clone()).unwrap_or_default();

    // Plugin rows: only the open repository's.
    let mut v = Vec::new();
    if !open.is_empty() {
        for (i, e) in list.iter().enumerate().filter(|(_, e)| e.repo_id == open) {
            let installed = e.inst.is_some();
            let enabled = e.inst.as_ref().is_none_or(|x| x.rec.enabled);
            let keep = match filter {
                1 => installed,
                2 => !installed,
                3 => e.status == "update",
                4 => health_of(e).is_some_and(|r| r.health == Health::Healthy),
                _ => true,
            };
            if !keep { continue; }
            if !query.is_empty() && !format!("{} {} {}", e.m.name, e.m.description.as_deref().unwrap_or(""), e.m.language.as_deref().unwrap_or("")).to_lowercase().contains(&query) {
                continue;
            }
            let icon_url = e.m.icon_url.clone().or_else(|| e.inst.as_ref().and_then(|x| x.manifest.icon_url.clone())).unwrap_or_default();
            let icon = icon_cached(&icon_url);
            want_icon(&w, &icon_url, scale);
            v.push(PluginItem {
                idx: i as i32,
                key: e.key.clone().into(),
                name: e.m.name.clone().into(),
                mono: mono_of(&e.m.name),
                tint: images::tint_of(&e.m.name),
                has_icon: icon.is_some(),
                icon: icon.unwrap_or_default(),
                icon_url: icon_url.into(),
                version: e.m.version.to_string().into(),
                lang: e.m.language.clone().unwrap_or_default().into(),
                types: e.m.tv_types.iter().map(|t| kind_tr(t)).filter(|t| !t.is_empty()).take(3).collect::<Vec<_>>().join(", ").into(),
                status: e.status.into(),
                enabled,
                desc: e.m.description.clone().unwrap_or_default().into(),
                busy: busy.contains(&e.key),
                health: health_of(e).map_or(0, |r| r.health.ui()),
                health_note: health_of(e).map(health::summary).unwrap_or_default().into(),
                has_settings: e.inst.as_ref().is_some_and(|x| x.rec.enabled && plugin_settings::has_settings(ctx, &x.path)),
            });
        }
    }
    let open_installed = if open.is_empty() {
        0
    } else {
        list.iter().filter(|e| e.repo_id == open && e.inst.is_some()).count() as i32
    };
    sh.set_plugin_repo(open.into());
    sh.set_plugin_repo_name(open_name);
    sh.set_plugin_repo_installed(open_installed);
    sh.set_plugins(ModelRc::new(VecModel::from(v)));
    sh.set_installed_count(installed_total as i32);
    sh.set_health_busy(ctx.health_running.load(Ordering::SeqCst));
    sh.set_repos(ModelRc::new(VecModel::from(cards)));
    sh.set_sandbox_degraded(ctx.engine.degraded.load(Ordering::SeqCst));
}

fn set_busy(ui: &MainWindow, key: &str, busy: bool) {
    let m = ui.global::<Shell>().get_plugins();
    for i in 0..m.row_count() {
        if let Some(mut p) = m.row_data(i) {
            if p.key.as_str() == key {
                p.busy = busy;
                m.set_row_data(i, p);
            }
        }
    }
}

fn update_plugin_health_row(ui: &MainWindow, key: &str, health: i32, note: &str) {
    let m = ui.global::<Shell>().get_plugins();
    for i in 0..m.row_count() {
        if let Some(mut p) = m.row_data(i) {
            if p.key.as_str() == key {
                p.busy = false;
                p.health = health;
                p.health_note = note.into();
                m.set_row_data(i, p);
            }
        }
    }
}

fn health_summary(tally: &[usize; Health::UI_COUNT]) -> String {
    let groups = [
        (tally[Health::Healthy.ui() as usize], "sağlıklı"),
        (tally[Health::Partial.ui() as usize] + tally[Health::Slow.ui() as usize], "kısmen/yavaş"),
        (
            tally[Health::NeedsConfig.ui() as usize]
                + tally[Health::Empty.ui() as usize]
                + tally[Health::Transient.ui() as usize],
            "geçici/boş/ayar gerekli",
        ),
        (tally[Health::Broken.ui() as usize] + tally[Health::Incompatible.ui() as usize], "bozuk/uyumsuz"),
    ];
    let parts: Vec<String> = groups.into_iter().filter(|(c, _)| *c > 0).map(|(c, l)| format!("{c} {l}")).collect();
    parts.join(", ")
}

struct HealthScanGuard {
    ctx: Arc<Ctx>,
    w: Weak<MainWindow>,
    /// The scan already gave the running mark back; another may hold it now.
    released: bool,
}

impl Drop for HealthScanGuard {
    fn drop(&mut self) {
        if !self.released {
            self.ctx.health_running.store(false, Ordering::SeqCst);
        }
        let ctx = self.ctx.clone();
        ui_do(&self.w, move |ui| ui.global::<Shell>().set_health_busy(ctx.health_running.load(Ordering::SeqCst)));
    }
}

fn set_repo_busy_one(ui: &MainWindow, id: &str, busy: bool) {
    let m = ui.global::<Shell>().get_repos();
    for i in 0..m.row_count() {
        if let Some(mut r) = m.row_data(i) {
            if r.id.as_str() == id {
                r.busy = busy;
                m.set_row_data(i, r);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PluginOp {
    Install,
    Update,
    Uninstall,
    /// Toggle: disabled plugins stay installed but are not loaded.
    Toggle,
}

/// Waits until every enabled plugin has answered or failed, asking those that
/// failed once more. `say` is told after each one (answered, enabled).
async fn await_plugins(ctx: &Arc<Ctx>, say: impl Fn(usize, usize)) {
    let c = ctx.clone();
    let paths: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
        c.installed().into_iter().filter(|i| i.rec.enabled).map(|i| i.path).collect()
    }).await.unwrap_or_default();
    let known = || {
        let st = ctx.st();
        paths.iter().filter(|p| st.infos.contains_key(*p)).count()
    };
    let (mut rounds, mut retried) = (0, false);
    loop {
        // Asks every plugin without an answer; may give up waiting before the
        // slow ones, which the loop below then sees through.
        {
            let ask = ctx.plugin_provs(None);
            tokio::pin!(ask);
            loop {
                say(known(), paths.len());
                tokio::select! {
                    _ = &mut ask => break,
                    () = ctx.loads_done.notified() => {}
                }
            }
        }
        loop {
            let woke = ctx.loads_done.notified();
            tokio::pin!(woke);
            woke.as_mut().enable();
            say(known(), paths.len());
            if !ctx.plugins_loading() { break; }
            woke.await;
        }
        // Another change meanwhile dropped the answers: ask again, not forever.
        if known() < paths.len() && rounds < 3 {
            rounds += 1;
            continue;
        }
        if retried { break; }
        retried = true;
        let failed: Vec<PathBuf> = {
            let st = ctx.st();
            paths.iter().filter(|p| matches!(st.infos.get(*p), Some(None))).cloned().collect()
        };
        if failed.is_empty() { break; }
        tracing::info!(plugins = failed.len(), "plugins that failed to load are asked once more");
        for p in &failed {
            ctx.engine.forget_hung(p);
        }
        ctx.forget_failed_plugins();
    }
}

/// After plugins were installed or updated, and `invalidate_providers`: their providers are found first,
/// then every view that lists providers follows (plugin rows, both pickers, the
/// home page, an open search). A health scan comes after this, on a warm engine.
async fn settle_plugins(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, progress: bool) {
    let _hold = ctx.engine.hold();
    refresh_plugins_async(ctx, w);
    await_plugins(ctx, |n, total| {
        if progress && total > 0 {
            ui_do(w, move |ui| ui.global::<Shell>().set_plugin_msg(format!("Eklentiler hazırlanıyor {n}/{total}…").into()));
        }
    }).await;
    let (ctx2, w2) = (ctx.clone(), w.clone());
    ui_do(w, move |ui| {
        refresh_plugins(&ctx2, ui);
        refresh_open_picks(&ctx2, ui);
        load_home(&ctx2, &w2, ui.global::<Shell>().get_home_recs());
    });
    widen_search(ctx, w);
}

fn plugin_op(ctx: &Arc<Ctx>, ui: &MainWindow, idx: i32, op: PluginOp) {
    let Some(e) = ctx.st().plugins.get(idx as usize).cloned() else { return };
    set_busy(ui, &e.key, true);
    let (ctx, w) = (ctx.clone(), ui.as_weak());
    runtime().spawn(async move {
        let r = run_plugin_op(&ctx, &e, op).await;
        ctx.invalidate_providers();
        let ok = r.is_ok();
        let probe = (ok && matches!(op, PluginOp::Install | PluginOp::Update)).then(|| e.key.clone());
        let msg = r.unwrap_or_else(|er| {
            if er.starts_with(&format!("{} kurulamadı", e.m.name)) {
                er
            } else {
                format!("{} işlemi başarısız: {er}", e.m.name)
            }
        });
        let ctx2 = ctx.clone();
        let w2 = w.clone();
        // Removing or switching one brings nothing new to wait for.
        let now = ok && probe.is_none();
        ui_do(&w, move |ui| {
            set_busy(ui, &e.key, false);
            refresh_plugins(&ctx2, ui);
            let sh = ui.global::<Shell>();
            sh.set_plugin_msg(msg.clone().into());
            sh.set_toast(msg.into());
            if now {
                let recs = sh.get_home_recs();
                load_home(&ctx2, &w2, recs);
            }
            refresh_open_picks(&ctx2, ui);
        });
        // A new or changed plugin is checked right away, so the list says
        // whether it works before the user finds out the hard way.
        if let Some(key) = probe {
            settle_plugins(&ctx, &w, false).await;
            health_scan(&ctx, &w, vec![key]).await;
        }
    });
}

/// Plugins probed at once. A probe is mostly network waits (measured: 22
/// plugins, 218 s one at a time, all but ~6 s in mainPage/load/loadLinks).
const HEALTH_PARALLEL: usize = 3;

// Start historically long probes early so the last one needn't run alone.
// Stable ties preserve the user's order, including on a first scan.
fn health_order<T>(todo: &mut [T], elapsed: impl Fn(&T) -> u64) {
    todo.sort_by_key(|e| std::cmp::Reverse(elapsed(e)));
}

/// Probe the given plugins (`health_batch`). While a scan is running they are
/// left to it, and it goes on until none is waiting.
async fn health_scan(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, keys: Vec<String>) {
    {
        let mut queue = ctx.health_queue();
        for k in keys {
            if !queue.contains(&k) { queue.push(k); }
        }
        if ctx.health_running.swap(true, Ordering::SeqCst) {
            return;
        }
    }
    let mut guard = HealthScanGuard { ctx: ctx.clone(), w: w.clone(), released: false };
    let _hold = ctx.engine.hold();
    ui_do(w, |ui| ui.global::<Shell>().set_health_busy(true));
    // The first round runs even without keys: it says there is nothing to scan.
    let mut keys = std::mem::take(&mut *ctx.health_queue());
    loop {
        health_batch(ctx, w, keys).await;
        let mut queue = ctx.health_queue();
        if queue.is_empty() {
            ctx.health_running.store(false, Ordering::SeqCst);
            guard.released = true;
            break;
        }
        keys = std::mem::take(&mut *queue);
    }
}

/// Probe the given installed, enabled plugins, `HEALTH_PARALLEL` at a time,
/// keep each report and update the rows as results arrive. One engine: a crash
/// or a timeout seen while others were in flight may be another plugin's, so
/// every doubtful probe (`health::worth_retry`) is repeated once, alone, before
/// it is recorded.
async fn health_batch(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, keys: Vec<String>) {
    let ctx_list = ctx.clone();
    let list = tokio::task::spawn_blocking(move || ctx_list.plugin_list()).await.unwrap_or_default();
    let mut todo: Vec<PEntry> = keys.iter().filter_map(|k| list.iter().find(|e| &e.key == k)).filter(|e| e.inst.as_ref().is_some_and(|i| i.rec.enabled)).cloned().collect();
    {
        let history = ctx.health();
        health_order(&mut todo, |e| history.reports.get(&e.key).map_or(0, |r| r.total_ms));
    }
    let n = todo.len();
    let mut tally = [0usize; Health::UI_COUNT];
    let mut dirty = false;
    let started = Arc::new(AtomicUsize::new(0));
    let probe_one = |e: PEntry, again: bool| {
        let (ctx, w, started) = (ctx.clone(), w.clone(), started.clone());
        async move {
            let inst = e.inst.clone()?;
            let icon = e.m.icon_url.clone().or_else(|| inst.manifest.icon_url.clone()).unwrap_or_default();
            let (k, name) = (e.key.clone(), e.m.name.clone());
            let i = if again { n.saturating_sub(1) } else { started.fetch_add(1, Ordering::Relaxed).min(n.saturating_sub(1)) };
            ui_do(&w, move |ui| {
                set_busy(ui, &k, true);
                ui.global::<Shell>().set_plugin_msg(format!("Sağlık taraması {}/{n}: {name}…", i + 1).into());
            });
            let t0 = std::time::Instant::now();
            let steps = {
                let _g = ctx.health_gate.read().await;
                health::probe(&ctx.engine, &inst.path, &icon, again).await
            };
            Some((e, steps, t0.elapsed()))
        }
    };
    let mut queue = todo.into_iter();
    let mut alone = Vec::new();
    let mut recorded = 0usize;
    {
        let mut running = tokio::task::JoinSet::new();
        loop {
            while running.len() < HEALTH_PARALLEL {
                let Some(e) = queue.next() else { break };
                running.spawn(probe_one(e, false));
            }
            let next = match running.join_next().await {
                Some(Ok(Some((e, steps, _)))) if health::worth_retry(&steps) => {
                    tracing::info!(plugin = %e.m.name, "plugin health: doubtful result; probing alone");
                    alone.push(e);
                    continue;
                }
                Some(Ok(Some(done))) => done,
                Some(Ok(None)) => continue,
                Some(Err(er)) => {
                    tracing::warn!("plugin health probe task: {er}");
                    continue;
                }
                None => match alone.pop() {
                    Some(e) => match probe_one(e, true).await {
                        Some(done) => done,
                        None => continue,
                    },
                    None => break,
                },
            };
            let (e, steps, elapsed) = next;
            let mut r = health::report(steps, chrono::Utc::now().timestamp());
            r.total_ms = elapsed.as_millis() as u64;
            tracing::info!(plugin = %e.m.name, health = r.health.label(), total_ms = r.total_ms, max_ms = r.max_ms, error = %r.last_error, "plugin health");
            if let Some(slot) = tally.get_mut(r.health.ui() as usize) {
                *slot += 1;
            }
            let ui_health = r.health.ui();
            let ui_note = health::summary(&r);
            {
                let mut s = ctx.health();
                s.reports.insert(e.key.clone(), r);
                dirty = true;
            }
            recorded += 1;
            if recorded % 5 == 0 {
                let snap = health::Store { reports: ctx.health().reports.clone() };
                match tokio::task::spawn_blocking(move || health::save_store(&app_data_dir(), &snap)).await {
                    Ok(Ok(())) => dirty = false,
                    Ok(Err(er)) => tracing::warn!("plugin health save: {er}"),
                    Err(er) => tracing::warn!("plugin health save join: {er}"),
                }
            }
            let k = e.key.clone();
            ui_do(w, move |ui| {
                update_plugin_health_row(ui, &k, ui_health, &ui_note);
            });
        }
    }
    if dirty {
        let snap = health::Store { reports: ctx.health().reports.clone() };
        match tokio::task::spawn_blocking(move || health::save_store(&app_data_dir(), &snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(er)) => tracing::warn!("plugin health save: {er}"),
            Err(er) => tracing::warn!("plugin health save join: {er}"),
        }
    }
    let msg = if n == 0 {
        "Taranacak etkin eklenti yok.".to_string()
    } else {
        let sum = health_summary(&tally);
        if sum.is_empty() {
            format!("Sağlık taraması bitti ({n} eklenti).")
        } else {
            format!("Sağlık taraması bitti ({n} eklenti): {sum}.")
        }
    };
    let ctx2 = ctx.clone();
    ui_do(w, move |ui| {
        if n > 0 {
            refresh_plugins(&ctx2, ui);
        }
        ui.global::<Shell>().set_plugin_msg(msg.into());
    });
}

async fn run_plugin_op(ctx: &Arc<Ctx>, e: &PEntry, op: PluginOp) -> Result<String, String> {
    let r = run_plugin_op_inner(ctx, e, op).await;
    // Files and enabled states changed: kept secrets and dependencies follow.
    let ctx_s = ctx.clone();
    let _ = tokio::task::spawn_blocking(move || plugin_settings::sync(&ctx_s)).await;
    r
}

async fn run_plugin_op_inner(ctx: &Arc<Ctx>, e: &PEntry, op: PluginOp) -> Result<String, String> {
    let name = &e.m.name;
    // A loaded plugin file is held open by the JVM; stop it first so the file can
    // be replaced or deleted. It restarts on the next request. A running health
    // probe finishes first (it would read the stop as a crash). Toggle does not
    // replace files, so it only unloads a disabled plugin without shutting down the JVM.
    let needs_shutdown = matches!(op, PluginOp::Update | PluginOp::Uninstall);
    let _gate = if needs_shutdown { Some(ctx.health_gate.write().await) } else { None };
    if needs_shutdown {
        ctx.engine.shutdown().await;
    }
    match op {
        PluginOp::Install | PluginOp::Update => {
            // An update rewrites the recorded file; an install picks the repo-scoped
            // name, so it can never replace another repo's plugin of the same name.
            let target = match (&e.inst, op) {
                (Some(i), PluginOp::Update) => Some(i.rec.file.clone()),
                (Some(_), _) => return Err("zaten yüklü".into()),
                _ => None,
            };
            if op == PluginOp::Install {
                let clash = identity::install_file_name(&e.repo_id, e.m.internal_name.as_deref().unwrap_or(name), "cs3");
                let ctx_c = ctx.clone();
                let key_c = e.key.clone();
                let has_clash = tokio::task::spawn_blocking(move || {
                    ctx_c.installed().iter().any(|i| i.rec.file.eq_ignore_ascii_case(&clash) && i.rec.key != key_c)
                })
                .await
                .map_err(|er| er.to_string())?;
                if has_clash {
                    return Err("aynı dosya adı başka bir eklentiye ait; kurulmadı".into());
                }
            }
            let install = {
                let ctx = ctx.clone();
                let target = target.clone();
                move |m: PluginManifest| {
                    let ctx = ctx.clone();
                    let target = target.clone();
                    async move { ctx.pm.install_plugin(&m, target.as_deref()).await }
                }
            };
            let refresh = {
                let ctx = ctx.clone();
                let repo_url = e.repo_url.clone();
                let repo_id = e.repo_id.clone();
                let key = e.key.clone();
                let want_internal = e.m.internal_name.clone().unwrap_or_else(|| e.m.name.clone());
                let fallback_repo_url = e.m.repository_url.clone();
                move || async move {
                    if repo_url.is_empty() || repo_url == identity::LOCAL_REPO || repo_id == identity::LOCAL_REPO {
                        return Ok(None);
                    }
                    let rm = ctx.refresh_repo_manifest(&repo_url).await.map_err(anyhow::Error::msg)?;
                    let found = rm.plugins.into_iter().find(|p| {
                        let p_internal = p.internal_name.as_deref().unwrap_or(&p.name);
                        p_internal == want_internal || identity::plugin_key(&repo_id, p_internal) == key
                    }).map(|mut p| {
                        if p.repository_url.is_none() {
                            p.repository_url = fallback_repo_url;
                        }
                        p
                    });
                    Ok(found)
                }
            };
            let (m, (path, sha)) = install_with_manifest_refresh(e.m.clone(), install, refresh)
                .await
                .map_err(|er| er.to_string())?;
            let file = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
            let old = e.inst.as_ref().map(|i| &i.rec);
            let rec = InstalledRecord {
                key: e.key.clone(),
                name: name.clone(),
                internal_name: m.internal_name.clone().unwrap_or_else(|| m.name.clone()),
                version: m.version,
                repo_url: e.repo_url.clone(),
                repo_id: e.repo_id.clone(),
                file,
                enabled: old.is_none_or(|o| o.enabled),
                installed_at: old.map_or_else(|| chrono::Utc::now().timestamp(), |o| o.installed_at),
                provider_keys: old.map(|o| o.provider_keys.clone()).unwrap_or_default(),
                sha256: sha,
                info_json: None,
                info_sig: None,
            };
            let db = ctx.db.clone();
            tokio::task::spawn_blocking(move || db.upsert_installed(&rec))
                .await
                .map_err(|er| er.to_string())?
                .map_err(|er| er.to_string())?;
            Ok(format!("{name} {}", if op == PluginOp::Install { "yüklendi" } else { "güncellendi" }))
        }
        PluginOp::Uninstall => {
            let i = e.inst.as_ref().ok_or("eklenti yüklü değil")?;
            let pm = ctx.pm.clone();
            let db = ctx.db.clone();
            let file = i.rec.file.clone();
            let key = e.key.clone();
            let ctx_h = ctx.clone();
            tokio::task::spawn_blocking(move || -> Result<(), String> {
                pm.delete_file(&file).map_err(|er| er.to_string())?;
                db.delete_installed(&key).map_err(|er| er.to_string())?;
                let mut s = ctx_h.health();
                if s.reports.remove(&key).is_some() {
                    let _ = health::save_store(&app_data_dir(), &s);
                }
                Ok(())
            })
            .await
            .map_err(|er| er.to_string())??;
            Ok(format!("{name} kaldırıldı"))
        }
        PluginOp::Toggle => {
            let i = e.inst.as_ref().ok_or("eklenti yüklü değil")?;
            let on = !i.rec.enabled;
            let db = ctx.db.clone();
            let key = e.key.clone();
            tokio::task::spawn_blocking(move || db.set_installed_enabled(&key, on))
                .await
                .map_err(|er| er.to_string())?
                .map_err(|er| er.to_string())?;
            if !on {
                if let Err(er) = ctx.engine.unload(&i.path).await {
                    tracing::debug!(plugin = %i.path.display(), "toggle unload ignored: {er}");
                }
            }
            Ok(format!("{name} {}", if on { "etkinleştirildi" } else { "devre dışı bırakıldı" }))
        }
    }
}

// ───────────────────────────── settings ─────────────────────────────

// Decode only a small local thumbnail off the event loop. A stale startup
// load must never overwrite a later selection or a reset to initials.
fn load_avatar(w: Weak<MainWindow>, app: Arc<AppState>, saved: Option<std::path::PathBuf>) {
    std::thread::spawn(move || {
        let choosing = saved.is_none();
        let Some(path) = saved.or_else(|| rfd::FileDialog::new()
            .add_filter("Profil fotoğrafı", &["png", "jpg", "jpeg", "webp"]).pick_file()) else { return };
        let decode = || {
            if !path.is_absolute() || path.to_string_lossy().starts_with(r"\\") { return None; }
            let mut reader = image::ImageReader::open(&path).ok()?;
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(128 << 20);
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            reader.limits(limits);
            let img = reader.decode().ok()?.resize_to_fill(128, 128, image::imageops::FilterType::Triangle).to_rgba8();
            Some(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(img.as_raw(), 128, 128))
        };
        let pixels = decode();
        ui_do(&w, move |ui| {
            let sh = ui.global::<Shell>();
            let Some(buf) = pixels else {
                if choosing { sh.set_avatar_error(true); }
                return;
            };
            if choosing {
                let _ = app.with(|s, _| s.profile.avatar_path = Some(path));
                crate::bridge::persist::save_debounced(&app);
            } else if !app.with(|s, _| s.profile.avatar_path.as_ref() == Some(&path)).unwrap_or(false) {
                return;
            }
            sh.set_avatar_error(false);
            sh.set_profile_image(Image::from_rgba8(buf));
            sh.set_has_avatar(true);
        });
    });
}

fn apply_settings(ui: &MainWindow, app_state: &Arc<AppState>) {
    let Ok((mode, rm, le, an, hr, st, cc, uc)) = app_state.with(|s, _| {
        (s.theme_mode.clone(), s.reduce_motion, s.low_effects, s.smartskip.auto_next, s.home_recs, s.seek_thumbs, s.credits_card, s.update_check)
    }) else {
        return;
    };
    let ts = ui.global::<Ts>();
    ts.set_mode(mode.into());
    ts.set_reduce_motion(rm);
    ts.set_low_effects(le);
    #[cfg(windows)]
    ts.set_system_dark(crate::win::system_dark());
    let sh = ui.global::<Shell>();
    sh.set_auto_next(an);
    sh.set_seek_thumbs(st);
    sh.set_update_auto(uc);
    sh.set_credits_card(cc);
    sh.set_home_recs(hr);
    sh.set_version(env!("CARGO_PKG_VERSION").into());
    // `liquid_glass::wire` ran before the saved settings were applied.
    sync_glass_env(ui);
}

fn fmt_bytes(b: u64) -> String {
    if b >= 1024 * 1024 { format!("{:.0} MB", b as f64 / 1048576.0) } else { format!("{} KB", b / 1024) }
}

fn refresh_cache_size(w: &Weak<MainWindow>) {
    let w = w.clone();
    runtime().spawn_blocking(move || {
        let n = images::disk_usage();
        ui_do(&w, move |ui| ui.global::<Shell>().set_cache_size(fmt_bytes(n).into()));
    });
}

// ───────────────────────────── wiring ─────────────────────────────

pub fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    apply_settings(ui, app_state);
    #[cfg(windows)]
    {
        let w = ui.as_weak();
        crate::win::set_theme_handler(move |dark| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Ts>().set_system_dark(dark);
            }
        });
    }
    images::prune_disk_cache();

    let ctx = match Ctx::new() {
        Ok(c) => c,
        Err(e) => {
            ui.global::<Shell>().set_toast(format!("Katalog başlatılamadı: {e}").into());
            return;
        }
    };
    let _ = CTX.set(ctx.clone());
    let sh = ui.global::<Shell>();
    let w = ui.as_weak();
    *ctx.ui.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(w.clone());

    profiles::start(&ctx, app_state, ui);
    FAVS.with(|f| *f.borrow_mut() = ctx.db.get_watchlist().unwrap_or_default().into_iter().map(|x| x.media_id).collect());
    refresh_plugins_async(&ctx, &w);
    ctx.st().home_sel = app_state.with(|s, _| s.home_providers.clone()).unwrap_or(None);
    if let Ok((off, pins, source)) = app_state.with(|s, _| (s.search_off.iter().cloned().collect(), s.search_pins.clone(), s.search_source.min(2))) {
        let mut st = ctx.st();
        st.search_off = off;
        st.search_pins = pins;
        st.search_source = source;
        sh.set_search_source(i32::from(source));
    }
    let sealed = app_state.with(|s, _| s.tmdb_sealed.clone()).unwrap_or_default();
    sh.set_tmdb_enabled(!sealed.is_empty());
    metadata::configure(sealed);
    discover::follow(&ctx, app_state, ui);
    load_home(&ctx, &w, sh.get_home_recs());
    sh.on_tmdb_save({
        let (w, app, ctx) = (w.clone(), app_state.clone(), ctx.clone());
        move |input| {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            let Some(blob) = metadata::protect(&input) else {
                sh.set_tmdb_status("Anahtar biçimini veya Windows güvenli deposunu kontrol edin.".into());
                return;
            };
            let enabled = !blob.is_empty();
            if app.with(|s, _| s.tmdb_sealed = blob.clone()).is_err() { return; }
            metadata::configure(blob);
            crate::bridge::persist::save_debounced(&app);
            sh.set_tmdb_enabled(enabled);
            sh.set_tmdb_status(if enabled { "Windows DPAPI ile kaydedildi." } else { "TMDB kapatıldı." }.into());
            load_home(&ctx, &w, sh.get_home_recs());
        }
    });
    sh.on_discover({
        let w = w.clone();
        move |kind| {
            let w = w.clone();
            runtime().spawn(async move {
                let results = metadata::discover(&kind).await.unwrap_or_default();
                ui_do(&w, move |ui| {
                    let sh = ui.global::<Shell>();
                    if sh.get_discovery_kind() != kind { return; }
                    let titles: Vec<SharedString> = results.into_iter().filter(|x| !x.title.is_empty()).map(|x| x.title.into()).collect();
                    sh.set_discoveries(ModelRc::new(VecModel::from(titles)));
                    sh.set_discovery_busy(false);
                });
            });
        }
    });
    sh.on_select_slide({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |i| select_slide(&ctx, &w, i as usize)
    });
    sh.on_want_poster({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |key, slot, logical_w, visible| {
            if let Some(ui) = w.upgrade() {
                if try_immediate_poster_hit(&ctx, &ui, key, slot, logical_w) {
                    return;
                }
            }
            POSTERS.with(|p| {
                let mut p = p.borrow_mut();
                p.request(key, slot, logical_w);
                if visible { p.priority.insert(slot); } else { p.priority.remove(&slot); }
            });
            schedule_posters(&ctx, &w);
        }
    });
    sh.on_cancel_poster(|slot| {
        IMMEDIATE_HITS.with(|q| q.borrow_mut().retain(|e| e.1 != slot));
        POSTERS.with(|p| {
            let mut p = p.borrow_mut();
            p.cancel(slot);
            p.note_scroll(std::time::Instant::now());
        });
    });
    let history = history_worker(ctx.clone(), w.clone());
    let _ = HISTORY_WRITER.set(history.clone());
    profiles::wire(&ctx, app_state, mpv_state, ui, &history);
    sh.on_toggle_fav_card({
        let history = history.clone();
        let (ctx, w) = (ctx.clone(), w.clone());
        move |key| {
            if let Some(ui) = w.upgrade() {
                toggle_fav_card(&ctx, &ui, key, &history);
            }
        }
    });
    sh.on_play_card({
        let (ctx, app, w) = (ctx.clone(), app_state.clone(), w.clone());
        move |key| {
            if let Some(ui) = w.upgrade() {
                open_detail(&ctx, &app, &ui, key, true);
            }
        }
    });
    sh.on_leave_detail({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            cancel_detail(&ctx);
            if let Some(ui) = w.upgrade() {
                let sh = ui.global::<Shell>();
                sh.set_d_brand_pending(false);
                sh.set_d_resolving(false);
                sh.set_p_prep(false);
            }
        }
    });
    sh.on_open_card({
        let (ctx, app, w) = (ctx.clone(), app_state.clone(), w.clone());
        move |key| {
            if let Some(ui) = w.upgrade() {
                open_detail(&ctx, &app, &ui, key, false);
            }
        }
    });
    sh.on_home_visible({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            if std::mem::take(&mut ctx.st().home_stale) {
                load_home(&ctx, &w, w.upgrade().is_some_and(|u| u.global::<Shell>().get_home_recs()));
                return;
            }
            if HOME_DIRTY.with(|dirty| dirty.get().is_some()) {
                let (ctx, w) = (ctx.clone(), w.clone());
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(ui) = w.upgrade() { flush_home_rows(&ctx, &ui); }
                });
            }
        }
    });
    sh.on_navigated({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |page| {
            let Some(ui) = w.upgrade() else { return };
            match page.as_str() {
                "library" => { refresh_library(&ctx, &ui); downloads::show(&ctx, &ui); }
                "plugins" => refresh_plugins_async(&ctx, &w),
                "settings" => refresh_cache_size(&w),
                "home" if std::mem::take(&mut ctx.st().home_stale) => load_home(&ctx, &w, ui.global::<Shell>().get_home_recs()),
                "home" => {
                    refresh_continue(&ctx, &w);
                    let amb = ctx.st().hero_ambient.clone();
                    match amb {
                        Some((buf, d, l)) => set_ambient(&ui, buf, d, l),
                        None => ui.global::<Shell>().set_has_ambient(false),
                    }
                }
                _ => {}
            }
        }
    });
    ctx.remote.follow(app_state);
    remote_ui::wire(&ctx, ui);
    discover::wire(&ctx, app_state, ui);
    sync::wire(&ctx, app_state, mpv_state, ui, &history);
    downloads::wire(&ctx, app_state, mpv_state, ui);
    runtime().spawn_blocking({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || net_status::start(move |by_system| {
            let ctx = ctx.clone();
            ui_do(&w, move |ui| net_changed(&ctx, ui, by_system));
        })
    });
    sh.on_reload_home({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let recs = w.upgrade().is_some_and(|u| u.global::<Shell>().get_home_recs());
            ctx.invalidate_providers();
            load_home(&ctx, &w, recs);
        }
    });
    sh.on_open_picks({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || refresh_picks(&ctx, &w)
    });
    sh.on_pick_query_changed({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |_| refresh_picks(&ctx, &w)
    });
    sh.on_toggle_pick({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name| {
            let name = name.to_string();
            // A provider that is the only one shown is, by definition, chosen:
            // toggling it can only mean removing it, and with it the focus.
            let was_only = ctx.st().home_only == name;
            if was_only {
                ctx.st().home_only.clear();
                if let Some(ui) = w.upgrade() {
                    ui.global::<Shell>().set_home_only("".into());
                }
            }
            change_home_sel(&ctx, &w, &app, move |cur| toggle_key(cur, &name));
        }
    });
    sh.on_pick_only({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name| {
            let name = name.to_string();
            let off = ctx.st().home_only == name;
            ctx.st().home_only = if off { String::new() } else { name.clone() };
            if let Some(ui) = w.upgrade() {
                let only = ctx.st().home_only.clone();
                ui.global::<Shell>().set_home_only(only.into());
                // An already enabled provider needs no reload, but the visible
                // rows still need filtering (or restoring on a second click).
                push_home_rows(&ctx, &ui);
            }
            change_home_sel(&ctx, &w, &app, move |cur| {
                if !off && !cur.contains(&name) {
                    cur.push(name);
                }
            });
        }
    });
    sh.on_pick_reset({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move || {
            ctx.st().home_only.clear();
            let (ctx2, w2, app2) = (ctx.clone(), w.clone(), app.clone());
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_home_only("".into());
                store_home_sel(&ctx2, &app2, None);
                discover::show(&ctx2, &app2, &ui, discover::View::CloudStream);
                let recs = ui.global::<Shell>().get_home_recs();
                load_home(&ctx2, &w2, recs);
                refresh_picks(&ctx2, &w2);
            }
        }
    });
    sh.on_pick_clear({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move || {
            let q = w
                .upgrade()
                .map(|ui| ui.global::<Shell>().get_pick_query().to_lowercase())
                .unwrap_or_default();
            if q.is_empty() {
                ctx.st().home_only.clear();
                if let Some(ui) = w.upgrade() {
                    ui.global::<Shell>().set_home_only("".into());
                }
            }
            change_home_sel_with(&ctx, &w, &app, move |all, cur| {
                if q.is_empty() {
                    cur.clear();
                } else {
                    let visible: HashSet<&str> = all
                        .iter()
                        .filter(|p| pick_matches(p, &q))
                        .map(|p| p.name.as_str())
                        .collect();
                    cur.retain(|k| !visible.contains(k.as_str()));
                }
            });
        }
    });
    sh.on_set_home_filter({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |f| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_home_filter(f);
                push_home_rows(&ctx, &ui);
            }
        }
    });
    sh.on_forget({
        let history = history.clone();
        move |term| {
            let _ = history.send(if term.is_empty() { History::Clear } else { History::Remove(term.to_lowercase()) });
        }
    });
    sh.on_want_featured({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |i| load_featured(&ctx, &w, i as usize)
    });
    sh.on_explore({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |tab, local, genre, week| explore(&ctx, &w, tab, local, genre, week)
    });
    sh.on_live_query({
        let (ctx, w, history) = (ctx.clone(), w.clone(), history.clone());
        move |q| search(&ctx, &w, q.to_string(), true, history.clone())
    });
    sh.on_search({
        let history = history.clone();
        let (ctx, w) = (ctx.clone(), w.clone());
        move |q| search(&ctx, &w, q.to_string(), false, history.clone())
    });
    sh.on_refresh_search_picks({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || refresh_search_picks(&ctx, &w)
    });
    sh.on_toggle_search_pick({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name| change_search_off(&ctx, &w, &app, |off, _| {
            if !off.remove(name.as_str()) { off.insert(name.to_string()); }
        })
    });
    sh.on_search_pick_only({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name| change_search_off(&ctx, &w, &app, |off, known| only_search_pick(off, known, &name))
    });
    sh.on_search_pick_all({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |on| {
            // With text in the filter's search box, only the rows it shows.
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            let listed: Option<Vec<String>> = (!sh.get_search_pick_query().is_empty())
                .then(|| sh.get_search_picks().iter().map(|p| p.key.to_string()).collect());
            change_search_off(&ctx, &w, &app, |off, known| match (on, listed) {
                (true, None) => off.retain(|n| !known.contains(n)),
                (true, Some(l)) => l.iter().for_each(|n| { off.remove(n); }),
                (false, l) => off.extend(l.unwrap_or_else(|| known.to_vec())),
            });
        }
    });
    sh.on_toggle_search_pin({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name| toggle_search_pin(&ctx, &w, &app, &name)
    });
    sh.on_reorder_search_pin({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |from, to| reorder_search_pin(&ctx, &w, &app, from, to)
    });
    sh.on_set_search_source({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |source| set_search_source(&ctx, &w, &app, source)
    });
    // The filter closed. Hiding is already applied; only a provider this search
    // has not asked yet needs it to run again.
    sh.on_apply_search_picks({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let Some(ui) = w.upgrade() else { return };
            let known = ctx.st().search_known.clone();
            ask_missing(&ctx, &ui, &known, false);
        }
    });
    bind_episode_reveal(ui);
    sh.on_want_episode({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |row, rev, hidden| {
            let ctx = ctx.clone();
            // Never mutate a model while Slint is constructing its repeater.
            ui_do(&w, move |ui| episode_art(&ctx, ui, row as usize, rev, hidden));
        }
    });
    sh.on_pick_season({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |i| {
            if let Some(ui) = w.upgrade() {
                pick_season(&ctx, &ui, i);
            }
        }
    });
    sh.on_play_episode({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move |i| {
            if let Some(ui) = w.upgrade() {
                play_episode(&ctx, &ui, &mpv, &app, i.max(0) as usize);
            }
        }
    });
    sh.on_play_main({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                let (i, _) = main_target(&ctx.st().detail);
                play_episode(&ctx, &ui, &mpv, &app, i);
            }
        }
    });
    sh.on_toggle_fav({
        let history = history.clone();
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                toggle_fav(&ctx, &ui, &history);
            }
        }
    });
    sh.on_add_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |url| {
            let url = url.trim().to_string();
            if url.is_empty() {
                return;
            }
            ui_do(&w, |ui| {
                let sh = ui.global::<Shell>();
                sh.set_repo_busy(true);
                sh.set_plugin_msg("Repo okunuyor…".into());
            });
            let (ctx, w) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                let r = ctx.add_repo(&url).await;
                let ctx2 = ctx.clone();
                ui_do(&w, move |ui| {
                    let sh = ui.global::<Shell>();
                    sh.set_repo_busy(false);
                    match r {
                        Ok((name, n)) => {
                            sh.set_repo_input(SharedString::new());
                            sh.set_plugin_msg(format!("“{name}” eklendi: {n} eklenti listelendi.").into());
                        }
                        Err(e) => sh.set_plugin_msg(format!("Depo eklenemedi: {e}").into()),
                    }
                    refresh_plugins(&ctx2, ui);
                });
            });
        }
    });
    sh.on_remove_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id| {
            let Some(url) = published_repo_url(&id) else { return };
            let (ctx, w, id) = (ctx.clone(), w.clone(), id.to_string());
            runtime().spawn_blocking(move || {
                if ctx.db.delete_repository(&url).is_err() {
                    toast(&w, "Depo kaldırılamadı");
                    return;
                }
                ui_do(&w, move |ui| {
                    let sh = ui.global::<Shell>();
                    if sh.get_plugin_repo().as_str() == id { sh.set_plugin_repo(SharedString::new()); }
                    refresh_plugins(&ctx, ui);
                    sh.set_plugin_msg("Depo kaldırıldı. Yüklü eklentiler “Yerel eklentiler” bölümünde kaldı.".into());
                });
            });
        }
    });
    sh.on_open_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id| {
            if let Some(ui) = w.upgrade() {
                let sh = ui.global::<Shell>();
                sh.set_plugin_repo(id.clone());
                sh.set_plugin_query(SharedString::new());
                sh.set_plugin_filter(0);
                filter_plugins(&ctx, &ui);
            }
            if let Some(url) = published_repo_url(&id) {
                if ctx.repo_refresh_due(&url) {
                    ctx.mark_repo_fetched(&url);
                    let (ctx, w) = (ctx.clone(), w.clone());
                    runtime().spawn(async move {
                        match ctx.refresh_repo_manifest(&url).await {
                            Ok(_) => {
                                let ctx2 = ctx.clone();
                                ui_do(&w, move |ui| refresh_plugins(&ctx2, ui));
                            }
                            Err(e) => {
                                let host = reqwest::Url::parse(&url)
                                    .ok()
                                    .and_then(|u| u.host_str().map(str::to_string))
                                    .unwrap_or_default();
                                tracing::warn!(host = %host, error = %e, "silent repo manifest refresh failed");
                            }
                        }
                    });
                }
            }
        }
    });
    sh.on_close_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                let sh = ui.global::<Shell>();
                sh.set_plugin_repo(SharedString::new());
                sh.set_plugin_query(SharedString::new());
                filter_plugins(&ctx, &ui);
            }
        }
    });
    sh.on_set_plugin_query({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |q| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_plugin_query(q);
                filter_plugins(&ctx, &ui);
            }
        }
    });
    sh.on_refresh_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id| {
            let Some(url) = published_repo_url(&id) else { return };
            if let Some(ui) = w.upgrade() {
                set_repo_busy_one(&ui, &id, true);
            }
            let (ctx, w) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                let r = ctx.add_repo(&url).await;
                let ctx2 = ctx.clone();
                ui_do(&w, move |ui| {
                    set_repo_busy_one(ui, &id, false);
                    let sh = ui.global::<Shell>();
                    match r {
                        Ok((name, n)) => sh.set_plugin_msg(format!("“{name}” yenilendi: {n} eklenti.").into()),
                        Err(e) => sh.set_plugin_msg(format!("Repo yenilenemedi: {e}").into()),
                    }
                    refresh_plugins(&ctx2, ui);
                });
            });
        }
    });
    sh.on_open_plugin_settings({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |i| plugin_settings::open(&ctx, &w, i)
    });
    sh.on_ps_text(|id, t| plugin_settings::on_text(id, t.to_string()));
    sh.on_ps_commit({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id, t| plugin_settings::on_commit(&ctx, &w, id, t.to_string())
    });
    sh.on_ps_toggle({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id, on| plugin_settings::on_toggle(&ctx, &w, id, on)
    });
    sh.on_ps_pick({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id, i| plugin_settings::on_pick(&ctx, &w, id, i)
    });
    sh.on_ps_slide({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id, v| plugin_settings::on_slide(&ctx, &w, id, v)
    });
    sh.on_ps_press({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |id| plugin_settings::on_press(&ctx, &w, id)
    });
    sh.on_ps_save({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || plugin_settings::on_save(&ctx, &w)
    });
    sh.on_ps_back({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || plugin_settings::on_back(&ctx, &w)
    });
    sh.on_ps_close({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || plugin_settings::on_close(&ctx, &w)
    });
    sh.on_toggle_plugin({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |i| {
            if let Some(ui) = w.upgrade() {
                plugin_op(&ctx, &ui, i, PluginOp::Toggle);
            }
        }
    });
    sh.on_update_all({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let Some(ui) = w.upgrade() else { return };
            let open = ui.global::<Shell>().get_plugin_repo().to_string();
            let todo: Vec<String> = ctx.st().plugins.iter().filter(|e| e.repo_id == open && e.status == "update").map(|e| e.key.clone()).collect();
            if todo.is_empty() {
                ui.global::<Shell>().set_plugin_msg("Güncellenecek eklenti yok.".into());
                return;
            }
            // One at a time: each stops the engine to release the file it replaces.
            let (ctx2, w2) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                let mut done = 0;
                let mut updated = Vec::new();
                for key in todo {
                    let Some(e) = ctx2.st().plugins.iter().find(|e| e.key == key).cloned() else { continue };
                    ui_do(&w2, {
                        let k = key.clone();
                        move |ui| set_busy(ui, &k, true)
                    });
                    if run_plugin_op(&ctx2, &e, PluginOp::Update).await.is_ok() {
                        done += 1;
                        updated.push(e.key.clone());
                    }
                    ui_do(&w2, move |ui| set_busy(ui, &key, false));
                }
                ctx2.invalidate_providers();
                if !updated.is_empty() {
                    settle_plugins(&ctx2, &w2, true).await;
                }
                toast(&w2, format!("{done} eklenti güncellendi."));
                let ctx3 = ctx2.clone();
                ui_do(&w2, move |ui| {
                    refresh_plugins(&ctx3, ui);
                    ui.global::<Shell>().set_plugin_msg(format!("{done} eklenti güncellendi.").into());
                });
                if !updated.is_empty() {
                    health_scan(&ctx2, &w2, updated).await;
                }
            });
        }
    });
    sh.on_remove_all_in_repo({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            if sh.get_repo_removing_all() {
                return;
            }
            let open = sh.get_plugin_repo().to_string();
            if open.is_empty() {
                return;
            }
            let todo: Vec<(String, String)> = ctx
                .st()
                .plugins
                .iter()
                .filter(|e| e.repo_id == open)
                .filter_map(|e| e.inst.as_ref().map(|i| (e.key.clone(), i.rec.file.clone())))
                .collect();
            if todo.is_empty() {
                sh.set_plugin_msg("Kaldırılacak yüklü eklenti yok.".into());
                return;
            }
            sh.set_repo_removing_all(true);
            for (k, _) in &todo {
                set_busy(&ui, k, true);
            }
            sh.set_plugin_msg(format!("{} eklenti kaldırılıyor…", todo.len()).into());

            let (ctx2, w2) = (ctx.clone(), w.clone());
            runtime().spawn(async move {
                struct RemoveAllGuard(Weak<MainWindow>);
                impl Drop for RemoveAllGuard {
                    fn drop(&mut self) {
                        ui_do(&self.0, |ui| ui.global::<Shell>().set_repo_removing_all(false));
                    }
                }
                let _guard = RemoveAllGuard(w2.clone());

                let result = {
                    let _gate = ctx2.health_gate.write().await;
                    ctx2.engine.shutdown().await;
                    let ctx_b = ctx2.clone();
                    tokio::task::spawn_blocking(move || -> Result<(usize, usize), String> {
                        let mut removed_keys = Vec::with_capacity(todo.len());
                        let mut failed = 0usize;
                        for (key, file) in todo {
                            match ctx_b.pm.delete_file(&file) {
                                Ok(()) => removed_keys.push(key),
                                Err(er) => {
                                    tracing::warn!(key = %key, error = %er, "remove-all delete file failed");
                                    failed += 1;
                                }
                            }
                        }
                        let removed = ctx_b
                            .db
                            .delete_installed_batch(&removed_keys)
                            .map_err(|er| er.to_string())?;
                        {
                            let mut s = ctx_b.health();
                            let mut changed = false;
                            for k in &removed_keys {
                                if s.reports.remove(k).is_some() {
                                    changed = true;
                                }
                            }
                            if changed {
                                let _ = health::save_store(&app_data_dir(), &s);
                            }
                        }
                        plugin_settings::sync(&ctx_b);
                        Ok((removed, failed))
                    })
                    .await
                    .map_err(|er| er.to_string())
                    .and_then(|r| r)
                };

                ctx2.invalidate_providers();
                let ctx3 = ctx2.clone();
                let w3 = w2.clone();
                ui_do(&w2, move |ui| {
                    let sh = ui.global::<Shell>();
                    refresh_plugins(&ctx3, ui);
                    refresh_open_picks(&ctx3, ui);
                    match result {
                        Ok((removed, failed)) => {
                            if removed > 0 {
                                let recs = sh.get_home_recs();
                                load_home(&ctx3, &w3, recs);
                            }
                            let msg = if failed == 0 {
                                format!("{removed} eklenti kaldırıldı.")
                            } else {
                                format!("{removed} eklenti kaldırıldı, {failed} kaldırılamadı.")
                            };
                            sh.set_plugin_msg(msg.into());
                        }
                        Err(er) => {
                            sh.set_plugin_msg(format!("Eklentiler kaldırılamadı: {er}").into());
                        }
                    }
                });
            });
        }
    });
    sh.on_plugins_export({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let (ctx2, w2) = (ctx.clone(), w.clone());
            crate::bridge::pick_async(
                || {
                    crate::bridge::dialog()
                        .add_filter("TurkoStream eklentileri", &["turkostream"])
                        .set_file_name("turkostream-eklentiler.turkostream")
                        .save_file()
                },
                move |path| {
                    if let Some(ui) = w2.upgrade() {
                        let sh = ui.global::<Shell>();
                        sh.set_share_busy(true);
                        sh.set_plugin_msg("Eklenti listesi dışa aktarılıyor…".into());
                    }
                    let (ctx3, w3) = (ctx2.clone(), w2.clone());
                    runtime().spawn_blocking(move || {
                        let res = (|| -> Result<(usize, usize), String> {
                            let repos = ctx3.db.get_repositories().map_err(|e| e.to_string())?;
                            let plugins = ctx3.db.installed_records().map_err(|e| e.to_string())?;
                            let export = plugin_share::build_export(&repos, &plugins);
                            let r_cnt = export.repos.len();
                            let p_cnt = export.plugins.len();
                            let bytes = serde_json::to_vec_pretty(&export).map_err(|e| e.to_string())?;
                            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
                            Ok((r_cnt, p_cnt))
                        })();
                        ui_do(&w3, move |ui| {
                            let sh = ui.global::<Shell>();
                            sh.set_share_busy(false);
                            match res {
                                Ok((r_cnt, p_cnt)) => sh.set_plugin_msg(
                                    format!("{r_cnt} depo ve {p_cnt} eklenti dışa aktarıldı.").into(),
                                ),
                                Err(er) => sh.set_plugin_msg(format!("Dışa aktarılamadı: {er}").into()),
                            }
                        });
                    });
                },
            );
        }
    });
    sh.on_plugins_import({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let (ctx2, w2) = (ctx.clone(), w.clone());
            crate::bridge::pick_async(
                || {
                    crate::bridge::dialog()
                        .add_filter("TurkoStream eklentileri", &["turkostream"])
                        .pick_file()
                },
                move |path| {
                    if let Some(ui) = w2.upgrade() {
                        let sh = ui.global::<Shell>();
                        if sh.get_share_busy() {
                            return;
                        }
                        sh.set_share_busy(true);
                        sh.set_plugin_msg("Eklenti listesi okunuyor…".into());
                    }
                    let (ctx3, w3) = (ctx2.clone(), w2.clone());
                    runtime().spawn(async move {
                        struct ShareBusyGuard(Weak<MainWindow>);
                        impl Drop for ShareBusyGuard {
                            fn drop(&mut self) {
                                ui_do(&self.0, |ui| ui.global::<Shell>().set_share_busy(false));
                            }
                        }
                        let busy = ShareBusyGuard(w3.clone());

                        let parsed = tokio::task::spawn_blocking(move || -> Result<(plugin_share::ExportFile, usize), String> {
                            let meta = std::fs::metadata(&path).map_err(|e| format!("Dosya okunamadı: {e}"))?;
                            if meta.len() > plugin_share::MAX_IMPORT_BYTES as u64 {
                                return Err("Dosya 2 MB sınırını aşıyor.".into());
                            }
                            let bytes = std::fs::read(&path).map_err(|e| format!("Dosya okunamadı: {e}"))?;
                            plugin_share::parse_import_with_skipped(&bytes)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);

                        let (import_file, skipped) = match parsed {
                            Ok(v) => v,
                            Err(er) => {
                                ui_do(&w3, move |ui| {
                                    ui.global::<Shell>().set_plugin_msg(format!("İçeri aktarılamadı: {er}").into());
                                });
                                return;
                            }
                        };

                        let ctx_r = ctx3.clone();
                        let existing_repos_vec = tokio::task::spawn_blocking(move || {
                            ctx_r.db.get_repositories().unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        let mut existing_urls: HashSet<String> = HashSet::new();
                        for r in existing_repos_vec {
                            if let Some(clean) = plugin_share::sanitize_url(&r.url) {
                                existing_urls.insert(clean);
                            }
                            existing_urls.insert(r.url);
                        }

                        let mut repos_added = 0usize;
                        let mut repos_failed = 0usize;
                        let repo_total = import_file.repos.len();
                        for (idx, repo) in import_file.repos.iter().enumerate() {
                            if existing_urls.contains(&repo.url) {
                                continue;
                            }
                            let label = if repo.name.trim().is_empty() {
                                repo.url.clone()
                            } else {
                                repo.name.clone()
                            };
                            ui_do(&w3, move |ui| {
                                ui.global::<Shell>().set_plugin_msg(
                                    format!("İçeri aktarılıyor (depo {}/{repo_total}): {label}…", idx + 1).into(),
                                );
                            });
                            match ctx3.add_repo(&repo.url).await {
                                Ok(_) => {
                                    repos_added += 1;
                                    existing_urls.insert(repo.url.clone());
                                }
                                Err(er) => {
                                    tracing::warn!(error = %er, "import add_repo failed");
                                    repos_failed += 1;
                                }
                            }
                        }

                        let ctx_l = ctx3.clone();
                        let list = tokio::task::spawn_blocking(move || ctx_l.plugin_list())
                            .await
                            .unwrap_or_default();

                        let mut installed = 0usize;
                        // Switched on by this import: the ones to probe at the end.
                        let mut fresh: Vec<String> = Vec::new();
                        let mut toggled = false;
                        let mut already = 0usize;
                        let mut failed = 0usize;
                        let total = import_file.plugins.len();
                        for (idx, p) in import_file.plugins.iter().enumerate() {
                            let step = idx + 1;
                            let pname = p.name.clone();
                            ui_do(&w3, move |ui| {
                                ui.global::<Shell>().set_plugin_msg(
                                    format!("İçeri aktarılıyor {step}/{total}: {pname}…").into(),
                                );
                            });
                            let want_repo_id = identity::repo_id(&p.repo_url);
                            let want_key = identity::plugin_key(&want_repo_id, &p.internal_name);
                            let found = list.iter().find(|e| {
                                e.key == want_key
                                    || (e.repo_id == want_repo_id
                                        && e.m
                                            .internal_name
                                            .as_deref()
                                            .unwrap_or(&e.m.name)
                                            .eq_ignore_ascii_case(&p.internal_name))
                            });
                            let Some(entry) = found else {
                                failed += 1;
                                continue;
                            };
                            if let Some(inst) = &entry.inst {
                                if inst.rec.enabled != p.enabled {
                                    let db = ctx3.db.clone();
                                    let key = entry.key.clone();
                                    let on = p.enabled;
                                    if on { fresh.push(key.clone()); }
                                    toggled = true;
                                    let _ = tokio::task::spawn_blocking(move || db.set_installed_enabled(&key, on)).await;
                                    if !on {
                                        let _ = ctx3.engine.unload(&inst.path).await;
                                    }
                                }
                                already += 1;
                            } else {
                                match run_plugin_op(&ctx3, entry, PluginOp::Install).await {
                                    Ok(_) => {
                                        installed += 1;
                                        if p.enabled {
                                            fresh.push(entry.key.clone());
                                        } else {
                                            let db = ctx3.db.clone();
                                            let key = entry.key.clone();
                                            let _ = tokio::task::spawn_blocking(move || db.set_installed_enabled(&key, false)).await;
                                        }
                                    }
                                    Err(er) => {
                                        tracing::warn!(plugin = %p.name, error = %er, "import install failed");
                                        failed += 1;
                                    }
                                }
                            }
                        }

                        // Shared plugins are ready to use when the import says so.
                        if installed > 0 || repos_added > 0 || toggled {
                            ctx3.invalidate_providers();
                            settle_plugins(&ctx3, &w3, true).await;
                        }
                        let repo_part = if repos_added > 0 || repos_failed > 0 {
                            format!("{repos_added} depo eklendi, {repos_failed} depo başarısız; ")
                        } else {
                            String::new()
                        };
                        let summary = format!(
                            "İçeri aktarma tamamlandı: {repo_part}{installed} eklendi, {already} zaten kurulu, {failed} başarısız, {skipped} atlandı."
                        );
                        // The scan writes over the message line; the toast keeps the outcome.
                        toast(&w3, summary.clone());
                        ui_do(&w3, move |ui| ui.global::<Shell>().set_plugin_msg(summary.into()));
                        drop(busy);
                        if !fresh.is_empty() {
                            health_scan(&ctx3, &w3, fresh).await;
                        }
                    });
                },
            );
        }
    });
    sh.on_health_scan({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            let Some(ui) = w.upgrade() else { return };
            if ctx.health_running.load(Ordering::SeqCst) {
                ui.global::<Shell>().set_plugin_msg("Sağlık taraması zaten sürüyor.".into());
                return;
            }
            // The open repository's installed plugins; from the repo list, all of them.
            let open = ui.global::<Shell>().get_plugin_repo().to_string();
            let keys: Vec<String> = ctx.st().plugins.iter().filter(|e| e.inst.is_some() && (open.is_empty() || e.repo_id == open)).map(|e| e.key.clone()).collect();
            let (ctx, w) = (ctx.clone(), w.clone());
            runtime().spawn(async move { health_scan(&ctx, &w, keys).await });
        }
    });
    for (cb, op) in [(0, PluginOp::Install), (1, PluginOp::Uninstall), (2, PluginOp::Update)] {
        let (ctx, w) = (ctx.clone(), w.clone());
        let f = move |i: i32| {
            if let Some(ui) = w.upgrade() {
                plugin_op(&ctx, &ui, i, op);
            }
        };
        match cb {
            0 => sh.on_install(f),
            1 => sh.on_uninstall(f),
            _ => sh.on_update(f),
        }
    }
    sh.on_set_plugin_filter({
        let (ctx, w) = (ctx.clone(), w.clone());
        move |f| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_plugin_filter(f);
                filter_plugins(&ctx, &ui);
            }
        }
    });
    sh.on_set_lib_tab({
        let w = w.clone();
        move |t| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Shell>().set_lib_tab(t);
            }
        }
    });
    sh.on_remove_history({
        let (ctx, history) = (ctx.clone(), history.clone());
        move |key| {
            if let Some(it) = ctx.item(key) { let _ = history.send(History::RemoveWatched(Some(it.url))); }
        }
    });
    sh.on_set_theme({
        let (w, app) = (w.clone(), app_state.clone());
        move |m| {
            if let Some(ui) = w.upgrade() {
                ui.global::<Ts>().set_mode(m.clone());
                sync_glass_env(&ui);
            }
            let _ = app.with(|s, _| s.theme_mode = m.to_string());
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_set_flag({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |name, v| {
            let Some(ui) = w.upgrade() else { return };
            let sh = ui.global::<Shell>();
            let ts = ui.global::<Ts>();
            let _ = app.with(|s, _| match name.as_str() {
                "reduce-motion" => s.reduce_motion = v,
                "low-effects" => s.low_effects = v,
                "auto-next" => s.auto_next = v,
                "seek-thumbs" => s.seek_thumbs = v,
                "update-auto" => s.update_check = v,
                "credits-card" => s.credits_card = v,
                "home-recs" => s.home_recs = v,
                _ => {}
            });
            if name == "discord-rpc" { crate::bridge::now_playing::set_discord(&ui, v); }
            match name.as_str() {
                "reduce-motion" => {
                    ts.set_reduce_motion(v);
                    sync_glass_env(&ui);
                }
                "low-effects" => {
                    ts.set_low_effects(v);
                    sync_glass_env(&ui);
                }
                "auto-next" => sh.set_auto_next(v),
                "seek-thumbs" => sh.set_seek_thumbs(v),
                "update-auto" => sh.set_update_auto(v),
                "credits-card" => {
                    sh.set_credits_card(v);
                    if !v {
                        sh.set_autonext_show(false);
                    }
                }
                "home-recs" => {
                    sh.set_home_recs(v);
                    load_home(&ctx, &w, v);
                }
                _ => {}
            }
            crate::bridge::persist::save_debounced(&app);
        }
    });
    sh.on_clear_history(move || { let _ = history.send(History::RemoveWatched(None)); });
    sh.on_clear_cache({
        let w = w.clone();
        move || {
            let w = w.clone();
            runtime().spawn_blocking(move || {
                images::clear_disk_cache();
                refresh_cache_size(&w);
                toast(&w, "Görsel önbelleği temizlendi");
            });
        }
    });
    sh.on_cancel_prep({
        let (ctx, w) = (ctx.clone(), w.clone());
        move || {
            PREP_GEN.fetch_add(1, Ordering::SeqCst);
            ep_switch_done();
            ctx.st().resolving = false;
            if let Some(task) = ctx.st().play_task.take() { task.abort(); }
            ctx.st().warm = None;
            dub_next::stop();
            if let Some(ui) = w.upgrade() {
                let sh = ui.global::<Shell>();
                sh.set_p_prep(false);
                sh.set_d_resolving(false);
                sh.set_d_status(SharedString::new());
                if party::here(&ctx) { party::left(&ctx, &ui); }
                crate::bridge::party::closed(&ui);
            }
        }
    });
    sh.on_player_back({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                player_back(&ctx, &ui, &mpv, &app);
            }
        }
    });
    sh.on_next_episode({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                step_episode(&ctx, &ui, &mpv, &app, 1);
            }
        }
    });
    sh.on_prev_episode({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                step_episode(&ctx, &ui, &mpv, &app, -1);
            }
        }
    });
    sh.on_seek_offer_accept({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move || {
            if let Some(ui) = w.upgrade() {
                accept_seek_offer(&ctx, &ui, &mpv, &app);
            }
        }
    });
    sh.on_pick_source({
        let (ctx, w, mpv, app) = (ctx.clone(), w.clone(), mpv_state.clone(), app_state.clone());
        move |i| {
            if let Some(ui) = w.upgrade() {
                let i = i.max(0) as usize;
                // Only a real switch takes the position (an unconsumed resume included).
                if ctx.st().playing.as_ref().is_some_and(|p| i < p.links.len() && i != p.current) {
                    let at = failover_pos(&ui);
                    pick_source(&ctx, &ui, &mpv, &app, i, at, PickBy::User);
                }
            }
        }
    });
    sh.on_label_source({
        let (ctx, w, app) = (ctx.clone(), w.clone(), app_state.clone());
        move |i| {
            if let Some(ui) = w.upgrade() {
                label_source(&ctx, &ui, &app, i.max(0) as usize);
            }
        }
    });

    if let Some(spec) = crate::brand::env("TURKOSTREAM_DEMO", &["KASMAYANSTREAM_DEMO"]).and_then(|v| v.into_string().ok()) {
        demo(ui.as_weak(), mpv_state.clone(), spec);
    }
    if let Some(spec) = crate::brand::env("TURKOSTREAM_SNAPSHOT", &["KASMAYANSTREAM_SNAPSHOT"]).and_then(|v| v.into_string().ok()) {
        snapshots(ui.as_weak(), &spec);
    }
}

/// Developer hook: `TURKOSTREAM_SNAPSHOT="dir|s1,s2:page,..."` writes the
/// window's own rendering to `dir/shot_<s>.png` at each second mark (`s:page`
/// switches to that shell page, `s:ctx` opens the player menu), for checking UI changes without
/// capturing the screen.
fn snapshots(w: Weak<MainWindow>, spec: &str) {
    let Some((dir, marks)) = spec.split_once('|') else { return };
    for m in marks.split(',') {
        let (t, page) = m.split_once(':').map_or((m, None), |(t, p)| (t, Some(p.trim().to_string())));
        let Ok(t) = t.trim().parse::<u64>() else { continue };
        let (w, path) = (w.clone(), std::path::Path::new(dir).join(format!("shot_{t}.png")));
        slint::Timer::single_shot(Duration::from_secs(t), move || {
            let Some(ui) = w.upgrade() else { return };
            if let Some(p) = page {
                // `ctx` opens the player's context menu instead of a page.
                if p == "ctx" {
                    ui.invoke_request_context_menu(320.0, 160.0);
                } else if let Some(provider) = p.strip_prefix("card=") {
                    let sh = ui.global::<Shell>();
                    let query = sh.get_query().to_lowercase();
                    if let Some(card) = sh.get_results().iter().find(|c| c.provider.eq_ignore_ascii_case(provider)
                        && c.title.to_lowercase().contains(&query)) {
                        sh.invoke_open_card(card.key);
                    }
                } else if let Some(panel) = p.strip_prefix("panel=") {
                    if ui.get_has_file() && matches!(panel, "" | "audio" | "sub" | "vision" | "sources" | "episodes" | "speed") {
                        ui.set_controls_visible(true);
                        ui.set_active_panel(panel.into());
                        if !panel.is_empty() { ui.invoke_panel_opened(panel.into()); }
                    }
                } else if p == "hover" && ui.get_has_file() {
                    // Deliver a pointer move to Slint only, not a seek or a video capture.
                    let win = ui.window();
                    let size = win.size().to_logical(win.scale_factor());
                    win.dispatch_event(slint::platform::WindowEvent::PointerMoved {
                        position: slint::LogicalPosition::new(size.width * 0.4, size.height - 89.0),
                    });
                } else if let Some(q) = p.strip_prefix("query=") {
                    // Replay successive edits through the normal debounce and cancellation path.
                    let sh = ui.global::<Shell>();
                    sh.set_page("search".into());
                    sh.set_query(q.into());
                    sh.invoke_live_query(q.into());
                } else if let Some(r) = p.strip_prefix("repo=") {
                    // `repo=<url>` opens that repository's plugin list.
                    ui.global::<Shell>().set_page("plugins".into());
                    ui.global::<Shell>().invoke_open_repo(identity::repo_id(r).into());
                } else if let Some(text) = p.strip_prefix("typed=") {
                    ui.global::<Shell>().set_addon_input(text.into());
                } else if let Some((kind, at)) = p.split_once('@') {
                    // `press@x/y`, `move@x/y`, `release@x/y`: the pointer, in logical pixels.
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let Some((x, y)) = at.split_once('/').and_then(|(x, y)| Some((x.parse().ok()?, y.parse().ok()?))) else { return };
                    let (position, button) = (slint::LogicalPosition::new(x, y), PointerEventButton::Left);
                    ui.window().dispatch_event(match kind {
                        "press" => WindowEvent::PointerPressed { position, button },
                        "release" => WindowEvent::PointerReleased { position, button },
                        _ => WindowEvent::PointerMoved { position },
                    });
                } else if let Some(address) = p.strip_prefix("addon=") {
                    ui.global::<Shell>().invoke_addon_add(address.into());
                } else if p == "stremio" {
                    ui.global::<Shell>().set_page("plugins".into());
                    ui.global::<Shell>().set_plugin_kind(1);
                } else if p == "play" {
                    ui.global::<Shell>().invoke_play_episode(0);
                } else if p == "fusion" {
                    ui.global::<Shell>().invoke_fu_find();
                } else {
                    ui.global::<Shell>().set_page(p.into());
                }
                return;
            }
            if ui.get_has_file() {
                tracing::info!(idle = ui.get_overlay_idle(), thumb = ui.get_thumb_ok(),
                    skip = ui.global::<Shell>().get_sk_show(), "snapshot: Slint overlay only");
            }
            match ui.window().take_snapshot() {
                Ok(buf) => match image::save_buffer(&path, buf.as_bytes(), buf.width(), buf.height(), image::ExtendedColorType::Rgba8) {
                    Ok(()) => tracing::info!(path = %path.display(), "snapshot saved"),
                    Err(e) => tracing::warn!("snapshot save: {e}"),
                },
                Err(e) => tracing::warn!("snapshot: {e}"),
            }
        });
    }
}

/// Developer hook: `TURKOSTREAM_DEMO="repoUrl|pluginName|query|episodeIdx[|season]"`
/// drives the real shell callbacks (same path as clicks) and logs each step and
/// mpv's state to `TURKOSTREAM_DEMO_LOG`.
fn demo(w: Weak<MainWindow>, mpv: Arc<MpvState>, spec: String) {
    use std::io::Write;
    let log_path = crate::brand::env("TURKOSTREAM_DEMO_LOG", &["KASMAYANSTREAM_DEMO_LOG"]).and_then(|v| v.into_string().ok()).unwrap_or_else(|| "demo.log".into());
    std::thread::spawn(move || {
        let Ok(mut log) = std::fs::File::create(&log_path) else { return };
        let mut say = move |m: String| {
            let _ = writeln!(log, "{m}");
            let _ = log.flush();
        };
        let parts: Vec<String> = spec.split('|').map(str::to_string).collect();
        if parts.len() < 3 {
            say("bad TURKOSTREAM_DEMO".into());
            return;
        }
        let ep: i32 = parts.get(3).and_then(|e| e.parse().ok()).unwrap_or(0);
        let get = |f: Box<dyn FnOnce(&MainWindow) -> String + Send>| -> String {
            let (tx, rx) = std::sync::mpsc::channel();
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let _ = tx.send(w.upgrade().map(|u| f(&u)).unwrap_or_default());
            });
            match rx.recv_timeout(Duration::from_secs(20)) {
                Ok(v) => v,
                Err(_) => {
                    let held = CTX.get().is_some_and(|c| c.st.try_lock().is_err());
                    eprintln!("DEMO: UI blocked; state lock held: {held}");
                    format!("<UI blocked; state lock held: {held}>")
                }
            }
        };
        let run = |f: Box<dyn FnOnce(&MainWindow) + Send>| {
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(u) = w.upgrade() {
                    f(&u);
                }
            });
        };
        let wait_until = |say: &mut dyn FnMut(String), step: &str, cond: &dyn Fn() -> bool, max: u64| {
            let t = std::time::Instant::now();
            std::thread::sleep(Duration::from_millis(400));
            while !cond() && t.elapsed().as_secs() < max {
                std::thread::sleep(Duration::from_millis(200));
            }
            say(format!("[{step}] {:.2}s", t.elapsed().as_secs_f32()));
        };
        std::thread::sleep(Duration::from_secs(3));
        say(format!("home-state at start: {}", get(Box::new(|u| u.global::<Shell>().get_home_state().to_string()))));
        // An empty repo URL uses the plugins already installed in the profile.
        if !parts[0].is_empty() {
            let repo = parts[0].clone();
            run(Box::new(move |u| u.global::<Shell>().invoke_add_repo(repo.into())));
            wait_until(&mut say, "add-repo", &|| get(Box::new(|u| u.global::<Shell>().get_repo_busy().to_string())) == "false", 60);
            say(format!("plugin-msg: {}", get(Box::new(|u| u.global::<Shell>().get_plugin_msg().to_string()))));
            // Plugins are listed per repository: open the one just added.
            let rid = identity::repo_id(&parts[0]);
            run(Box::new(move |u| u.global::<Shell>().invoke_open_repo(rid.into())));
            std::thread::sleep(Duration::from_millis(800));
            let name = parts[1].clone();
            let idx: i32 = get(Box::new(move |u| {
                let m = u.global::<Shell>().get_plugins();
                m.iter().find(|p| p.name.as_str().eq_ignore_ascii_case(&name)).map_or(-1, |p| if p.status == "available" { p.idx } else { -2 - p.idx }).to_string()
            }))
            .parse()
            .unwrap_or(-1);
            say(format!("plugin index: {idx}"));
            if idx == -1 {
                say("plugin not in list".into());
                return;
            }
            if idx >= 0 {
                run(Box::new(move |u| u.global::<Shell>().invoke_install(idx)));
                let n = parts[1].clone();
                wait_until(
                    &mut say,
                    "install",
                    &|| {
                        let n = n.clone();
                        get(Box::new(move |u| u.global::<Shell>().get_plugins().iter().any(|p| p.name.as_str().eq_ignore_ascii_case(&n) && p.status != "available" && !p.busy).to_string())) == "true"
                    },
                    120,
                );
            }
        }
        let q = parts[2].clone();
        run(Box::new(move |u| {
            // The scripted title may live on a provider the user filtered out.
            if let Some(ctx) = CTX.get() {
                let mut st = ctx.st();
                st.search_off.clear();
                st.search_source = 0;
            }
            let sh = u.global::<Shell>();
            sh.set_page("search".into());
            sh.set_query(q.clone().into());
            sh.invoke_search(q.into());
        }));
        // State 2 can come before the slowest provider; the pick below needs them all.
        wait_until(&mut say, "search", &|| get(Box::new(|u| {
            let sh = u.global::<Shell>();
            (sh.get_search_state() == 2 && sh.get_answered() as usize == sh.get_chips().row_count()).to_string()
        })) == "true", 120);
        say(format!("search: {} | first: {}", get(Box::new(|u| u.global::<Shell>().get_search_msg().to_string())), get(Box::new(|u| u.global::<Shell>().get_results().row_data(0).map(|c| format!("{} [{}] {} / {}", c.title, c.meta, c.provider, c.repo)).unwrap_or_default()))));
        // Strict: the first result whose title contains the query and, when `TURKOSTREAM_DEMO_PROVIDER`
        // is set, whose provider key (`Name @repoid`, `Item.provider`) or display name equals it exactly.
        // No match → nothing is opened (never falls back to another title/provider).
        let qn = parts[2].to_lowercase();
        let want = crate::brand::env("TURKOSTREAM_DEMO_PROVIDER", &["KASMAYANSTREAM_DEMO_PROVIDER"]).and_then(|v| v.into_string().ok()).map(|v| v.to_lowercase());
        let key: i32 = get(Box::new(move |u| {
            let r = u.global::<Shell>().get_results();
            let hit = r.iter().find(|c| {
                c.title.to_lowercase().contains(&qn)
                    && want.as_ref().is_none_or(|w| {
                        let k = CTX.get().and_then(|x| x.item(c.key)).map(|i| i.provider).unwrap_or_default();
                        k.to_lowercase() == *w || identity::provider_display(&k).to_lowercase() == *w
                    })
            });
            hit.map_or(-1, |c| c.key).to_string()
        }))
        .parse()
        .unwrap_or(-1);
        if key < 0 {
            say("no results: no result matches the requested title/provider; nothing opened".into());
            return;
        }
        say(format!("open key {key}: {:?}", CTX.get().and_then(|c| c.item(key)).map(|i| (i.title, "", i.provider))));
        run(Box::new(move |u| u.global::<Shell>().invoke_open_card(key)));
        wait_until(&mut say, "detail", &|| get(Box::new(|u| u.global::<Shell>().get_d_loading().to_string())) == "false", 90);
        say(get(Box::new(|u| {
            let sh = u.global::<Shell>();
            format!(
                "detail: {} | meta={} | series={} seasons={} episodes={} | provider={} plugin={} repo={} | play={} | err={}",
                sh.get_d_title(),
                sh.get_d_meta(),
                sh.get_d_series(),
                sh.get_d_seasons().row_count(),
                sh.get_d_episodes().row_count(),
                sh.get_d_provider(),
                sh.get_d_plugin(),
                sh.get_d_repo(),
                sh.get_d_play_label(),
                sh.get_d_error()
            )
        })));
        if let Some(sn) = parts.get(4).and_then(|e| e.parse::<i32>().ok()) {
            run(Box::new(move |u| u.global::<Shell>().invoke_pick_season(sn)));
            std::thread::sleep(Duration::from_millis(400));
        }
        // Verify the requested season/episode exist and are the ones picked, before anything plays.
        let (n_seasons, n_eps): (usize, usize) = {
            let v = get(Box::new(|u| format!("{} {}", u.global::<Shell>().get_d_seasons().row_count(), u.global::<Shell>().get_d_episodes().row_count())));
            let mut it = v.split(' ').filter_map(|x| x.parse().ok());
            (it.next().unwrap_or(0), it.next().unwrap_or(0))
        };
        if parts.get(4).and_then(|e| e.parse::<usize>().ok()).is_some_and(|sn| sn >= n_seasons.max(1)) || ep as usize >= n_eps {
            say(format!("no match: season/episode index out of range (seasons={n_seasons} episodes={n_eps}); nothing played"));
            return;
        }
        let picked = get(Box::new(move |u| {
            let sh = u.global::<Shell>();
            let seasons = sh.get_d_seasons();
            let label = seasons.row_data(sh.get_d_season().max(0) as usize).map(|x| x.label.to_string()).unwrap_or_default();
            let num = sh.get_d_episodes().row_data(ep.max(0) as usize).map_or("-1".to_string(), |e| e.num.to_string());
            format!("season=\"{label}\" ep-num={num}")
        }));
        say(format!("picked: {picked}"));
        if let Some(want) = crate::brand::env("TURKOSTREAM_DEMO_EPNUM", &["KASMAYANSTREAM_DEMO_EPNUM"]).and_then(|v| v.into_string().ok()) {
            if !picked.ends_with(&format!("ep-num={want}")) {
                say(format!("no match: requested episode number {want}; nothing played"));
                return;
            }
        }
        let ep_idx: i32 = get(Box::new(move |u| u.global::<Shell>().get_d_episodes().row_data(ep.max(0) as usize).map_or(0, |e| e.idx).to_string())).parse().unwrap_or(0);
        run(Box::new(move |u| u.global::<Shell>().invoke_play_episode(ep_idx)));
        wait_until(&mut say, "resolve", &|| get(Box::new(|u| u.global::<Shell>().get_d_resolving().to_string())) == "false", 90);
        say(format!("status: {} | sources={}", get(Box::new(|u| u.global::<Shell>().get_d_status().to_string())), get(Box::new(|u| u.global::<Shell>().get_sources().row_count().to_string()))));
        let episodes_state = || {
            get(Box::new(|u| {
                let sh = u.global::<Shell>();
                let seasons: Vec<String> = sh.get_d_seasons().iter().map(|s| format!("{}({}/{})", s.label, s.watched, s.count)).collect();
                format!(
                    "now={} | prev={} next={} next-label={} | season#{} of [{}] | info={} | warn={} | list={}",
                    sh.get_p_sub(),
                    sh.get_p_has_prev(),
                    sh.get_p_has_next(),
                    sh.get_p_next_label(),
                    sh.get_d_season(),
                    seasons.join(", "),
                    sh.get_d_season_info(),
                    sh.get_d_season_warn(),
                    sh.get_d_episodes().iter().map(|e| e.num.to_string()).collect::<Vec<_>>().join(",")
                )
            }))
        };
        say(episodes_state());
        // Walk forward N episodes (TURKOSTREAM_DEMO_NEXT) to check season
        // boundaries and the finale stop.
        let steps: u32 = crate::brand::env("TURKOSTREAM_DEMO_NEXT", &["KASMAYANSTREAM_DEMO_NEXT"]).and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
        for _ in 0..steps {
            run(Box::new(|u| u.global::<Shell>().invoke_next_episode()));
            wait_until(&mut say, "next", &|| get(Box::new(|u| u.global::<Shell>().get_d_resolving().to_string())) == "false", 60);
            std::thread::sleep(Duration::from_millis(600));
            say(episodes_state());
        }
        // How long to keep playing before reporting and backing out
        // (`TURKOSTREAM_DEMO_HOLD` seconds, default 10).
        let hold: u64 = crate::brand::env("TURKOSTREAM_DEMO_HOLD", &["KASMAYANSTREAM_DEMO_HOLD"]).and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(10);
        // Source list (names only) and an optional pick (`TURKOSTREAM_DEMO_SRC` =
        // case-insensitive substring of the source name or detail), then every
        // 5 s a state line, and an optional forward seek of `TURKOSTREAM_DEMO_SEEK`
        // seconds at half the hold.
        let list = get(Box::new(|u| u.global::<Shell>().get_sources().iter().map(|s| format!("{}:{} | {} | {}{}", s.idx, s.name, s.detail, s.quality, if s.current { " *" } else { "" })).collect::<Vec<_>>().join("\n    ")));
        say(format!("source list:\n    {list}"));
        if let Some(pat) = crate::brand::env("TURKOSTREAM_DEMO_SRC", &["KASMAYANSTREAM_DEMO_SRC"]).and_then(|v| v.into_string().ok()).map(|v| v.to_lowercase()) {
            let pat2 = pat.clone();
            let qual = crate::brand::env("TURKOSTREAM_DEMO_QUALITY", &["KASMAYANSTREAM_DEMO_QUALITY"]).and_then(|v| v.into_string().ok()).map(|v| v.to_lowercase());
            let idx: i32 = get(Box::new(move |u| u.global::<Shell>().get_sources().iter().find(|s| format!("{} {}", s.name, s.detail).to_lowercase().contains(&pat2) && qual.as_ref().is_none_or(|q| s.quality.to_lowercase().contains(q))).map_or(-1, |s| s.idx).to_string())).parse().unwrap_or(-1);
            say(format!("pick source '{pat}' -> {idx}"));
            if idx < 0 {
                // The default source already started after resolve: stop it, it is not what was asked for.
                run(Box::new(|u| u.global::<Shell>().invoke_player_back()));
                std::thread::sleep(Duration::from_secs(1));
                say("no match: requested source/quality not in the list; default source stopped, not evaluated".into());
                return;
            }
            if idx >= 0 {
                run(Box::new(move |u| u.global::<Shell>().invoke_pick_source(idx)));
                wait_until(&mut say, "pick", &|| get(Box::new(|u| u.global::<Shell>().get_p_loading().to_string())) == "false", 60);
            }
        }
        let seek: f64 = crate::brand::env("TURKOSTREAM_DEMO_SEEK", &["KASMAYANSTREAM_DEMO_SEEK"]).and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let state_line = |m: &crate::mpv::player::MpvPlayer| {
            let g = |p: &str| m.get_property_string(p).unwrap_or_else(|_| "-".into());
            format!(
                "t+ host={} pts={} paused-for-cache={} cache-duration={} cache-speed={} idle={} fw-bytes={} dropped={} dec-dropped={} seekable={} eof={} avsync={} clock={} vf-fps={} audio-pts={} audio-delay={}",
                m.get_property_string("path").ok().filter(|p| p.contains("://")).map_or_else(|| "local".to_owned(), |p| crate::services::stream_caps::host_of(&p)),
                g("time-pos"),
                g("paused-for-cache"),
                g("demuxer-cache-duration"),
                g("cache-speed"),
                g("demuxer-cache-idle"),
                cache_fw_bytes(m),
                g("frame-drop-count"),
                g("decoder-frame-drop-count"),
                g("seekable"),
                g("eof-reached"),
                g("avsync"),
                g("video-sync"),
                g("estimated-vf-fps"),
                g("audio-pts"),
                g("audio-delay"),
            )
        };
        // Test-only Fusion trigger (`TURKOSTREAM_DEMO_FUSION` = seconds to observe after the
        // trigger; `TURKOSTREAM_DEMO_FUSION_NEXT=1` repeats it on the next episode). Unset: no-op.
        let fusion_hold: u64 = crate::brand::env("TURKOSTREAM_DEMO_FUSION", &["KASMAYANSTREAM_DEMO_FUSION"]).and_then(|v| v.into_string().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
        let fusion_next = fusion_hold > 0 && crate::brand::env("TURKOSTREAM_DEMO_FUSION_NEXT", &["KASMAYANSTREAM_DEMO_FUSION_NEXT"]).is_some_and(|v| v == "1");
        let hold = if fusion_hold > 0 { fusion_hold } else { hold };
        let rounds = if fusion_next && crate::brand::env("TURKOSTREAM_DEMO_FUSION_THREE", &["KASMAYANSTREAM_DEMO_FUSION_THREE"]).is_some_and(|s| s == "1") {
            3
        } else if fusion_next { 2 } else { 1 };
        for round in 0..rounds {
        if round > 0 {
            run(Box::new(|u| u.global::<Shell>().invoke_next_episode()));
            wait_until(&mut say, "next", &|| get(Box::new(|u| u.global::<Shell>().get_d_resolving().to_string())) == "false", 90);
            std::thread::sleep(Duration::from_millis(600));
            say(episodes_state());
        }
        let pause_for = std::env::var("TURKOSTREAM_DEMO_FUSION_PAUSE")
            .ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0).min(fusion_hold);
        let mut demo_paused = false;
        if fusion_hold > 0 {
            let playing = || mpv.get().ok().and_then(|m| m.get::<f64>("time-pos").ok()).is_some_and(|t| t >= 5.0);
            wait_until(&mut say, "play-5s", &playing, 120);
            // A resumed file is past 5 s before its FILE_LOADED setup has run.
            std::thread::sleep(Duration::from_millis(1500));
            if playing() {
                if pause_for > 0 {
                    demo_paused = mpv.get().is_ok_and(|m| m.set("pause", true).is_ok());
                }
                say(format!("fusion-trigger round={round}: {}", episodes_state()));
                run(Box::new(|u| {
                    if !u.global::<Shell>().get_fu_active() && !crate::bridge::fusion::analysing() {
                        u.global::<Shell>().invoke_fu_find();
                    }
                }));
            } else {
                say(format!("fusion-trigger round={round}: NOT sent (playback never reached 5 s)"));
                break;
            }
        }
        let began = std::time::Instant::now();
        let mut seeked = seek == 0.0;
        let mut near_end = rounds == 3 && round < 2;
        while began.elapsed().as_secs() < hold {
            std::thread::sleep(Duration::from_secs(5));
            if let Ok(m) = mpv.get() {
                say(format!("[{:>3}s] {}", began.elapsed().as_secs(), state_line(m)));
                if demo_paused && began.elapsed().as_secs() >= pause_for {
                    m.set("pause", false).log_err("demo resume");
                    demo_paused = false;
                }
                // In the opt-in three-episode demo let the normal progress
                // timer trigger preparation, only on a seekable source.
                if near_end && began.elapsed().as_secs() >= 30 && m.get::<bool>("seekable").unwrap_or(false)
                    && m.get_num::<f64>("duration", 0.0) > 600.0
                    && get(Box::new(|u| u.global::<Shell>().get_fu_active().to_string())) == "true" {
                    near_end = false;
                    say("episode demo: seek near end".into());
                    m.command(&["seek", &(m.get_num::<f64>("duration", 0.0) - 155.0).to_string(), "absolute"]).log_err("demo near end");
                }
                if !seeked && began.elapsed().as_secs() >= hold / 2 {
                    seeked = true;
                    say(format!("seek +{seek} s"));
                    m.command(&["seek", &seek.to_string(), "relative"]).log_err("demo seek");
                }
            }
        }
        }
        if let Ok(m) = mpv.get() {
            for p in ["media-title", "hwdec-current", "video-codec", "video-params/w", "video-params/h", "audio-codec-name", "track-list/count", "time-pos", "estimated-vf-fps", "frame-drop-count", "decoder-frame-drop-count"] {
                say(format!("mpv {p} = {}", m.get_property_string(p).unwrap_or_else(|e| format!("<{e}>"))));
            }
        }
        run(Box::new(|u| u.global::<Shell>().invoke_player_back()));
        std::thread::sleep(Duration::from_secs(1));
        say(format!("after back: has-file={} page={} continue={}", get(Box::new(|u| u.get_has_file().to_string())), get(Box::new(|u| u.global::<Shell>().get_page().to_string())), get(Box::new(|u| u.global::<Shell>().get_continue_items().row_count().to_string()))));
        say("DONE".into());
    });
}

#[cfg(test)]
mod reveal_tests {
    use super::{art_wait, reveal_within, ART_WAIT};
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    /// Runs art of the given length and returns the order of events with the
    /// time the page was revealed at.
    fn run(cap: Duration, art: Duration) -> (Vec<&'static str>, Duration) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let log = RefCell::new(Vec::new());
        let start = Instant::now();
        let shown = RefCell::new(Duration::ZERO);
        rt.block_on(reveal_within(cap, async {
            if !art.is_zero() { tokio::time::sleep(art).await; }
            log.borrow_mut().push("art");
        }, || {
            log.borrow_mut().push("shown");
            *shown.borrow_mut() = start.elapsed();
        }));
        (log.into_inner(), shown.into_inner())
    }

    #[test]
    fn the_page_opens_with_its_art_when_the_art_is_quick() {
        let (order, at) = run(Duration::from_secs(5), Duration::from_millis(20));
        assert_eq!(order, ["art", "shown"]);
        assert!(at < Duration::from_secs(2), "{at:?}");
    }

    #[test]
    fn slow_art_holds_the_page_only_up_to_the_limit_and_still_arrives() {
        let (order, at) = run(Duration::from_millis(40), Duration::from_millis(400));
        assert_eq!(order, ["shown", "art"]);
        assert!(at >= Duration::from_millis(40) && at < Duration::from_millis(400), "{at:?}");
    }

    #[test]
    fn a_banner_from_the_hero_or_a_direct_play_never_waits() {
        assert_eq!(art_wait(false, false), ART_WAIT);
        assert_eq!(ART_WAIT, Duration::from_millis(800));
        for (hero, autoplay) in [(true, false), (false, true), (true, true)] {
            assert_eq!(art_wait(hero, autoplay), Duration::ZERO);
        }
        let (order, _) = run(Duration::ZERO, Duration::from_millis(30));
        assert_eq!(order, ["shown", "art"]);
    }
}

#[cfg(test)]
mod pick_tests {
    use super::{edited_choice, toggle_key, Prov};
    use std::path::PathBuf;

    fn prov(name: &str, has_main: bool) -> Prov {
        Prov { name: name.into(), engine: name.into(), path: PathBuf::new(), plugin: String::new(), repo: String::new(), lang: String::new(), types: vec![], has_main, sections: vec![] }
    }
    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn suffixed_key_can_be_unticked() {
        // Picker rows send the key ("Dizi @abcd1234"), not the display name.
        let all = vec![prov("Dizi", true), prov("Dizi @abcd1234", true), prov("Film", true)];
        let sel = Some(v(&["Dizi @abcd1234", "Film"]));
        let (before, after) = edited_choice(&all, &sel, |c| toggle_key(c, "Dizi @abcd1234"));
        assert_eq!(before, v(&["Dizi @abcd1234", "Film"]));
        assert_eq!(after, v(&["Film"]));
    }

    #[test]
    fn sequential_toggles_accumulate_and_keep_order() {
        let all = vec![prov("A", true), prov("B", true), prov("C", true)];
        let (_, s1) = edited_choice(&all, &Some(v(&["A"])), |c| toggle_key(c, "C"));
        let (_, s2) = edited_choice(&all, &Some(s1), |c| toggle_key(c, "B"));
        assert_eq!(s2, v(&["A", "B", "C"]));
    }

    #[test]
    fn removed_plugin_drops_out_and_duplicates_collapse() {
        let all = vec![prov("A", true), prov("B", true)];
        let sel = Some(v(&["A", "A", "Gone"]));
        let (_, after) = edited_choice(&all, &sel, |c| toggle_key(c, "B"));
        assert_eq!(after, v(&["A", "B"]));
        let (_, none) = edited_choice(&all, &sel, |c| toggle_key(c, "A"));
        assert!(none.is_empty());
    }
}

#[cfg(test)]
mod provider_list_tests {
    use super::{build_provs, effective_home, pick_items};
    use crate::catalog::database::InstalledRecord;
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;

    fn rec(name: &str) -> (InstalledRecord, PathBuf) {
        let r = InstalledRecord { key: format!("r:{name}"), name: name.into(), repo_url: "u".into(), repo_id: "abcd1234ef".into(), enabled: true, ..Default::default() };
        (r, PathBuf::from(format!("{name}.cs3")))
    }
    fn info(provs: &[(&str, bool)]) -> Option<Value> {
        Some(json!({ "providers": provs.iter().map(|(n, m)| json!({ "name": n, "hasMainPage": m })).collect::<Vec<_>>() }))
    }
    fn names(v: &[super::Prov]) -> Vec<&str> {
        v.iter().map(|p| p.name.as_str()).collect()
    }

    /// Start: a plugin still loading is left out, the others are listed at
    /// once (one slow plugin no longer empties the list).
    #[test]
    fn startup_lists_loaded_plugins_without_waiting_for_slow_one() {
        let active = vec![rec("A"), rec("Slow"), rec("B")];
        let mut infos = HashMap::new();
        infos.insert(active[0].1.clone(), info(&[("A", true)]));
        infos.insert(active[2].1.clone(), info(&[("B", false)]));
        let (out, _) = build_provs(&active, &infos, |_| String::new(), &mut HashSet::new());
        assert_eq!(names(&out), ["A", "B"]);
        // The picker shows both, even with nothing chosen; only `A` has a home page.
        let (rows, count, total) = pick_items(&out, &Some(vec![]), "");
        assert_eq!(rows.len(), 2);
        assert_eq!((count, total), (0, 1));
        assert!(rows[0].supported && !rows[1].supported);
    }

    /// The late plugin joins in its place in the plugin order; a failed load
    /// (`None`) stays out.
    #[test]
    fn late_or_new_plugin_joins_in_order_and_failed_one_stays_out() {
        let active = vec![rec("A"), rec("Late"), rec("Broken")];
        let mut infos = HashMap::new();
        infos.insert(active[0].1.clone(), info(&[("A", true)]));
        infos.insert(active[2].1.clone(), None);
        infos.insert(active[1].1.clone(), info(&[("L1", true), ("L2", true)]));
        let (out, changed) = build_provs(&active, &infos, |_| "Repo".into(), &mut HashSet::new());
        assert_eq!(names(&out), ["A", "L1", "L2"]);
        assert_eq!(out[1].repo, "Repo");
        assert_eq!(changed.len(), 2, "new keys are saved for the plugins that got them");
    }

    /// Disabled then enabled again: the persisted keys are reused, so the
    /// stored choice still ticks the same providers.
    #[test]
    fn reenabled_plugin_keeps_keys_and_choice() {
        let (mut r, p) = rec("Dizi");
        r.provider_keys.insert("Dizi".into(), "Dizi @abcd1234".into());
        let mut infos = HashMap::new();
        infos.insert(p.clone(), info(&[("Dizi", true)]));
        let (out, changed) = build_provs(&[(r, p)], &infos, |_| String::new(), &mut HashSet::new());
        assert_eq!(names(&out), ["Dizi @abcd1234"]);
        assert!(changed.is_empty());
        let sel = Some(vec!["Dizi @abcd1234".to_string()]);
        assert_eq!(effective_home(&out, &sel).len(), 1);
        let (rows, count, _) = pick_items(&out, &sel, "");
        assert!(rows[0].selected && count == 1);
        assert_eq!(rows[0].name.as_str(), "Dizi");
    }

    /// A same-named provider of a second plugin gets its own key.
    #[test]
    fn colliding_names_get_distinct_keys() {
        let active = vec![rec("X"), rec("Y")];
        let mut infos = HashMap::new();
        infos.insert(active[0].1.clone(), info(&[("Same", true)]));
        infos.insert(active[1].1.clone(), info(&[("Same", true)]));
        let mut taken = HashSet::new();
        let (out, _) = build_provs(&active, &infos, |_| String::new(), &mut taken);
        assert_eq!(out.len(), 2);
        assert_ne!(out[0].name, out[1].name);
    }

    #[test]
    fn plugin_meta_cache_hits_matching_sig_and_misses_on_change() {
        let p = std::env::temp_dir().join(format!("ks-meta-cache-{}.cs3", std::process::id()));
        std::fs::write(&p, b"v1").unwrap();
        let sig = super::plugin_file_sig(&p, "sha-v1").unwrap();
        let mut r = InstalledRecord {
            key: "r:A".into(),
            sha256: "sha-v1".into(),
            info_json: Some(r#"{"providers":[{"name":"A","hasMainPage":true}]}"#.into()),
            info_sig: Some(sig),
            ..Default::default()
        };
        let hit = super::cached_plugin_info(&r, &p);
        assert!(hit.is_some(), "matching file signature must hit metadata cache without JVM");
        // Modifying the plugin file invalidates the cached signature immediately.
        std::fs::write(&p, b"v2-longer").unwrap();
        assert!(super::cached_plugin_info(&r, &p).is_none(), "changed file must miss cache");
        r.sha256 = "sha-v2".into();
        assert!(super::cached_plugin_info(&r, &p).is_none());
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod link_tests {
    use super::{collect_dub_links, dedupe_links, link_ok, link_url};
    use serde_json::json;

    #[test]
    fn identical_streams_collapse_but_different_headers_do_not() {
        // DiziYou returned the same play.m3u8 twice under the same name.
        let a = json!({ "name": "DiziYou", "url": "https://c.example/10551/play.m3u8", "quality": 400 });
        let b = json!({ "name": "DiziYou", "url": "https://c.example/10551_tr/play.m3u8", "quality": 400 });
        let c = json!({ "name": "DiziYou", "url": "https://c.example/10551/play.m3u8", "headers": { "Referer": "https://x/" } });
        let out = dedupe_links(vec![a.clone(), b, a, c]);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn dedupe_links_preserves_richest_audio_quality_and_tracks_metadata() {
        let bare = json!({ "name": "Server 1", "source": "DiziYou", "url": "https://cdn.example/1.m3u8", "quality": 400 });
        let rich = json!({
            "name": "Türkçe Dublaj",
            "source": "DiziYou",
            "url": "https://cdn.example/1.m3u8",
            "quality": 1080,
            "type": "M3U8",
            "audioTracks": [{ "url": "https://cdn.example/tr.m4a" }]
        });
        let extra = json!({
            "name": "Mirror",
            "source": "DiziYou",
            "url": "https://cdn.example/1.m3u8",
            "quality": 720,
            "audioTracks": [{ "url": "https://cdn.example/tr.m4a" }, { "url": "https://cdn.example/en.m4a" }]
        });
        let out = dedupe_links(vec![bare, rich, extra]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], "Türkçe Dublaj");
        assert_eq!(out[0]["quality"], 1080);
        assert_eq!(out[0]["type"], "M3U8");
        assert_eq!(out[0]["audioTracks"].as_array().map(Vec::len), Some(2));

        // Split richness: highest quality on first, audio label on second.
        let hi_q = json!({ "name": "HubCloud", "source": "HubCloud", "url": "https://cdn.example/2.mkv", "quality": 2160 });
        let dub = json!({ "name": "Türkçe Dublaj", "source": "HubCloud", "url": "https://cdn.example/2.mkv", "quality": 0 });
        let merged = dedupe_links(vec![hi_q, dub]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["name"], "Türkçe Dublaj");
        assert_eq!(merged[0]["quality"], 2160);

        // Stale conflicting source on first must not contaminate richer Turkish dub label on second.
        let stale = json!({ "name": "DiziYou", "source": "Altyazılı", "url": "https://cdn.example/3.m3u8", "quality": 720 });
        let tr_dub = json!({ "name": "Türkçe Dublaj", "url": "https://cdn.example/3.m3u8", "quality": 720 });
        let merged_tr = dedupe_links(vec![stale, tr_dub]);
        assert_eq!(merged_tr.len(), 1);
        assert!(crate::bridge::sources::provider_turkish(&merged_tr[0]).is_some());
    }

    #[test]
    fn link_ok_accepts_trimmed_case_insensitive_http_and_empty_drm_but_keeps_guards() {
        assert!(link_ok(&json!({ "url": "  HTTPS://cdn.example/v.mp4  " })));
        assert!(link_ok(&json!({ "url": "\tHtTp://cdn.example/v.m3u8\n" })));
        assert_eq!(link_url(&json!({ "url": "  HTTPS://cdn.example/Film 1.mkv?sig=AbC  " })), "https://cdn.example/Film%201.mkv?sig=AbC");
        for empty_drm in [json!(null), json!(false), json!(""), json!("   "), json!({}), json!([])] {
            assert!(link_ok(&json!({ "url": "https://cdn.example/v.mp4", "drm": empty_drm })), "empty drm must pass: {empty_drm}");
        }
        // DRM security guards preserved.
        for real_drm in [json!(true), json!("widevine"), json!({ "licenseUrl": "https://lic.example" }), json!(["widevine"]), json!(1)] {
            assert!(!link_ok(&json!({ "url": "https://cdn.example/v.mp4", "drm": real_drm })), "real drm must be rejected: {real_drm}");
        }
        // Scheme, control-char, and type guards preserved.
        assert!(!link_ok(&json!({ "url": "https://cdn.example/v.mp4", "type": "TORRENT" })));
        assert!(!link_ok(&json!({ "url": "https://cdn.example/v.mp4", "type": "MAGNET" })));
        assert!(!link_ok(&json!({ "url": "file:///etc/passwd" })));
        assert!(!link_ok(&json!({ "url": "javascript:alert(1)" })));
        assert!(!link_ok(&json!({ "url": "rtmp://cdn.example/live" })));
        assert!(!link_ok(&json!({ "url": "https://" })));
        assert!(!link_ok(&json!({ "url": "https://cdn.example/v.mp4\r\nX-Test: 1" })));
    }

    #[test]
    fn op12_rejects_subtitles_before_link_analysis() {
        let link = |name| json!({"name":name, "url":"https://cdn.example/video.m3u8"});
        for name in ["Türkçe Alt Yazılı", "TR-SUB", "İngilizce Ses", "Original Audio", "TRSUB"] {
            assert!(collect_dub_links("Site", "Film Türkçe Dublaj", &[link(name)]).is_empty(), "{name}");
        }
        assert!(collect_dub_links("Site", "Film Türkçe Altyazılı", &[link("1080p")]).is_empty());
        assert_eq!(collect_dub_links("Site", "Film", &[link("Türkçe Dublaj")]).len(), 1);
    }

    #[test]
    fn op12_duplicate_episode_picks_dub() {
        let episodes = super::episodes::parse(&json!({"episodes":[
            {"name":"Türkçe Altyazılı","season":1,"episode":2,"data":"sub"},
            {"name":"Türkçe Dublaj","season":1,"episode":2,"data":"dub"}
        ]}));
        assert_eq!(super::episode_for(&episodes, 1, 2).unwrap().data, "dub");
    }

    #[test]
    fn collect_dub_links_keeps_links_from_provider_named_original() {
        let l1 = json!({ "name": "DiziPalOriginal", "source": "DiziPalOriginal", "url": "https://cdn.example/1.m3u8" });
        assert_eq!(collect_dub_links("DiziPalOriginal", "Show", &[l1]).len(), 1);

        let l2 = json!({ "name": "DiziPal Original 1080p", "source": "DiziPal Original", "url": "https://cdn.example/2.m3u8" });
        assert_eq!(collect_dub_links("DiziPal Original", "Show", &[l2]).len(), 1);

        // A genuine Original audio label from the same provider is still filtered out.
        let l3 = json!({ "name": "DiziPal Original (Orijinal)", "source": "DiziPal Original", "url": "https://cdn.example/3.m3u8" });
        assert!(collect_dub_links("DiziPal Original", "Show", &[l3]).is_empty());

        // Provider name "DiziPal" must not strip prefix off "DiziPalOriginal" and expose "Original".
        let l4 = json!({ "name": "DiziPalOriginal", "source": "DiziPalOriginal", "url": "https://cdn.example/4.m3u8" });
        assert_eq!(collect_dub_links("DiziPal", "Show", &[l4]).len(), 1);
    }

    #[test]
    fn audio_hint_comes_only_from_the_providers_own_labels() {
        use crate::bridge::sources::provider_hint as audio_hint;
        assert_eq!(audio_hint(&json!({ "name": "[PUB] DiziPal (Orijinal)" })), Some("Orijinal ses"));
        assert_eq!(audio_hint(&json!({ "name": "Türkçe Dublaj", "source": "X" })), Some("Dublaj"));
        assert_eq!(audio_hint(&json!({ "name": "Fembed", "source": "Altyazılı" })), Some("Altyazılı"));
        // A url suffix like `_tr` is not a statement about the audio.
        assert_eq!(audio_hint(&json!({ "name": "DiziYou", "url": "https://c.example/10551_tr/play.m3u8" })), None);
        assert_eq!(audio_hint(&json!({ "name": "Subway" })), None);
    }
}

#[cfg(test)]
mod episode_text_tests {
    use super::episode_title_rest as rest;

    #[test]
    fn numbering_only_names_collapse_to_nothing() {
        assert_eq!(rest(""), None);
        assert_eq!(rest("1. Sezon 3. Bölüm"), None);
        assert_eq!(rest("Bölüm 3"), None);
        assert_eq!(rest("S1:E3"), None);
        assert_eq!(rest("Season 1 Episode 3"), None);
    }

    #[test]
    fn real_titles_survive_without_the_numbering_prefix() {
        assert_eq!(rest("Pilot").as_deref(), Some("Pilot"));
        assert_eq!(rest("Bölüm 3 - Pilot").as_deref(), Some("Pilot"));
        assert_eq!(rest("S01E03 Kayıp Çocuk").as_deref(), Some("Kayıp Çocuk"));
        assert_eq!(rest("3. Bölüm: Gizli Oda").as_deref(), Some("Gizli Oda"));
        assert_eq!(rest("Seven Nation Army").as_deref(), Some("Seven Nation Army"));
    }
}

#[cfg(test)]
mod hero_tests {
    #[test]
    fn hero_metadata_keeps_distinct_title_numbers() {
        use super::hero_lookup_title;
        assert_eq!(hero_lookup_title("Black Hawk Down (2001) WEB-DL [Hindi]", 2001), "Black Hawk Down");
        assert_eq!(hero_lookup_title("Dark (Season 1) 2017 [HD]", 2017), "Dark");
        assert_eq!(hero_lookup_title("Blade Runner 2049 (2017)", 2017), "Blade Runner 2049");
        assert_eq!(hero_lookup_title("1917", 2019), "1917");
        assert_eq!(hero_lookup_title("Dune (1984)", 2021), "Dune (1984)");
    }

    use super::hero_backdrop_ok as ok;

    #[test]
    fn only_wide_landscape_artwork_is_a_backdrop() {
        assert!(ok(1920, 1080));
        assert!(ok(1280, 720));
        assert!(!ok(500, 750)); // poster
        assert!(!ok(780, 439)); // landscape but small
        assert!(!ok(1000, 1000)); // square
    }

    #[test]
    fn only_range_shaped_failures_are_probed() {
        use super::worth_probing;
        use crate::services::stream_caps::Fault;
        for f in [None, Some(Fault::Http(400)), Some(Fault::Http(403)), Some(Fault::Http(416)), Some(Fault::BadRange), Some(Fault::EarlyEof)] {
            assert!(worth_probing(f), "{f:?}");
        }
        for f in [Some(Fault::Net), Some(Fault::NotMedia), Some(Fault::Http(404)), Some(Fault::Http(410)), Some(Fault::Http(502))] {
            assert!(!worth_probing(f), "{f:?}");
        }
    }

    #[test]
    fn preload_starts_inside_the_answer_lifetime() {
        use super::{preload_due, PRELOAD_TTL};
        let ttl = PRELOAD_TTL.as_secs_f64();
        for dur in [1200.0, 2400.0, 2700.0, 3600.0, 5400.0] {
            let first = (0..=dur as u32).map(f64::from).find(|p| preload_due(*p, dur)).unwrap();
            assert!(dur - first < ttl, "{dur}: preload {}s before the end outlives its TTL", dur - first);
        }
        assert!(!preload_due(1000.0, 3600.0));
        assert!(preload_due(3200.0, 3600.0));
        assert!(preload_due(1920.0, 2400.0 - 1.0));
        assert!(!preload_due(10.0, 0.0));
    }

    #[test]
    fn home_rows_sync_touches_only_changed_rows() {
        use slint::{Model, VecModel};
        use std::cell::Cell;
        let built = Cell::new(0);
        let build = |s: &&str| {
            built.set(built.get() + 1);
            s.to_string()
        };
        let mut old = vec!["a", "b", "c"];
        let model = VecModel::from(old.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let rows = |m: &VecModel<String>| (0..m.row_count()).filter_map(|i| m.row_data(i)).collect::<Vec<_>>();
        super::sync_rows(&model, &mut old, &["a", "x", "b", "c"], build);
        assert_eq!(rows(&model), ["a", "x", "b", "c"]);
        assert_eq!(built.get(), 1, "one inserted row, nothing rebuilt");
        super::sync_rows(&model, &mut old, &["a", "b", "c", "d"], build);
        assert_eq!(rows(&model), ["a", "b", "c", "d"]);
        assert_eq!(built.get(), 2);
        super::sync_rows(&model, &mut old, &["a", "B", "c", "d"], build);
        assert_eq!(rows(&model), ["a", "B", "c", "d"]);
        assert_eq!(built.get(), 3, "a changed row is rebuilt in place");
        super::sync_rows(&model, &mut old, &["c"], build);
        assert_eq!(rows(&model), ["c"]);
        assert_eq!(old, ["c"]);
        assert_eq!(built.get(), 3);
    }

    #[test]
    fn cached_home_rows_are_replaced_by_fresh_ones() {
        use slint::{Model, VecModel};
        let row = |pi, ord, title: &str, prov: &str, k: i32| (pi, ord, title.to_string(), prov.to_string(), vec![k], String::new());
        let cached = vec![row(0, 0, "Popüler", "A", 1), row(0, 1, "Yeni", "A", 2), row(1, 0, "Dizi", "B", 3)];
        // First frame: only the cache is there.
        let shown = super::overlay_rows(&[], &cached);
        assert_eq!(shown.len(), 3);
        let sig = |rows: &[super::HomeRow]| {
            let mut r = rows.to_vec();
            r.sort_by_key(|x| (x.0, x.1));
            r.into_iter().map(|x| (x.2, x.3, x.4, x.5)).collect::<Vec<_>>()
        };
        let mut old = sig(&shown);
        let model = VecModel::from(old.iter().map(|s| s.0.clone()).collect::<Vec<_>>());
        // Provider A answers: its section 0 replaces the cached one, section 1 stays until it answers or the load ends.
        let fresh = vec![row(0, 0, "Popüler 2", "A", 10)];
        let merged = super::overlay_rows(&fresh, &cached);
        assert_eq!(merged.len(), 3);
        assert!(merged.iter().all(|r| r.4 != vec![1]), "stale section 0 is gone");
        super::sync_rows(&model, &mut old, &sig(&merged), |s| s.0.clone());
        let titles: Vec<_> = (0..model.row_count()).filter_map(|i| model.row_data(i)).collect();
        assert_eq!(titles, ["Popüler 2", "Yeni", "Dizi"]);
        // Load complete: cache dropped, only fresh rows remain.
        let done = super::overlay_rows(&fresh, &[]);
        super::sync_rows(&model, &mut old, &sig(&done), |s| s.0.clone());
        assert_eq!(model.row_count(), 1);
    }

    #[test]
    fn home_providers_start_in_two_waves() {
        assert_eq!(super::wave_delay(0), std::time::Duration::ZERO);
        assert_eq!(super::wave_delay(1), std::time::Duration::ZERO);
        assert_eq!(super::wave_delay(2), std::time::Duration::from_millis(300));
    }

    #[test]
    fn op1010_display_fallbacks() {
        use super::{metadata, preferred_plot, repo_title, usable_cover};
        let mut r = metadata::Record { plot: "Kayıp şehir".into(), localized_plot: true, ..Default::default() };
        assert_eq!(preferred_plot("Lost city", &r), "Kayıp şehir");
        r.plot = "Lost city".into();
        assert_eq!(preferred_plot("Kayıp şehir", &r), "Kayıp şehir");
        r.localized_plot = false;
        assert_eq!(preferred_plot("Kayıp şehir", &r), "Kayıp şehir");
        assert_eq!(preferred_plot(" ", &r), "Lost city");
        assert!(!usable_cover(1, 1) && !usable_cover(120, 900) && usable_cover(180, 270));
        assert_eq!(repo_title("plugins.json?t=1", "https://raw.githubusercontent.com/team/films/main/plugins.json"), "team / films");
        assert_eq!(repo_title("Sinema", ""), "Sinema");
        assert_eq!(repo_title("repo.json", "https://example.org/repo.json"), "example.org");
    }

    #[test]
    fn poster_cache_separates_physical_width_buckets() {
        let key = |scale| ("test-poster".to_owned(), super::poster_width(190.5, scale));
        assert_eq!(key(2.0).1, 520);
        assert_eq!(key(1.0).1, 280);
        super::cache_put(key(1.0), slint::Image::default());
        assert!(super::cached(&key(1.0)).is_some());
        assert!(super::cached(&key(2.0)).is_none());
    }

    #[test]
    fn coarse_width_buckets_hit_lru_across_nearby_sizes() {
        for (px, expected) in [(160, 185), (185, 185), (186, 280), (240, 280), (280, 280), (281, 380), (380, 380), (381, 520), (520, 520), (521, 780), (900, 780)] {
            assert_eq!(super::poster_bucket(px), expected, "px={px}");
        }
        let url = "coarse-bucket-lru-poster".to_owned();
        super::cache_put((url.clone(), 200), slint::Image::default());
        // Different raw widths in the same [186..=280] bucket must hit the same LRU entry.
        assert!(super::cached(&(url.clone(), 260)).is_some());
        assert!(super::cached(&(url.clone(), 280)).is_some());
        // Next bucket remains distinct.
        assert!(super::cached(&(url, 300)).is_none());
    }

    #[test]
    fn ram_hit_dispatches_immediately_and_pump_limits_adapt_to_scroll() {
        assert_eq!(super::poster_dispatch(true), super::PosterDispatch::ImmediateCacheHit);
        assert_eq!(super::poster_dispatch(false), super::PosterDispatch::QueueAfterRender);
        assert_eq!(super::poster_pump_limits(false), (10, std::time::Duration::from_micros(2500)));
        assert_eq!(super::poster_pump_limits(true), (4, std::time::Duration::from_micros(650)));

        let mut q = super::PosterQueue::default();
        let t0 = std::time::Instant::now();
        assert!(!q.is_scrolling(t0));
        q.note_scroll(t0);
        assert!(q.is_scrolling(t0 + std::time::Duration::from_millis(50)));
        assert!(!q.is_scrolling(t0 + super::SCROLL_ACTIVE_WINDOW));
    }

    #[test]
    fn op109_one_delivery_consumes_one_subscriber() {
        let key = ("shared".to_owned(), 320);
        super::INFLIGHT.with(|f| f.borrow_mut().insert(key.clone(), [3, 7].into()));
        assert_eq!(super::take_poster_slot(&key), Some((3, true)));
        assert_eq!(super::take_poster_slot(&key), Some((7, false)));
        assert_eq!(super::take_poster_slot(&key), None);
    }

    #[test]
    fn op109_visible_slots_precede_prefetch_and_cancel_cleanly() {
        let mut queue = super::PosterQueue::default();
        queue.request(1, 1, 180.);
        queue.request(2, 2, 180.);
        queue.priority.insert(2);
        let idle = room(&[]);
        assert_eq!(queue.next(&idle).unwrap().1, 2);
        queue.waiting.push_back(waiting(2, "a.example"));
        queue.cancel(2);
        assert!(!queue.priority.contains(&2));
        assert_eq!(queue.next(&idle).unwrap().1, 1);
        assert!(!queue.arm(&idle));
    }

    #[test]
    fn op109_unchanged_history_preserves_slots_but_progress_invalidates() {
        let mut store = super::ItemStore::default();
        let mut item = super::Item { url: "episode".into(), progress: 0.1, ..Default::default() };
        let k = store.insert(item.clone());
        assert!(super::matches_items(&store, &[k], std::slice::from_ref(&item)));
        item.progress = 0.5;
        assert!(!super::matches_items(&store, &[k], &[item]));
        assert!(!super::matches_items(&store, &[k], &[]));
    }

    #[test]
    fn poster_queue_coalesces_slots_and_sleeps_when_saturated() {
        let mut q = super::PosterQueue::default();
        q.request(1, 10, 180.0);
        q.request(1, 11, 180.0);
        q.request(1, 10, 220.0);
        assert_eq!(q.pending.len(), 2);
        assert_eq!(q.pending.front(), Some(&(1, 10, 220.0)));
        let busy = room(&[("a.example", super::POSTER_JOBS)]);
        let request = q.next(&busy).unwrap();
        q.waiting.push_back(super::WaitingPoster { request, host: "b.example".into() });
        q.cancel(11);
        assert!(!q.arm(&busy));
        q.ready.push_back(super::PosterResult { key: ("poster".into(), 220), image: None, cached: false });
        assert!(q.arm(&busy));
        assert!(!q.arm(&room(&[])));
    }

    fn waiting(slot: i32, host: &str) -> super::WaitingPoster {
        super::WaitingPoster { request: (slot, slot, 180.), host: host.into() }
    }

    fn room(hosts: &[(&str, usize)]) -> super::PosterRoom {
        let urls: Vec<_> = hosts.iter().flat_map(|(h, n)| (0..*n).map(move |i| format!("https://{h}/{i}.jpg"))).collect();
        super::PosterRoom::of(urls.iter().map(String::as_str))
    }

    #[test]
    fn poster_queue_passes_over_a_silent_host() {
        assert_eq!(super::poster_host("https://a.example/p/1.jpg?x=1"), "a.example");
        assert_eq!(super::poster_host("https://a.example?x=/1"), "a.example");
        let silent = room(&[("dead.example", super::POSTER_HOST_JOBS)]);
        let mut q = super::PosterQueue::default();
        q.waiting.extend([waiting(1, "dead.example"), waiting(2, "live.example")]);
        q.priority.insert(1);
        assert!(q.arm(&silent), "another server has room");
        assert_eq!(q.next(&silent).unwrap().1, 2);
        q.scheduled = false;
        assert!(q.next(&silent).is_none() && !q.arm(&silent), "asleep until a job ends");
        assert_eq!(q.next(&room(&[])).unwrap().1, 1);
        // Two silent servers together still leave slots.
        assert!(room(&[("a.example", super::POSTER_HOST_JOBS), ("b.example", super::POSTER_HOST_JOBS)]).admits("live.example"));
    }

    #[test]
    fn poster_slots_ignore_late_decodes_after_resize() {
        use slint::Model;
        let item = super::Item { poster: "same-poster".into(), ..Default::default() };
        let cards = [super::card(0, &item), super::card(0, &item)];
        let [a, b] = cards.each_ref().map(|c| c.poster_slot);
        let model = std::rc::Rc::new(slint::VecModel::from(Vec::from(cards)));
        let _rows = super::model_rc(&model);
        let small = (item.poster.clone(), 180);
        let large = (item.poster, 360);
        assert!(super::apply_poster(&small, a, super::PosterUpdate::Loading));
        assert!(!super::apply_poster(&small, a, super::PosterUpdate::Loading));
        super::apply_poster(&small, b, super::PosterUpdate::Loading);
        super::apply_poster(&large, a, super::PosterUpdate::Loading);
        let img = slint::Image::default();
        assert!(!super::apply_poster(&small, a, super::PosterUpdate::Decoded(Some(&img))));
        assert!(super::apply_poster(&small, b, super::PosterUpdate::Decoded(Some(&img))));
        assert_eq!(model.row_data(0).unwrap().pstate, 1);
        assert_eq!(model.row_data(1).unwrap().pstate, 2);
    }

    #[test]
    fn posters_qualify_only_when_large_enough_to_crop() {
        use super::{hero_accept, HeroArt::*};
        let hero_art_ok = |a, w, h| hero_accept(a)(w, h);
        assert!(hero_art_ok(PosterCrop, 1000, 1500));
        assert!(!hero_art_ok(PosterCrop, 500, 750));
        assert!(!hero_art_ok(Backdrop, 1000, 1500), "a portrait image is not a backdrop");
        assert!(hero_art_ok(Still, 1280, 720));
    }

    #[test]
    fn sources_are_ranked_backdrop_still_poster() {
        use super::{hero_sources, HeroArt::*, Item};
        use serde_json::json;
        let it = Item { poster: "list.jpg".into(), ..Default::default() };
        let d = json!({ "backgroundPosterUrl": "bg.jpg", "posterUrl": "p.jpg",
            "episodes": [{ "posterUrl": "" }, { "posterUrl": "still.jpg" }] });
        let kinds = hero_sources(&d, &it);
        assert_eq!(kinds, vec![(Backdrop, "bg.jpg".into()), (Still, "still.jpg".into()), (PosterCrop, "p.jpg".into())]);
        // Nothing but the listing's poster: that is the only (crop) candidate.
        assert_eq!(hero_sources(&json!({}), &it), vec![(PosterCrop, "list.jpg".to_string())]);
        assert!(hero_sources(&json!({}), &Item::default()).is_empty());
    }
}

#[cfg(test)]
mod open_entry_tests {
    use super::*;

    #[test]
    fn events_count_only_for_the_open_entry() {
        // Ids above anything another test supersedes (statics are shared).
        opened(Some(1010));
        assert!(ours(1010) && !ours(1009) && !ours(1011));
        assert!(stale(1009) && !stale(1010) && !stale(1011), "a newer entry is another file, not a stale one");
        opened(None);
        assert!(ours(1003) && !stale(1003), "entry unknown: a file not replaced counts");
    }

    #[test]
    fn a_resume_never_completes_an_episode() {
        // A 95 % resume refused: the playhead is at 2 min of 45.
        assert!(!completed(false, 120.0, 2700.0), "requested is not watched");
        assert!(completed(false, 2600.0, 2700.0));
        assert!(completed(true, 0.0, 2700.0), "natural end");
        assert!(!completed(false, 10.0, 0.0), "no duration: never");
    }

    #[test]
    fn startup_stages_are_told_apart() {
        use crate::services::stream_caps::{startup, Startup};
        let av = r#"[{"type":"video","id":1,"selected":true},{"type":"audio","id":1,"selected":true}]"#;
        let audio = r#"[{"type":"audio","id":1,"selected":true}]"#;
        let art = r#"[{"type":"video","id":1,"albumart":true,"selected":true},{"type":"audio","id":1,"selected":true}]"#;
        assert_eq!(startup(false, "", 0.0, 0.0, false, false), Startup::Demux);
        // An empty or unreadable list is nothing to play, never audio-only.
        assert_eq!(startup(true, "[]", 0.0, 0.0, true, true), Startup::NoTracks);
        assert_eq!(startup(true, "", 0.0, 0.0, true, true), Startup::NoTracks);
        assert_eq!(startup(true, r#"[{"type":"sub","id":1,"selected":true}]"#, 0.0, 0.0, true, true), Startup::NoTracks);
        // Sound alone on black: the video track was deselected.
        assert_eq!(startup(true, r#"[{"type":"video","id":1,"selected":false},{"type":"audio","id":1,"selected":true}]"#, 0.0, 0.0, true, true), Startup::TrackSelection);
        assert_eq!(startup(true, av, 0.0, 0.0, true, true), Startup::Decoder);
        assert_eq!(startup(true, av, 1920.0, 0.0, true, true), Startup::VideoOut);
        // The output still holds the replaced file's frame: not this entry's.
        assert_eq!(startup(true, av, 1920.0, 1920.0, false, false), Startup::VideoOut);
        assert_eq!(startup(true, av, 1920.0, 1920.0, true, false), Startup::Pts);
        assert_eq!(startup(true, av, 1920.0, 1920.0, true, true), Startup::Ready);
        assert_eq!(startup(true, audio, 0.0, 0.0, true, false), Startup::Pts);
        assert_eq!(startup(true, audio, 0.0, 0.0, true, true), Startup::Ready, "a real audio-only file");
        assert_eq!(startup(true, art, 0.0, 0.0, true, true), Startup::Ready, "cover art is not a video to wait for");
        assert_eq!(startup(true, r#"[{"type":"audio","id":1,"selected":false}]"#, 0.0, 0.0, true, true), Startup::TrackSelection);
    }
}

#[cfg(test)]
mod dub_discovery_tests {
    use super::*;

    fn mk_prov(name: &str, lang: &str, types: &[&str]) -> Prov {
        Prov {
            name: name.into(),
            engine: name.into(),
            path: PathBuf::new(),
            plugin: String::new(),
            repo: String::new(),
            lang: lang.into(),
            types: types.iter().map(|s| (*s).to_owned()).collect(),
            has_main: true,
            sections: vec![],
        }
    }

    #[tokio::test]
    async fn dub_localized_provider() {
        use std::cell::Cell;
        for (original, local, year, series) in [
            ("American Pie", "Amerikan Pastası", 1999, false),
            ("Game of Thrones", "Taht Oyunları", 2011, true),
        ] {
            let mut providers = vec![mk_prov("TR", "tr", &["Movie", "TvSeries"]), mk_prov("EN", "en", &["Movie", "TvSeries"])];
            rank_dub_providers(&mut providers, series, &HashMap::new());
            assert_eq!(providers.len(), 1);
            let p = &providers[0];
            assert_eq!(p.name, "TR");
            let mut q = DubQuery {
                provider: "EN".into(), title: original.into(), year: Some(year), series, anime: false,
                ids: sync_ids(&json!({"syncIds":{"tmdb":123}})), alts: vec![], season: 1, episode: 2,
            };
            let record = if series {
                json!({"id":123,"original_name":original,"name":local,"first_air_date":"2011-04-17"})
            } else {
                json!({"id":123,"original_title":original,"title":local,"release_date":"1999-07-09"})
            };
            let searches = Cell::new(0);
            let call = |method, args: Value| {
                let result = match method {
                    "search" => {
                        searches.set(searches.get()+1);
                        if args["query"] == local {
                            json!({"items":[{"name":local,"url":"right","year":year}]})
                        } else if series {
                            json!({"items":[{"name":original,"url":"wrong","year":year},{"name":original,"url":"wrong2","year":year}]})
                        } else { json!({"items":[]}) }
                    }
                    "load" if args["url"] == "wrong" => json!({"name":original,"episodes":[{"season":1,"episode":1,"data":"wrong"}]}),
                    "load" if series => json!({"name":local,"episodes":[{"season":1,"episode":2,"data":"right"}]}),
                    "load" => json!({"name":local,"dataUrl":"right"}),
                    "loadLinks" => {
                        assert_eq!(args["data"], "right");
                        json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/test.mp4"}]})
                    }
                    _ => unreachable!(),
                };
                std::future::ready(Ok(result))
            };
            let (tx,mut rx) = tokio::sync::mpsc::channel(2);
            assert_eq!(search_dubs(p,&q,None,original,Some(&tx),call,async { None }, None).await.0,0);
            assert_eq!(searches.replace(0),1);
            let titles = async {
                tokio::task::yield_now().await;
                metadata::dub::fixture(series, original, i64::from(year), &record)
            };
            let start = std::time::Instant::now();
            let result = search_dubs(p,&q,None,original,Some(&tx),call,titles, None).await;
            assert_eq!(result.0,1);
            assert!(rx.try_recv().is_ok());
            eprintln!("{original}: {} us, searches={}", start.elapsed().as_micros(),searches.get());
            assert_eq!(searches.get(),2);
            // Both language directions work without metadata when detail and card differ.
            let detail = Detail {
                title: local.into(), original_title: original.into(), year: q.year,
                item: Item { title: local.into(), ..Default::default() }, ids: q.ids.clone(),
                ..Default::default()
            };
            let from_detail = query_for(&detail, 0);
            assert_eq!(from_detail.alts, [original]);
            assert_eq!(from_detail.ids.tmdb.as_deref(), Some("123"));
            q.title = local.into();
            add_dub_name(&q.title, &mut q.alts, format!("{local}!"));
            assert!(q.alts.is_empty());
            assert_eq!(search_dubs(p,&q,None,original,Some(&tx),call,async { panic!("unnecessary lookup") }, None).await.0,1);
            assert_eq!(searches.get(),3);
            if !series {
                let original_only = |m, args: Value| {
                    if m == "search" {
                        return std::future::ready(Ok(if args["query"] == original {
                            json!({"items":[{"name":original,"url":"original","year":year}]})
                        } else { json!({"items":[]}) }));
                    }
                    if m == "load" { return std::future::ready(Ok(json!({"name":original,"dataUrl":"right"}))); }
                    call(m,args)
                };
                assert_eq!(search_dubs(p,&from_detail,None,"original",Some(&tx),original_only,async { panic!("detail sufficient") }, None).await.0,1);
            }
        }
    }

    #[tokio::test]
    async fn dub_unnamed_original_does_not_hide_localized_card() {
        let p = mk_prov("TR-replay", "tr", &["Movie"]);
        let q = DubQuery {
            provider: "EN".into(), title: "The Matrix".into(), year: Some(1999),
            series: false, anime: false, season: 0, episode: 0,
            ids: sync_ids(&json!({"syncIds":{"tmdb":123}})), alts: vec![],
        };
        let local = "Sanal Dünya";
        let record = json!({"id":123,"original_title":q.title,"title":local,"release_date":"1999-03-31"});
        let searches = std::cell::Cell::new(0);
        let call = |method, args: Value| std::future::ready(Ok(match method {
            "search" => {
                searches.set(searches.get() + 1);
                json!({"items":[{"name":q.title,"url":"first","year":1999},
                    {"name":local,"url":"second","year":1999}]})
            }
            "load" if args["url"] == "first" => json!({"name":q.title,"year":1999,"dataUrl":"a"}),
            "load" => json!({"name":local,"year":1999,"dataUrl":"b"}),
            "loadLinks" if args["data"] == "a" => json!({"links":[{"name":"Server 1","url":"https://example.invalid/a.mp4"}]}),
            "loadLinks" => json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/b.mp4"}]}),
            _ => unreachable!(),
        }));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let titles = async { metadata::dub::fixture(false, &q.title, 1999, &record) };
        let result = search_dubs(&p, &q, None, "unnamed-replay", Some(&tx), call, titles, None).await;
        assert_eq!((result.0, result.1), (2, 1));
        assert_eq!(searches.get(), 1);
        assert_eq!(rx.try_recv().unwrap().tier(), 3);
        assert!(rx.try_recv().unwrap().tier() < 3);
    }

    #[tokio::test]
    async fn dub_localized_spider_man_card_survives_metadata_race() {
        let p = mk_prov("TR","tr",&["Movie"]);
        let q = DubQuery {
            provider: "EN".into(), title: "Spider-Man: Brand New Day".into(),
            year: Some(2026), series: false, anime: false, season: 0, episode: 0,
            ids: sync_ids(&json!({"syncIds":{"tmdb":123}})), alts: vec![],
        };
        let local = "Örümcek-Adam: Yepyeni Bir Gün";
        let record = json!({"id":123,"original_title":q.title,"title":local,"release_date":"2026-07-31"});
        let calls = std::cell::Cell::new(0usize);
        let call = |method, args: Value| std::future::ready(Ok(match method {
            "search" => {
                calls.set(calls.get()+1);
                if args["query"] == "Spider Man Brand New Day" {
                    json!({"items":[{"name":local,"url":"wrong","year":2012},
                        {"name":local,"url":"right","year":2026}]})
                } else { json!({"items":[]}) }
            }
            "load" => {
                assert_eq!(args["url"], "right");
                json!({"name":local,"year":2026,"dataUrl":"right"})
            }
            "loadLinks" => json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/dub.mp4"}]}),
            _ => unreachable!(),
        }));
        let titles = async { metadata::dub::fixture(false, &q.title, 2026, &record) };
        let (tx,mut rx) = tokio::sync::mpsc::channel(2);
        assert_eq!(search_dubs(&p,&q,None,"spider-man",Some(&tx),call,titles, None).await.0,1);
        assert!(rx.try_recv().is_ok());
        assert_eq!(calls.get(),1);
    }

    #[tokio::test]
    async fn dub_turkish_name_searched_despite_foreign_alts() {
        use std::cell::{Cell, RefCell};
        // Two unverified alts (foreign original, English variant) used to fill
        // the 3-query budget and skip the tr-TR lookup.
        let p = mk_prov("TR","tr",&["Movie"]);
        let q = DubQuery {
            provider: "EN".into(), title: "The Intouchables".into(), year: Some(2011), series: false, anime: false,
            ids: sync_ids(&json!({"syncIds":{"tmdb":123}})), alts: vec!["Intouchables".into(), "Untouchable".into()],
            season: 0, episode: 0,
        };
        let record = json!({"id":123,"original_title":"Intouchables","title":"Can Dostum","release_date":"2011-11-02"});
        let queries = RefCell::new(Vec::new());
        let lookups = Cell::new(0);
        let call = |m, args: Value| std::future::ready(Ok(match m {
            "search" => {
                queries.borrow_mut().push(args["query"].as_str().unwrap_or_default().to_owned());
                if args["query"] == "Can Dostum" {
                    json!({"items":[{"name":"Can Dostum","url":"right","year":2011}]})
                } else { json!({"items":[]}) }
            }
            "load" => json!({"name":"Can Dostum","dataUrl":"right"}),
            "loadLinks" => json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/test.mp4"}]}),
            _ => unreachable!(),
        }));
        let titles = async {
            lookups.set(lookups.get() + 1);
            metadata::dub::fixture(false, "The Intouchables", 2011, &record)
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        assert_eq!(search_dubs(&p,&q,None,"intouchables",Some(&tx),call,titles, None).await.0,1);
        assert!(rx.try_recv().is_ok());
        assert_eq!(lookups.get(), 1);
        assert_eq!(*queries.borrow(), ["The Intouchables", "Intouchables", "Can Dostum"]);
    }

    #[tokio::test]
    async fn dub_rejects_unrelated_candidates() {
        let p = mk_prov("TR","tr",&["Movie"]);
        for (name, year, kind, id) in [("American Pie 2",1999,"Movie",123),("Dune",1984,"Movie",123),
            ("Dune",2021,"TvSeries",123),("Dune",2021,"Movie",124)] {
            let q = DubQuery { title: if name == "Dune" { "Dune" } else { "American Pie" }.into(),
                provider:"EN".into(),year:Some(if name=="Dune" {2021} else {1999}),series:false,anime:false,
                ids: sync_ids(&json!({"syncIds":{"tmdb":123}})),alts:vec![],season:0,episode:0 };
            let call = |m, _:Value| std::future::ready(Ok(match m {
                "search" => json!({"items":[{"name":name,"year":year,"url":"x","type":kind}]}),
                "load" => json!({"name":name,"syncIds":{"tmdb":id}}),
                _ => panic!("wrong candidate"),
            }));
            let (tx,_rx) = tokio::sync::mpsc::channel(1);
            assert_eq!(search_dubs(&p,&q,None,"negative",Some(&tx),call,async { None }, None).await.0,0);
        }
    }

    #[test]
    fn dub_providers_exclude_foreign_ambiguous_live_and_opposite_types() {
        let mut provs = vec![
            mk_prov("EnglishMovie", "en", &["Movie"]),
            mk_prov("LiveSport", "tr", &["Live"]),
            mk_prov("EnglishSeries", "en", &["TvSeries"]),
            mk_prov("NoMetadata", "", &[]),
            mk_prov("TurkishMissingTypes", "tr", &[]),
            mk_prov("TurkishSlowTimeout", "tr", &["TvSeries"]),
            mk_prov("TurkishSeries", "tr", &["TvSeries"]),
            mk_prov("TurkishWinner", "tr", &["TvSeries"]),
        ];
        let mut perf = HashMap::new();
        perf.insert("TurkishWinner".into(), DubProvPerf { verified_wins: 1, dub_hits: 1, last_ms: Some(900), ..Default::default() });
        perf.insert("TurkishSlowTimeout".into(), DubProvPerf { timeouts: 1, ..Default::default() });

        rank_dub_providers(&mut provs, true, &perf);
        let names: Vec<&str> = provs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["TurkishWinner", "TurkishSeries", "TurkishMissingTypes", "TurkishSlowTimeout"]);
    }

    #[tokio::test]
    async fn search_dubs_movie_peer_alias_queries_when_english_empty() {
        let p = mk_prov("TR", "tr", &["Movie"]);
        let q = DubQuery {
            provider: "EN".into(), title: "Spider-Man: Brand New Day".into(),
            year: Some(2026), series: false, anime: false, season: 0, episode: 0,
            ids: Default::default(), alts: vec![],
        };
        let names = DubNames::default();
        let peer_alias = "Örümcek-Adam: Yepyeni Bir Gün";
        names.alias.send_replace(Some(peer_alias.to_string()));
        for (local_year, untranslated) in [(Some(2012), false), (Some(2026), false), (Some(2026), true)] {
            let queries = std::sync::Mutex::new(Vec::<String>::new());
            let call = |method, args: Value| {
                if method == "search" {
                    let query = args["query"].as_str().unwrap_or("").to_string();
                    queries.lock().unwrap().push(query.clone());
                    let items = if query.contains("Örümcek") {
                        json!([{"name": peer_alias, "url": "local", "year": local_year}])
                    } else {
                        json!([])
                    };
                    return std::future::ready(Ok(json!({"items": items})));
                }
                std::future::ready(Ok(match method {
                    "load" => json!({"name": peer_alias, "year": local_year, "dataUrl": "local"}),
                    "loadLinks" => {
                        assert_eq!(local_year, Some(2026));
                        json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/local.mp4"}]})
                    }
                    _ => unreachable!(),
                }))
            };
            let (tx, _rx) = tokio::sync::mpsc::channel(2);
            let titles = async {
                untranslated.then(|| metadata::dub::Titles {
                    id: "123".into(), original: q.title.clone(), local: q.title.clone(), year: 2026, imdb: String::new(),
                })
            };
            let result = search_dubs(&p, &q, None, "peer-empty", Some(&tx), call, titles, Some(&names)).await;
            assert_eq!(queries.lock().unwrap()[1], peer_alias);
            assert!(queries.lock().unwrap().len() <= 3);
            assert_eq!(result.0, usize::from(local_year == Some(2026)));
        }
    }

    #[test]
    fn dub_retry_keeps_cooling_movie_providers_as_last_resort() {
        let cool = DubProvPerf {
            verified_wins: 4, failures: DUB_FAIL_DEMOTE,
            retry_after: Some(std::time::Instant::now() + Duration::from_secs(60)),
            ..Default::default()
        };
        let perf = HashMap::from([("Last".to_owned(), cool)]);
        let mut providers = vec![
            mk_prov("Last", "tr", &["Movie"]),
            mk_prov("Other", "en", &["Movie"]),
            mk_prov("First", "tr", &["Movie"]),
        ];
        rank_dub_providers(&mut providers, false, &perf);
        assert_eq!(providers.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["First", "Last"]);
        providers.remove(0);
        rank_dub_providers(&mut providers, false, &perf);
        assert_eq!(providers.len(), 1);
    }

    #[tokio::test]
    async fn dub_bilingual_movie_requires_confirmation_after_load() {
        let p = mk_prov("TR", "tr", &["Movie"]);
        let q = DubQuery {
            provider: "EN".into(), title: "Spider-Man: Brand New Day".into(),
            year: Some(2026), series: false, anime: false, season: 0, episode: 0,
            ids: Default::default(), alts: vec![],
        };
        let card = "Örümcek-Adam: Yepyeni Bir Gün - Spider-Man: Brand New Day";
        for year in [None, Some(2012), Some(2026)] {
            let call = |method, _: Value| std::future::ready(Ok(match method {
                "search" => json!({"items":[{"name":card,"url":"movie"}]}),
                "load" => json!({"name":card,"year":year,"dataUrl":"movie"}),
                "loadLinks" => {
                    assert_eq!(year, Some(2026));
                    json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/dub.mp4"}]})
                }
                _ => unreachable!(),
            }));
            let (tx, _rx) = tokio::sync::mpsc::channel(2);
            let names = DubNames::default();
            let result = search_dubs(&p, &q, None, "dual", Some(&tx), call, async { None }, Some(&names)).await;
            assert_eq!(result.0, usize::from(year == Some(2026)));
            assert_eq!(names.alias.borrow().is_some(), year == Some(2026));
            if year != Some(2026) { continue; }
            for local_year in [None, Some(2012), Some(2026)] {
                let local = "Örümcek-Adam: Yepyeni Bir Gün";
                let local_call = |method, _: Value| std::future::ready(Ok(match method {
                    "search" => json!({"items":[{"name":local,"url":"local","year":local_year}]}),
                    "load" => json!({"name":local,"year":local_year,"dataUrl":"other"}),
                    "loadLinks" => json!({"links":[{"name":"Türkçe Dublaj","url":"https://example.invalid/local.mp4"}]}),
                    _ => unreachable!(),
                }));
                let (tx, _rx) = tokio::sync::mpsc::channel(2);
                let result = search_dubs(&p, &q, None, "local", Some(&tx), local_call, async { None }, Some(&names)).await;
                assert_eq!(result.0, usize::from(local_year == Some(2026)));
            }
        }
    }

    #[test]
    #[ignore = "isolated plugin folder, sandbox launcher and network"]
    fn dub_movie_provider_live() {
        let data = app_data_dir();
        assert!(data.join("op101-isolated").is_file());
        let path = data.join("plugins").join("film.cs3");
        assert!(path.is_file());
        let ctx = Ctx::new().unwrap();
        runtime().block_on(async {
            let _hold = ctx.engine.hold();
            let (cid, info) = ctx.engine.fusion_plugin(&path).await.expect("sandbox preload failed");
            let name = info["providers"].as_array().unwrap().iter().find_map(|p| {
                let name = p["name"].as_str()?;
                dub_runtime(&info, name, false, false).then_some(name)
            }).expect("Turkish film provider");
            let mut p = mk_prov(name, "tr", &["Movie"]);
            p.path = path;
            eprintln!("discovery premium={}",name.contains("Premium"));
            let q = DubQuery {
                provider: "original".into(), title: "Spider-Man: Brand New Day".into(),
                alts: vec!["Örümcek-Adam: Yepyeni Bir Gün".into()],
                year: Some(2026), series: false, anime: false, season: 0, episode: 0,
                ids: Default::default(),
            };
            let (tx,mut rx) = tokio::sync::mpsc::channel(32);
            let t = std::time::Instant::now();
            let localized = DubNames::default();
            let work = dub_work_key(&q);
            let search = dubs_of(&ctx,cid,&p,&q,&localized,None,&work,Some(&tx));
            tokio::pin!(search);
            let link = tokio::select! {
                x = rx.recv() => x,
                _ = &mut search => rx.try_recv().ok(),
                _ = tokio::time::sleep(Duration::from_secs(60)) => None,
            }.expect("no candidate");
            eprintln!("film candidate ms={} hinted={}",t.elapsed().as_millis(),link.tier()<3);
            if std::env::var_os("TURKOSTREAM_TEST_DUB_PROBE").is_some() {
                use crate::services::fusion::{sync, Lang};
                let src = sync::Source { ctx: link.ctx, stream: None };
                let info = sync::Reads::default().probe(&src, std::time::Instant::now() + Duration::from_secs(20))
                    .await.unwrap_or_else(|_| panic!("film candidate probe failed"));
                let turkish = info.audio.iter().filter(|a| Lang::of(a.lang.as_deref().unwrap_or(""), &a.title).named_turkish()).count();
                eprintln!("discovery audio={} tr={} duration={:.1}", info.audio.len(), turkish, info.duration);
                assert!(turkish > 0, "no explicit Turkish audio");
            }
        });
    }

    #[test]
    #[ignore = "real installed plugins, isolated verify profile and sandbox launcher required"]
    fn fusion_isolated_plugins() {
        let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
        assert!(data.join("op101-isolated").is_file() && app_data_dir() == data);
        let ctx = Ctx::new().unwrap();
        assert!(CTX.set(ctx.clone()).is_ok());
        runtime().block_on(async {
            let _hold = ctx.engine.hold();
            let mut selected = std::env::var("TURKOSTREAM_TEST_PROVIDER").ok();
            let mut success = 0;
            for round in 0..2 {
                let cold = ctx.engine.current_conn().await.is_none();
                let start = std::time::Instant::now();
                let (mut providers, trusted) = fusion_providers(&ctx, true).await;
                let lookup = start.elapsed();
                rank_dub_providers(&mut providers, true, &HashMap::new());
                assert!(providers.iter().all(|p| crate::services::fusion::turkish_tag(&p.lang)));
                let p = providers.iter().find(|p| selected.as_ref().is_none_or(|k| k == &p.name)).expect("no Turkish series provider");
                selected = Some(p.name.clone());
                let t = std::time::Instant::now();
                assert!(ctx.engine.call(None, "kasProviders", json!({})).await.is_ok());
                let jvm = t.elapsed();
                let t = std::time::Instant::now();
                let (cid, info) = ctx.engine.fusion_plugin(&p.path).await.expect("sandbox preload failed");
                assert!(dub_runtime(&info, &p.engine, trusted.contains(&p.path), true));
                let preload = t.elapsed();
                let t = std::time::Instant::now();
                let result = tokio::time::timeout(Duration::from_secs(20),
                    ctx.engine.call_on(cid, "search", p.with(json!({"query":"Big Buck Bunny", "page":1})))).await;
                if matches!(result, Ok(Ok(_))) { success += 1; }
                println!("round={round} cold={cold} providers={} lookup={lookup:?} jvm={jvm:?} preload={preload:?} search={:?} ok={}", providers.len(), t.elapsed(), matches!(result, Ok(Ok(_))));
            }
            ctx.engine.shutdown().await;
            assert_eq!(success, 2, "both isolated search RPCs must complete");
        });
    }

    #[test]
    fn dub_runtime_manifest_never_overrides_individual_language() {
        let info = json!({"providers":[{"name":"a","lang":"en"},{"name":"b","lang":"tr-TR"},{"name":"c"}]});
        assert!(!dub_runtime(&info, "a", true, true));
        assert!(dub_runtime(&info, "b", false, true));
        assert!(!dub_runtime(&info, "c", true, true));
        let one = json!({"providers":[{"name":"c"}]});
        assert!(dub_runtime(&one, "c", true, false));
        assert!(!dub_runtime(&one, "c", false, false));
        assert!(!dub_runtime(&json!({"providers":[{"name":"c","lang":"multi"}]}), "c", true, false));
    }

    #[test]
    fn dub_profile_and_kind_boundaries() {
        for series in [false, true] {
            let mut v = vec![mk_prov("foreign", "en", &["Movie", "TvSeries"])];
            rank_dub_providers(&mut v, series, &HashMap::new());
            assert!(v.is_empty());
            for lang in ["", "unknown", "universal", "all", "multi", "tr-en-us", "tr, en", "und"] {
                v.push(mk_prov("ambiguous", lang, &[]));
            }
            for kind in ["Live", "Sports", "Radio", "Music", "Torrent"] {
                v.push(mk_prov("wrong", "tr", &[kind]));
            }
            v.extend([mk_prov("a", "tur", &["Anime"]), mk_prov("b", "TR_tr", &["AnimeMovie"]),
                mk_prov("doc", "tr-TR", &["Documentary"]), mk_prov("fallback", "tr", &[])]);
            rank_dub_providers(&mut v, series, &HashMap::new());
            assert_eq!(v.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                [if series { "a" } else { "b" }, "doc", "fallback"]);
        }
    }

    /// A provider with fast verified locks goes first (before metadata), a
    /// slower verified one after it, a repeatedly failing one last; the
    /// table survives a restart as names and numbers only.
    #[test]
    fn dub_perf_persists_and_ranks_fast_locks_first() {
        let mut provs = vec![
            mk_prov("TurkishSeries", "tr", &["TvSeries"]),
            mk_prov("SlowWinner", "tr", &["TvSeries"]),
            mk_prov("Failing", "tr", &["TvSeries"]),
            mk_prov("FastTurkish", "tr", &["TvSeries"]),
        ];
        let mut perf: HashMap<String, DubProvPerf> = HashMap::new();
        let mut fast = DubProvPerf::default();
        note_verified(&mut fast, 6_000);
        note_verified(&mut fast, 10_000);
        assert_eq!((fast.fast_locks, fast.verified_wins, fast.avg_lock_ms), (2, 2, Some(8_000)));
        let mut slow = DubProvPerf::default();
        note_verified(&mut slow, 40_000);
        assert_eq!(slow.fast_locks, 0);
        perf.insert("FastTurkish".into(), fast);
        perf.insert("SlowWinner".into(), slow);
        perf.insert("Failing".into(), DubProvPerf { verified_wins: 3, fast_locks: 3, failures: DUB_FAIL_DEMOTE, ..Default::default() });
        // Never persisted: anything that could be a URL or carry a token.
        perf.insert("https://x.example/?token=abc".into(), fast);
        perf.insert("a=b".into(), fast);

        let dir = std::env::temp_dir().join(format!("ks-dubperf-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("dub_perf.json");
        save_dub_perf(&path, &perf).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("http") && !text.contains("token") && !text.contains("a=b"), "{text}");
        assert!(!path.with_extension("json.tmp").exists());
        let back = load_dub_perf(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back.len(), 3);
        assert_eq!(back["FastTurkish"], fast);

        rank_dub_providers(&mut provs, true, &back);
        let names: Vec<&str> = provs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["FastTurkish", "SlowWinner", "TurkishSeries", "Failing"], "fast < slow proven < untried < failing");
        // A success clears the failure streak.
        let mut f = back["Failing"];
        note_verified(&mut f, 5_000);
        assert_eq!(f.failures, 0);
        assert!(load_dub_perf(&dir.join("missing.json")).is_empty());
    }

    /// "DiziLife" and "Dizilife" are one provider: their history is merged on
    /// load and every lookup ignores case, so a failing site cannot escape
    /// its record through a second spelling.
    #[test]
    fn dub_perf_merges_provider_spellings() {
        let mut perf: HashMap<String, DubProvPerf> = HashMap::new();
        perf.insert("DiziLife".into(), DubProvPerf { failures: 9, ..Default::default() });
        perf.insert("Dizilife".into(), DubProvPerf { failures: 12, verified_wins: 1, last_ms: Some(900), ..Default::default() });
        perf.insert("RecTV".into(), DubProvPerf { verified_wins: 11, avg_lock_ms: Some(9_000), ..Default::default() });
        let dir = std::env::temp_dir().join(format!("ks-dubperf-case-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("dub_perf.json");
        save_dub_perf(&path, &perf).unwrap();
        let back = load_dub_perf(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back.len(), 2);
        let life = perf_of(&back, "DIZILIFE").unwrap();
        assert_eq!((life.failures, life.verified_wins, life.last_ms), (21, 1, Some(900)));
        assert_eq!(dub_perf_class(&life), 3);
        assert_eq!(perf_key(&back, "dizilife").map(String::as_str), Some("DiziLife"));
        assert_eq!(perf_of(&back, "rectv").map(|p| dub_perf_class(&p)), Some(0));
        let mut provs = vec![mk_prov("Dizilife", "tr", &["Movie"]), mk_prov("Untried", "tr", &["Movie"]), mk_prov("RecTV", "tr", &["Movie"])];
        rank_dub_providers(&mut provs, false, &back);
        let names: Vec<&str> = provs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["RecTV", "Untried", "Dizilife"]);
    }

    #[test]
    fn dub_perf_proven_slow_avg_ranks_before_untried() {
        let mut provs = vec![
            mk_prov("UntriedA", "tr", &["TvSeries"]),
            mk_prov("ProvenSlow", "tr", &["TvSeries"]),
            mk_prov("UntriedB", "tr", &["TvSeries"]),
        ];
        let mut proven = DubProvPerf {
            verified_wins: 11,
            last_ms: Some(4_000),
            avg_lock_ms: Some(33_000),
            ..Default::default()
        };
        assert!(matches!(dub_perf_class(&proven), 0 | 1));
        let mut perf = HashMap::new();
        perf.insert("ProvenSlow".into(), proven);
        rank_dub_providers(&mut provs, true, &perf);
        let names: Vec<&str> = provs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names[0], "ProvenSlow");

        note_verified(&mut proven, 4_000);
        note_verified(&mut proven, 4_000);
        assert_eq!(dub_perf_class(&proven), 0);
    }

    /// Live `dub_perf.json` shape: RecTV (11 wins, 0 failures, slow average)
    /// ranks before a 0-win/12-failure provider and a 1-win/26-failure one,
    /// and its discovery rank stays ahead of theirs.
    #[test]
    fn dub_perf_proven_rectv_ranks_before_failing_providers() {
        let mut provs = vec![
            mk_prov("DiziBol", "tr", &["TvSeries"]),
            mk_prov("DiziLife", "tr", &["TvSeries"]),
            mk_prov("RecTV", "tr", &["TvSeries"]),
        ];
        let rectv = DubProvPerf { verified_wins: 11, dub_hits: 43, last_ms: Some(1_180), avg_lock_ms: Some(33_856), ..Default::default() };
        let dizibol = DubProvPerf { failures: 12, ..Default::default() };
        let dizilife = DubProvPerf { verified_wins: 1, failures: 26, avg_lock_ms: Some(36_694), ..Default::default() };
        assert_eq!((dub_perf_class(&rectv), dub_perf_class(&dizibol), dub_perf_class(&dizilife)), (1, 3, 3));
        let mut perf = HashMap::new();
        perf.insert("RecTV".into(), rectv);
        perf.insert("DiziBol".into(), dizibol);
        perf.insert("DiziLife".into(), dizilife);
        rank_dub_providers(&mut provs, true, &perf);
        let names: Vec<&str> = provs.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names[0], "RecTV", "{names:?}");
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn dub_preparation_only_refreshes_previous_winner_when_needed() {
        let mut c = DubShowCache { last_win: Some(("show".into(), "provider".into())), ..Default::default() };
        let now = std::time::Instant::now();
        let shows = vec![CachedShow { item_title: "show".into(), url: String::new(), episodes: vec![(1, 2, "data".into())] }];
        c.put("provider", "show", shows.clone(), now);
        assert_eq!(c.refresh_for("other", (1, 2)), None);
        assert_eq!(c.refresh_for("show", (1, 2)), None);
        assert_eq!(c.refresh_for("show", (2, 1)).as_deref(), Some("provider"));
        c.put("provider", "show", shows, now - DUB_CACHE_TTL);
        assert_eq!(c.refresh_for("show", (1, 2)).as_deref(), Some("provider"));
    }

    #[test]
    fn dub_show_cache_honours_ttl_capacity_and_eviction() {
        let mut c = DubShowCache::default();
        let t0 = std::time::Instant::now();
        let show = vec![CachedShow { item_title: "Game of Thrones".into(), url: String::new(), episodes: vec![(1, 2, "ep2".into())] }];
        c.put("RecTV", "imdb:tt0944947", show.clone(), t0);
        assert_eq!(c.get("RecTV", "imdb:tt0944947", t0 + Duration::from_secs(60)), Some(show));
        // Expired past TTL.
        assert_eq!(c.get("RecTV", "imdb:tt0944947", t0 + DUB_CACHE_TTL + Duration::from_secs(1)), None);
        // Bounded to DUB_CACHE_MAX, evicting oldest.
        for i in 0..=DUB_CACHE_MAX {
            let s = vec![CachedShow { item_title: format!("Show {i}"), url: String::new(), episodes: vec![(1, 1, format!("d{i}"))] }];
            c.put("RecTV", &format!("k{i}"), s, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(c.entries.len(), DUB_CACHE_MAX);
        assert_eq!(c.get("RecTV", "k0", t0 + Duration::from_secs(1)), None, "oldest entry evicted");
        assert!(c.get("RecTV", &format!("k{DUB_CACHE_MAX}"), t0 + Duration::from_secs(1)).is_some());
        // Manual eviction (stale loadLinks self-heal).
        c.remove("RecTV", &format!("k{DUB_CACHE_MAX}"));
        assert_eq!(c.get("RecTV", &format!("k{DUB_CACHE_MAX}"), t0 + Duration::from_secs(1)), None);
    }

    #[test]
    fn dub_work_key_prefers_ids_and_normalizes_titles() {
        let base = DubQuery {
            provider: "UHDmovies".into(),
            title: "Game of Thrones!".into(),
            alts: vec![],
            year: Some(2011),
            series: true,
            anime: false,
            season: 1,
            episode: 2,
            ids: crate::services::smartskip::online::Ids::default(),
        };
        assert_eq!(dub_work_key(&base), "title:gameofthrones:s:2011");
        let mut with_imdb = base.clone();
        with_imdb.ids.imdb = Some("tt0944947".into());
        assert_eq!(dub_work_key(&with_imdb), "imdb:tt0944947");
        let mut with_tmdb = base;
        with_tmdb.ids.tmdb = Some("1399".into());
        assert_eq!(dub_work_key(&with_tmdb), "tmdb:s:1399");
    }

    #[test]
    fn build_provs_extracts_lang_and_types_with_missing_metadata_preserved() {
        let path = PathBuf::from("test.cs3");
        let rec = InstalledRecord {
            key: "k".into(),
            name: "RecTV".into(),
            internal_name: "RecTV".into(),
            version: 1,
            repo_url: "https://repo.example".into(),
            repo_id: "r1".into(),
            file: "test.cs3".into(),
            enabled: true,
            installed_at: 0,
            provider_keys: Default::default(),
            sha256: String::new(),
            info_json: None,
            info_sig: None,
        };
        let mut infos = HashMap::new();
        infos.insert(
            path.clone(),
            Some(json!({
                "providers": [
                    { "name": "RecTV", "lang": "tr", "types": ["TvSeries", "Movie"], "hasMainPage": true },
                    { "name": "NoMeta", "hasMainPage": false }
                ]
            })),
        );
        let mut taken = HashSet::new();
        let (provs, _) = build_provs(&[(rec, path)], &infos, |_| "Repo".into(), &mut taken);
        assert_eq!(provs.len(), 2);
        assert_eq!(provs[0].lang, "tr");
        assert_eq!(provs[0].types, vec!["TvSeries", "Movie"]);
        assert_eq!(provs[1].lang, "");
        assert!(provs[1].types.is_empty());
    }

    #[test]
    fn fusion_warm_providers_start_without_cold_loads() {
        let rec = |name: &str| InstalledRecord {
            key: name.into(), name: name.into(), internal_name: name.into(), version: 1,
            repo_url: "https://repo.example".into(), repo_id: "r1".into(), file: format!("{name}.cs3"),
            enabled: true, installed_at: 0, provider_keys: Default::default(), sha256: String::new(),
            info_json: None, info_sig: None,
        };
        let info = |name: &str| json!({ "providers": [{ "name": name, "lang": "tr", "types": ["TvSeries"] }] });
        let (warm, cold) = (PathBuf::from("Warm.cs3"), PathBuf::from("Cold.cs3"));
        let mut scan = FusionScan {
            active: vec![(rec("Warm"), warm.clone()), (rec("Cold"), cold.clone())],
            infos: HashMap::from([(warm.clone(), Some(info("Warm")))]),
            trusted: HashSet::new(),
            taken: HashSet::new(),
            cold: VecDeque::from([cold.clone()]),
        };
        // t=0: the warm plugin's provider is ready; the cold one is not waited for.
        let first: Vec<_> = scan.provs(true, false).into_iter().map(|p| p.engine).collect();
        assert_eq!(first, ["Warm"]);
        // A finished cold load adds only its own provider(s)…
        let joined: Vec<_> = scan.provs_of(cold.clone(), Some(info("Cold")), true, false).into_iter().map(|p| p.engine).collect();
        assert_eq!(joined, ["Cold"]);
        // …a failed one adds none, and both stay known for a later full build.
        assert!(scan.provs_of(PathBuf::from("Gone.cs3"), None, true, false).is_empty());
        let all: Vec<_> = scan.provs(true, false).into_iter().map(|p| p.engine).collect();
        assert_eq!(all, ["Warm", "Cold"]);
        assert_eq!((PER_PROVIDER, DUB_PIPELINES), (Duration::from_secs(70), 6));
        assert!(SLOW_PROVIDER + Duration::from_secs(35) < PER_PROVIDER);
    }

    #[test]
    fn item_store_dedups_and_evicts_unreferenced_items() {
        let mut store = ItemStore::default();
        let a = store.insert(Item { provider: "P".into(), url: "https://a".into(), title: "A1".into(), ..Default::default() });
        let a2 = store.insert(Item { provider: "P".into(), url: "https://a".into(), title: "A2".into(), ..Default::default() });
        assert_eq!(a, a2, "same (provider, url) reuses its key and updates in place");
        assert_eq!(store.get(a).unwrap().title, "A2");
        // Continue-watching progress item stays distinct from plain home card.
        let a_cw = store.insert(Item { provider: "P".into(), url: "https://a".into(), title: "A2".into(), progress: 0.5, ..Default::default() });
        assert_ne!(a, a_cw);
        // Exceed ITEM_CAP and verify unreferenced entries are evicted while kept ones survive.
        let mut keep = HashSet::new();
        keep.insert(a);
        for i in 0..=ITEM_CAP + 32 {
            store.insert(Item { provider: "P".into(), url: format!("https://x/{i}"), title: format!("T{i}"), ..Default::default() });
        }
        store.prune(&keep);
        assert!(store.by_key.len() <= ITEM_CAP);
        assert!(store.get(a).is_some(), "referenced key preserved");
    }

    #[test]
    fn hero_slide_limit_and_duplicates() {
        let slide = HeroCache {
            logo_digest: "a".repeat(64),
            provider: "p".into(), url: "https://example.org/movie".into(), item_title: "A".into(),
            poster: String::new(), headers: vec![], kind: "Movie".into(), year: None, title: "A".into(),
            plot: String::new(), meta: String::new(), provider_display: "p".into(),
            art_url: "https://example.org/a.jpg".into(), art_kind: "backdrop".into(), crop_top: false,
        };
        let mut slides = vec![(0, slide.clone())];
        assert!(!super::can_append_slide(&slides, 0));
        for i in 1..8 {
            assert!(super::can_append_slide(&slides, i));
            slides.push((i, slide.clone()));
        }
        assert!(!super::can_append_slide(&slides, 8));
        assert!(slide.safe());
        let mut unsafe_slide = slide;
        unsafe_slide.headers.push(("Cookie".into(), "private".into()));
        assert!(!unsafe_slide.safe());
    }

    #[test]
    fn hero_cache_roundtrip_and_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("kasmayanstream-hero-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("hero.json");

        let sample = HeroCache {
            logo_digest: "a".repeat(64),
            provider: "RecTV".into(),
            url: "https://example.invalid/movie/1".into(),
            item_title: "Örnek Film".into(),
            poster: "https://example.invalid/p.jpg".into(),
            headers: vec![("Referer".into(), "https://example.invalid/".into())],
            kind: "Movie".into(),
            year: Some(2024),
            title: "Örnek Film".into(),
            plot: "Kısa özet.".into(),
            meta: "2024 · Film".into(),
            provider_display: "RECTV".into(),
            art_url: "https://example.invalid/back.jpg".into(),
            art_kind: HeroArt::Backdrop.as_str().into(),
            crop_top: false,
        };

        let json = serde_json::to_string(&sample).expect("serialize");
        let parsed: HeroCache = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, sample);

        let mut signed = sample.clone();
        signed.art_url.push_str("?signature=private");
        write_hero_cache(&path, &signed);
        assert!(!path.exists());
        write_hero_cache(&path, &sample);
        assert_eq!(read_hero_cache(&path), Some(sample));

        std::fs::write(&path, b"{not valid json").expect("write corrupt");
        assert_eq!(read_hero_cache(&path), None);
        assert_eq!(read_hero_cache(&dir.join("missing.json")), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod plugin_cache_tests {
    use super::*;

    /// `providers()` saves new provider keys from the record it read before
    /// the loads; the metadata cache a load wrote meanwhile must survive it.
    #[test]
    fn saving_provider_keys_keeps_the_plugin_info_cache() {
        let db = Database::in_memory().unwrap();
        let rec = InstalledRecord { key: "repo:plug".into(), name: "Plug".into(), file: "plug.cs3".into(), enabled: true, ..Default::default() };
        db.upsert_installed(&rec).unwrap();
        let mut stale = db.installed_records().unwrap().into_iter().find(|r| r.key == rec.key).unwrap();
        assert!(stale.info_json.is_none());
        db.save_plugin_info(&rec.key, r#"{"providers":[]}"#, "1:2:abc").unwrap();
        stale.provider_keys.insert("Plug".into(), "Plug".into());
        save_provider_keys(&db, &stale);
        let now = db.installed_records().unwrap().into_iter().find(|r| r.key == rec.key).unwrap();
        assert_eq!(now.provider_keys.get("Plug").map(String::as_str), Some("Plug"), "keys saved");
        assert_eq!(now.info_json.as_deref(), Some(r#"{"providers":[]}"#), "info cache kept");
        assert_eq!(now.info_sig.as_deref(), Some("1:2:abc"));
    }

    #[test]
    fn manifest_due_respects_ttl() {
        let base = std::time::Instant::now();
        assert!(manifest_due(None, base));
        assert!(!manifest_due(Some(base), base + Duration::from_secs(10)));
        assert!(manifest_due(Some(base), base + Duration::from_secs(301)));
    }

    #[test]
    fn slow_stall_pick_selects_non_ranged_fast_alternative_within_first_30s_and_penalizes_slow_host() {
        let links = vec![
            serde_json::json!({
                "name": "Pixeldrain Show.S01E01.1080p.WEB-DL",
                "source": "Pixeldrain",
                "url": "https://slow-stall-test.example/v.mkv",
                "quality": 1080
            }),
            serde_json::json!({
                "name": "HubCloud 10Gbps Show.S01E01.1080p.WEB-DL",
                "source": "HubCloud 10Gbps",
                "url": "https://fast-nonranged-test.example/v.mkv",
                "quality": 1080
            }),
        ];
        let ranged = [Some(true), Some(false)];
        sources::note_host_ok("slow-stall-test.example");
        sources::note_host_ok("fast-nonranged-test.example");

        // Early stall (pos <= 30s): non-ranged fast mirror is eligible and picked as same file.
        assert_eq!(slow_stall_pick(&links, &[], 0, &[false, false], &ranged, 12.0), [(1, true)]);
        assert!(sources::host_failed_recently("slow-stall-test.example"), "slow host must be penalized");

        // Past 30s: non-ranged mirror cannot resume, so it is skipped.
        sources::note_host_ok("slow-stall-test.example");
        assert_eq!(slow_stall_pick(&links, &[], 0, &[false, false], &ranged, 45.0), []);
        assert!(sources::host_failed_recently("slow-stall-test.example"), "slow host is still penalized even without alternative");
        sources::note_host_ok("slow-stall-test.example");
    }
}

#[cfg(test)]
mod dub_match_tests {
    use super::*;

    fn ep(season: i64, num: i64, name: &str, data: &str) -> episodes::Ep {
        episodes::Ep { season, num, name: name.into(), data: data.into(), desc: String::new(), meta: String::new(), still: String::new() }
    }

    /// Numbers decide the episode; a provider without them (one season pack
    /// list, MoviesDrive style) is matched by its `SxxEyy`/`1x02` label, not
    /// by the episode's title.
    #[test]
    fn op12_seasons_share_episodes_and_count_history_once() {
        let mut d = Detail { series: true, seasons: vec![1, 2], eps: vec![
            ep(1,1,"a","1"), ep(1,2,"b","2"), ep(2,1,"c","3")
        ].into(), ..Default::default() };
        d.history.insert((1, 1), (true, 0, 0, 0));
        d.history.insert((2, 1), (false, 5, 10, 1));
        let totals = super::season_totals(&d);
        assert_eq!(totals[&1], (2, 1));
        assert_eq!(totals[&2], (1, 0));
        assert!(std::sync::Arc::ptr_eq(&d.eps, &d.clone().eps));
    }

    #[test]
    fn op12_recent_detail_promotes_without_extending_lifetime() {
        let mut st = super::St::default();
        let at = std::time::Instant::now();
        for key in ["a", "b"] {
            st.detail_cache.push(("p".into(), key.into(), at, std::sync::Arc::new(json!({"name":key}))));
        }
        assert!(st.recent_detail("other", "a").is_none());
        assert_eq!(st.recent_detail("p", "a").unwrap()["name"], "a");
        assert_eq!(st.detail_cache[0].1, "b");
        assert_eq!(st.detail_cache[1].2, at);
        st.detail_cache[1].2 = at - super::DETAIL_TTL;
        assert!(st.recent_detail("p", "a").is_none());
    }

    #[test]
    fn episode_numbers_and_labels_win_over_titles() {
        let eps = [ep(1, 1, "Winter Is Coming", "a"), ep(1, 2, "Kral Yolu", "b")];
        assert_eq!(episode_for(&eps, 1, 2).map(|e| e.data.as_str()), Some("b"));
        let pack = [ep(0, 1, "Game.of.Thrones.S01E01.1080p", "x1"), ep(0, 2, "Game.of.Thrones.S01E02.1080p", "x2"), ep(0, 3, "Bölüm", "https://h/got-2x01.mkv")];
        assert_eq!(episode_for(&pack, 1, 2).map(|e| e.data.as_str()), Some("x2"));
        assert_eq!(episode_for(&pack, 2, 1).map(|e| e.data.as_str()), Some("https://h/got-2x01.mkv"));
        assert!(episode_for(&pack, 3, 1).is_none());
        assert!(episode_for(&[ep(1, 2, "S02E02", "x")], 1, 2).is_none());
        assert!(episode_for(&[ep(1, 2, "S02E02", "x")], 2, 2).is_none());
        assert_eq!(sxxeyy("s1e2"), Some((1, 2)));
        assert_eq!(sxxeyy("1080x720"), None, "resolution is not an episode");
        assert_eq!(sxxeyy("Series 01"), None);
    }

    /// One header with no value does not drop the link; the others are kept.
    #[test]
    fn candidate_with_a_null_header_is_kept() {
        let l = json!({ "url": "https://cdn.example/a.m3u8", "referer": "https://site.example/", "headers": { "Origin": null, "User-Agent": "ua", "X": ["a"] } });
        let c = candidate_ctx(&l).expect("kept");
        assert_eq!(c.headers.get("user-agent").map(String::as_str), Some("ua"));
        assert_eq!(c.headers.get("referer").map(String::as_str), Some("https://site.example/"));
        assert!(!c.headers.contains_key("origin"));
    }
}

#[cfg(test)]
mod early_open_identity_tests {
    use super::*;

    #[test]
    fn late_links_append_without_moving_known_ones() {
        let known = vec![json!({ "url": "https://a.example/1.mp4", "name": "A" })];
        let more = vec![
            json!({ "url": "https://a.example/1.mp4", "name": "A again" }),
            json!({ "url": "https://b.example/2.mp4", "name": "B" }),
            json!({ "url": "https://b.example/2.mp4", "name": "B dup" }),
        ];
        let add = new_links(&known, more);
        assert_eq!(add.len(), 1);
        assert_eq!(link_url(&add[0]), "https://b.example/2.mp4");
    }

    #[test]
    fn dead_source_fails_over_fast_but_a_filling_cache_gets_grace() {
        assert!(OPEN_WAIT <= Duration::from_secs(10) && OPEN_WAIT >= Duration::from_secs(8));
        // A slow but alive start still has room: OPEN_GRACE extensions up to OPEN_MAX.
        assert!(OPEN_WAIT + OPEN_GRACE * 2 <= OPEN_MAX);
    }

    fn it(title: &str) -> Item {
        Item { title: title.into(), url: format!("https://x/{title}"), ..Default::default() }
    }

    #[test]
    fn season_cards_of_other_seasons_are_skipped() {
        let items = vec![it("Show (2011) Season 1 1080p"), it("Show (2011) Season 1-8 1080p"), it("Show (2011) Season 2 720p"), it("Show")];
        let got: Vec<String> = season_cards_first(items.clone(), true, 2).into_iter().map(|i| i.title).collect();
        assert_eq!(got, vec!["Show (2011) Season 2 720p", "Show (2011) Season 1-8 1080p"]);
        assert_eq!(season_cards_first(items, false, 0).len(), 2);
    }

    #[test]
    fn release_only_detail_uses_the_card_title() {
        assert_eq!(detail_display_title("720p | 1080p | 2160p", "Dark (2017) Season 1"), "Dark");
        let release = "[18+] Game of Thrones (Season1 – 8) Dual Audio Series 480p | 720p | 1080p";
        assert_eq!(detail_display_title(release, release), "Game of Thrones");
        assert_eq!(detail_display_title("1917", "Other"), "1917");
    }

    #[test]
    fn moviesdrive_style_episode_gets_canonical_identity_for_fusion_skip_and_subs() {
        let answer = json!({
            "name": "Game of Thrones (2011) Season 1 1080p WEB-DL",
            "episodes": [{ "name": "Episode 1 - 1.1GB", "data": "a" }, { "name": "Episode 2 - 1.2GB", "data": "b" }]
        });
        let eps = episodes::parse(&answer);
        let title = "Game of Thrones (2011) Season 1 1080p WEB-DL".to_string();
        let canon = crate::bridge::media_id::parse_title(&title);
        let d = Detail { title, series: true, eps: eps.into(), year: canon.year, canon, ..Default::default() };
        let id = d.identity(1);
        assert_eq!((id.title.as_str(), id.season, id.episode, id.year), ("Game of Thrones", Some(1), Some(2), Some(2011)));
        assert_eq!(d.player_title(1), "Game of Thrones · S01E02");
        let h = sub_hint(&d, 1, crate::bridge::subtitle::SubHint::default());
        assert_eq!((h.query.as_str(), h.season, h.episode, h.year), ("Game of Thrones S01E02", 1, 2, 2011));
        let sk = skip_ctx(&d, 1, "u");
        assert_eq!((sk.title.as_str(), sk.season, sk.episode, sk.year), ("Game of Thrones", Some(1), Some(2), Some(2011)));
        // The raw media_id rule, with no numbers from the provider at all.
        let c = crate::bridge::media_id::canonical_identity(&d.title, None, None, None, "Episode 2 - 1.2GB", None);
        assert_eq!((c.title.as_str(), c.season, c.episode, c.year), ("Game of Thrones", Some(1), Some(2), Some(2011)));
    }

    #[test]
    fn health_long_probes_start_first_without_reordering_ties() {
        let mut jobs = [('a', 0), ('b', 600), ('c', 600), ('d', 0), ('e', 12000)];
        health_order(&mut jobs, |job| job.1);
        assert_eq!(jobs.map(|j| j.0), ['e', 'b', 'c', 'a', 'd']);
    }

    #[test]
    fn health_tally_and_summary_cover_all_variants() {
        let all = [
            Health::Untested,
            Health::Healthy,
            Health::Partial,
            Health::Slow,
            Health::Broken,
            Health::NeedsConfig,
            Health::Empty,
            Health::Transient,
            Health::Incompatible,
        ];
        assert_eq!(all.len(), Health::UI_COUNT);
        let mut tally = [0usize; Health::UI_COUNT];
        for h in all {
            let idx = h.ui() as usize;
            assert!(idx < Health::UI_COUNT, "ui index out of bounds for {h:?}: {idx}");
            if let Some(slot) = tally.get_mut(idx) {
                *slot += 1;
            }
        }
        let s = health_summary(&tally);
        assert_eq!(s, "1 sağlıklı, 2 kısmen/yavaş, 3 geçici/boş/ayar gerekli, 2 bozuk/uyumsuz");
        assert_eq!(health_summary(&[0usize; Health::UI_COUNT]), "");
    }
}


#[cfg(all(test, windows))]
#[test]
#[ignore = "requires a Windows desktop and its own Slint event loop"]
fn scrolled_episode_reveal_and_overlay_idle() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};

    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new().with_winit_event_loop_builder(builder).select().unwrap();
    let ui = MainWindow::new().unwrap();
    ui.set_entering(false);
    // As in main, reapply the app preference after winit reads Windows settings.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(250), move || crate::sync_motion(&weak.unwrap()));
    let sh = ui.global::<Shell>();
    bind_episode_reveal(&ui);
    sh.set_page("detail".into());
    sh.set_d_series(true);
    sh.set_d_episodes(ModelRc::new(VecModel::from(vec![EpisodeItem::default(); 20])));
    ui.window().set_size(slint::LogicalSize::new(1420., 647.));
    // Select Episodes to anchor the tabs, then reveal the third card.
    for (ms, x, y) in [(450, 140., 530.), (950, 710., 281.)] {
        let w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            let ui = w.unwrap();
            let win = ui.window();
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            win.dispatch_event(WindowEvent::PointerMoved { position });
            win.dispatch_event(WindowEvent::PointerPressed { position, button });
            win.dispatch_event(WindowEvent::PointerReleased { position, button });
        });
    }
    // A panel must continue blocking cloak until its exit animation ends.
    let idle = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    for ms in [1200, 1800, 2150, 2550] {
        let w = ui.as_weak();
        let log = idle.clone();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            let ui = w.unwrap();
            let sh = ui.global::<Shell>();
            let mut log = log.borrow_mut();
            match ms {
                1200 => {
                    ui.set_fullscreen(true);
                    ui.set_playing(true);
                    ui.set_has_file(true);
                    ui.set_controls_visible(false);
                }
                1800 => {
                    log.push(ui.get_overlay_idle());
                    sh.set_sk_show(true);
                    log.push(ui.get_overlay_idle());
                    sh.set_sk_show(false);
                    ui.set_active_panel("vision".into());
                    log.push(ui.get_overlay_idle());
                }
                2150 => {
                    ui.set_active_panel("".into());
                    log.push(ui.get_overlay_idle());
                }
                _ => {
                    log.push(ui.get_overlay_idle());
                    slint::quit_event_loop().unwrap();
                }
            }
        });
    }
    ui.run().unwrap();
    let rows = sh.get_d_episodes();
    assert!(rows.row_data(2).unwrap().revealed);
    assert_eq!(rows.iter().filter(|e| e.revealed).count(), 1);
    assert_eq!(*idle.borrow(), [true, false, false, false, true]);
}

// Offline UI exercise for states normally reached only through a provider.
// Run on its own (winit owns the event loop). Only the Slint overlay is sampled.
#[cfg(windows)]
#[cfg(test)]
#[test]
#[ignore = "requires a Windows desktop and its own Slint event loop"]
fn catalogue_player_surfaces() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::winit_030::winit::{event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows};
    let mut builder = EventLoop::with_user_event();
    builder.with_any_thread(true);
    slint::BackendSelector::new().with_winit_event_loop_builder(builder).select().unwrap();
    let ui = MainWindow::new().unwrap();
    ui.set_entering(false);
    // As in main, reapply the app preference after winit reads Windows settings.
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(250), move || crate::sync_motion(&weak.unwrap()));
    ui.window().set_size(slint::LogicalSize::new(1420., 800.));
    ui.set_has_file(true);
    ui.set_controls_visible(true);
    let sh = ui.global::<Shell>();
    sh.set_p_catalog(true);
    sh.set_p_title("Kıyı".into());
    sh.set_p_sub("S1 · B2".into());
    sh.set_p_src_name("Yerel".into());
    sh.set_p_src_quality("1080p".into());
    sh.set_p_src_audio("TR".into());
    sh.set_d_series(true);
    sh.set_d_current_ep(1);
    sh.set_d_episodes(ModelRc::new(VecModel::from((0..300).map(|idx| EpisodeItem {
        idx, num: (idx + 1).to_string().into(), title: format!("{}. Bölüm", idx + 1).into(),
        watched: idx == 0, ..Default::default()
    }).collect::<Vec<_>>())));
    sh.set_sources(ModelRc::new(VecModel::from((0..3).map(|idx| SourceItem {
        idx, name: format!("Kaynak {}", idx + 1).into(), current: idx == 0,
        quality: if idx == 0 { "4K" } else { "1080p" }.into(), range: if idx == 0 { "DV" } else { "" }.into(),
        size: "12,4 GB".into(), cached: idx != 1, dim: idx == 1, ..Default::default()
    }).collect::<Vec<_>>())));
    let pick = std::rc::Rc::new(std::cell::Cell::new(-1));
    let result = pick.clone();
    sh.on_pick_source(move |idx| result.set(idx));
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(310), move || weak.unwrap().set_active_panel("sources".into()));
    for (ms, name) in [(650, "sources"), (1200, "episodes"), (1700, "skip"), (2300, "next")] {
        let w = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            let ui = w.unwrap();
            let sh = ui.global::<Shell>();
            let win = ui.window();
            if let Some(dir) = std::env::var_os("OP09_SHOTS") {
                let buf = win.take_snapshot().unwrap();
                let file = std::path::PathBuf::from(dir).join(format!("{name}.png"));
                image::save_buffer(file, buf.as_bytes(), buf.width(), buf.height(), image::ExtendedColorType::Rgba8).unwrap();
            }
            match name {
                "sources" => {
                    // Third row, above the provider disclosure at the foot of the panel.
                    let position = slint::LogicalPosition::new(1150., 620.);
                    let button = PointerEventButton::Left;
                    win.dispatch_event(WindowEvent::PointerMoved { position });
                    win.dispatch_event(WindowEvent::PointerPressed { position, button });
                    win.dispatch_event(WindowEvent::PointerReleased { position, button });
                    ui.set_active_panel("episodes".into());
                }
                "episodes" => {
                    ui.set_active_panel("".into());
                    sh.set_sk_label("Girişi atla".into());
                    sh.set_sk_show(true);
                }
                "skip" => {
                    sh.set_sk_show(false);
                    sh.set_p_next_label("S1 · B3".into());
                    sh.set_autonext_show(true);
                }
                _ => slint::quit_event_loop().unwrap(),
            }
        });
    }
    ui.run().unwrap();
    assert_eq!(pick.get(), 2);
}

#[test]
fn main_button_says_what_it_does() {
    let min = 60_000;
    assert_eq!(resume_label(Some(("S2".into(), 4)), 20 * min, 38 * min), "S2 B4'ten devam et · 18 dk kaldı");
    assert_eq!(resume_label(None, 20 * min, 38 * min), "Devam et · 18 dk kaldı");
    // No known length, no time.
    assert_eq!(resume_label(None, 20 * min, 0), "Devam et");
    let said = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 113].map(from_suffix);
    assert_eq!(said, ["den", "den", "ten", "ten", "ten", "dan", "den", "den", "dan", "dan",
        "den", "dan", "tan", "den", "tan", "ten", "den", "dan", "den", "ten"]);
}

#[test]
fn pins_move_and_hidden_ones_keep_their_place() {
    let list = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    let mut pins = list("a b c d");
    assert!(move_pin(&mut pins, "a", "c"));
    assert_eq!(pins, list("b c a d"));
    assert!(move_pin(&mut pins, "d", "b"));
    assert_eq!(pins, list("d b c a"));
    assert!(!move_pin(&mut pins, "d", "d") && !move_pin(&mut pins, "x", "b"));
    assert_eq!(pins, list("d b c a"));
}

#[test]
fn only_a_named_turkish_dub_gets_the_badge() {
    assert!(names_turkish_dub("Örnek Film (Türkçe Dublaj)") && names_turkish_dub("Örnek Film TR Dub"));
    assert!(!names_turkish_dub("Örnek Film Dublaj") && !names_turkish_dub("Örnek Film Türkçe Altyazılı"));
    assert!(!names_turkish_dub("Örnek Film") && !names_turkish_dub("English Dub"));
}
