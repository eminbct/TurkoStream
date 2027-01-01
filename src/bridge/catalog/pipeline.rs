//! Share an in-flight plugin request while at least one consumer needs it.
//! Request digests and unsanitized answers stay in memory.
use super::*;
use std::time::Instant;
use tokio::sync::watch;

pub(super) type Reply = Result<Value, String>;
pub(super) struct Flight {
    answer: watch::Receiver<Option<Arc<Reply>>>,
    found: Arc<Found>,
    task: tokio::task::AbortHandle,
    started: Instant,
}

/// What a running `loadLinks` found so far, as the engine tells it.
pub(super) struct Found {
    links: Mutex<Vec<Value>>,
    subs: Mutex<Vec<Value>>,
    count: watch::Sender<usize>,
    video: watch::Sender<usize>,
}

impl Default for Found {
    fn default() -> Self { Self { links: Mutex::default(), subs: Mutex::default(), count: watch::channel(0).0, video: watch::channel(0).0 } }
}

impl Found {
    pub(super) fn add(&self, sub: bool, item: Value) {
        let list = if sub { &self.subs } else { &self.links };
        list.lock().unwrap_or_else(|e| e.into_inner()).push(item);
        if !sub { self.video.send_modify(|n| *n += 1); }
        self.count.send_modify(|n| *n += 1);
    }
    pub(super) fn links(&self) -> Vec<Value> { self.links.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() }
    /// In the shape of an answer the plugin had no time to finish.
    pub(super) fn answer(&self) -> Value {
        json!({ "links": self.links(), "subtitles": *self.subs.lock().unwrap_or_else(|e| e.into_inner()), "completed": false, "error": null })
    }
}

impl Drop for Flight {
    fn drop(&mut self) { self.task.abort(); }
}

impl Flight {
    pub(super) async fn result(&self) -> Reply {
        let mut rx = self.answer.clone();
        let reply = rx.wait_for(Option::is_some).await.map_err(|_| "İstek durduruldu".to_owned())?;
        reply
            .as_deref().expect("ready reply").clone()
    }

    pub(super) fn done(&self) -> bool { self.answer.borrow().is_some() || self.answer.has_changed().is_err() }

    /// Waits for more than `seen` items or the final answer; the count then.
    pub(super) async fn more(&self, seen: usize) -> usize {
        let mut count = self.found.count.subscribe();
        let mut answer = self.answer.clone();
        tokio::select! {
            n = count.wait_for(|n| *n > seen) => n.map_or(seen, |n| *n),
            _ = answer.wait_for(Option::is_some) => *self.found.count.borrow(),
        }
    }

    pub(super) async fn video_after(&self, seen: usize) {
        let mut video = self.found.video.subscribe();
        let mut answer = self.answer.clone();
        tokio::select! {
            _ = video.wait_for(|n| *n > seen) => {},
            _ = answer.wait_for(Option::is_some) => {},
        }
    }

    pub(super) fn videos(&self) -> Vec<Value> { self.found.links() }

    pub(super) fn elapsed(&self) -> Duration { self.started.elapsed() }

    /// The final answer, or what was found by the moment `ready` accepts it
    /// (`completed: false`). `ready` sees the links, the time since the start
    /// and since the last video. It is asked again on each new video and
    /// when the time it named has passed.
    pub(super) async fn enough(&self, ready: impl Fn(&[Value], Duration, Duration) -> Enough) -> Reply {
        let (mut seen, mut last) = (0, Instant::now());
        loop {
            if self.done() { return self.result().await; }
            let now = *self.found.video.borrow();
            if now > seen { (seen, last) = (now, Instant::now()); }
            let links = self.found.links();
            let wait = match ready(&links, self.started.elapsed(), last.elapsed()) {
                Enough::Yes => return Ok(self.found.answer()),
                Enough::After(d) => d,
                Enough::No => Duration::from_secs(3600),
            };
            let _ = tokio::time::timeout(wait.max(Duration::from_millis(5)), self.video_after(seen)).await;
        }
    }

    /// The links playback starts with (`start_now`); `ok` says which count.
    pub(super) async fn start_links(&self, ok: impl Fn(&Value) -> bool) -> Reply {
        self.enough(|links, elapsed, quiet|
            start_now(links.iter().filter(|l| ok(l)).map(sources::height_of).max(), elapsed, quiet)).await
    }

    pub(super) fn so_far(&self) -> Value { self.found.answer() }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Enough {
    Yes,
    /// Not yet; so after this long even if nothing new is found.
    After(Duration),
    No,
}

/// Whether playback starts with what was found, or gives the plugin a moment
/// for something better. `best` is the greatest height among playable links.
/// Within the first `EARLY_LINKS` (the short first call of old) only a 4K link
/// starts at once: the best source is not traded for a second. Later the wait
/// is for links that come in one burst.
pub(super) fn start_now(best: Option<i64>, elapsed: Duration, quiet: Duration) -> Enough {
    const BURST: Duration = Duration::from_millis(350);
    let Some(best) = best else { return Enough::No };
    let until = if best >= 2160 { Duration::ZERO } else { EARLY_LINKS.saturating_sub(elapsed) };
    let left = until.max(BURST.saturating_sub(quiet));
    if left.is_zero() { Enough::Yes } else { Enough::After(left) }
}

#[cfg(test)]
fn shared(key: String, job: impl std::future::Future<Output = Reply> + Send + 'static) -> Arc<Flight> {
    shared_with(key, move |_| job)
}

fn shared_with<F>(key: String, job: impl FnOnce(Arc<Found>) -> F) -> Arc<Flight>
where F: std::future::Future<Output = Reply> + Send + 'static {
    static ACTIVE: OnceLock<Mutex<HashMap<String, std::sync::Weak<Flight>>>> = OnceLock::new();
    let mut map = ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = map.get(&key).and_then(std::sync::Weak::upgrade) { return f; }
    map.retain(|_, task| task.strong_count() > 0);
    let (tx, answer) = watch::channel(None);
    let started = Instant::now();
    let found = Arc::new(Found::default());
    let job = job(found.clone());
    let task = tokio::spawn(async move {
        let result = job.await;
        let _ = tx.send(Some(Arc::new(result)));
    });
    let flight = Arc::new(Flight { answer, found, started, task: task.abort_handle() });
    map.insert(key, Arc::downgrade(&flight));
    flight
}

pub(super) fn request(ctx: &Arc<Ctx>, p: &Prov, cid: Option<u64>, method: &'static str, params: Value) -> Arc<Flight> {
    let params = p.with(params);
    let key = sources::digest((Arc::as_ptr(&ctx.engine) as usize, cid, method, &params));
    let (engine, path) = (ctx.engine.clone(), p.path.clone());
    if cid.is_none() && remote::handles(p) {
        let (ctx, p) = (ctx.clone(), p.clone());
        return shared_with(key, move |found| async move {
            let start = Instant::now();
            let result = remote::call(&ctx, &p, method, params, Some(found)).await;
            tracing::info!(method, ms = start.elapsed().as_millis() as u64, ok = result.is_ok(), "perf: online source round trip");
            result
        });
    }
    if cid.is_none() && discover::handles(p) {
        let ctx = ctx.clone();
        return shared_with(key, move |found| async move {
            let start = Instant::now();
            let result = discover::call(&ctx, method, params, found).await;
            tracing::info!(method, ms = start.elapsed().as_millis() as u64, ok = result.is_ok(), "perf: discover round trip");
            result
        });
    }
    shared_with(key, move |found| async move {
        let start = Instant::now();
        let sink = (method == "loadLinks").then(|| {
            let found = found.clone();
            Arc::new(move |sub: bool, item: Value| {
                if !sub && link_ok(&item) && !found.links().iter().any(link_ok) {
                    tracing::info!(ms = start.elapsed().as_millis() as u64, "perf: first link from plugin");
                }
                found.add(sub, item);
            }) as crate::engine::LinkSink
        });
        let result = match cid {
            Some(id) => engine.call_on_with(id, method, params, sink).await,
            None => engine.call_with(Some(&path), method, params, sink).await,
        };
        tracing::info!(method, rpc_ms = start.elapsed().as_millis() as u64, ok = result.is_ok(), streamed = found.links().len(), "perf: plugin round trip");
        result
    })
}

pub(super) async fn detail(ctx: &Arc<Ctx>, p: &Prov, url: &str) -> Reply {
    request(ctx, p, None, "load", json!({"url": url})).result().await
}

/// One `loadLinks` for every use of an episode: it runs to its end once, and
/// each consumer takes what it needs from it on the way.
pub(super) fn links(ctx: &Arc<Ctx>, p: &Prov, data: &str) -> Arc<Flight> {
    let mut params = json!({ "data": data, "timeoutMs": LINKS_MS });
    if discover::handles(p) { ctx.discover.ask(&mut params); }
    request(ctx, p, None, "loadLinks", params)
}

/// Outer bound on one provider's `loadLinks`.
pub(super) fn links_wait(p: &Prov) -> Duration {
    if discover::handles(p) { discover::LINKS_WAIT } else { LOAD_LINKS_TIMEOUT }
}

pub(super) struct Warm {
    gen: u64,
    idx: usize,
    provider: PathBuf,
    ttl: Duration,
    prepared: Option<Value>,
    flight: Arc<Flight>,
}

/// An unclaimed answer is kept this long (link tokens live longer; a preload
/// is kept for `PRELOAD_TTL`).
const WARM_TTL: Duration = Duration::from_secs(180);

pub(super) fn warm(ctx: &Arc<Ctx>, p: &Prov, gen: u64, idx: usize, full: bool) -> Option<Arc<Flight>> {
    let mut st = ctx.st();
    if st.detail_gen != gen || st.resolving || st.playing.is_some() != full { return None; }
    let flight = links(ctx, p, &st.detail.eps.get(idx)?.data);
    let ttl = if full { PRELOAD_TTL } else { WARM_TTL };
    st.warm = Some(Warm { gen, idx, ttl, prepared: None, provider: p.path.clone(), flight: flight.clone() });
    // Never retain an unclaimed response for the life of a detail page.
    let owner = Arc::downgrade(ctx);
    let weak = Arc::downgrade(&flight);
    tokio::spawn(async move {
        tokio::time::sleep(ttl).await;
        if let (Some(ctx), Some(f)) = (owner.upgrade(), weak.upgrade()) {
            let mut st = ctx.st();
            if st.warm.as_ref().is_some_and(|w| Arc::ptr_eq(&w.flight, &f)) {
                st.warm = None;
            }
        }
    });
    Some(flight)
}

/// The outgoing episode is saved once. Offline files already have their
/// own progress writer in downloads::play_file.
pub(super) fn save_switch(ctx: &Ctx, ms: &Arc<MpvState>, target: usize) {
    let (next, completed) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        (st.detail.next_ep(p.detail_ep) == Some(target), st.detail.history.get(&st.detail.ep_key(p.detail_ep)).is_some_and(|h| h.0))
    };
    let Ok(m) = ms.get() else { return };
    // Natural EOF has already written a completed row and refreshed history.
    if completed && m.get::<bool>("eof-reached").unwrap_or(false) {
        return;
    }
    let raw = m.get::<f64>("time-pos").unwrap_or_default();
    let dur = m.get::<f64>("duration").unwrap_or_default();
    let finished = next && dur > 0. && crate::bridge::playback::watched_pos(raw, dur) / dur > 0.85;
    save_progress_with(ctx, raw, dur, finished);
    refresh_history(ctx);
}

/// Keep the producer alive when a click cancels the preload consumer.
/// A partial snapshot always hands the same producer to late_links,
/// even when the final response arrived while the UI was switching.
pub(super) fn take_more(ctx: &Ctx, gen: u64, idx: usize, answer: &Value) -> Option<Arc<Flight>> {
    let w = ctx.st().warm.take()?;
    (w.gen == gen && w.idx == idx && answer["completed"] == false).then_some(w.flight)
}

pub(super) async fn early(ctx: &Arc<Ctx>, p: &Prov, app: &Arc<AppState>, d: &Detail, idx: usize, flight: &Flight, preload: bool) -> Reply {
    let valid = |l: &Value| link_ok(l) && sources::automatic(l) && source_choice::matches_episode(d, idx, l);
    let race = async {
        if remote::handles(p) || discover::handles(p) {
            flight.start_links(valid).await
        } else {
            source_choice::early(app, d, idx, flight, valid, || {
                let st = ctx.st();
                !preload || (st.playing.is_some() && !st.resolving)
            })
            .await
        }
    };
    tokio::time::timeout(links_wait(p), race).await.unwrap_or_else(|_| Err("zaman aşımı".into()))
}

/// Stage one publishes the first usable snapshot. The original Flight stays
/// in Warm for the click, including while TorBox is inspecting a file list.
/// Only an answered, ordinary HTTP link is handed to Fusion.
pub(super) async fn preload_episode(ctx: &Arc<Ctx>, p: &Prov, app: &Arc<AppState>, ms: &Arc<MpvState>, gen: u64, idx: usize, flight: &Arc<Flight>) -> bool {
    let d = ctx.st().detail.clone();
    let allowed = || {
        let owned = {
            let st = ctx.st();
            st.detail_gen == gen
                && !st.resolving
                && st.playing.as_ref().is_some_and(|v| st.detail.next_ep(v.detail_ep) == Some(idx))
                && st.warm.as_ref().is_some_and(|w| Arc::ptr_eq(&w.flight, flight))
        };
        owned && ms.get().is_ok_and(|m| crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Preload))
    };
    if idx >= d.eps.len() || !allowed() {
        return false;
    }
    let Ok(mut answer) = early(ctx, p, app, &d, idx, flight, true).await else { return false };
    let links = dedupe_links(answer["links"].as_array().into_iter().flatten().filter(|l| link_ok(l) && source_choice::matches_episode(&d, idx, l)).cloned().collect());
    let Some(i) = source_choice::prepare(app, &d, idx, &links, true, allowed).await else {
        if !allowed() {
            *PRELOAD_TRIED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        return false;
    };
    if !allowed() {
        return false;
    }
    let link = &links[i];
    if sources::is_lazy(link) {
        source_choice::inspect_next(ctx, &mut answer, link).await;
        if !allowed() {
            return false;
        }
    }
    let subs = crate::bridge::subfiles::parse_subs(answer.get("subtitles"));
    // `inspect_next` names the file of a lazy link in the answer's own row.
    let row = answer["links"].as_array().into_iter().flatten().find(|l| sources::is_lazy(link) && l["lazy"] == link["lazy"]).unwrap_or(link);
    crate::bridge::subtitle::preload_next_subtitle(sub_hint(&d, idx, spec_of(row, String::new()).sub), subs, app.clone(), ms.clone());
    let partial = answer["completed"] == false;
    {
        let mut st = ctx.st();
        if st.resolving || st.detail_gen != gen {
            return false;
        }
        let Some(warm) = st.warm.as_mut().filter(|w| Arc::ptr_eq(&w.flight, flight)) else { return false };
        if sources::is_lazy(link) {
            warm.prepared = Some(answer);
        } else {
            let spec = spec_of(link, String::new());
            if !http_url_ok(&spec.url) {
                return false;
            }
            let main = crate::services::fusion::HttpCtx::from_lines(&spec.url, &spec.headers, spec.referer.as_deref());
            *PRELOAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Preload { main, gen, idx, at: flight.started, answer });
            let (c, m, a) = (ctx.clone(), ms.clone(), app.clone());
            let _ = slint::invoke_from_event_loop(move || dub_next::tick(&c, &m, &a));
        }
    }
    if partial {
        // Stage two is owned by the preload consumer. If the click wins,
        // aborting this wait leaves Warm's producer available to late_links.
        let remaining = links_wait(p).saturating_sub(flight.elapsed());
        if let Ok(Ok(final_answer)) = tokio::time::timeout(remaining, flight.result()).await {
            let mut st = ctx.st();
            if st.resolving || st.detail_gen != gen {
                return true;
            }
            let Some(w) = st.warm.as_mut().filter(|w| Arc::ptr_eq(&w.flight, flight)) else { return true };
            if let Some(early) = w.prepared.as_mut() {
                merge_final(early, final_answer);
            } else if let Some(pre) = PRELOAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut().filter(|v| v.gen == gen && v.idx == idx && v.at == flight.started) {
                merge_final(&mut pre.answer, final_answer);
            }
        }
    }
    true
}

/// Late answers may contain only the last batch. Preserve validated rows
/// (especially the file size from inspect_next) and merge duplicate subtitle rows.
fn merge_final(early: &mut Value, mut complete: Value) {
    if !complete.is_object() {
        return;
    }
    let take = |v: &mut Value| if let Value::Array(rows) = v.take() { rows } else { Vec::new() };
    let mut links = take(&mut early["links"]);
    links.extend(take(&mut complete["links"]));
    let links = dedupe_links(links);
    let mut subs = take(&mut early["subtitles"]);
    let mut seen: HashSet<_> = subs.iter().map(sources::digest).collect();
    subs.extend(take(&mut complete["subtitles"]).into_iter().filter(|l| seen.insert(sources::digest(l))));
    complete["links"] = Value::Array(links);
    complete["subtitles"] = Value::Array(subs);
    complete["completed"] = true.into();
    *early = complete;
}

pub(super) async fn open_episode(ctx: &Arc<Ctx>, p: &Prov, app: &Arc<AppState>, d: &Detail, gen: u64, idx: usize) -> (Arc<Flight>, Reply) {
    let ok = |l: &Value| link_ok(l) && sources::automatic(l) && source_choice::matches_episode(d, idx, l);
    let prepared = {
        let mut st = ctx.st();
        if st.warm.as_ref().is_some_and(|w| w.gen == gen && w.idx == idx && w.provider == p.path && w.flight.started.elapsed() < w.ttl && w.prepared.is_some()) {
            st.warm.take().and_then(|w| w.prepared.map(|v| (w.flight, v)))
        } else {
            None
        }
    };
    if let Some((flight, answer)) = prepared {
        return (flight, Ok(answer));
    }
    let flight = claim(ctx, p, gen, idx, &d.eps[idx].data, ok);
    let reply = early(ctx, p, app, d, idx, &flight, false).await;
    (flight, reply)
}

fn claim(ctx: &Arc<Ctx>, p: &Prov, gen: u64, idx: usize, data: &str, ok: impl Fn(&Value) -> bool) -> Arc<Flight> {
    let warm = ctx.st().warm.take().filter(|w| w.gen == gen && w.idx == idx && w.provider == p.path
        && w.flight.started.elapsed() < w.ttl
        && w.flight.answer.borrow().as_deref().is_none_or(|r|
            r.as_ref().is_ok_and(|v| v["links"].as_array().is_some_and(|a| a.iter().any(&ok)))));
    warm.map_or_else(|| links(ctx, p, data), |w| w.flight)
}

#[derive(Clone, Copy)]
pub(super) struct Times {
    detail: Instant,
    play: Instant,
}
thread_local! {
    static TIMES: std::cell::Cell<Option<Times>> = const { std::cell::Cell::new(None) };
}

impl Times {
    pub(super) fn detail() -> Self {
        let now = Instant::now();
        let times = Self { detail: now, play: now };
        TIMES.set(Some(times));
        times
    }
    pub(super) fn play() -> Self {
        let mut times = TIMES.get().unwrap_or_else(Self::detail);
        times.play = Instant::now();
        TIMES.set(Some(times));
        times
    }
    pub(super) fn mark(self, stage: &'static str) {
        let now = Instant::now();
        tracing::info!(stage, detail_ms = now.duration_since(self.detail).as_millis() as u64,
            play_ms = now.duration_since(self.play).as_millis() as u64, "perf: catalog stage");
    }
}

pub(crate) fn stage(name: &'static str) {
    if let Some(times) = TIMES.get() { times.mark(name); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn op109b_slow_provider_one_reply_two_consumers() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let a = shared("slow-test".into(), async move {
            rx.await.unwrap();
            Ok(json!({"completed":false,"links":[{"url":"https://test.invalid/video"}]}))
        });
        let b = shared("slow-test".into(), async { panic!("duplicate request") });
        assert!(Arc::ptr_eq(&a, &b));
        drop(a);
        tx.send(()).unwrap();
        assert!(b.result().await.is_ok());
        drop(b);
        assert_eq!(shared("slow-test".into(), async { Ok(json!(2)) }).result().await.unwrap(), json!(2));
    }

    #[test]
    fn start_waits_for_quality_early_and_for_a_burst_later() {
        let ms = Duration::from_millis;
        assert_eq!(start_now(None, ms(9000), ms(9000)), Enough::No);
        // 1080p at 0.8 s: something better may come until 3 s, as before.
        assert_eq!(start_now(Some(1080), ms(800), ms(0)), Enough::After(ms(2200)));
        assert_eq!(start_now(Some(1080), ms(3000), ms(900)), Enough::Yes);
        // 4K: only its own burst.
        assert_eq!(start_now(Some(2160), ms(800), ms(100)), Enough::After(ms(250)));
        assert_eq!(start_now(Some(2160), ms(800), ms(350)), Enough::Yes);
        // A slow plugin's first link after 3 s.
        assert_eq!(start_now(Some(720), ms(7000), ms(0)), Enough::After(ms(350)));
    }

    #[test]
    fn final_batch_keeps_checked_metadata_and_late_tracks() {
        let mut first = json!({"links":[{"lazy":"one","size":100}],"subtitles":[{"url":"a"}],"completed":false});
        let last = json!({"links":[{"lazy":"one","size":999},{"lazy":"two"}],"subtitles":[{"url":"a"},{"url":"b"}]});
        merge_final(&mut first, last);
        assert_eq!(first["links"][0]["size"], 100);
        assert_eq!(first["links"].as_array().unwrap().len(), 2);
        assert_eq!(first["subtitles"].as_array().unwrap().len(), 2);
        assert_eq!(first["completed"], true);
    }

    #[tokio::test]
    async fn late_subtitles_notify_merging_but_never_restart_video_quiet_time() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let f = shared_with("late-subs-test".into(), |found| async move {
            found.add(false, json!({"quality":2160}));
            for n in 0..25 {
                found.add(true, json!({"id":n}));
            }
            let _ = rx.await;
            Ok(found.answer())
        });
        assert_eq!(f.more(25).await, 26);
        assert_eq!(*f.found.video.borrow(), 1);
        assert!(tokio::time::timeout(Duration::from_millis(10), f.video_after(1)).await.is_err());
        tx.send(()).unwrap();
        f.video_after(1).await;
        assert!(f.done());
    }

    #[tokio::test]
    async fn links_are_usable_before_the_final_answer() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let link = |q: i64| json!({ "url": format!("https://test.invalid/{q}"), "quality": q });
        let (first, last) = (link(2160), link(1080));
        let f = shared_with("stream-test".into(), |found| async move {
            found.add(false, first.clone());
            found.add(true, json!({ "url": "https://test.invalid/s" }));
            rx.await.unwrap();
            found.add(false, last.clone());
            Ok(json!({ "links": [first, last], "subtitles": [], "completed": true }))
        });
        let early = f.enough(|l, e, q| start_now(l.iter().map(sources::height_of).max(), e, q)).await.unwrap();
        assert_eq!((early["links"].as_array().unwrap().len(), early["subtitles"].as_array().unwrap().len()), (1, 1));
        assert_eq!(early["completed"], json!(false));
        tx.send(()).unwrap();
        assert_eq!(f.more(2).await, 3);
        assert_eq!(f.enough(|_, _, _| Enough::No).await.unwrap()["links"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn op109b_back_cancels_last_consumer() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let flight = shared("cancel-test".into(), async move {
            let _keep = tx;
            std::future::pending().await
        });
        drop(flight);
        assert!(tokio::time::timeout(Duration::from_secs(1), rx).await.unwrap().is_err());
    }
}

/// How often a provider's file hosts answer each request shape, and why they
/// refuse. Prints hosts and statuses only.
/// `TURKOSTREAM_LIVE="provider|title|season|episode"`.
#[cfg(test)]
#[test]
#[ignore = "live plugins and hosts, in an explicitly isolated verification profile"]
fn live_transport_matrix() {
    use crate::mpv::player::DEFAULT_USER_AGENT;
    use crate::services::stream_caps as caps;
    let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
    assert!(data.join("op1011-isolated").is_file() && app_data_dir() == data);
    let spec = std::env::var("TURKOSTREAM_LIVE").unwrap();
    let f: Vec<&str> = spec.split('|').collect();
    let (season, episode) = (f[2].parse::<i64>().unwrap(), f[3].parse::<i64>().unwrap());
    let ctx = Ctx::new().unwrap();
    runtime().block_on(async {
        let provs = ctx.providers().await;
        let Some(p) = provs.iter().find(|p| p.name == f[0]) else {
            panic!("{:?}", provs.iter().map(|p| &p.name).collect::<Vec<_>>());
        };
        let found = request(&ctx, p, None, "search", json!({ "query": f[1], "page": 1 })).result().await.unwrap();
        let items = found.as_array().or_else(|| found["results"].as_array()).or_else(|| found["items"].as_array()).cloned().unwrap_or_default();
        let mut data = None;
        for it in items.iter().take(6) {
            let Ok(d) = detail(&ctx, p, it["url"].as_str().unwrap_or("")).await else { continue };
            // Season 0 = a film.
            data = if season == 0 {
                d["dataUrl"].as_str().or(it["url"].as_str()).filter(|x| !x.is_empty()).map(str::to_owned)
            } else {
                episodes::parse(&d).into_iter().find(|e| (e.season, e.num) == (season, episode)).map(|e| e.data)
            };
            println!("aday: {} bolum={}", it["title"].as_str().or(it["name"].as_str()).unwrap_or("?"), data.is_some());
            if data.is_some() { break; }
        }
        let links = links(&ctx, p, &data.expect("no such episode")).result().await.unwrap();
        let mut jobs = tokio::task::JoinSet::new();
        for l in links["links"].as_array().unwrap().iter().filter(|l| link_ok(l)).take(10) {
            let (url, h) = (link_url(l), caps::link_headers(l["headers"].as_object(), l["referer"].as_str().unwrap_or("")));
            jobs.spawn(async move {
                let mut lines = h.lines.clone();
                if !lines.iter().any(|x| x.to_ascii_lowercase().starts_with("user-agent")) { lines.push(format!("User-Agent: {DEFAULT_USER_AGENT}")); }
                let mut out = format!("== {}\n", caps::host_of(&url));
                let shapes = ["bytes=0-", "bytes=0-67108863", "bytes=0-8388607", "bytes=0-4194303", "bytes=0-1048575", "bytes=0-262143", "bytes=0-15"];
                let mut rows = vec![String::new(); shapes.len()];
                let mut why = std::collections::BTreeMap::<String, u32>::new();
                for _ in 0..3 {
                    for (r, row) in shapes.iter().zip(&mut rows) {
                        let (st, body) = caps::status_of(&url, &lines, h.referer.as_deref(), r).await;
                        row.push_str(if st == "206" { "+" } else if st == "403" { "." } else { "?" });
                        if st != "206" { *why.entry(format!("{st} {body}")).or_default() += 1; }
                    }
                }
                for (r, row) in shapes.iter().zip(&rows) { out.push_str(&format!("  {r:<18} {row}\n")); }
                for (w, n) in why { out.push_str(&format!("  x{n} {w}\n")); }
                out
            });
        }
        while let Some(o) = jobs.join_next().await { println!("{}", o.unwrap()); }
    });
}

/// One connection against several ranged ones on the same file, second by
/// second. Prints hosts and MB/s only.
/// `TURKOSTREAM_LIVE="provider|title|season|episode|host part"`.
#[cfg(test)]
#[test]
#[ignore = "live plugins and hosts, in an explicitly isolated verification profile"]
fn live_parallel_rate() {
    use crate::mpv::player::DEFAULT_USER_AGENT;
    use crate::services::stream_caps as caps;
    use std::sync::{Arc, atomic::{AtomicU64, Ordering}};
    let secs: u64 = std::env::var("TURKOSTREAM_SECS").map_or(8, |v| v.parse().unwrap());
    const PART: u64 = 8 << 20;
    let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
    assert!(data.join("op1011-isolated").is_file() && app_data_dir() == data);
    let spec = std::env::var("TURKOSTREAM_LIVE").unwrap();
    let f: Vec<&str> = spec.split('|').collect();
    let ctx = Ctx::new().unwrap();
    runtime().block_on(async {
        let provs = ctx.providers().await;
        let p = provs.iter().find(|p| p.name == f[0]).expect("provider");
        let found = request(&ctx, p, None, "search", json!({ "query": f[1], "page": 1 })).result().await.unwrap();
        let items = found.as_array().or_else(|| found["results"].as_array()).or_else(|| found["items"].as_array()).cloned().unwrap_or_default();
        let d = detail(&ctx, p, items[0]["url"].as_str().unwrap()).await.unwrap();
        let (season, episode) = (f[2].parse::<i64>().unwrap(), f[3].parse::<i64>().unwrap());
        let page = if season == 0 {
            d["dataUrl"].as_str().or(items[0]["url"].as_str()).unwrap().to_owned()
        } else {
            episodes::parse(&d).into_iter().find(|e| (e.season, e.num) == (season, episode)).unwrap().data
        };
        let links = links(&ctx, p, &page).result().await.unwrap();
        for l in links["links"].as_array().unwrap().iter().filter(|l| link_ok(l) && link_url(l).contains(f[4])).take(1) {
            let (url, h) = (link_url(l), caps::link_headers(l["headers"].as_object(), l["referer"].as_str().unwrap_or("")));
            println!("== {}", caps::host_of(&url));
            let h = Arc::new(h);
            // `4x0`: four connections; `1v4`, `1v6`: one, on that address family;
            // `@k`: the k-th part of the file.
            let plan = std::env::var("TURKOSTREAM_PLAN").unwrap_or_else(|_| "1x0@1 4x0@2 1x0@3 4x0@4".into());
            for step in plan.split(' ') {
                let (n, rest) = (step[..1].parse::<u64>().unwrap(), &step[1..]);
                let round = step.split_once('@').unwrap().1.parse::<u64>().unwrap();
                let local: Option<std::net::IpAddr> = if rest.starts_with("v4") { Some([0, 0, 0, 0].into()) } else if rest.starts_with("v6") { Some([0u16; 8].into()) } else { None };
                let seen = Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new()));
                let (got, next) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
                // Every round reads its own part of the file: no edge cache.
                let base = round * (300 << 20);
                let mut jobs = tokio::task::JoinSet::new();
                for _ in 0..n {
                    let (url, h, got, next, seen) = (url.clone(), h.clone(), got.clone(), next.clone(), seen.clone());
                    jobs.spawn(async move {
                        let c = reqwest::Client::builder().http1_only().local_address(local).user_agent(DEFAULT_USER_AGENT).build().unwrap();
                        loop {
                            let at = base + next.fetch_add(1, Ordering::Relaxed) * PART;
                            let range = if n == 1 { format!("bytes={base}-") } else { format!("bytes={at}-{}", at + PART - 1) };
                            let mut q = c.get(&url).header("Range", range);
                            for x in &h.lines { if let Some((k, v)) = x.split_once(':') { q = q.header(k.trim(), v.trim()); } }
                            if let Some(r) = &h.referer { q = q.header("Referer", r); }
                            let Ok(mut a) = q.send().await else { return "istek hatası".to_owned() };
                            let hd = |k: &str| a.headers().get(k).and_then(|v| v.to_str().ok()).unwrap_or("-").to_owned();
                            seen.lock().unwrap().insert(format!("{} ray={} cache={}", a.remote_addr().map_or("?".into(), |x| x.ip().to_string()), hd("cf-ray").rsplit('-').next().unwrap(), hd("cf-cache-status")));
                            if a.status().as_u16() != 206 { return a.status().to_string(); }
                            while let Ok(Some(b)) = a.chunk().await { got.fetch_add(b.len() as u64, Ordering::Relaxed); }
                        }
                    });
                }
                let mut row = String::new();
                let mut last = 0;
                for _ in 0..secs {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let now = got.load(Ordering::Relaxed);
                    row.push_str(&format!(" {:.1}", (now - last) as f64 / 1e6));
                    last = now;
                }
                while let Some(Ok(e)) = jobs.try_join_next() { row.push_str(&format!(" [{e}]")); }
                jobs.abort_all();
                println!("  {step}: toplam {:.0} MB |{row} {:?}", last as f64 / 1e6, seen.lock().unwrap());
            }
        }
    });
}
