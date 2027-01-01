//! Single-use, in-memory continuation of a user's successful Fusion session.
use super::*;
use crate::bridge::{fusion, playback};
use crate::services::fusion::{sync, HttpCtx};
use fusion::episode::Prepared;
use std::time::Instant;

#[derive(Clone, PartialEq, Eq)]
struct Target {
    series: String,
    season: i64,
    episode: i64,
}

fn target(q: &DubQuery) -> Option<Target> {
    (q.series && !q.title.is_empty() && q.episode > 0).then(|| Target {
        series: dub_series_key(q).unwrap(),
        season: q.season,
        episode: q.episode,
    })
}

#[derive(Clone)]
struct Preference {
    series: String,
    provider: String,
    host: String,
    track: bool,
    group: u64,
    hint: f64,
}

// Labels can include episode numbers. Only compare a few release attributes.
fn group(title: &str) -> u64 {
    let lower = title.to_ascii_lowercase();
    ["web-dl", "webrip", "bluray", "extended", "director", "aac", "eac3", "ac3", "5.1"]
        .iter()
        .enumerate()
        .fold(0, |mask, (i, s)| mask | (u64::from(lower.contains(s)) << i))
}

pub(crate) struct Flight {
    pub(crate) provider: String,
    key: Target,
    task: tokio::task::JoinHandle<Option<Prepared>>,
    claimed: Arc<AtomicBool>,
    finish: Arc<tokio::sync::Notify>,
    main: tokio::sync::watch::Sender<Option<HttpCtx>>,
    started: Instant,
    expires: Arc<OnceLock<Instant>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Flight {
    #[cfg(test)]
    pub(crate) fn blocked() -> Self {
        Self {
            provider: "winner".into(),
            key: Target { series: "show".into(), season: 2, episode: 4 },
            task: tokio::spawn(std::future::pending()),
            claimed: Arc::default(),
            finish: Arc::default(),
            main: tokio::sync::watch::channel(None).0,
            started: Instant::now(),
            expires: Arc::default(),
        }
    }

    fn matches(&self, key: &Target) -> bool {
        &self.key == key
            && self
                .expires
                .get()
                .map_or_else(|| self.started.elapsed() < Duration::from_secs(90), |at| *at > Instant::now())
    }

    pub(crate) async fn receive(mut self, alternatives: &tokio::sync::Notify) -> Option<Prepared> {
        let t = Instant::now();
        let completed = self.task.is_finished();
        // Yield the already resolved URL/probe instead of discarding both
        // when the optional remote picture checks would delay handoff.
        // Once the first frame is available, hand off a resolved candidate
        // immediately, including any probe/proof already completed.
        if !completed {
            self.finish.notify_one();
        }
        // Keep the original flight and its deadline. Only other providers
        // become eligible if the first frame precedes link resolution.
        let receive = async {
            match tokio::time::timeout(Duration::from_millis(3500), &mut self.task).await {
                Ok(result) => Some(result),
                Err(_) => {
                    self.finish.notify_one();
                    tokio::time::timeout(Duration::from_millis(500), &mut self.task).await.ok()
                }
            }
        };
        tokio::pin!(receive);
        let result = tokio::select! {
            biased;
            r = &mut receive => r,
            _ = tokio::time::sleep(Duration::from_millis(350)) => {
                tracing::info!(wait_ms = t.elapsed().as_millis() as u64, "fusion: episode alternatives eligible");
                alternatives.notify_one();
                receive.await
            }
        };
        let ready = result.and_then(Result::ok).flatten().filter(Prepared::valid);
        tracing::info!(
            completed,
            hit = ready.is_some(),
            wait_ms = t.elapsed().as_millis() as u64,
            age_ms = self.started.elapsed().as_millis() as u64,
            "fusion: episode handoff"
        );
        ready
    }
}

struct Opening {
    key: Target,
    clicked: Instant,
    main: Option<HttpCtx>,
}

#[derive(Default)]
struct Next {
    pref: Option<Preference>,
    flight: Option<Flight>,
    opening: Option<Opening>,
}

// Only UI callbacks change ownership. Worker results never write here.
thread_local! { static NEXT: RefCell<Next> = RefCell::default(); }

pub(crate) fn preparing() -> bool {
    PRELOAD_BUSY.load(Ordering::Relaxed) || NEXT.with_borrow(|s| s.flight.as_ref().is_some_and(|f| !f.task.is_finished()))
}

pub(crate) fn clear() {
    NEXT.with_borrow_mut(|s| *s = Next::default());
}

pub(crate) fn remember(series: String, provider: String, host: String, title: &str, track: bool, hint: f64) {
    NEXT.with_borrow_mut(|s| {
        s.flight = None;
        s.opening = None;
        s.pref = Some(Preference {
            series,
            provider,
            host,
            track,
            group: group(title),
            hint,
        });
    });
    tracing::info!("fusion: episode preference remembered");
}

/// May be called when backing out to the detail page. Keep only the
/// non-sensitive preference, never a runnable task or a resolved media URL.
pub(super) fn stop() {
    NEXT.with_borrow_mut(|s| {
        s.flight = None;
        s.opening = None;
    });
}

fn horizon(duration: f64, auto: bool) -> f64 {
    (duration * 0.12).clamp(60.0, if auto { 180.0 } else { 120.0 })
}

/// Runs on the existing 30 s progress tick. The preloaded main choice is
/// optional: if unavailable resolve the dub only, without inferring headers.
pub(super) fn tick(ctx: &Arc<Ctx>, ms: &Arc<MpvState>, app: &Arc<AppState>) {
    let Some(pref) = NEXT.with_borrow(|s| s.opening.is_none().then(|| s.pref.clone()).flatten()) else {
        return;
    };
    let Ok(m) = ms.get() else { return };
    let Ok(aid) = m.get::<i64>("aid") else { return };
    if pref.provider.is_empty() || fusion::verified_label(aid, true).is_none() || fusion::analysing() {
        return;
    }
    let dur = m.get_num::<f64>("duration", 0.0);
    let pos = m.get_num::<f64>("time-pos", 0.0);
    let auto = app.with(|s, _| s.smartskip.auto_next).unwrap_or(false) && !crate::bridge::credits::dismissed();
    let at = crate::bridge::credits::next_at().filter(|v| *v > 0.0 && *v < dur).unwrap_or(dur);
    let left = (at - pos).max(0.0);
    if dur <= 120.0 || left > horizon(dur, auto) || pos < 1.0 {
        return;
    }
    let (gen, next, q, url) = {
        let st = ctx.st();
        let Some(p) = st.playing.as_ref() else { return };
        let Some(n) = st.detail.next_ep(p.detail_ep) else { return };
        (st.detail_gen, n, query_for(&st.detail, n), p.url.clone())
    };
    let Some(key) = target(&q).filter(|k| k.series == pref.series) else {
        return;
    };
    if !playback::may_read(m, playback::Helper::Preload) {
        return;
    }
    let main = PRELOAD.lock().ok().and_then(|p| {
        p.as_ref()
            .filter(|p| p.gen == gen && p.idx == next && p.at.elapsed() < PRELOAD_TTL && http_url_ok(&p.main.url))
            .map(|p| p.main.clone())
    });
    if NEXT.with_borrow(|s| {
        let Some(f) = s.flight.as_ref().filter(|f| f.matches(&key)) else { return false };
        if let Some(m) = main.as_ref() { f.main.send_replace(Some(m.clone())); }
        true
    }) { return; }
    tracing::info!(
        remaining_s = left,
        auto,
        main = main.is_some(),
        "fusion: episode prefetch triggered"
    );
    let flight = launch(ctx, ms, key, q, pref, main, Some((gen, url, aid)));
    NEXT.with_borrow_mut(|s| s.flight = Some(flight));
}

/// Common entry for manual, next-button, AutoNext and resume. Resolve only
/// the previous winner alongside the main request when the user jumps early.
pub(super) fn requested(ctx: &Arc<Ctx>, ms: &Arc<MpvState>, d: &Detail, idx: usize) {
    NEXT.with_borrow_mut(|s| {
        let Some(pref) = s.pref.clone() else { return };
        let q = query_for(d, idx);
        let Some(key) = target(&q).filter(|k| k.series == pref.series) else {
            *s = Next::default();
            return;
        };
        let clicked = Instant::now();
        let hit = s.flight.as_ref().is_some_and(|f| f.matches(&key));
        if !hit {
            s.flight = None;
            if !pref.provider.is_empty() && ms.get().is_ok_and(|m| playback::may_read(m, playback::Helper::Preload)) {
                s.flight = Some(launch(ctx, ms, key.clone(), q, pref, None, None));
            }
        }
        if let Some(f) = &s.flight {
            f.claimed.store(true, Ordering::SeqCst);
        }
        s.opening = Some(Opening { key, clicked, main: None });
        tracing::info!(hit, "fusion: episode request");
    });
}

pub(super) fn bind(spec: &StreamSpec) {
    if !http_url_ok(&spec.url) { return; }
    NEXT.with_borrow_mut(|s| {
        if let Some(o) = &mut s.opening {
            let main = HttpCtx::from_lines(&spec.url, &spec.headers, spec.referer.as_deref());
            if let Some(f) = &s.flight { f.main.send_replace(Some(main.clone())); }
            o.main = Some(main);
        }
    });
}

pub(crate) fn changing(spec: Option<&StreamSpec>) {
    NEXT.with_borrow_mut(|s| {
        let expected = s.opening.as_ref().and_then(|o| o.main.as_ref());
        if !expected
            .zip(spec)
            .is_some_and(|(m, sp)| *m == HttpCtx::from_lines(&sp.url, &sp.headers, sp.referer.as_deref()))
        {
            s.flight = None;
            s.opening = None;
            if spec.is_none() {
                s.pref = None;
            }
        }
    });
}

pub(crate) fn first_frame(ui: &MainWindow, ms: &Arc<MpvState>) {
    let Some((o, flight)) = NEXT.with_borrow_mut(|s| Some((s.opening.take()?, s.flight.take()))) else {
        return;
    };
    let Some(main) = o.main else { return };
    let Some(q) = dub_query(&main.url) else { return };
    if target(&q).as_ref() != Some(&o.key) {
        return;
    }
    let frame_ms = o.clicked.elapsed().as_millis() as u64;
    tracing::info!(frame_ms, "fusion: episode first frame");
    fusion::resume_episode(ui, ms, &main, flight.filter(|f| f.key == o.key), o.clicked);
}

fn launch(
    ctx: &Arc<Ctx>,
    ms: &Arc<MpvState>,
    key: Target,
    q: DubQuery,
    pref: Preference,
    main: Option<HttpCtx>,
    background: Option<(u64, String, i64)>,
) -> Flight {
    let (ctx, ms) = (ctx.clone(), ms.clone());
    let started = Instant::now();
    let claimed = Arc::new(AtomicBool::new(background.is_none()));
    let flag = claimed.clone();
    let finish = Arc::new(tokio::sync::Notify::new());
    let handoff = finish.clone();
    let expires = Arc::new(OnceLock::new());
    let expiry = expires.clone();
    let (main, mut main_rx) = tokio::sync::watch::channel(main);
    let provider = pref.provider.clone();
    let task = runtime().spawn(async move {
        let current = || {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            let Some((gen, url, aid)) = &background else { return false };
            let current = {
                let st = ctx.st();
                st.detail_gen == *gen && st.playing.as_ref().is_some_and(|p| p.url == *url)
            };
            current
                && ms
                    .get()
                    .is_ok_and(|m| m.get::<i64>("aid").ok() == Some(*aid))
        };
        let allowed = || ms.get().is_ok_and(|m| {
            if flag.load(Ordering::SeqCst) { !playback::helpers_must_stop(m) }
            else { playback::may_read(m, playback::Helper::Preload) }
        });
        // Monitoring exists only while one bounded operation is in flight.
        let mut resolved = None;
        let waiting = AtomicBool::new(false);
        let work = async {
            let Some(link) = resolve(&ctx, &q, &pref).await else { return };
            let ready = resolved.insert(Prepared::new(link));
            // Notify retains a permit if the first frame preceded resolution.
            let prepare = async {
                waiting.store(true, Ordering::Relaxed);
                // The provider can resolve in parallel with B2 source selection.
                // Warm only the actual selected rendition.
                let main = main_rx.wait_for(Option::is_some).await.ok().and_then(|m| m.clone());
                if let Some(main) = main.filter(|m| http_url_ok(&m.url)) {
                    while current() && !allowed() {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    waiting.store(false, Ordering::Relaxed);
                    if !current() { return; }
                    let end = started + Duration::from_secs(32);
                    let _ = tokio::time::timeout_at(end.into(), ready.warm(main, pref.hint, end)).await;
                }
            };
            tokio::select! {
                biased;
                _ = handoff.notified() => (),
                _ = prepare => (),
            }
        };
        let deadline = tokio::time::sleep(Duration::from_secs(33));
        tokio::pin!(deadline);
        {
            tokio::pin!(work);
            loop {
                tokio::select! {
                    _ = &mut work => break,
                    _ = &mut deadline => break,
                    _ = tokio::time::sleep(Duration::from_millis(400)) => {
                        if !current() || (!waiting.load(Ordering::Relaxed) && !allowed()) {
                            break;
                        }
                    }
                }
            }
        }
        // A budget cut stops media work, but a completed link or probe is
        // still useful. Recheck validity and resource identity on handoff.
        if let Some(ready) = &resolved {
            let _ = expiry.set(ready.expires());
        }
        resolved
    });
    Flight {
        provider,
        key,
        task,
        claimed,
        finish,
        main,
        started,
        expires,
    }
}

async fn resolve(ctx: &Arc<Ctx>, q: &DubQuery, pref: &Preference) -> Option<DubLink> {
    #[cfg(test)]
    if q.provider == "FixtureMain" && pref.provider == "Fixture" {
        return FIXTURE_LINK.lock().unwrap().take();
    }
    let start = Instant::now();
    // Fusion discovery can run before the general catalog cache exists.
    // Restrict a cold lookup to the installation that owns the winning key.
    let cached = ctx
        .st()
        .providers
        .iter()
        .flatten()
        .find(|p| p.name == pref.provider && crate::services::fusion::turkish_tag(&p.lang) && dub_kind(&p.types, true))
        .cloned();
    let (p, trusted) = if let Some(p) = cached {
        (p, false)
    } else {
        let (provs, trusted) = fusion_subset(ctx, true, Some(&pref.provider)).await;
        let p = provs.into_iter().find(|p| p.name == pref.provider)?;
        let manifest = trusted.contains(&p.path);
        (p, manifest)
    };
    if p.name == q.provider {
        return None;
    }
    if dub_perf()
        .lock()
        .is_ok_and(|perf| perf_of(&perf, &p.name).and_then(|e| e.retry_after).is_some_and(|t| t > Instant::now()))
    {
        return None;
    }
    if !ctx.installed().iter().any(|i| i.rec.enabled && i.path == p.path) {
        return None;
    }
    let lookup_ms = start.elapsed().as_millis() as u64;
    let _hold = ctx.engine.hold();
    let cold = ctx.engine.current_conn().await.is_none();
    let t = Instant::now();
    let (cid, info) = ctx.engine.fusion_plugin(&p.path).await?;
    if !dub_runtime(&info, &p.engine, trusted, true) {
        return None;
    }
    let jvm_ms = t.elapsed().as_millis() as u64;
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let work = dub_work_key(q);
    let collect = async {
        let mut links = Vec::new();
        while let Some(link) = rx.recv().await {
            links.push(link);
            if links.len() == 16 {
                break;
            }
        }
        rx.close();
        links
    };
    let request = async {
        let res = dubs_of(ctx, cid, &p, q, &DubNames::default(), None, &work, Some(&tx)).await;
        drop(tx);
        res
    };
    let ((_, _, _, cache_hit), mut links) = tokio::join!(request, collect);
    tracing::info!(
        lookup_ms,
        cold,
        jvm_ms,
        cache_hit,
        links = links.len(),
        total_ms = start.elapsed().as_millis() as u64,
        "fusion: episode provider"
    );
    links.retain(|l| l.ctx.is_http() && fusion::episode::lifetime(&l.ctx.url) > Duration::from_secs(3));
    links.into_iter().min_by_key(|l| {
        let host = crate::services::stream_caps::host_of(&l.ctx.url);
        (
            sync::stalled(&l.ctx) || sources::host_failed_recently(&host),
            l.tier(),
            host != pref.host,
            l.track != pref.track,
            group(&l.title) != pref.group,
        )
    })
}

#[cfg(test)]
static FIXTURE_LINK: Mutex<Option<DubLink>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn fixture_open(ms: &Arc<MpvState>, ep: i64, main: &HttpCtx, link: DubLink) {
    assert!(app_data_dir().starts_with(std::env::temp_dir()));
    let ctx = CTX.get_or_init(|| Ctx::new().unwrap());
    let idx = (ep - 1) as usize;
    let d = Detail {
        title: "Fixture".into(),
        series: true,
        item: Item {
            provider: "FixtureMain".into(),
            title: "Fixture".into(),
            ..Default::default()
        },
        eps: (1..=3)
            .map(|num| Ep {
                season: 1,
                num,
                data: num.to_string(),
                name: String::new(),
                desc: String::new(),
                meta: String::new(),
                still: String::new(),
            })
            .collect(),
        ..Default::default()
    };
    if idx == 0 {
        ctx.st().detail = d.clone();
        remember(
            dub_series_key(&query_for(&d, idx)).unwrap(),
            "Fixture".into(),
            String::new(),
            "",
            false,
            0.0,
        );
        *FIXTURE_LINK.lock().unwrap() = Some(link);
    } else {
        assert!(NEXT.with_borrow(|s| s.flight.as_ref().is_some_and(Flight::complete)));
    }
    requested(ctx, ms, &d, idx);
    let l = serde_json::json!({"url":main.url});
    let spec = spec_of(&l, "Fixture".into());
    ctx.st().playing = Some(Playing {
        detail_ep: idx,
        url: main.url.clone(),
        links: vec![l],
        subs: vec![],
        current: 0,
        labels: vec![None],
        failed: vec![false],
        last_family: None,
        start_order: vec![0],
        retries: 0,
        verified: HashMap::new(),
        seek_ok: HashMap::new(),
        show: d.title.clone(),
        profile: ctx.db.active_profile(),
    });
    bind(&spec);
    fusion::on_stream_opts(ms.get().unwrap(), Some(&spec));
}

#[cfg(test)]
pub(crate) fn fixture_tick(ms: &Arc<MpvState>, idx: usize, main: HttpCtx, link: DubLink) -> bool {
    let ctx = CTX.get().unwrap();
    if NEXT.with_borrow(|s| s.flight.is_none()) {
        *PRELOAD.lock().unwrap() = Some(Preload {
            main,
            gen: ctx.st().detail_gen,
            idx,
            at: Instant::now(),
            answer: Value::Null,
        });
        *FIXTURE_LINK.lock().unwrap() = Some(link);
        tick(ctx, ms, &Arc::new(AppState::default()));
    }
    NEXT.with_borrow(|s| s.flight.as_ref().is_some_and(Flight::complete))
}

#[cfg(test)]
impl Flight {
    pub(crate) fn fixture(ep: i64, link: DubLink, main: HttpCtx, mode: String) -> Self {
        let started = Instant::now();
        let provider = link.provider.clone();
        let task = runtime().spawn(async move {
            let mut ready = Prepared::new(link);
            if mode == "C" {
                ready.warm(main, (ep - 2) as f64 * 1.001, started + Duration::from_secs(25)).await;
            } else if mode == "P" {
                ready.warm(main, (ep - 2) as f64 * 1.001, started + Duration::from_secs(25)).await;
                ready.probe_only();
            } else if mode == "D" {
                ready.expire();
            }
            Some(ready)
        });
        Flight {
            provider,
            key: Target {
                series: "fixture".into(),
                season: 1,
                episode: ep,
            },
            task,
            claimed: Arc::new(AtomicBool::new(false)),
            finish: Arc::default(),
            main: tokio::sync::watch::channel(None).0,
            started,
            expires: Arc::default(),
        }
    }
    pub(crate) fn complete(&self) -> bool {
        self.task.is_finished()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn episode_cancel_drops_inflight_work_and_preference() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = runtime().spawn(async move {
            let _keep = tx;
            std::future::pending::<Option<Prepared>>().await
        });
        remember("series".into(), "winner".into(), String::new(), "", false, 0.0);
        let now = Instant::now();
        let key = Target {
            series: "series".into(),
            season: 1,
            episode: 2,
        };
        let flight = Flight {
            provider: "winner".into(),
            key: key.clone(),
            task,
            started: now,
            claimed: Arc::default(),
            finish: Arc::default(),
            main: tokio::sync::watch::channel(None).0,
            expires: Arc::default(),
        };
        assert!(flight.matches(&key));
        assert!(!flight.matches(&Target { episode: 3, ..key.clone() }));
        flight.expires.set(now).unwrap();
        assert!(!flight.matches(&key));
        NEXT.with_borrow_mut(|s| s.flight = Some(flight));
        clear();
        assert!(NEXT.with_borrow(|s| s.flight.is_none() && s.pref.is_none()));
        runtime().block_on(async {
            assert!(tokio::time::timeout(Duration::from_secs(2), rx).await.unwrap().is_err());
        });
    }

    #[test]
    fn op109b_resolved_handoff_does_not_wait_for_slow_warmup() {
        runtime().block_on(async {
            let finish = Arc::new(tokio::sync::Notify::new());
            let signal = finish.clone();
            let task = tokio::spawn(async move { signal.notified().await; None });
            let flight = Flight {
                provider: "winner".into(),
                key: Target { series: "show".into(), season: 2, episode: 4 },
                task, finish, started: Instant::now(), expires: Arc::default(),
                claimed: Arc::default(),
                main: tokio::sync::watch::channel(None).0,
            };
            assert!(tokio::time::timeout(Duration::from_secs(1), flight.receive(&tokio::sync::Notify::new())).await.is_ok());
        });
    }

    #[test]
    fn episode_horizon_respects_short_and_auto_next() {
        assert_eq!(horizon(180.0, false), 60.0);
        assert_eq!(horizon(3000.0, true), 180.0);
        assert_eq!(horizon(3000.0, false), 120.0);
    }
    #[test]
    fn episode_target_separates_versions_and_titles() {
        let mut q = DubQuery {
            series: true,
            anime: false,
            title: "Show".into(),
            season: 1,
            episode: 2,
            year: Some(2019),
            provider: "P".into(),
            alts: vec![],
            ids: Default::default(),
        };
        let first = target(&q);
        q.episode = 3;
        assert!(target(&q) != first);
        q.episode = 2;
        q.season = 2;
        assert!(target(&q) != first);
        q.season = 1;
        q.year = Some(2020);
        assert!(target(&q) != first);
        q.series = false;
        assert!(target(&q).is_none());
    }
}

#[cfg(test)]
#[test]
#[ignore = "installed RecTV plugin in an explicitly isolated verification profile"]
fn episode_real_provider() {
    let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
    assert!(data.join("op1011-isolated").is_file() && app_data_dir() == data);
    use tracing_subscriber::prelude::*;
    let filter = tracing_subscriber::filter::Targets::new().with_target("TurkoStream::bridge::catalog", tracing::Level::INFO);
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_filter(filter))
        .try_init();
    let ctx = Ctx::new().unwrap();
    let mut q = DubQuery {
        provider: "UHDmovies".into(),
        anime: false,
        title: "Game of Thrones".into(),
        alts: vec![],
        year: Some(2011),
        series: true,
        season: 1,
        episode: 1,
        ids: Default::default(),
    };
    q.ids.imdb = Some("tt0944947".into());
    runtime().block_on(async {
        let (provs, _) = fusion_providers(&ctx, true).await;
        let name = provs
            .iter()
            .find(|p| p.name == "RecTV")
            .expect("no enabled Turkish RecTV")
            .name
            .clone();
        ctx.st().providers = Some(provs);
        let p = Preference {
            series: dub_series_key(&q).unwrap(),
            provider: name,
            host: String::new(),
            track: false,
            group: 0,
            hint: 0.0,
        };
        let mut resolved = 0;
        for ep in 1..=3 {
            q.episode = ep;
            let t = Instant::now();
            let Some(link) = tokio::time::timeout(Duration::from_secs(36), resolve(&ctx, &q, &p))
                .await
                .ok()
                .flatten()
            else {
                println!("ep={ep} no usable link elapsed={:?}", t.elapsed());
                break;
            };
            resolved += 1;
            let lookup = t.elapsed();
            let hls = sync::hls_master_candidate(&link.ctx);
            let reads = sync::Reads::default();
            let start = Instant::now();
            let stamp = crate::services::stream_caps::fusion_version(&link.ctx).await;
            let connect = start.elapsed();
            let probe = reads
                .probe(
                    &sync::Source {
                        ctx: link.ctx,
                        stream: None,
                    },
                    Instant::now() + Duration::from_secs(10),
                )
                .await;
            println!(
                "ep={ep} lookup={lookup:?} hls={hls} stamp={} connect={connect:?} probe={}ms ok={} muxed={} bytes={}",
                stamp.is_some(),
                reads.cost().probe_ms,
                probe.is_ok(),
                probe.is_ok_and(|p| !p.muxed.is_empty()),
                reads.cost().bytes
            );
        }
        ctx.engine.shutdown().await;
        assert_eq!(resolved, 3);
    });
}
