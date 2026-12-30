//! "Keşfet": a home page that is never empty. A provider that lists and
//! describes titles by itself (`showcase`) and takes the links of a title from
//! the user's Stremio addons and `.cs3` providers, in the order they chose.
//!
//! It is not part of the provider lists: search, the pickers and Fusion's scan
//! never see it. Each link names in `via` the provider it really came from.

use std::time::Instant;

use tokio::task::JoinSet;

use super::pipeline::Found;
use super::*;
use crate::services::metadata::showcase::{self, Shelf, Title};

pub(super) const NAME: &str = "Keşfet";
const PATH: &str = "discover:";
/// The play button leads to the extensions page on this answer.
pub(super) const NO_SOURCE: &str = "Oynatmak için bir kaynak gerekir. Bir Stremio eklentisi veya CloudStream deposu ekleyin.";
/// Addons get this long before the `.cs3` providers are asked instead.
const ADDONS_WAIT: Duration = Duration::from_secs(14);
/// The `.cs3` providers get this long before the addons are asked instead.
const PLUGINS_WAIT: Duration = Duration::from_secs(30);
/// The last side to be asked gets this long: every enabled provider may be tried.
const PLUGINS_LAST_WAIT: Duration = Duration::from_secs(60);
/// One provider's search for the title, so a slow site does not hold a place.
const FIND_WAIT: Duration = Duration::from_secs(25);
/// `.cs3` providers asked at once.
const PLUGINS_AT_ONCE: usize = 4;
/// Outer bound on one `loadLinks` of this page: both sides, one after the other.
pub(super) const LINKS_WAIT: Duration = Duration::from_secs(80);
/// Works whose working provider is remembered in this session.
const WORKS_KEPT: usize = 200;

/// What the home page shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum View {
    #[default]
    Discover,
    CloudStream,
    Stremio,
}

/// Whose links a title of this page plays first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Order {
    #[default]
    Auto,
    Stremio,
    CloudStream,
}

const VIEWS: [(View, &str); 3] = [(View::Discover, "discover"), (View::CloudStream, "cloudstream"), (View::Stremio, "stremio")];
const ORDERS: [(Order, &str); 3] = [(Order::Auto, "auto"), (Order::Stremio, "stremio"), (Order::CloudStream, "cloudstream")];

/// A saved name or a place in the list, else the default.
fn named<T: Copy + Default>(all: &[(T, &str)], id: &str) -> T {
    all.iter().find(|x| x.1 == id).map_or_else(T::default, |x| x.0)
}

fn place<T: Copy + PartialEq>(all: &[(T, &'static str)], v: T) -> (i32, &'static str) {
    all.iter().enumerate().find(|(_, x)| x.0 == v).map_or((0, all[0].1), |(i, x)| (i as i32, x.1))
}

fn at<T: Copy + Default>(all: &[(T, &str)], i: i32) -> T {
    usize::try_from(i).ok().and_then(|i| all.get(i)).map_or_else(T::default, |x| x.0)
}

/// Where the titles of this page are played from: one choice for all of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Choice {
    #[default]
    Auto,
    Addon(String),
    Plugin(String),
    /// One side first; the other one only when it has nothing that plays.
    Addons,
    Plugins,
}

impl Choice {
    fn of(id: &str) -> Self {
        match id.split_once(':') {
            Some(("addon", a)) if !a.is_empty() => Self::Addon(a.to_owned()),
            Some(("cs3", p)) if !p.is_empty() => Self::Plugin(p.to_owned()),
            None if id == "addons" => Self::Addons,
            None if id == "plugins" => Self::Plugins,
            _ => Self::Auto,
        }
    }
    fn id(&self) -> String {
        match self {
            Self::Auto => String::new(),
            Self::Addon(a) => format!("addon:{a}"),
            Self::Plugin(p) => format!("cs3:{p}"),
            Self::Addons => "addons".into(),
            Self::Plugins => "plugins".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// All addons, or one by id.
    Addons(Option<String>),
    /// The providers by speed, or one by name.
    Plugins(Option<String>),
}

fn plan(choice: &Choice, order: Order, addons: bool, plugins: bool) -> Vec<Step> {
    let (a, p) = (addons.then_some(Step::Addons(None)), plugins.then_some(Step::Plugins(None)));
    match (choice, order) {
        (Choice::Addon(id), _) => vec![Step::Addons(Some(id.clone()))],
        (Choice::Plugin(name), _) => vec![Step::Plugins(Some(name.clone()))],
        (Choice::Plugins, _) | (Choice::Auto, Order::CloudStream) => p.into_iter().chain(a).collect(),
        (Choice::Addons | Choice::Auto, _) => a.into_iter().chain(p).collect(),
    }
}

/// The side to ask when nothing opens on the one these links came from. `None`
/// for a source the user picked by name.
fn other_side(choice: &Choice, tried: &[Value]) -> Option<Choice> {
    if tried.is_empty() || !matches!(choice, Choice::Auto | Choice::Addons | Choice::Plugins) { return None; }
    let (mut addons, mut plugins) = (false, false);
    for l in tried {
        if via(l) == Some(remote::STREMIO) { addons = true } else { plugins = true }
    }
    match (addons, plugins) {
        (true, false) => Some(Choice::Plugins),
        (false, true) => Some(Choice::Addons),
        // Both were asked already.
        _ => None,
    }
}

/// The user's choices. Its lock is never held while another one is taken.
#[derive(Default)]
pub(super) struct Discover(Mutex<Chosen>);

#[derive(Default)]
struct Chosen {
    view: View,
    order: Order,
    source: Choice,
    /// `dub_work_key` -> the `.cs3` provider that played it.
    works: HashMap<String, String>,
}

impl Discover {
    fn st(&self) -> std::sync::MutexGuard<'_, Chosen> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn choice(&self) -> Choice {
        self.st().source.clone()
    }

    /// Two choices make two requests, so an answer never serves the other.
    pub(super) fn ask(&self, params: &mut Value) {
        let st = self.st();
        // The addons are tried in the user's own order when they are the pick.
        let order = if st.source == Choice::Addons { Order::Stremio } else { st.order };
        params["source"] = st.source.id().into();
        params["order"] = place(&ORDERS, order).1.into();
    }

    fn worked(&self, work: &str) -> Option<String> {
        self.st().works.get(work).cloned()
    }

    fn note_work(&self, work: &str, provider: &str) {
        let mut st = self.st();
        if st.works.len() >= WORKS_KEPT && !st.works.contains_key(work) { st.works.clear(); }
        st.works.insert(work.to_owned(), provider.to_owned());
    }

    /// The providers the home page draws from; `None` = the first `.cs3` ones.
    /// A choice that names the Stremio side only says nothing about the `.cs3`
    /// page, so that page starts with its defaults instead of empty.
    pub(super) fn scope(&self, home_sel: Option<&[String]>) -> Option<Vec<String>> {
        match self.view() {
            View::Discover => Some(vec![NAME.to_owned()]),
            View::Stremio => Some(remote::names().to_vec()),
            View::CloudStream => {
                let chosen = home_sel?;
                let own: Vec<String> = chosen.iter().filter(|n| !remote::names().contains(n)).cloned().collect();
                (chosen.is_empty() || !own.is_empty()).then_some(own)
            }
        }
    }

    /// Provider pages know no age rating, so a child's home page is this one.
    pub(super) fn view(&self) -> View {
        if metadata::kids::on() { View::Discover } else { self.st().view }
    }
}

pub(super) fn prov() -> Prov {
    Prov {
        name: NAME.into(),
        engine: NAME.into(),
        path: PathBuf::from(PATH),
        plugin: "TMDB".into(),
        repo: String::new(),
        lang: String::new(),
        types: vec!["Movie".into(), "TvSeries".into()],
        has_main: true,
        sections: Vec::new(),
    }
}

pub(super) fn named_prov(name: &str) -> Option<Prov> {
    (name == NAME).then(prov)
}

pub(super) fn handles(p: &Prov) -> bool {
    p.path.as_path() == Path::new(PATH)
}

/// `discover:series:tmdb:1399` -> (true, "tmdb:1399").
fn parse(url: &str) -> Option<(bool, &str)> {
    let (kind, id) = url.strip_prefix(PATH)?.split_once(':')?;
    let known = showcase::is_imdb(id) || id.strip_prefix("tmdb:").is_some_and(|n| n.parse::<u64>().is_ok());
    (known && matches!(kind, "movie" | "series")).then_some((kind == "series", id))
}

const fn kind_id(series: bool) -> &'static str {
    if series { "series" } else { "movie" }
}

const fn kind_name(series: bool, anime: bool) -> &'static str {
    match (series, anime) {
        (true, true) => "Anime",
        (true, false) => "TvSeries",
        (false, true) => "AnimeMovie",
        (false, false) => "Movie",
    }
}

fn page(shelves: &[Shelf]) -> Value {
    let card = |(series, r): &(bool, metadata::Record)| {
        json!({
            "url": format!("{PATH}{}:{}", kind_id(*series), showcase::key(r)),
            "name": r.title,
            "posterUrl": r.poster,
            "type": kind_name(*series, false),
            "year": r.year,
            "score": r.rating.parse::<f64>().ok(),
        })
    };
    let sections: Vec<Value> = shelves.iter().map(|s| json!({ "name": s.name, "items": s.titles.iter().map(card).collect::<Vec<_>>(), "error": null })).collect();
    json!({ "sections": sections })
}

fn detail(url: &str, series: bool, id: &str, t: &Title) -> Value {
    let r = &t.record;
    // The id addons know. A title without one is still found by its name.
    let known = if t.imdb.is_empty() { id } else { &t.imdb };
    let data = format!("{PATH}{}:{known}", kind_id(series));
    let some = |x: &str| (!x.is_empty()).then(|| x.to_owned());
    let mut v = json!({
        "url": url,
        "name": r.title,
        "originalTitle": some(&r.original),
        "posterUrl": r.poster,
        "backgroundPosterUrl": r.backdrop,
        "logoUrl": r.logo,
        "type": kind_name(series, t.anime),
        "year": r.year,
        "duration": (t.minutes > 0).then_some(t.minutes),
        "score": r.rating.parse::<f64>().ok(),
        "tags": r.genres,
        "plot": r.plot,
        "showStatus": t.ongoing.map(|on| if on { "Ongoing" } else { "Completed" }),
        "actors": r.cast.iter().map(|c| json!({ "name": c })).collect::<Vec<_>>(),
        "recommendations": r.similar.iter().map(|c| json!({ "name": c })).collect::<Vec<_>>(),
        "syncIds": { "imdb": some(&t.imdb), "tmdb": some(&t.tmdb) },
    });
    if series {
        v["episodes"] = t
            .episodes
            .iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "season": e.season,
                    "episode": e.number,
                    "data": format!("{data}:{}:{}", e.season, e.number),
                    "date": e.date,
                    "description": e.plot,
                    "posterUrl": some(&e.still),
                })
            })
            .collect();
    } else {
        v["dataUrl"] = data.into();
    }
    v
}

pub(super) async fn call(ctx: &Arc<Ctx>, method: &str, params: Value, found: Arc<Found>) -> Result<Value, String> {
    let text = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or_default();
    match method {
        "mainPage" => {
            let shelves = showcase::shelves().await;
            if shelves.is_empty() { return Err("TMDB ve Cinemeta yanıt vermedi. İnternet bağlantınızı denetleyin.".into()); }
            Ok(page(&shelves))
        }
        "load" => {
            let url = text("url");
            let (series, id) = parse(url).ok_or("Bilinmeyen içerik")?;
            let t = showcase::title(series, id).await.ok_or("Bilgiler alınamadı. Bağlantınızı denetleyip yeniden deneyin.")?;
            Ok(detail(url, series, id, &t))
        }
        "loadLinks" => {
            let alone = params["alone"] == true;
            links(ctx, text("data"), Choice::of(text("source")), named(&ORDERS, text("order")), alone, found).await
        }
        _ => Err("Bu sağlayıcı bunu desteklemiyor".into()),
    }
}

fn plays(l: &Value) -> bool {
    link_ok(l) && !sources::not_cached(l)
}

async fn links(ctx: &Arc<Ctx>, data: &str, choice: Choice, order: Order, alone: bool, found: Arc<Found>) -> Result<Value, String> {
    let rest = data.strip_prefix(PATH).ok_or("Bilinmeyen içerik")?;
    let (kind, id) = rest.split_once(':').ok_or("Bilinmeyen içerik")?;
    let addons = ctx.remote.stream_addons(kind, id);
    let on = enabled_plugins(ctx).await;
    let choice = settled(choice, &addons, on.as_ref());
    let mut steps = plan(&choice, order, !addons.is_empty(), on.is_some());
    // The other side was asked just before.
    if alone { steps.retain(|s| matches!(s, Step::Addons(_)) == (choice == Choice::Addons)); }
    if steps.is_empty() { return Err(NO_SOURCE.into()); }
    let stremio = format!("stremio:{rest}");
    let mut why: Vec<String> = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let start = Instant::now();
        let last = i + 1 == steps.len();
        let r = match step {
            Step::Addons(only) => {
                let ask = ctx.remote.clone().stremio_links(&stremio, only.as_deref(), order == Order::Stremio, found.clone());
                let limit = if last { LOAD_LINKS_TIMEOUT } else { ADDONS_WAIT };
                tokio::time::timeout(limit, ask).await.unwrap_or_else(|_| Err("Stremio eklentileri zamanında yanıt vermedi.".into())).map(|_| ())
            }
            Step::Plugins(only) => from_plugins(ctx, data, only.as_deref(), if last { PLUGINS_LAST_WAIT } else { PLUGINS_WAIT }, &found).await,
        };
        let answer = found.answer();
        let ready = answer["links"].as_array().is_some_and(|l| l.iter().any(plays));
        tracing::info!(addons = matches!(step, Step::Addons(_)), ready, ms = start.elapsed().as_millis() as u64, "discover: source step");
        if ready { return Ok(finished(answer)); }
        if let Err(e) = r { why.push(e); }
    }
    let answer = found.answer();
    // Only sources TorBox does not hold: listed, dimmed.
    if answer["links"].as_array().is_some_and(|l| !l.is_empty()) { return Ok(finished(answer)); }
    why.dedup();
    Err(if why.is_empty() { "Bu içerik için kaynak bulunamadı.".into() } else { why.join("\n") })
}

fn finished(mut answer: Value) -> Value {
    answer["completed"] = true.into();
    answer
}

/// The first `.cs3` provider that has the title and gives a link that plays.
async fn from_plugins(ctx: &Arc<Ctx>, data: &str, only: Option<&str>, limit: Duration, found: &Arc<Found>) -> Result<(), String> {
    let q = {
        let st = ctx.st();
        let d = &st.detail;
        let i = d.eps.iter().position(|e| e.data == data).ok_or("İçerik bilgisi hazır değil.")?;
        query_for(d, i)
    };
    let work = dub_work_key(&q);
    let end = tokio::time::Instant::now() + limit;
    let queue = tokio::time::timeout_at(end, async {
        match only {
            Some(name) => Queue::one(ctx.prov(name).await),
            None => Queue::all(ctx, &q).await,
        }
    });
    let Ok(queue) = queue.await else { return Err("CloudStream eklentileri zamanında yüklenmedi.".into()) };
    if queue.waiting.is_empty() && !queue.growing { return Err("Bu içeriği arayabilecek bir CloudStream eklentisi yok.".into()); }
    let asked = Arc::new(Asked { work: work.clone(), q, names: tokio::sync::OnceCell::default(), won: OnceLock::new(), settled: tokio::sync::Notify::default(), found: found.clone() });
    let _ = tokio::time::timeout_at(end, ask_all(ctx, &asked, queue)).await;
    if let Some(name) = asked.won.get() { ctx.discover.note_work(&work, name); }
    match (asked.won.get(), only) {
        (Some(name), _) => {
            tracing::info!(provider = %name, "discover: plugin source");
            Ok(())
        }
        (None, Some(name)) => Err(format!("“{}” bu içerik için kaynak vermedi.", identity::provider_display(name))),
        (None, None) => Err("CloudStream eklentileri bu içeriği bulamadı.".into()),
    }
}

/// Whether a provider may hold the title. One that names no kind, or only
/// kinds that say nothing ("Others"), is asked too.
/// Asian series are series here, whatever the title's language.
fn suits(types: &[String], series: bool, anime: bool) -> bool {
    let vague = |t: &String| !is_film(t) && !is_series(t) && !matches!(t.as_str(), "Documentary" | "Live" | "NSFW" | "Music" | "AudioBook" | "Audio" | "Podcast");
    dub_kind_for(types, series, anime) || types.iter().any(|t| vague(t) || (series && t == "AsianDrama"))
}

/// The provider that played this work before comes first, then those seen
/// working, by their speed, before the unknown ones; those in Turkish first
/// among equals.
fn fastest_first(list: &mut [Prov], perf: &HashMap<String, DubProvPerf>, worked: Option<&str>) {
    let now = Instant::now();
    list.sort_by_cached_key(|p| {
        let pf = perf_of(perf, &p.name).unwrap_or_default();
        (
            worked != Some(p.name.as_str()),
            pf.retry_after.is_some_and(|at| at > now),
            dub_perf_class(&pf),
            !crate::services::fusion::turkish_tag(&p.lang),
            pf.last_ms.unwrap_or(u64::MAX),
        )
    });
}

/// The providers still to be asked. Plugins that load late join it.
struct Queue {
    waiting: VecDeque<Prov>,
    seen: HashSet<String>,
    /// Some enabled plugins have not told their providers yet.
    growing: bool,
}

impl Queue {
    fn one(p: Option<Prov>) -> Self {
        Self { waiting: p.into_iter().collect(), seen: HashSet::new(), growing: false }
    }

    /// Every enabled provider that suits the title. The search page's own
    /// filter (`search_off`) says nothing about playing.
    async fn all(ctx: &Arc<Ctx>, q: &DubQuery) -> Self {
        let mut queue = Self { waiting: VecDeque::new(), seen: HashSet::new(), growing: false };
        queue.join(ctx, q, ctx.plugin_provs(None).await);
        // Plugins that failed to load once are not kept out for the session.
        if queue.waiting.is_empty() && !queue.growing && ctx.forget_failed_plugins() {
            queue.join(ctx, q, ctx.plugin_provs(None).await);
        }
        queue
    }

    fn join(&mut self, ctx: &Ctx, q: &DubQuery, all: Vec<Prov>) {
        let mut new: Vec<Prov> = all.into_iter().filter(|p| suits(&p.types, q.series, q.anime) && self.seen.insert(p.name.clone())).collect();
        let perf = dub_perf().lock().map(|m| m.clone()).unwrap_or_default();
        let work = dub_work_key(q);
        let worked = ctx.discover.worked(&work).or_else(|| dub_show_cache().lock().ok()?.winner(&work).map(str::to_owned));
        fastest_first(&mut new, &perf, worked.as_deref());
        // Those that do not say they have such titles are asked last.
        new.sort_by_key(|p| worked.as_deref() != Some(p.name.as_str()) && !dub_kind_for(&p.types, q.series, q.anime));
        self.waiting.extend(new);
        self.growing = ctx.plugins_loading();
    }
}

/// Asks the queue, a few at a time, until one has a link that plays.
async fn ask_all(ctx: &Arc<Ctx>, asked: &Arc<Asked>, mut queue: Queue) {
    let mut jobs: JoinSet<()> = JoinSet::new();
    let mut handles: Vec<(String, tokio::task::AbortHandle)> = Vec::new();
    let mut settled = false;
    loop {
        while asked.won.get().is_none() && jobs.len() < PLUGINS_AT_ONCE {
            let Some(p) = queue.waiting.pop_front() else { break };
            let (ctx, asked, name) = (ctx.clone(), asked.clone(), p.name.clone());
            handles.push((name, jobs.spawn(async move { Box::pin(asked.one(&ctx, &p)).await })));
        }
        let grows = queue.growing && asked.won.get().is_none();
        if jobs.is_empty() && !grows { return; }
        tokio::select! {
            () = asked.settled.notified(), if !settled => {
                settled = true;
                let won = asked.won.get();
                for (_, h) in handles.iter().filter(|(n, _)| Some(n) != won) { h.abort(); }
            }
            Some(_) = jobs.join_next() => {}
            all = ctx.grown_plugin_provs(), if grows => queue.join(ctx, &asked.q, all),
        }
    }
}

/// One search over several providers.
struct Asked {
    q: DubQuery,
    work: String,
    names: tokio::sync::OnceCell<Option<metadata::dub::Titles>>,
    /// The provider whose link came first; the others stop.
    won: OnceLock<String>,
    settled: tokio::sync::Notify,
    found: Arc<Found>,
}

impl Asked {
    fn known(&self, p: &Prov) -> Option<String> {
        let shows = dub_show_cache().lock().ok()?.get(&p.name, &self.work, Instant::now())?;
        data_in(&shows, &self.q)
    }

    /// The series was found before, but without this episode: it may have come
    /// out since, so the same pages are read again.
    async fn renewed<F, R>(&self, p: &Prov, call: &F) -> Option<String>
    where F: Fn(&'static str, Value) -> R + Sync, R: std::future::Future<Output = pipeline::Reply> + Send {
        if !self.q.series { return None; }
        let mut shows = dub_show_cache().lock().ok()?.get(&p.name, &self.work, Instant::now())?;
        for show in shows.iter_mut().filter(|s| !s.url.is_empty()) {
            let Ok(d) = call("load", json!({ "url": show.url })).await else { continue };
            let mut eps = episodes::parse(&d);
            eps.sort_by_key(|e| !crate::services::fusion::Lang::of("", &e.name).maybe_turkish());
            if eps.is_empty() { continue; }
            show.episodes = cached_episodes(&eps);
            if data_in(std::slice::from_ref(show), &self.q).is_some() { break; }
        }
        let data = data_in(&shows, &self.q)?;
        tracing::info!(provider = %p.name, "discover: episode list renewed");
        if let Ok(mut c) = dub_show_cache().lock() { c.put(&p.name, &self.work, shows, Instant::now()); }
        Some(data)
    }

    async fn one(&self, ctx: &Arc<Ctx>, p: &Prov) {
        let mut data = self.known(p);
        if data.is_none() {
            let call = |method: &'static str, v: Value| {
                let flight = pipeline::request(ctx, p, None, method, v);
                let limit = Duration::from_secs(if method == "load" { 18 } else { 16 });
                async move { tokio::time::timeout(limit, flight.result()).await.unwrap_or_else(|_| Err("zaman aşımı".into())) }
            };
            let titles = async {
                Box::pin(self.names.get_or_init(|| async { Box::pin(tokio::time::timeout(TITLE_WAIT, local_titles(&self.q, None))).await.ok()?.ok()? })).await.clone()
            };
            data = self.renewed(p, &call).await;
            if data.is_none() {
                let _ = tokio::time::timeout(FIND_WAIT, Box::pin(search_dubs(p, &self.q, None, &self.work, None, call, titles, None))).await;
                data = self.known(p);
            }
        }
        let Some(data) = data else { return };
        let flight = pipeline::links(ctx, p, &data);
        self.relay(&p.name, &flight).await;
    }

    /// Looks a title up at one plugin and gives the links it finds, a moment
    /// after the first ones came.
    async fn alone(self: Arc<Self>, ctx: &Arc<Ctx>, p: &Prov) -> Value {
        tokio::select! {
            () = self.one(ctx, p) => {}
            () = async { self.settled.notified().await; tokio::time::sleep(EARLY_LINKS).await } => {}
        }
        self.found.answer()
    }

    /// Passes the links on as the plugin finds them.
    async fn relay(&self, name: &str, flight: &pipeline::Flight) {
        let (mut mark, mut sent) = (0, HashSet::new());
        loop {
            let last = flight.done();
            let answer = if last { flight.result().await.unwrap_or_else(|_| flight.so_far()) } else { flight.so_far() };
            let part = |k: &str| answer[k].as_array().cloned().unwrap_or_default();
            let links: Vec<Value> = part("links").into_iter().filter(link_ok).collect();
            if !links.is_empty() {
                if self.won.get_or_init(|| name.to_owned()) != name { return; }
                self.settled.notify_one();
                for mut l in links {
                    if !sent.insert(sources::digest((s(&l, "url"), s(&l, "name")))) { continue; }
                    l["via"] = name.into();
                    self.found.add(false, l);
                }
                for sub in part("subtitles") {
                    if sent.insert(sources::digest(("sub", s(&sub, "url")))) { self.found.add(true, sub); }
                }
            }
            if last { return; }
            mark = flight.more(mark).await;
        }
    }
}

/// The asked episode (or the film) among the titles a search matched.
fn data_in(shows: &[CachedShow], q: &DubQuery) -> Option<String> {
    shows.iter().flat_map(|s| &s.episodes).find(|(s, e, _)| !q.series || (*s, *e) == (q.season, q.episode)).map(|x| x.2.clone())
}

/// The provider a link really came from.
/// What `p` has for a title it was not opened from.
pub(super) async fn ask_at(ctx: &Arc<Ctx>, p: &Prov, q: DubQuery) -> Value {
    Arc::new(Asked { work: dub_work_key(&q), q, names: tokio::sync::OnceCell::default(), won: OnceLock::new(), settled: tokio::sync::Notify::default(), found: Arc::default() }).alone(ctx, p).await
}

pub(super) fn via(l: &Value) -> Option<&str> {
    l["via"].as_str().filter(|v| !v.is_empty())
}

/// Nothing of the first side opens: the links of the other one, unless the
/// user picked the source themselves.
pub(super) async fn instead(ctx: &Arc<Ctx>, d: &Detail, idx: usize, tried: &[Value]) -> Option<(Arc<pipeline::Flight>, Value)> {
    let data = &d.eps.get(idx)?.data;
    if d.item.provider != NAME { return None; }
    let other = other_side(&source_of(ctx, data).await, tried)?;
    tracing::info!(to = %other.id(), "discover: nothing opens, asking the other side");
    let flight = pipeline::request(ctx, &prov(), None, "loadLinks", json!({ "data": data, "timeoutMs": LINKS_MS, "source": other.id(), "order": "auto", "alone": true }));
    let ok = |l: &Value| plays(l) && source_choice::matches_episode(d, idx, l);
    let answer = tokio::time::timeout(LINKS_WAIT, flight.start_links(ok)).await.ok()?.ok()?;
    answer["links"].as_array().is_some_and(|l| l.iter().any(ok)).then_some((flight, answer))
}

/// Reads the saved choices; before the first `load_home`.
pub(super) fn follow(ctx: &Ctx, app: &AppState, ui: &MainWindow) {
    let (view, order, source) = app.with(|s, _| (s.home_view.clone(), s.source_order.clone(), s.discover_source.clone())).unwrap_or_default();
    let mut st = ctx.discover.st();
    *st = Chosen { view: named(&VIEWS, &view), order: named(&ORDERS, &order), source: Choice::of(&source), works: HashMap::new() };
    let (view, order) = (st.view, st.order);
    drop(st);
    let sh = ui.global::<Shell>();
    sh.set_home_view(place(&VIEWS, view).0);
    sh.set_source_order(place(&ORDERS, order).0);
}

/// Follows the settings after another device changed them. The caller loads the
/// home page when the view is a new one.
pub(super) fn adopt(ctx: &Ctx, app: &Arc<AppState>, ui: &MainWindow, from: &str, to: &str) {
    let (from, to) = (named(&VIEWS, from), named(&VIEWS, to));
    follow(ctx, app, ui);
    if from != to {
        ctx.discover.st().view = from;
        show(ctx, app, ui, to);
        ctx.st().home_only.clear();
        ui.global::<Shell>().set_home_only(SharedString::new());
    }
}

/// Keeps the view; whether it changed. The caller loads the home page.
pub(super) fn show(ctx: &Ctx, app: &Arc<AppState>, ui: &MainWindow, view: View) -> bool {
    if std::mem::replace(&mut ctx.discover.st().view, view) == view { return false; }
    let (i, id) = place(&VIEWS, view);
    let _ = app.with(|s, _| s.home_view = id.into());
    crate::bridge::persist::save_debounced(app);
    let sh = ui.global::<Shell>();
    sh.set_home_view(i);
    // The rows and the banner of the other page do not stay under this one.
    ctx.st().hero_key = None;
    clear_home_rows(&sh);
    sh.set_home_state(1);
    sh.set_hero_show(false);
    sh.set_hero_pending(true);
    true
}

fn addons_of(ctx: &Ctx, data: &str) -> Vec<(String, String)> {
    data.strip_prefix(PATH).and_then(|r| r.split_once(':')).map(|(kind, id)| ctx.remote.stream_addons(kind, id)).unwrap_or_default()
}

/// The names of the providers of every enabled plugin, loaded or not.
async fn enabled_plugins(ctx: &Arc<Ctx>) -> Option<HashSet<String>> {
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || {
        let on: Vec<Inst> = c.installed().into_iter().filter(|i| i.rec.enabled).collect();
        (!on.is_empty()).then(|| on.into_iter().flat_map(|i| i.rec.provider_keys.into_values()).collect())
    })
    .await
    .ok()
    .flatten()
}

/// A single source that is removed, off or not for this title counts as
/// automatic. The saved choice stays: the source may come back.
fn settled(choice: Choice, addons: &[(String, String)], plugins: Option<&HashSet<String>>) -> Choice {
    match choice {
        Choice::Addon(a) if !addons.iter().any(|x| x.0 == a) => Choice::Auto,
        Choice::Plugin(p) if !plugins.is_some_and(|on| on.contains(&p)) => Choice::Auto,
        c => c,
    }
}

/// The choice as it counts for this title.
async fn source_of(ctx: &Arc<Ctx>, data: &str) -> Choice {
    match ctx.discover.choice() {
        c @ (Choice::Auto | Choice::Addons | Choice::Plugins) => c,
        c => settled(c, &addons_of(ctx, data), enabled_plugins(ctx).await.as_ref()),
    }
}

const AUTO: &str = "Otomatik";
const ADDONS: &str = "Stremio Eklentileri";
const PLUGINS: &str = "CloudStream Eklentileri";

fn named_choice(choice: &Choice, addons: &[(String, String)]) -> String {
    match choice {
        Choice::Auto => AUTO.into(),
        Choice::Addons => ADDONS.into(),
        Choice::Plugins => PLUGINS.into(),
        Choice::Addon(id) => addons.iter().find(|a| a.0 == *id).map_or_else(|| AUTO.into(), |a| a.1.clone()),
        Choice::Plugin(p) => identity::provider_display(p).to_owned(),
    }
}

/// The name on the source button before the title is known.
pub(super) fn first_label(ctx: &Ctx) -> String {
    let choice = ctx.discover.choice();
    let addons = if matches!(choice, Choice::Addon(_)) { ctx.remote.addon_names() } else { Vec::new() };
    named_choice(&choice, &addons)
}

/// The name on the source button of the open title.
pub(super) async fn label(ctx: &Arc<Ctx>, d: &Detail) -> String {
    let Some(data) = d.eps.first().map(|e| e.data.as_str()) else { return first_label(ctx) };
    named_choice(&source_of(ctx, data).await, &addons_of(ctx, data))
}

/// The sources the titles of this page can be played from.
fn offered(addons: Vec<(String, String)>, plugins: Vec<Prov>, now: &Choice) -> Vec<PickItem> {
    let row = |c: Choice, name: &str, sub: String| PickItem { key: c.id().into(), name: name.into(), sub: sub.into(), selected: c == *now, supported: true };
    [
        row(Choice::Auto, AUTO, "Öncelik sırasına göre en sorunsuz kaynak".into()),
        row(Choice::Addons, ADDONS, "Önce Stremio eklentileri, yoksa CloudStream".into()),
        row(Choice::Plugins, PLUGINS, "Önce CloudStream eklentileri, yoksa Stremio".into()),
    ]
    .into_iter()
    .chain(addons.into_iter().map(|(id, name)| row(Choice::Addon(id), &name, "Stremio eklentisi".into())))
    .chain(plugins.into_iter().map(|p| {
        let sub = if p.repo.is_empty() { "CloudStream".to_owned() } else { format!("CloudStream · {}", p.repo) };
        row(Choice::Plugin(p.name.clone()), identity::provider_display(&p.name), sub)
    }))
    .collect()
}

fn fill_sources(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    let (gen, d) = {
        let st = ctx.st();
        (st.detail_gen, st.detail.clone())
    };
    if d.item.provider != NAME { return; }
    let Some(data) = d.eps.first().map(|e| e.data.clone()) else { return };
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        let now = source_of(&ctx, &data).await;
        let show = |plugins: Vec<Prov>, busy: bool| {
            let rows = offered(addons_of(&ctx, &data), plugins, &now);
            let owner = ctx.clone();
            ui_do(&w, move |ui| {
                if owner.st().detail_gen != gen { return; }
                let sh = ui.global::<Shell>();
                sh.set_d_sources_busy(busy);
                sh.set_d_sources(ModelRc::new(VecModel::from(rows)));
            });
        };
        // The addons are known at once; the plugins may still be loading.
        show(Vec::new(), true);
        let mut plugins = ctx.plugin_provs(None).await;
        plugins.retain(|p| suits(&p.types, d.series, d.anime));
        show(plugins, false);
    });
}

fn choose(ctx: &Arc<Ctx>, app: &Arc<AppState>, ui: &MainWindow, id: &str) {
    let choice = Choice::of(id);
    let (gen, d) = {
        let mut st = ctx.st();
        if st.resolving || st.playing.is_some() { return; }
        st.warm = None;
        (st.detail_gen, st.detail.clone())
    };
    let (idx, _) = main_target(&d);
    if std::mem::replace(&mut ctx.discover.st().source, choice.clone()) == choice { return; }
    let _ = app.with(|s, _| s.discover_source = choice.id());
    crate::bridge::persist::save_debounced(app);
    forget_preload();
    let sh = ui.global::<Shell>();
    let addons = d.eps.get(idx).map(|e| addons_of(ctx, &e.data)).unwrap_or_default();
    sh.set_d_source(named_choice(&choice, &addons).into());
    sh.set_d_status("Kaynak hazırlanıyor…".into());
    let (ctx, app, w) = (ctx.clone(), app.clone(), ui.as_weak());
    runtime().spawn(async move {
        let Some(flight) = pipeline::warm(&ctx, &prov(), gen, idx, false) else { return };
        let answer = flight.start_links(plays).await;
        let count = answer.as_ref().ok().and_then(|v| v["links"].as_array()).map_or(0, |l| l.iter().filter(|l| plays(l)).count());
        let text = match &answer {
            Err(e) => e.clone(),
            Ok(_) if count == 0 => NOT_CACHED.into(),
            Ok(_) => "Kaynak hazır".into(),
        };
        let owner = ctx.clone();
        ui_do(&w, move |ui| {
            let st = owner.st();
            let shown = st.detail_gen == gen && st.playing.is_none() && !st.resolving;
            drop(st);
            if shown && owner.discover.choice() == choice { ui.global::<Shell>().set_d_status(text.into()); }
        });
        source_choice::warm(&app, &ctx, gen, idx, &flight).await;
    });
}

pub(super) fn wire(ctx: &Arc<Ctx>, app: &Arc<AppState>, ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    sh.on_home_view_pick({
        let (ctx, app, w) = (ctx.clone(), app.clone(), ui.as_weak());
        move |i| {
            let Some(ui) = w.upgrade() else { return };
            if !show(&ctx, &app, &ui, at(&VIEWS, i)) { return; }
            ctx.st().home_only.clear();
            let sh = ui.global::<Shell>();
            sh.set_home_only(SharedString::new());
            load_home(&ctx, &w, sh.get_home_recs());
        }
    });
    sh.on_source_order_pick({
        let (ctx, app, w) = (ctx.clone(), app.clone(), ui.as_weak());
        move |i| {
            let order = at(&ORDERS, i);
            ctx.discover.st().order = order;
            // The next title, and the open one, are asked in the new order.
            ctx.st().warm = None;
            ctx.st().detail_ready = None;
            forget_preload();
            let (i, id) = place(&ORDERS, order);
            let _ = app.with(|s, _| s.source_order = id.into());
            crate::bridge::persist::save_debounced(&app);
            if let Some(ui) = w.upgrade() { ui.global::<Shell>().set_source_order(i); }
        }
    });
    sh.on_d_sources_open({
        let (ctx, w) = (ctx.clone(), ui.as_weak());
        move || fill_sources(&ctx, &w)
    });
    sh.on_d_source_pick({
        let (ctx, app, w) = (ctx.clone(), app.clone(), ui.as_weak());
        move |id| if let Some(ui) = w.upgrade() { choose(&ctx, &app, &ui, &id); }
    });
}

#[cfg(test)]
#[path = "discover_tests.rs"]
mod tests;
