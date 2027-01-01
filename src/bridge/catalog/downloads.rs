//! Titles kept on this disk for watching without a connection.
//!
//! Each one goes through four stages (`services::downloader`): the video, a
//! Turkish dub, a Turkish subtitle, one Matroska file. What it is and how far
//! it is lives in the `downloads` table, without any address or key: those are
//! asked for again from the source when needed. Nothing here polls; rows change
//! when a stage reports something.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::home_cache::sensitive;
use super::{
    begin_playing, candidate_ctx, dedupe_links, detail_from, discover, history_of, images, link_labels, link_ok, link_url, metadata, open_link, pipeline, play_episode, quality_of, query_for,
    runtime, s, short_ep, source_choice, sources, sub_hint, toast, ui_do, AppState, Arc, ComponentHandle, Ctx, Detail, DubLink, Duration, Ep, HashMap, Image, Item, Kind,
    MainWindow, Model, ModelRc, MpvState, Mutex, OnceLock, Path, PathBuf, Playing, Rc, RefCell, SharedString, Shell, SubItem, Value, VecModel, Weak,
};
use crate::bridge::fusion::headless::{self as dubbing, DubFound};
use crate::bridge::subfiles;
use crate::bridge::subtitle::headless as subbing;
use crate::catalog::database::DownloadDbRecord;
use crate::services::downloader::{self as dl, Control, Fail, Progress};
use crate::services::fusion::sync::Source;
use crate::error::LogErr;
use crate::{DownloadItem, DownloadSource};

/// Videos fetched at once, and files worked on at once.
const FETCHES: usize = 2;
const WORKERS: usize = 1;
/// Unfinished ones go on this long after the start, out of its way.
const AFTER_START: Duration = Duration::from_secs(10);
/// A stopped stage may close its file this long before it is dropped.
const GRACE: Duration = Duration::from_secs(3);
/// Sources tried for one video.
const TRIED: usize = 3;
const PARTS: &str = ".turkostream-parts";

// ───────────────────────────── what is kept ─────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Extra {
    #[default]
    Open,
    /// The source's own file has it.
    InFile,
    Ready,
    #[serde(rename = "bulunamadı")]
    Missing,
}

impl Extra {
    const fn there(self) -> bool { matches!(self, Self::InFile | Self::Ready) }
}

/// How the chosen source is found again. Digests only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Pick {
    link: String,
    family: String,
    height: i64,
    /// Its source and name: they stay when the address is a new one.
    file: String,
}

impl Pick {
    fn of(l: &Value) -> Self {
        Self { link: sources::digest(sources::link_id(l)), family: sources::family(l, None), height: sources::height_of(l), file: sources::digest((s(l, "source"), s(l, "name"))) }
    }

    /// 0: this very source … 4: another one of another size.
    fn distance(&self, l: &Value) -> u8 {
        let o = Self::of(l);
        if o.link == self.link { 0 } else if o.height != self.height { 4 } else if o.family != self.family { 3 } else if o.file == self.file { 1 } else { 2 }
    }
}

/// `job_json`: no address, header or key.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Job {
    v: u32,
    profile: String,
    series: bool,
    item_title: String,
    original_title: String,
    year: Option<i32>,
    anime: bool,
    /// IMDb, TMDB, TVDB, MAL, AniList.
    ids: [Option<String>; 5],
    /// "S1 · B2"
    label: String,
    root: PathBuf,
    pick: Option<Pick>,
    /// The source the bytes in the `.part` came from.
    part: String,
    release: String,
    height: i64,
    /// A stream (HLS) cannot go on where it stopped after a restart.
    stream: bool,
    /// Seconds a stream had when it was copied. The copy itself does not tell:
    /// it was written to a pipe.
    secs: Option<f64>,
    want_dub: bool,
    want_sub: bool,
    dub: Extra,
    offset: f64,
    tempo: Option<f64>,
    channels: u32,
    sub: Extra,
    sub_file: String,
}

struct State {
    rec: DownloadDbRecord,
    job: Job,
    /// 0..1 of the running stage.
    part: Option<f64>,
    /// Memory only, they hold addresses: the link the player or the dialog
    /// already has, the dub locked there, what else the source lists.
    hot: Option<Value>,
    locked: Option<DubFound>,
    subs: Vec<SubItem>,
    known: Vec<DubLink>,
    /// Removed: must not come back into the table.
    gone: bool,
}

struct Entry {
    id: String,
    state: Mutex<State>,
    /// A stage goes on only while the run it was started with is this one.
    run: AtomicU64,
    /// A stream paused by the user: it waits instead of starting over.
    held: AtomicBool,
    stop: Notify,
    busy: tokio::sync::Mutex<()>,
    slot: Mutex<Option<OwnedSemaphorePermit>>,
    /// Table writes, one at a time.
    writing: Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

impl Entry {
    fn new(rec: DownloadDbRecord, job: Job) -> Arc<Self> {
        Arc::new(Self {
            id: rec.id.clone(),
            state: Mutex::new(State { rec, job, part: None, hot: None, locked: None, subs: Vec::new(), known: Vec::new(), gone: false }),
            run: AtomicU64::new(0),
            held: AtomicBool::new(false),
            stop: Notify::new(),
            busy: tokio::sync::Mutex::default(),
            slot: Mutex::default(),
            writing: Mutex::default(),
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> { lock(&self.state) }

    fn alive(&self, run: u64) -> bool { self.run.load(Ordering::SeqCst) == run }

    /// Ends the running stage; the new run's number.
    fn end(&self) -> u64 {
        let run = self.run.fetch_add(1, Ordering::SeqCst) + 1;
        self.held.store(false, Ordering::SeqCst);
        self.stop.notify_waiters();
        run
    }

    async fn stopped(&self, run: u64) {
        loop {
            let wake = self.stop.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if !self.alive(run) { return; }
            wake.await;
        }
    }

    fn dir(&self) -> PathBuf { self.st().job.root.join(PARTS).join(&self.id) }
}

struct Queue {
    ctx: Arc<Ctx>,
    app: Arc<AppState>,
    mpv: Arc<MpvState>,
    w: Weak<MainWindow>,
    list: Mutex<Vec<Arc<Entry>>>,
    net: Arc<Semaphore>,
    work: Arc<Semaphore>,
    /// Last answer about the network, asked at most twice a second.
    free: Mutex<Option<(Instant, bool)>>,
    draft: AtomicU64,
}

static QUEUE: OnceLock<Arc<Queue>> = OnceLock::new();

/// What the open dialog is about.
struct Draft {
    gen: u64,
    d: Detail,
    idx: usize,
    links: Vec<Value>,
    subs: Vec<SubItem>,
    task: Option<tokio::task::AbortHandle>,
}

impl Drop for Draft {
    fn drop(&mut self) { if let Some(t) = self.task.take() { t.abort(); } }
}

thread_local! {
    static DRAFT: RefCell<Option<Draft>> = const { RefCell::new(None) };
    static ROWS: Rc<VecModel<DownloadItem>> = Rc::default();
    /// Those of `ROWS` that can be watched: the home page's shelf offline.
    static READY: Rc<VecModel<DownloadItem>> = Rc::default();
    /// The file playing was opened from the home page.
    static FROM_HOME: Cell<bool> = const { Cell::new(false) };
    static POSTERS: RefCell<HashMap<String, Option<Image>>> = RefCell::default();
    /// The title that was open before a file was played.
    static BEFORE: Cell<Option<Detail>> = const { Cell::new(None) };
}

/// An online source's link before its address was asked for: `lazy:…` stands in
/// its place until then.
fn unopened(l: &Value) -> bool { sources::is_lazy(l) && !s(l, "url").starts_with("http") }

// ───────────────────────────── the queue ─────────────────────────────

impl Queue {
    fn find(&self, id: &str) -> Option<Arc<Entry>> { lock(&self.list).iter().find(|e| e.id == id).cloned() }

    /// Whether a download may use the line now: what is watched comes first.
    fn network_free(&self) -> bool {
        let mut last = lock(&self.free);
        if let Some((at, free)) = *last {
            if at.elapsed() < Duration::from_millis(500) { return free; }
        }
        let opening = { let st = self.ctx.st(); st.resolving || st.playing.is_some() && !st.detail.offline };
        let free = self.mpv.get().map_or(!opening, |m| {
            let network = m.get::<bool>("demuxer-via-network").unwrap_or(false);
            if network { crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Preload) } else { !opening }
        });
        *last = Some((Instant::now(), free));
        free
    }

    /// Writes the row as it is now, off this thread.
    fn save(self: &Arc<Self>, e: &Arc<Entry>) {
        let (me, e) = (self.clone(), e.clone());
        runtime().spawn_blocking(move || {
            let _one = lock(&e.writing);
            let rec = {
                let st = e.st();
                if st.gone { return; }
                let mut rec = DownloadDbRecord { job_json: serde_json::to_string(&st.job).ok(), ..st.rec.clone() };
                // Waiting for the user: still so after a restart.
                if e.held.load(Ordering::SeqCst) { "paused".clone_into(&mut rec.status); }
                rec
            };
            me.ctx.db.upsert_download(&rec).log_err("save download");
        });
    }

    /// Changes the entry unless `run` was ended meanwhile, then shows and keeps it.
    fn set(self: &Arc<Self>, e: &Arc<Entry>, run: u64, f: impl FnOnce(&mut State)) -> Result<(), Fail> {
        {
            let mut st = e.st();
            if !e.alive(run) { return Err(Fail::Stopped); }
            f(&mut st);
        }
        self.save(e);
        self.show(e);
        Ok(())
    }

    fn stage(self: &Arc<Self>, e: &Arc<Entry>, run: u64, name: &str) -> Result<(), Fail> {
        self.set(e, run, |s| { s.rec.status = name.to_owned(); s.part = None; })
    }

    fn show(&self, e: &Arc<Entry>) {
        let e = e.clone();
        ui_do(&self.w, move |ui| show_one(ui, &e));
    }

    fn start(self: &Arc<Self>, e: &Arc<Entry>) {
        let run = e.end();
        let _ = self.set(e, run, |s| { "queued".clone_into(&mut s.rec.status); s.rec.error_message = None; s.part = None; });
        let (me, e) = (self.clone(), e.clone());
        runtime().spawn(async move {
            // The run before this one closes its files first.
            let _one = e.busy.lock().await;
            if !e.alive(run) { return; }
            let end = async { e.stopped(run).await; tokio::time::sleep(GRACE).await; };
            let r = tokio::select! {
                r = me.work(&e, run) => r,
                () = end => Err(Fail::Stopped),
            };
            lock(&e.slot).take();
            match r {
                Ok(()) | Err(Fail::Stopped) => {}
                Err(f) => {
                    tracing::warn!(id = %e.id, error = %f, "download: failed");
                    let _ = me.set(&e, run, |s| { "failed".clone_into(&mut s.rec.status); s.rec.error_message = Some(f.to_string()); s.part = None; });
                }
            }
        });
    }

    fn pause(self: &Arc<Self>, e: &Arc<Entry>) {
        let stream = { let st = e.st(); st.job.stream && st.rec.status == "video" };
        if stream {
            e.held.store(true, Ordering::SeqCst);
            lock(&e.slot).take();
            self.save(e);
            self.show(e);
            return;
        }
        let run = e.end();
        let _ = self.set(e, run, |s| "paused".clone_into(&mut s.rec.status));
    }

    fn resume(self: &Arc<Self>, e: &Arc<Entry>) {
        if !e.held.load(Ordering::SeqCst) { self.start(e); return; }
        let (me, e, run) = (self.clone(), e.clone(), e.run.load(Ordering::SeqCst));
        runtime().spawn(async move {
            let Ok(slot) = me.net.clone().acquire_owned().await else { return };
            if !e.alive(run) || !e.held.load(Ordering::SeqCst) { return; }
            *lock(&e.slot) = Some(slot);
            e.held.store(false, Ordering::SeqCst);
            me.save(&e);
            me.show(&e);
        });
    }

    /// Takes it off the list. `file`: with the finished file.
    fn remove(self: &Arc<Self>, e: &Arc<Entry>, file: bool) {
        let (me, e) = (self.clone(), e.clone());
        runtime().spawn(async move {
            if file {
                let (path, root) = { let st = e.st(); (PathBuf::from(&st.rec.file_path), st.job.root.clone()) };
                let gone = tokio::task::spawn_blocking(move || {
                    match std::fs::remove_file(&path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return false,
                        _ => {}
                    }
                    // A series' own folder, once nothing is left in it.
                    if let Some(dir) = path.parent().filter(|d| *d != root) { let _ = std::fs::remove_dir(dir); }
                    true
                }).await.unwrap_or(false);
                if !gone { toast(&me.w, "Dosya silinemedi, başka bir program kullanıyor olabilir"); return; }
            }
            e.end();
            e.st().gone = true;
            lock(&me.list).retain(|x| x.id != e.id);
            ui_do(&me.w, { let me = me.clone(); move |ui| fill(&me, ui) });
            let _one = e.busy.lock().await;
            let row = e.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _one = lock(&row.writing);
                me.ctx.db.delete_download(&row.id).log_err("delete download");
                clear(&row.dir());
            }).await;
        });
    }

    async fn slot(self: &Arc<Self>, of: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, Fail> {
        of.clone().acquire_owned().await.map_err(|_| Fail::Stopped)
    }

    /// The four stages. Each one that is done is not done again.
    async fn work(self: &Arc<Self>, e: &Arc<Entry>, run: u64) -> Result<(), Fail> {
        let dir = e.dir();
        let alive: Arc<dyn Fn() -> bool + Send + Sync> = { let e = e.clone(); Arc::new(move || e.alive(run)) };
        let may: Arc<dyn Fn() -> bool + Send + Sync> = { let (me, e) = (self.clone(), e.clone()); Arc::new(move || !e.held.load(Ordering::SeqCst) && me.network_free()) };
        let progress = { let (me, e) = (self.clone(), e.clone()); move |p: Progress| me.progress(&e, run, p) };
        let ctl = Control { alive: &*alive, may: &*may, progress: &progress };
        let video = dir.join("video.bin");
        if !video.is_file() {
            let slot = self.slot(&self.net).await?;
            *lock(&e.slot) = Some(slot);
            self.stage(e, run, "video")?;
            tokio::fs::create_dir_all(&dir).await?;
            self.video(e, run, &ctl, &dir).await?;
            lock(&e.slot).take();
            self.stage(e, run, "queued")?;
        }
        let _slot = self.slot(&self.work).await?;
        let job = e.st().job.clone();
        let info = look(&video, job.secs).await?;
        let dub = if job.want_dub { Box::pin(self.dub(e, run, &ctl, &dir, &video, &info, (&alive, &may))).await? } else { None };
        if info.of("audio").next().is_none() && dub.is_none() {
            return Err(Fail::Other("bu kaynakta ses yok, başka kaynak seç".into()));
        }
        let sub = if job.want_sub { Box::pin(self.sub(e, run, &dir, &video, &info, &alive)).await? } else { None };
        self.stage(e, run, "mux")?;
        let made = if info.matroska && dub.is_none() && sub.is_none() {
            video
        } else {
            let out = dir.join("video.out.mkv");
            dl::remux(&video, dub.as_ref(), sub.as_deref(), &out, &ctl).await?;
            out
        };
        if !e.alive(run) { return Err(Fail::Stopped); }
        let wanted = PathBuf::from(&e.st().rec.file_path);
        let (place, bytes) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let to = dl::place(&made, &wanted)?;
            let bytes = std::fs::metadata(&to)?.len();
            clear(&dir);
            Ok((to, bytes))
        }).await.map_err(|_| Fail::Stopped)??;
        // The file is there: this counts even if it was paused at this moment.
        {
            let mut st = e.st();
            st.rec.file_path = place.to_string_lossy().into_owned();
            (st.rec.total_bytes, st.rec.downloaded_bytes) = (bytes, bytes);
            "done".clone_into(&mut st.rec.status);
            st.rec.error_message = None;
            st.rec.completed_at = Some(chrono::Utc::now().timestamp());
            (st.part, st.hot, st.locked) = (None, None, None);
            (st.subs, st.known) = (Vec::new(), Vec::new());
        }
        self.save(e);
        self.show(e);
        let st = e.st();
        toast(&self.w, format!("İndirildi · {}", name_of(&st)));
        tracing::info!(id = %e.id, bytes, dub = ?st.job.dub, sub = ?st.job.sub, "download: finished");
        Ok(())
    }

    fn progress(self: &Arc<Self>, e: &Arc<Entry>, run: u64, p: Progress) {
        let learnt = {
            let mut st = e.st();
            if !e.alive(run) { return; }
            let video = st.rec.status == "video";
            #[allow(clippy::cast_precision_loss)]
            let share = p.part.or_else(|| p.total.filter(|t| *t > 0).map(|t| p.done as f64 / t as f64));
            st.part = share;
            if video { st.rec.downloaded_bytes = p.done; }
            let total = p.total.filter(|t| video && st.rec.total_bytes != *t);
            if let Some(t) = total { st.rec.total_bytes = t; }
            total.is_some()
        };
        if learnt { self.save(e); }
        self.show(e);
    }

    // ───────────── stage 1: the video ─────────────

    async fn video(self: &Arc<Self>, e: &Arc<Entry>, run: u64, ctl: &Control<'_>, dir: &Path) -> Result<(), Fail> {
        let mut links: VecDeque<Value> = e.st().hot.clone().into_iter().collect();
        let (mut asked, mut why) = (false, None);
        loop {
            let mut l = match links.pop_front() {
                Some(l) => l,
                None if asked => break,
                None => {
                    asked = true;
                    links = self.links(e).await?.into();
                    links.truncate(TRIED);
                    continue;
                }
            };
            if !e.alive(run) { return Err(Fail::Stopped); }
            if unopened(&l) {
                if let Err(f) = open_link(&self.ctx.remote, &mut l, false).await {
                    why = Some(Fail::Other(f.text));
                    if f.account { break; }
                    continue;
                }
            }
            match self.one(e, run, ctl, dir, &l).await {
                Ok(()) => return Ok(()),
                Err(f @ (Fail::Stopped | Fail::NoSpace { .. })) => return Err(f),
                // The line broke: what arrived is worth more than another source.
                Err(f @ Fail::Other(_)) if std::fs::metadata(dir.join("video.part")).is_ok_and(|m| m.len() > 0) => return Err(f),
                Err(f) => why = Some(f),
            }
        }
        Err(why.unwrap_or_else(|| Fail::Other("indirilebilir bağlantı bulunamadı".into())))
    }

    async fn one(self: &Arc<Self>, e: &Arc<Entry>, run: u64, ctl: &Control<'_>, dir: &Path, l: &Value) -> Result<(), Fail> {
        let Some(ctx) = candidate_ctx(l) else { return Err(Fail::Other("kaynağın bağlantı ayarları desteklenmiyor".into())) };
        let family = sources::family(l, None);
        let part = dir.join("video.part");
        let known = {
            let st = e.st();
            let known = Some(st.rec.total_bytes).filter(|n| *n > 0);
            if known.is_none() && st.job.part != family { let _ = std::fs::remove_file(&part); }
            known
        };
        let mut hls = streamed(l);
        self.set(e, run, |st| {
            st.job.pick = Some(Pick::of(l));
            st.job.part = family;
            st.job.stream = hls;
            st.job.secs = None;
            st.job.height = sources::height_of(l);
            st.job.release = Some(s(l, "name")).filter(|n| !n.contains("://")).unwrap_or_default();
            let mine = crate::services::fusion::provider_tracks(l).into_iter().map(|ctx| DubLink { provider: st.rec.source_api.clone(), title: st.rec.media_title.clone(), ctx, label: None, track: true });
            st.known.retain(|k| !k.track);
            st.known.extend(mine);
        })?;
        tracing::info!(id = %e.id, host = %crate::services::stream_caps::host_of(&ctx.url), hls, "download: video");
        if !hls {
            let renew = || {
                let (me, e, mut l) = (self.clone(), e.clone(), l.clone());
                async move {
                    if sources::is_lazy(&l) && me.ctx.remote.renewable(&s(&l, "lazy")) {
                        open_link(&me.ctx.remote, &mut l, true).await.map_err(|f| f.text)?;
                    } else if sources::is_lazy(&l) {
                        let list = me.links(&e).await.map_err(|f| f.to_string())?;
                        l = list.into_iter().filter_map(|n| Some((likeness(&l, &n)?, n))).min_by_key(|(d, _)| *d).ok_or("kaynak artık listede yok")?.1;
                        if unopened(&l) { open_link(&me.ctx.remote, &mut l, false).await.map_err(|f| f.text)?; }
                    } else {
                        let same = Pick::of(&l);
                        l = me.links(&e).await.map_err(|f| f.to_string())?.into_iter().find(|n| same.distance(n) < 3).ok_or("kaynak artık listede yok")?;
                    }
                    candidate_ctx(&l).ok_or_else(|| "kaynağın bağlantı ayarları desteklenmiyor".to_owned())
                }
            };
            match dl::fetch(ctx.clone(), &part, known, ctl, renew).await {
                Ok(n) => {
                    self.set(e, run, |st| (st.rec.total_bytes, st.rec.downloaded_bytes) = (n, n))?;
                    return keep(&part, dir).await;
                }
                Err(Fail::Playlist) => hls = true,
                Err(f) => return Err(f),
            }
        }
        self.set(e, run, |st| st.job.stream = hls)?;
        let out = dir.join("video.part.mkv");
        let secs = dl::copy_stream(&Source { ctx, stream: None }, false, &out, ctl).await?;
        self.set(e, run, |st| (st.job.stream, st.job.secs) = (false, Some(secs).filter(|n| *n > 0.)))?;
        keep(&out, dir).await
    }

    /// The source's links for this very episode, the wanted one first.
    async fn links(self: &Arc<Self>, e: &Arc<Entry>) -> Result<Vec<Value>, Fail> {
        let other = |t: &str| Fail::Other(t.to_owned());
        let ctx = &self.ctx;
        let _hold = ctx.engine.hold();
        let (rec, job) = { let st = e.st(); (st.rec.clone(), st.job.clone()) };
        let p = ctx.prov(&rec.source_api).await.ok_or_else(|| other("kaynağın eklentisi yüklü değil"))?;
        let d = if let Some(d) = ctx.detail_cached(&p.name, &rec.parent_id) { d } else {
            let d = pipeline::detail(ctx, &p, &rec.parent_id).await.map_err(|_| other("kaynak yanıt vermedi"))?;
            ctx.detail_store(&p.name, &rec.parent_id, &d);
            d
        };
        let d = detail_from(ctx, &item_of(&rec, &job), &d);
        let at = key_of(&rec);
        let idx = (0..d.eps.len()).find(|i| d.ep_key(*i) == at).ok_or_else(|| other("bölüm kaynakta bulunamadı"))?;
        let flight = pipeline::links(ctx, &p, &d.eps[idx].data);
        let reply = tokio::time::timeout(pipeline::links_wait(&p), flight.result()).await.unwrap_or_else(|_| Ok(flight.so_far()));
        let mut answer = reply.map_err(|_| other("kaynak bağlantı vermedi"))?;
        let mut links = usable(&d, idx, &answer);
        if links.is_empty() {
            if let Some((_, v)) = discover::instead(ctx, &d, idx, &links).await { links = usable(&d, idx, &v); answer = v; }
        }
        if links.is_empty() { return Err(other("indirilebilir bağlantı bulunamadı")); }
        let labels = link_labels(&self.app, &d, &links);
        let mut order = source_choice::ranked(&self.app, &d, idx, &links, &labels);
        if let Some(pick) = &job.pick { order.sort_by_key(|i| pick.distance(&links[*i])); }
        {
            let mut st = e.st();
            st.known = order.first().map(|i| dubs(&links, Some(*i), &rec.source_api)).unwrap_or_default();
            st.subs = subfiles::parse_subs(answer.get("subtitles"));
        }
        Ok(order.into_iter().map(|i| links[i].clone()).collect())
    }

    // ───────────── stage 2: the dub ─────────────

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    async fn dub(self: &Arc<Self>, e: &Arc<Entry>, run: u64, ctl: &Control<'_>, dir: &Path, video: &Path, info: &dl::Info, (alive, may): (&Arc<dyn Fn() -> bool + Send + Sync>, &Arc<dyn Fn() -> bool + Send + Sync>)) -> Result<Option<dl::Dub>, Fail> {
        let file = dir.join("video.dub.mka");
        let job = e.st().job.clone();
        let made = |job: &Job, start: f64| dl::Dub { file: file.clone(), start, channels: job.channels, offset: job.offset, tempo: job.tempo };
        match job.dub {
            Extra::InFile | Extra::Missing => return Ok(None),
            Extra::Ready => if let Ok(i) = dl::inspect(&file).await { return Ok(Some(made(&job, i.start))); },
            Extra::Open => {}
        }
        if info.turkish("audio").is_some() {
            self.set(e, run, |s| s.job.dub = Extra::InFile)?;
            return Ok(None);
        }
        self.stage(e, run, "dub")?;
        // What the player had locked, else a search of its own.
        let locked = e.st().locked.take();
        for own in [true, false] {
            let found = if own { locked.clone() } else {
                let (rec, job, known) = { let st = e.st(); (st.rec.clone(), st.job.clone(), st.known.clone()) };
                let Some(duration) = info.duration.filter(|d| *d > 0.) else { break };
                let query = query_for(&detail_of(&self.ctx, &rec, &job, vec![ep_of(&rec, "")]), 0);
                let sound = info.of("audio").find(|a| a.default).or_else(|| info.of("audio").next()).map(|a| (a.index, a.lang.clone()));
                Box::pin(dubbing::headless_dub(dubbing::Ask { video, duration, sound, query, known, alive: alive.clone(), may: may.clone() })).await
            };
            if !e.alive(run) { return Err(Fail::Stopped); }
            let Some(f) = found else { continue };
            match dl::copy_stream(&Source { ctx: f.ctx.clone(), stream: Some(f.stream) }, true, &file, ctl).await {
                Ok(_) => {}
                Err(f @ (Fail::Stopped | Fail::NoSpace { .. })) => return Err(f),
                Err(why) => { tracing::warn!(id = %e.id, error = %why, "download: dub could not be fetched"); continue; }
            }
            let Ok(i) = dl::inspect(&file).await else { continue };
            self.set(e, run, |s| {
                s.job.dub = Extra::Ready;
                (s.job.offset, s.job.tempo, s.job.channels) = (f.offset, f.tempo, f.channels);
            })?;
            return Ok(Some(made(&e.st().job, i.start)));
        }
        self.set(e, run, |s| s.job.dub = Extra::Missing)?;
        Ok(None)
    }

    // ───────────── stage 3: the subtitle ─────────────

    async fn sub(self: &Arc<Self>, e: &Arc<Entry>, run: u64, dir: &Path, video: &Path, info: &dl::Info, alive: &Arc<dyn Fn() -> bool + Send + Sync>) -> Result<Option<PathBuf>, Fail> {
        let (rec, job, offered) = { let st = e.st(); (st.rec.clone(), st.job.clone(), st.subs.clone()) };
        match job.sub {
            Extra::InFile | Extra::Missing => return Ok(None),
            Extra::Ready if dir.join(&job.sub_file).is_file() => return Ok(Some(dir.join(&job.sub_file))),
            Extra::Ready | Extra::Open => {}
        }
        self.stage(e, run, "sub")?;
        let d = detail_of(&self.ctx, &rec, &job, vec![ep_of(&rec, "")]);
        let hint = sub_hint(&d, 0, crate::bridge::subtitle::SubHint { release: job.release.clone(), ..Default::default() });
        let translate = self.app.with(|s, _| s.smart_sub.translate_consent && s.smart_sub.auto_translate_embedded).unwrap_or(false);
        let got = Box::pin(subbing::turkish(subbing::Ask { video, info, hint, offered, dir, translate, alive: alive.clone() })).await;
        let (state, file) = match got {
            subbing::Got::InFile => (Extra::InFile, None),
            subbing::Got::Made(p) => (Extra::Ready, Some(p)),
            subbing::Got::Nothing => (Extra::Missing, None),
        };
        self.set(e, run, |s| {
            s.job.sub = state;
            s.job.sub_file = file.as_deref().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        })?;
        Ok(file)
    }

    // ───────────── adding ─────────────

    fn folder(&self) -> PathBuf {
        let set = self.app.with(|s, _| s.download_dir.clone()).unwrap_or_default();
        if set.is_empty() { default_folder() } else { set.into() }
    }

    /// Queues episodes `eps` of `d`; what the user is told.
    fn add(self: &Arc<Self>, d: &Detail, eps: &[usize], ask: &Asked) -> String {
        if sensitive(&d.item.url) { return "Bu başlığın adresi geçici bir anahtar taşıyor, indirilemez".into(); }
        let root = self.folder();
        let size = ask.link.as_ref().and_then(|(l, _)| l["size"].as_u64()).unwrap_or(0);
        if let Some(free) = nearest(&root).and_then(|p| dl::free_space(&p)) {
            let need = size.saturating_mul(eps.len() as u64 + 1);
            if size > 0 && free < need { return format!("Diskte yer yok: yaklaşık {} gerekli, {} boş", dl::size_text(need), dl::size_text(free)); }
        }
        let (now, profile) = (chrono::Utc::now().timestamp(), self.ctx.db.active_profile());
        let mut new = Vec::new();
        for &i in eps {
            let (season, num) = d.ep_key(i);
            let there = lock(&self.list).iter().find(|e| {
                let st = e.st();
                st.rec.parent_id == d.item.url && st.rec.source_api == d.item.provider && key_of(&st.rec) == (season, num)
            }).cloned();
            if let Some(e) = there {
                // Finished once, but its file was moved or deleted since.
                let lost = { let st = e.st(); st.rec.status == "done" && !Path::new(&st.rec.file_path).is_file() };
                if !lost { continue; }
                self.remove(&e, false);
            }
            let id = d.identity(i);
            let episode = d.series.then(|| (narrow(id.season.unwrap_or(1)), narrow(id.episode.unwrap_or(num))));
            let title = if id.title.is_empty() { d.title.clone() } else { id.title };
            let file = dl::target(&root, &title, id.year.or(d.year), episode);
            let link = ask.link.as_ref();
            let job = Job {
                v: 1,
                profile: profile.clone(),
                series: d.series,
                item_title: d.item.title.clone(),
                original_title: d.original_title.clone(),
                year: d.year,
                anime: d.anime,
                ids: [&d.ids.imdb, &d.ids.tmdb, &d.ids.tvdb, &d.ids.mal, &d.ids.anilist].map(Clone::clone),
                label: if d.series { short_ep(d, i) } else { String::new() },
                root: root.clone(),
                pick: link.map(|(l, _)| Pick::of(l)),
                height: link.map_or(0, |(l, _)| sources::height_of(l)),
                want_dub: ask.dub,
                want_sub: ask.sub,
                ..Job::default()
            };
            let rec = DownloadDbRecord {
                id: sources::digest((&d.item.provider, &d.item.url, season, num, now))[..16].to_owned(),
                parent_id: d.item.url.clone(),
                source_api: d.item.provider.clone(),
                media_title: d.title.clone(),
                episode_title: Some(d.eps[i].name.clone()).filter(|n| !n.is_empty()),
                season_num: Some(narrow(season)),
                episode_num: Some(narrow(num)),
                tv_type: d.item.kind.clone(),
                poster_url: Some(d.poster.clone()).filter(|p| !p.is_empty() && !sensitive(p)),
                file_path: file.to_string_lossy().into_owned(),
                total_bytes: 0,
                downloaded_bytes: 0,
                status: "queued".into(),
                error_message: None,
                job_json: None,
                created_at: now,
                completed_at: None,
            };
            let e = Entry::new(rec, job);
            if let Some((l, _)) = link.filter(|(_, at)| *at == i) {
                let mut st = e.st();
                st.hot = Some(l.clone());
                st.locked.clone_from(&ask.locked);
                st.subs.clone_from(&ask.subs);
                st.known.clone_from(&ask.known);
            }
            new.push(e);
        }
        let Some(first) = new.first() else { return "Zaten indirilenler arasında".into() };
        let text = if new.len() == 1 { format!("İndirme sırasına alındı · {}", name_of(&first.st())) } else { format!("{} bölüm indirme sırasına alındı", new.len()) };
        lock(&self.list).splice(0..0, new.iter().cloned());
        for e in &new { self.start(e); }
        text
    }
}

/// The answers of the dialog, or what the player has.
#[derive(Default)]
struct Asked {
    /// The chosen link and the episode it belongs to; `None` = the best one.
    link: Option<(Value, usize)>,
    dub: bool,
    sub: bool,
    locked: Option<DubFound>,
    subs: Vec<SubItem>,
    known: Vec<DubLink>,
}

// ───────────────────────────── small parts ─────────────────────────────

fn narrow(n: i64) -> i32 { i32::try_from(n).unwrap_or(0) }

fn key_of(rec: &DownloadDbRecord) -> (i64, i64) { (rec.season_num.unwrap_or(0).into(), rec.episode_num.unwrap_or(0).into()) }

fn default_folder() -> PathBuf { dirs::video_dir().unwrap_or_else(crate::brand::data_dir).join(crate::brand::NAME) }

/// The closest folder above `p` that exists.
fn nearest(p: &Path) -> Option<PathBuf> { p.ancestors().find(|a| a.is_dir()).map(Path::to_path_buf) }

/// The working folder of a download, and the one they share once it is empty.
fn clear(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    if let Some(parts) = dir.parent() { let _ = std::fs::remove_dir(parts); }
}

/// A whole video becomes `video.bin`; anything else is thrown away.
async fn keep(made: &Path, dir: &Path) -> Result<(), Fail> {
    let ok = match dl::inspect(made).await {
        Ok(i) if i.of("video").next().is_some() => Ok(()),
        Ok(_) => Err(Fail::Other("kaynaktan video yerine başka bir dosya geldi".into())),
        Err(e) => Err(e),
    };
    if ok.is_err() { let _ = tokio::fs::remove_file(made).await; } else { tokio::fs::rename(made, dir.join("video.bin")).await?; }
    ok
}

/// A playlist, not a file.
fn streamed(l: &Value) -> bool {
    let kind = s(l, "type").to_ascii_uppercase();
    let url = link_url(l).to_ascii_lowercase();
    let end = url.split(['?', '#']).next().and_then(|p| p.rsplit_once('.')).map(|(_, e)| e);
    ["M3U8", "HLS", "DASH"].contains(&kind.as_str()) || matches!(end, Some("m3u8" | "mpd"))
}

/// Whether `new`, of a list asked for again, is the file `old` was: `None` it
/// is not, else the lower the surer. The rest of the bytes will come from it.
fn likeness(old: &Value, new: &Value) -> Option<u8> {
    if s(old, "source") != s(new, "source") || sources::height_of(old) != sources::height_of(new) { return None; }
    let hash = |l: &Value| Some(s(l, "videoHash")).filter(|h| !h.is_empty());
    if let (Some(a), Some(b)) = (hash(old), hash(new)) { return (a == b).then_some(0); }
    let size = |l: &Value| l["size"].as_u64().filter(|n| *n > 0);
    let sized = match (size(old), size(new)) {
        (Some(a), Some(b)) if a != b => return None,
        (Some(_), Some(_)) => true,
        _ => false,
    };
    match (s(old, "name") == s(new, "name"), sized) {
        (true, true) => Some(1),
        (true, false) => Some(2),
        (false, true) => Some(3),
        (false, false) => None,
    }
}

/// What is in the fetched video; its length from the copy when the file has none.
async fn look(video: &Path, secs: Option<f64>) -> Result<dl::Info, Fail> {
    let mut info = dl::inspect(video).await?;
    info.duration = info.duration.filter(|d| *d > 0.).or(secs);
    Ok(info)
}

fn usable(d: &Detail, idx: usize, answer: &Value) -> Vec<Value> {
    dedupe_links(answer["links"].as_array().into_iter().flatten().filter(|l| link_ok(l) && !sources::not_cached(l) && source_choice::matches_episode(d, idx, l)).cloned().collect())
}

/// The other links whose names promise a Turkish dub.
fn dubs(links: &[Value], but: Option<usize>, provider: &str) -> Vec<DubLink> {
    links.iter().enumerate()
        .filter(|(i, l)| Some(*i) != but && !link_url(l).is_empty())
        .filter_map(|(_, l)| {
            let label = sources::fusion_label_for(l, None, Some(provider));
            let link = DubLink { provider: provider.to_owned(), title: sources::title_of(l), ctx: candidate_ctx(l)?, label, track: false };
            link.lang().maybe_turkish().then_some(link)
        })
        .collect()
}

fn item_of(rec: &DownloadDbRecord, job: &Job) -> Item {
    Item {
        provider: rec.source_api.clone(),
        url: rec.parent_id.clone(),
        title: if job.item_title.is_empty() { rec.media_title.clone() } else { job.item_title.clone() },
        poster: rec.poster_url.clone().unwrap_or_default(),
        kind: rec.tv_type.clone(),
        year: job.year.map(i64::from),
        ..Item::default()
    }
}

fn ep_of(rec: &DownloadDbRecord, data: &str) -> Ep {
    let (season, num) = key_of(rec);
    Ep { season, num, name: rec.episode_title.clone().unwrap_or_default(), data: data.to_owned(), desc: String::new(), meta: String::new(), still: String::new() }
}

/// The title as its page had it, with `eps` for its episodes.
fn detail_of(ctx: &Ctx, rec: &DownloadDbRecord, job: &Job, eps: Vec<Ep>) -> Detail {
    let item = item_of(rec, job);
    let mut ids = crate::services::smartskip::online::Ids::default();
    for (to, id) in [&mut ids.imdb, &mut ids.tmdb, &mut ids.tvdb, &mut ids.mal, &mut ids.anilist].into_iter().zip(&job.ids) { to.clone_from(id); }
    let ids = ids.sanitized();
    Detail {
        original_title: job.original_title.clone(),
        title: rec.media_title.clone(),
        poster: item.poster.clone(),
        series: job.series,
        seasons: super::episodes::seasons(&eps),
        eps: eps.into(),
        history: history_of(ctx, &rec.parent_id, &rec.media_title),
        ids,
        year: job.year,
        anime: job.anime,
        canon: crate::bridge::media_id::parse_title(&super::detail_display_title(&rec.media_title, &item.title)),
        item,
        offline: true,
        ..Detail::default()
    }
}

fn name_of(st: &State) -> String {
    if st.job.label.is_empty() { st.rec.media_title.clone() } else { format!("{} · {}", st.rec.media_title, st.job.label) }
}

/// What the row says about its stage, and in which tone (`HealthPill`).
fn badge(st: &State, held: bool) -> (String, i32) {
    #[allow(clippy::cast_possible_truncation)]
    let pct = |t: &str| st.part.map_or_else(|| t.to_owned(), |p| format!("{t} %{}", (p * 100.).clamp(0., 100.) as i32));
    match st.rec.status.as_str() {
        "video" if held => (pct("Duraklatıldı"), 3),
        "video" => (pct("İndiriliyor"), 2),
        "dub" => ("Dublaj eşitleniyor".into(), 2),
        "sub" => ("Altyazı eşitleniyor".into(), 2),
        "mux" => (pct("Paketleniyor"), 2),
        "paused" => (pct("Duraklatıldı"), 3),
        "failed" => ("Hata".into(), 4),
        "done" => {
            let has: Vec<_> = [(st.job.dub, "TR Dublaj"), (st.job.sub, "TR Altyazı")].into_iter().filter(|(x, _)| x.there()).map(|(_, t)| t).collect();
            (if has.is_empty() { "Hazır".into() } else { format!("Hazır ({})", has.join(" · ")) }, 1)
        }
        _ => ("Sırada".into(), 3),
    }
}

/// The quiet line of the row: size, and what was not found or went wrong.
fn note(st: &State) -> String {
    let mut out = Vec::new();
    if st.job.height > 0 { out.push(if st.job.height >= 2160 { "4K".into() } else { format!("{}p", st.job.height) }); }
    let (done, total) = (st.rec.downloaded_bytes, st.rec.total_bytes);
    if total > 0 && done > 0 && done < total { out.push(format!("{} / {}", dl::size_text(done), dl::size_text(total))); }
    else if total.max(done) > 0 { out.push(dl::size_text(total.max(done))); }
    if let Some(e) = &st.rec.error_message { out.push(e.clone()); }
    if st.job.dub == Extra::Missing { out.push("Dublaj bulunamadı".into()); }
    if st.job.sub == Extra::Missing { out.push("Altyazı bulunamadı".into()); }
    out.join("  ·  ")
}

// ───────────────────────────── the page ─────────────────────────────

fn row(e: &Entry) -> DownloadItem {
    let held = e.held.load(Ordering::SeqCst);
    let st = e.st();
    let (badge, tone) = badge(&st, held);
    let status = st.rec.status.as_str();
    let poster = st.rec.poster_url.as_ref().and_then(|p| POSTERS.with_borrow(|c| c.get(p).cloned().flatten()));
    let stopped = held || matches!(status, "paused" | "failed");
    #[allow(clippy::cast_possible_truncation)]
    DownloadItem {
        id: e.id.as_str().into(),
        title: st.rec.media_title.as_str().into(),
        sub: match (&st.job.label, &st.rec.episode_title) { (l, Some(n)) if !l.is_empty() => format!("{l} — {n}"), (l, _) => l.clone() }.into(),
        badge: badge.into(),
        tone,
        note: note(&st).into(),
        progress: st.part.unwrap_or(0.) as f32,
        done: status == "done",
        can_pause: !stopped && status != "done",
        can_resume: stopped,
        has_poster: poster.is_some(),
        poster: poster.unwrap_or_default(),
    }
}

fn show_one(ui: &MainWindow, e: &Arc<Entry>) {
    // Behind the player nobody sees them; they are filled again after it.
    if ui.get_has_file() || !matches!(ui.global::<Shell>().get_page().as_str(), "library" | "home") { return; }
    let new = row(e);
    // Not listed: another profile's, as `fill` decided.
    let listed = ROWS.with(|rows| {
        let at = rows.iter().position(|r| r.id == new.id);
        if let Some(i) = at { rows.set_row_data(i, new.clone()); }
        at.is_some()
    });
    if !listed || !new.done { return; }
    READY.with(|ready| match ready.iter().position(|r| r.id == new.id) {
        Some(i) => ready.set_row_data(i, new),
        None => ready.insert(0, new),
    });
}

/// A child's profile lists what was downloaded in it.
fn fill(me: &Arc<Queue>, ui: &MainWindow) {
    let own = metadata::kids::on().then(|| me.ctx.db.active_profile());
    let list: Vec<_> = lock(&me.list).iter().filter(|e| own.as_ref().is_none_or(|p| e.st().job.profile == *p)).cloned().collect();
    ROWS.with(|rows| {
        rows.set_vec(list.iter().map(|e| row(e)).collect::<Vec<_>>());
        ui.global::<Shell>().set_downloads(ModelRc::from(rows.clone()));
        READY.with(|ready| {
            ready.set_vec(rows.iter().filter(|r| r.done).collect::<Vec<_>>());
            ui.global::<Shell>().set_downloads_ready(ModelRc::from(ready.clone()));
        });
    });
    let px = 2 * 48 * ui.window().scale_factor().ceil() as u32;
    for url in list.iter().filter_map(|e| e.st().rec.poster_url.clone()) {
        if POSTERS.with_borrow_mut(|c| c.contains_key(&url) || c.insert(url.clone(), None).is_some()) { continue; }
        let (me, w) = (me.clone(), ui.as_weak());
        runtime().spawn(async move {
            let Ok(buf) = images::load(url.clone(), Vec::new(), Kind::Fit(px)).await else { return };
            ui_do(&w, move |ui| {
                POSTERS.with_borrow_mut(|c| c.insert(url.clone(), Some(Image::from_rgba8(buf))));
                let same: Vec<_> = lock(&me.list).iter().filter(|e| e.st().rec.poster_url.as_deref() == Some(url.as_str())).cloned().collect();
                for e in &same { show_one(ui, e); }
            });
        });
    }
}

pub(super) fn show(ctx: &Arc<Ctx>, ui: &MainWindow) {
    restore(ctx);
    if let Some(me) = QUEUE.get() { fill(me, ui); }
}

/// The home page's shelf, of the profile that is in now.
pub(super) fn shelf(ui: &MainWindow) {
    if let Some(me) = QUEUE.get() { fill(me, ui); }
}

/// The title that was open before a file was played is the open one again.
pub(super) fn restore(ctx: &Ctx) {
    let mut st = ctx.st();
    if st.playing.is_some() || !(st.detail.offline || st.detail.shared.is_some()) { return; }
    st.detail = BEFORE.take().unwrap_or_default();
    st.detail_gen += 1;
    st.detail_ready = None;
}

/// `d` takes the open title's place for the player; `restore` undoes it.
pub(super) fn stand_in(ctx: &Ctx, d: Detail) {
    let mut st = ctx.st();
    let before = st.swap_detail(d);
    if !before.offline && before.shared.is_none() { BEFORE.set(Some(before)); }
}

/// Back from the player, to the page the file was opened from.
pub(super) fn left(ctx: &Arc<Ctx>, ui: &MainWindow) {
    ui.global::<Shell>().set_page(if FROM_HOME.take() { "home" } else { "library" }.into());
    show(ctx, ui);
}

/// Plays a finished download, and after it the next episodes that are there.
fn open(me: &Arc<Queue>, ui: &MainWindow, e: &Arc<Entry>) {
    let (rec, job) = { let st = e.st(); (st.rec.clone(), st.job.clone()) };
    if !Path::new(&rec.file_path).is_file() {
        toast(&me.w, "Dosya bulunamadı: taşınmış veya silinmiş olabilir");
        return;
    }
    let mut files: Vec<(DownloadDbRecord, i64)> = lock(&me.list).iter().filter_map(|x| {
        let st = x.st();
        (st.rec.status == "done" && st.rec.parent_id == rec.parent_id && st.rec.source_api == rec.source_api).then(|| (st.rec.clone(), st.job.height))
    }).collect();
    files.sort_by_key(|(r, _)| key_of(r));
    let idx = files.iter().position(|(r, _)| r.id == rec.id).unwrap_or(0);
    let d = detail_of(&me.ctx, &rec, &job, files.iter().map(|(r, _)| ep_of(r, &r.file_path)).collect());
    super::leave_playing(&me.ctx, &me.mpv);
    FROM_HOME.set(ui.global::<Shell>().get_page() == "home");
    stand_in(&me.ctx, d);
    play_episode(&me.ctx, ui, &me.mpv, &me.app, idx);
}

/// `play_episode` for a title whose episodes are files.
pub(super) fn play_file(ctx: &Arc<Ctx>, ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>, idx: usize) {
    pipeline::save_switch(ctx, mpv, idx);
    let d = {
        let mut st = ctx.st();
        for t in [st.preload_task.take(), st.late_task.take()].into_iter().flatten() { t.abort(); }
        st.detail.clone()
    };
    let Some(ep) = d.eps.get(idx) else { return };
    super::dub_next::stop();
    let sh = ui.global::<Shell>();
    sh.set_autonext_show(false);
    sh.set_d_series(d.series);
    let link = serde_json::json!({ "name": "İndirilen dosya", "url": ep.data });
    let url = link_url(&link);
    if !Path::new(&url).is_file() {
        toast(&ui.as_weak(), "Dosya bulunamadı: taşınmış veya silinmiş olabilir");
        return;
    }
    let p = Playing {
        detail_ep: idx, url, links: vec![link], subs: Vec::new(), current: 0, labels: vec![None], failed: vec![false], retries: 0,
        verified: HashMap::new(), seek_ok: HashMap::new(), last_family: None, start_order: vec![0], show: d.title.clone(), profile: ctx.db.active_profile(),
    };
    begin_playing(ctx, ui, mpv, app, &d, p, String::new(), pipeline::Times::play());
}

// ───────────────────────────── the dialog ─────────────────────────────

fn close(ui: &MainWindow) {
    DRAFT.take();
    ui.global::<Shell>().set_dl_show(false);
}

fn ask(me: &Arc<Queue>, ui: &MainWindow, idx: i32) {
    let d = me.ctx.st().detail.clone();
    let idx = usize::try_from(idx).unwrap_or_else(|_| super::main_target(&d).0);
    if d.offline || idx >= d.eps.len() { return; }
    let sh = ui.global::<Shell>();
    let gen = me.draft.fetch_add(1, Ordering::SeqCst) + 1;
    let season = season_of(&d, idx).len();
    sh.set_dl_title(d.player_labels(idx).0.into());
    sh.set_dl_sub(if d.series { short_ep(&d, idx) } else { d.year.map(|y| y.to_string()).unwrap_or_default() }.into());
    sh.set_dl_season_count(i32::try_from(season).unwrap_or(0));
    sh.set_dl_season(false);
    sh.set_dl_rows(ModelRc::default());
    sh.set_dl_pick(-1);
    sh.set_dl_busy(true);
    sh.set_dl_text(SharedString::new());
    show_folder(me, ui);
    sh.set_dl_show(true);
    let (mine, w, data, provider) = (me.clone(), ui.as_weak(), d.eps[idx].data.clone(), d.item.provider.clone());
    let work = { let d = d.clone(); async move {
        let _hold = mine.ctx.engine.hold();
        let put = |answer: &Value, last: bool| {
            let links = usable(&d, idx, answer);
            let labels = link_labels(&mine.app, &d, &links);
            let order = source_choice::ranked(&mine.app, &d, idx, &links, &labels);
            let links: Vec<_> = order.iter().map(|i| links[*i].clone()).collect();
            let rows: Vec<_> = order.iter().zip(&links).map(|(i, l)| source_row(l, labels[*i].as_ref().map(|l| l.0.as_str()), &d.title)).collect();
            let subs = subfiles::parse_subs(answer.get("subtitles"));
            ui_do(&w, move |ui| offer(ui, gen, links, subs, rows, last));
        };
        let Some(p) = mine.ctx.prov(&provider).await else { put(&Value::Null, true); return };
        let flight = pipeline::links(&mine.ctx, &p, &data);
        let ok = |l: &Value| link_ok(l) && source_choice::matches_episode(&d, idx, l);
        if let Ok(Ok(v)) = tokio::time::timeout(pipeline::links_wait(&p), flight.start_links(ok)).await { put(&v, false); }
        let v = tokio::time::timeout(pipeline::links_wait(&p), flight.result()).await.unwrap_or_else(|_| Ok(flight.so_far()));
        put(&v.unwrap_or_default(), true);
    } };
    let task = runtime().spawn(work).abort_handle();
    DRAFT.set(Some(Draft { gen, d, idx, links: Vec::new(), subs: Vec::new(), task: Some(task) }));
}

fn source_row(l: &Value, label: Option<&str>, show: &str) -> DownloadSource {
    let (name, range, mut size) = if sources::is_lazy(l) { sources::facts(l) } else { (sources::display_title(l, Some(show)), String::new(), String::new()) };
    if let Some(n) = l["size"].as_u64().filter(|n| *n > 0) { size = dl::size_text(n); }
    let detail: Vec<_> = [sources::display_detail(l, label), range].into_iter().filter(|t| !t.is_empty()).collect();
    DownloadSource { name: name.into(), detail: detail.join(" · ").into(), quality: quality_of(l).into(), size: size.into() }
}

/// New links for the open dialog. A choice already made stays made.
fn offer(ui: &MainWindow, gen: u64, links: Vec<Value>, subs: Vec<SubItem>, rows: Vec<DownloadSource>, last: bool) {
    DRAFT.with_borrow_mut(|draft| {
        let Some(draft) = draft.as_mut().filter(|d| d.gen == gen) else { return };
        let sh = ui.global::<Shell>();
        let chosen = usize::try_from(sh.get_dl_pick()).ok().and_then(|i| draft.links.get(i)).map(sources::link_id);
        let at = chosen.and_then(|id| links.iter().position(|l| sources::link_id(l) == id)).and_then(|i| i32::try_from(i).ok()).unwrap_or(-1);
        (draft.links, draft.subs) = (links, subs);
        sh.set_dl_rows(ModelRc::new(VecModel::from(rows)));
        sh.set_dl_pick(at);
        sh.set_dl_busy(!last);
        if last && draft.links.is_empty() { sh.set_dl_text("İndirilebilir kaynak bulunamadı. Başka bir sağlayıcı deneyin.".into()); }
    });
}

/// The episodes of the season `idx` is in.
fn season_of(d: &Detail, idx: usize) -> Vec<usize> {
    if !d.series { return vec![idx]; }
    (0..d.eps.len()).filter(|i| d.eps[*i].season == d.eps[idx].season).collect()
}

fn confirm(me: &Arc<Queue>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    let text = DRAFT.with_borrow(|draft| {
        let draft = draft.as_ref()?;
        let pick = usize::try_from(sh.get_dl_pick()).ok().filter(|i| *i < draft.links.len());
        let ask = Asked {
            link: pick.map(|i| (draft.links[i].clone(), draft.idx)),
            dub: sh.get_dl_dub(),
            sub: sh.get_dl_tr(),
            locked: None,
            subs: draft.subs.clone(),
            known: dubs(&draft.links, pick, &draft.d.item.provider),
        };
        let eps = if sh.get_dl_season() { season_of(&draft.d, draft.idx) } else { vec![draft.idx] };
        Some(me.add(&draft.d, &eps, &ask))
    });
    close(ui);
    if let Some(t) = text { toast(&me.w, t); }
    fill(me, ui);
}

/// "İndir" in the player: this very source, with the dub that is locked.
fn current(me: &Arc<Queue>) {
    let (d, idx, ask) = {
        let st = me.ctx.st();
        let Some(p) = st.playing.as_ref().filter(|_| !st.detail.offline) else { return };
        let provider = &st.detail.item.provider;
        (st.detail.clone(), p.detail_ep, Asked {
            link: Some((p.links[p.current].clone(), p.detail_ep)),
            dub: true,
            sub: true,
            locked: dubbing::locked(&p.url),
            subs: p.subs.clone(),
            known: dubs(&p.links, Some(p.current), provider),
        })
    };
    let text = me.add(&d, &[idx], &ask);
    toast(&me.w, text);
}

fn show_folder(me: &Queue, ui: &MainWindow) {
    let (dir, w) = (me.folder(), ui.as_weak());
    let sh = ui.global::<Shell>();
    sh.set_dl_folder(dir.to_string_lossy().as_ref().into());
    sh.set_dl_folder_set(me.app.with(|s, _| !s.download_dir.is_empty()).unwrap_or(false));
    // A sleeping disk answers late.
    runtime().spawn_blocking(move || {
        let free = nearest(&dir).and_then(|p| dl::free_space(&p)).map(|n| format!("{} boş", dl::size_text(n))).unwrap_or_default();
        ui_do(&w, move |ui| ui.global::<Shell>().set_dl_free(free.into()));
    });
}

fn set_folder(me: &Arc<Queue>, ui: &MainWindow, dir: &str) {
    let _ = me.app.with(|s, _| dir.clone_into(&mut s.download_dir));
    crate::bridge::persist::save_debounced(&me.app);
    show_folder(me, ui);
}

fn act(me: &Arc<Queue>, ui: &MainWindow, id: &str, what: &str) {
    let Some(e) = me.find(id) else { return };
    let done = e.st().rec.status == "done";
    match what {
        "pause" if !done => me.pause(&e),
        "resume" if !done => me.resume(&e),
        "cancel" if !done => me.remove(&e, false),
        "delete" if done => me.remove(&e, true),
        "play" if done => open(me, ui, &e),
        _ => {}
    }
}

/// The table's rows. What was under way when the program ended is queued again;
/// rows of older builds, which only had an address, are left alone.
fn load(rows: Vec<DownloadDbRecord>) -> Vec<Arc<Entry>> {
    rows.into_iter().filter_map(|mut rec| {
        let job: Job = serde_json::from_str(rec.job_json.as_deref()?).ok()?;
        if !matches!(rec.status.as_str(), "done" | "paused" | "failed") { rec.status = "queued".into(); }
        Some(Entry::new(rec, job))
    }).collect()
}

pub(super) fn wire(ctx: &Arc<Ctx>, app: &Arc<AppState>, mpv: &Arc<MpvState>, ui: &MainWindow) {
    let me = Arc::new(Queue {
        ctx: ctx.clone(),
        app: app.clone(),
        mpv: mpv.clone(),
        w: ui.as_weak(),
        list: Mutex::default(),
        net: Arc::new(Semaphore::new(FETCHES)),
        work: Arc::new(Semaphore::new(WORKERS)),
        free: Mutex::default(),
        draft: AtomicU64::new(0),
    });
    if QUEUE.set(me.clone()).is_err() { return; }
    show_folder(&me, ui);
    let sh = ui.global::<Shell>();
    let on = |f: fn(&Arc<Queue>, &MainWindow)| { let me = me.clone(); move || if let Some(ui) = me.w.upgrade() { f(&me, &ui); } };
    sh.on_dl_open({ let me = me.clone(); move |i| if let Some(ui) = me.w.upgrade() { ask(&me, &ui, i); } });
    sh.on_dl_close(on(|_, ui| close(ui)));
    sh.on_dl_start(on(confirm));
    sh.on_dl_now(on(|me, _| current(me)));
    sh.on_dl_act({ let me = me.clone(); move |id, what| if let Some(ui) = me.w.upgrade() { act(&me, &ui, &id, &what); } });
    sh.on_dl_default_folder(on(|me, ui| set_folder(me, ui, "")));
    sh.on_dl_pick_folder(on(|me, _| {
        let me = me.clone();
        crate::bridge::pick_async(|| crate::bridge::dialog().pick_folder(), move |dir| {
            if let Some(ui) = me.w.upgrade() { set_folder(&me, &ui, &dir.to_string_lossy()); }
        });
    }));
    runtime().spawn(async move {
        let db = me.clone();
        let rows = tokio::task::spawn_blocking(move || db.ctx.db.get_all_downloads().unwrap_or_default()).await.unwrap_or_default();
        lock(&me.list).extend(load(rows));
        ui_do(&me.w, { let me = me.clone(); move |ui| fill(&me, ui) });
        tokio::time::sleep(AFTER_START).await;
        let waiting: Vec<_> = lock(&me.list).iter().filter(|e| e.st().rec.status == "queued" && e.run.load(Ordering::SeqCst) == 0).cloned().collect();
        for e in &waiting { me.start(e); }
    });
}

#[cfg(test)]
#[path = "downloads_tests.rs"]
mod tests;
