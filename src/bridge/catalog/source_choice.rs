use super::*;
use crate::services::stream_caps;

#[derive(Clone, Copy)]
struct Observation {
    at: std::time::Instant,
    seek: Option<bool>,
    failed: bool,
    /// Final: the file's download allowance is used up, or the file is gone.
    spent: bool,
}

impl Observation {
    fn new(seek: Option<bool>) -> Self {
        Self { at: std::time::Instant::now(), seek, failed: false, spent: false }
    }
}

/// Seekable and served whole: a file handed out only in small pieces is near
/// its host's limit and may stop halfway, so it never beats an open one.
fn sound(l: &Value) -> Option<bool> {
    let o = observation(l, None)?;
    Some(!o.failed && o.seek == Some(true) && !stream_caps::bounded_only(&link_url(l)))
}

/// Every link's file is used up or gone: no player can open them.
pub(super) fn all_spent(links: &[Value]) -> bool {
    !links.is_empty() && links.iter().all(|l| observation(l, None).is_some_and(|o| o.spent))
}

/// This link's file is used up or gone (asked within the last minute).
pub(super) fn closed(l: &Value) -> bool {
    observation(l, None).is_some_and(|o| o.spent)
}

/// Keeps what a link answered; returns whether it was refused.
fn learn(l: &Value, result: Result<Option<bool>, stream_caps::LinkError>) -> bool {
    let spent = matches!(result, Err(stream_caps::LinkError::Quota(_) | stream_caps::LinkError::Http(404 | 410, _)));
    let failed = result.is_err();
    observation(l, Some(Observation { failed, spent, ..Observation::new(result.ok().flatten()) }));
    failed
}

/// What opening a lazy link said about it.
pub(super) fn opened(l: &Value, result: Result<Option<bool>, ()>) {
    let failed = result.is_err();
    let seek = result.ok().flatten().filter(|_| l["hlsVod"] != true);
    observation(l, Some(Observation { failed, ..Observation::new(seek) }));
}

/// Asks the links nothing is known about, all at once: the next failover then
/// passes over the ones that refuse. `skip` = the link that just failed.
pub(super) async fn ask_rest(links: &[Value], skip: usize) {
    let mut jobs = tokio::task::JoinSet::new();
    for (i, l) in links.iter().enumerate().filter(|(i, l)| *i != skip && !sources::is_lazy(l) && observation(l, None).is_none()).take(MAX_ASKED) {
        let spec = spec_of(l, String::new());
        jobs.spawn(async move { (i, stream_caps::probe_seek(&spec.url, &spec.headers, spec.referer.as_deref(), &AtomicBool::new(false)).await) });
    }
    let _ = tokio::time::timeout(Duration::from_millis(2500), async {
        while let Some(Ok((i, r))) = jobs.join_next().await { learn(&links[i], r); }
    }).await;
}

/// The first of `order` that opens, seeks and gives clearly more than
/// `now` bytes per second. One at a time: the player shares the line.
pub(super) async fn faster(links: &[Value], order: &[usize], now: f64) -> Option<usize> {
    for &i in order.iter().filter(|&&i| !sources::is_lazy(&links[i])) {
        let spec = spec_of(&links[i], String::new());
        let asked = tokio::time::timeout(Duration::from_secs(5), stream_caps::probe_seek(&spec.url, &spec.headers, spec.referer.as_deref(), &AtomicBool::new(false))).await;
        let Ok(answer) = asked else { continue };
        if learn(&links[i], answer) || sound(&links[i]) != Some(true) { continue; }
        let rate = tokio::time::timeout(Duration::from_secs(6), stream_caps::measured_rate(&spec.url, &spec.headers, spec.referer.as_deref())).await.ok().flatten();
        if let Some(bytes) = rate { sources::note_capacity(bytes); }
        tracing::info!(to = i, kbps = rate.unwrap_or(0.0) as u64 / 1000, now_kbps = now as u64 / 1000, "slow source: alternative measured");
        if rate.is_some_and(|r| r > now * 1.5) { return Some(i); }
    }
    None
}

fn observation(l: &Value, new: Option<Observation>) -> Option<Observation> {
    // Exact request and release, including headers. Only a digest lives in RAM.
    static CACHE: Mutex<VecDeque<(String, Observation)>> = Mutex::new(VecDeque::new());
    // A lazy link keeps its name when its address is filled in.
    let key = if sources::is_lazy(l) { sources::link_id(l) } else { sources::digest(l) };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = new {
        cache.retain(|(k, _)| k != &key);
        if cache.len() >= 128 { cache.pop_front(); }
        cache.push_back((key, v));
        return Some(v);
    }
    cache.iter().find(|(k, v)| *k == key && v.at.elapsed() < Duration::from_secs(if v.failed { 45 } else { 600 })).map(|v| v.1)
}

pub(super) fn ranged_of(links: &[Value]) -> Vec<Option<bool>> {
    links.iter().map(|l| observation(l, None).and_then(|o| o.seek)).collect()
}

pub(super) fn matches_episode(d: &Detail, idx: usize, l: &Value) -> bool {
    if !d.series { return true; }
    let Some(tag) = crate::services::opensubtitles::episode_tag_of(&sources::title_of(l)) else { return true };
    let id = d.identity(idx);
    id.episode.is_none_or(|e| e <= 0 || e == i64::from(tag.episode))
        && id.season.zip(tag.season).is_none_or(|(s, n)| s <= 0 || s == i64::from(n))
}

fn work(profile: &str, d: &Detail, idx: usize) -> Option<String> {
    let q = query_for(d, idx);
    if q.provider.is_empty() || (q.series && (q.season <= 0 || q.episode <= 0)) { return None; }
    let id = dub_work_key(&q);
    if id.starts_with("title:") && (q.title.is_empty() || (q.year.is_none() && d.item.url.is_empty())) { return None; }
    let card = if id.starts_with("title:") { d.item.url.split(['?', '#']).next() } else { None };
    Some(sources::digest((profile, q.provider, q.series, id, card)))
}

pub(super) fn health(links: &[Value]) -> Vec<bool> {
    let mut bad = sources::bad_hosts(links);
    for (i, l) in links.iter().enumerate() {
        bad[i] |= observation(l, None).is_some_and(|v| v.failed);
    }
    bad
}

pub(super) fn ranked(app: &Arc<AppState>, d: &Detail, idx: usize, links: &[Value], labels: &[Option<(String, bool)>]) -> Vec<usize> {
    ranked_with_history(app, d, idx, links, labels).0
}

pub(super) fn ranked_with_history(app: &Arc<AppState>, d: &Detail, idx: usize, links: &[Value], labels: &[Option<(String, bool)>]) -> (Vec<usize>, Option<String>) {
    let (pin, last) = app.with(|s, _| {
        let pin = s.source_pref.get(&pref_key(&d.item.provider, &d.item.url))
            .or_else(|| s.source_pref.get(&format!("{}|{}", d.item.provider, d.item.url))).cloned();
        let last = work(&s.profile.name, d, idx).and_then(|k| s.successful_sources.get(&k).cloned());
        (pin, last)
    }).unwrap_or_default();
    let bad = health(links);
    let mut ranged = ranged_of(links);
    for (r, l) in ranged.iter_mut().zip(links) {
        if *r == Some(true) && sound(l) == Some(false) { *r = Some(false); }
    }
    let mut order = sources::ranked(links, labels, saved_pref(app, d).as_deref(), pin.as_ref(), last.as_deref(), &ranged, &bad);
    // A remembered audio group can contain only non-seekable mirrors.
    // Probe alternatives too, without changing explicit audio menu choices.
    if order.len() < links.len() {
        let all = sources::ranked(links, labels, None, pin.as_ref(), last.as_deref(), &ranged, &bad);
        include_seekable_alternatives(&mut order, all, &ranged, &bad);
    }
    order.retain(|&i| sources::automatic(&links[i]));
    (order, last)
}

fn include_seekable_alternatives(order: &mut Vec<usize>, all: Vec<usize>, ranged: &[Option<bool>], bad: &[bool]) {
    let preferred: HashSet<_> = order.iter().copied().collect();
    order.extend(all.into_iter().filter(|i| !preferred.contains(i)));
    order.sort_by_key(|&i| (bad[i], ranged[i] == Some(false)));
}

/// The race is over when the best link still in it has answered with seek
/// support: every link before it failed, cannot seek or is not being asked.
fn settled(order: &[usize], waiting: impl Fn(usize) -> bool, good: impl Fn(usize) -> Option<bool>) -> Option<usize> {
    for &i in order {
        if waiting(i) { return None; }
        if good(i) == Some(true) { return Some(i); }
    }
    None
}

/// Asks the likely starters of an open detail page before "play" is pressed,
/// so the choice is already made then. Observations stay in RAM.
pub(super) async fn warm(app: &Arc<AppState>, ctx: &Arc<Ctx>, gen: u64, idx: usize, flight: &pipeline::Flight) {
    let d = {
        let st = ctx.st();
        if st.detail_gen != gen || idx >= st.detail.eps.len() { return; }
        st.detail.clone()
    };
    let ok = |l: &Value| link_ok(l) && matches_episode(&d, idx, l);
    let Ok(answer) = early(app, &d, idx, flight, ok, || {
        let st = ctx.st();
        st.detail_gen == gen && st.playing.is_none() && !st.resolving
    }).await else { return };
    let links = dedupe_links(answer["links"].as_array().into_iter().flatten().filter(|l| ok(l)).cloned().collect());
    let alive = || { let st = ctx.st(); st.detail_gen == gen && st.playing.is_none() && !st.resolving };
    let start = std::time::Instant::now();
    let found = prepare(app, &d, idx, &links, true, alive).await.is_some();
    tracing::info!(links = links.len(), found, ms = start.elapsed().as_millis() as u64, "perf: starters asked on the detail page");
}

/// Race only ordinary CS3 URLs. The winning family includes the audio label,
/// rendition height and transport. A newly published mirror cannot extend
/// the short window once the previous winner proved seekable.
pub(super) async fn early(app: &Arc<AppState>, d: &Detail, idx: usize, flight: &pipeline::Flight, valid: impl Fn(&Value) -> bool, alive: impl Fn() -> bool) -> pipeline::Reply {
    use pipeline::Enough;
    let mut jobs = tokio::task::JoinSet::new();
    let mut asked = HashSet::new();
    let mut seen = 0;
    let mut quiet = std::time::Instant::now();
    let mut winner = None;
    loop {
        if !alive() {
            return Err("İstek durduruldu".into());
        }
        if flight.done() {
            return flight.result().await;
        }
        let all = flight.videos();
        if seen != all.len() {
            seen = all.len();
            quiet = std::time::Instant::now();
        }
        let links = dedupe_links(all.into_iter().filter(&valid).collect());
        if links.is_empty() {
            flight.video_after(seen).await;
            continue;
        }
        let labels = link_labels(app, d, &links);
        let (order, last) = ranked_with_history(app, d, idx, &links, &labels);
        for &i in &order {
            let l = &links[i];
            if sources::is_lazy(l) {
                continue;
            }
            let label = labels.get(i).and_then(Option::as_ref).map(|a| a.0.as_str());
            if last.as_ref().is_some_and(|f| *f == sources::family(l, label)) && !sources::host_failed_recently(&sources::failed_host_of(l)) && sound(l) == Some(true) {
                winner.get_or_insert_with(std::time::Instant::now);
            }
            if jobs.len() >= PRELOAD_LINK_TRIES || asked.len() >= MAX_ASKED || observation(l, None).is_some() || !asked.insert(sources::digest(l)) {
                continue;
            }
            let link = l.clone();
            let spec = spec_of(&link, String::new());
            jobs.spawn(async move {
                let result = stream_caps::probe_seek(&spec.url, &spec.headers, spec.referer.as_deref(), &AtomicBool::new(false)).await;
                learn(&link, result);
            });
        }
        let best = order.iter().filter(|&&i| !closed(&links[i])).map(|&i| sources::height_of(&links[i])).max();
        let mut wait = match pipeline::start_now(best, flight.elapsed(), quiet.elapsed()) {
            Enough::Yes => return Ok(flight.so_far()),
            Enough::After(d) => d,
            Enough::No => Duration::from_secs(3600),
        };
        if let Some(start) = winner {
            wait = wait.min(Duration::from_millis(200).saturating_sub(start.elapsed()));
            if wait.is_zero() {
                return Ok(flight.so_far());
            }
        }
        tokio::select! {
            () = flight.video_after(seen) => {},
            _ = jobs.join_next(), if !jobs.is_empty() => {},
            () = tokio::time::sleep(wait) => {},
        }
    }
}

/// Stash only quota-free file metadata. A missing episode invalidates this
/// candidate but never opens a second torrent or an addon URL speculatively.
pub(super) async fn inspect_next(ctx: &Ctx, answer: &mut Value, selected: &Value) {
    use turkostream_sources::torbox::TorBoxError;
    if !sources::is_lazy(selected) {
        return;
    }
    let result = ctx.remote.inspect(selected).await;
    let Some(row) = answer["links"].as_array_mut().and_then(|a| a.iter_mut().find(|l| l["lazy"] == selected["lazy"])) else { return };
    match result {
        Ok(Some(file)) => {
            chosen_file(row, &file);
            row["singleFile"] = true.into();
            row["cacheProof"] = "torbox".into();
            row["cache"] = "ready".into();
        }
        Err(TorBoxError::NoEpisode | TorBoxError::NoVideo) => row["wrongEpisode"] = true.into(),
        Err(TorBoxError::NotCached) => row["cache"] = "missing".into(),
        _ => {}
    }
}

/// Most links one race asks, and how long it may run while every answer so
/// far was a refusal.
const MAX_ASKED: usize = 9;
const REFUSED_WAIT: u64 = 3500;

/// Asks the starters before a playback. `false` only when that playback was
/// cancelled; that none of `links` can start is for the caller to tell.
pub(super) async fn went_on(app: &Arc<AppState>, d: &Detail, idx: usize, links: &[Value], alive: impl Fn() -> bool, stopped: impl Fn() -> bool) -> bool {
    prepare(app, d, idx, links, false, alive).await;
    !stopped()
}

/// One shared deadline. Dropping JoinSet cancels all outstanding requests.
pub(super) async fn prepare(app: &Arc<AppState>, d: &Detail, idx: usize, links: &[Value], preload: bool, alive: impl Fn() -> bool) -> Option<usize> {
    if links.is_empty() || !alive() { return None; }
    let labels = link_labels(app, d, links);
    let order = ranked(app, d, idx, links, &labels);
    // Asking a lazy link opens it on the user's account: the best by name plays.
    if links.iter().any(sources::is_lazy) { return order.first().copied(); }
    if (!preload && order.len() <= 1) || order.first().is_some_and(|&i| sound(&links[i]) == Some(true)) {
        return order.first().copied();
    }
    let mut jobs = tokio::task::JoinSet::new();
    let mut waiting = HashSet::new();
    let mut candidates = order.iter().copied().filter(|&i| observation(&links[i], None).is_none()).collect::<Vec<_>>();
    // Sample distinct qualities before spending the budget on identical mirrors.
    let mut seen = HashSet::new();
    let mut distinct = Vec::new();
    candidates.retain(|&i| {
        if seen.insert(sources::height_of(&links[i])) { distinct.push(i); false } else { true }
    });
    // Legacy host history only breaks ties for spare probe slots. It is
    // never evidence for a different rendition on the same host.
    if candidates.len() > PRELOAD_LINK_TRIES.saturating_sub(distinct.len()) {
        candidates.sort_by_cached_key(|&i| stream_caps::known(&sources::failed_host_of(&links[i])) != Some(true));
    }
    // A refused link hands its slot to the next one: asking here costs a
    // fraction of what a failed open in the player does.
    let mut queue = distinct.into_iter().chain(candidates).take(MAX_ASKED);
    // A first refusal counts at once: the link's other ways take another round
    // trip or two, and the next link need not wait for them.
    let doubts: Vec<Arc<AtomicBool>> = links.iter().map(|_| Arc::default()).collect();
    let mut replaced = HashSet::new();
    let ask = |i: usize, jobs: &mut tokio::task::JoinSet<_>| {
        let spec = spec_of(&links[i], String::new());
        let doubt = doubts[i].clone();
        jobs.spawn(async move { (i, stream_caps::probe_seek(&spec.url, &spec.headers, spec.referer.as_deref(), &doubt).await) });
    };
    for i in queue.by_ref().take(PRELOAD_LINK_TRIES) {
        waiting.insert(i);
        ask(i, &mut jobs);
    }
    let start = tokio::time::Instant::now();
    let (mut refused, mut usable) = (0, false);
    while !jobs.is_empty() {
        for i in waiting.iter().copied().filter(|&i| doubts[i].load(Ordering::Acquire)).collect::<Vec<_>>() {
            if replaced.insert(i) {
                for n in queue.by_ref().take(2) { waiting.insert(n); ask(n, &mut jobs); }
            }
        }
        let limit = if (refused > 0 || !replaced.is_empty()) && !usable { REFUSED_WAIT } else if preload { 2000 } else { 1200 };
        tokio::select! {
            _ = tokio::time::sleep_until(start + Duration::from_millis(limit)) => break,
            _ = tokio::time::sleep(Duration::from_millis(75)) => {},
            Some(Ok((i, result))) = jobs.join_next() => {
                if !alive() { return None; }
                let failed = learn(&links[i], result);
                waiting.remove(&i);
                if failed {
                    refused += 1;
                    if replaced.insert(i) {
                        for n in queue.by_ref().take(2) { waiting.insert(n); ask(n, &mut jobs); }
                    }
                } else {
                    usable = true;
                }
                if let Some(best) = settled(&order, |i| waiting.contains(&i), |i| sound(&links[i])) {
                    return Some(best);
                }
            }
        }
        if !alive() { return None; }
    }
    if refused > 0 { tracing::info!(refused, usable, ms = start.elapsed().as_millis() as u64, "sources refused before opening"); }
    // Refused once and still unanswered goes after the links nothing is known
    // against.
    let mut last = ranked(app, d, idx, links, &labels);
    last.sort_by_key(|i| waiting.contains(i) && doubts[*i].load(Ordering::Acquire));
    last.into_iter().find(|&i| !preload || observation(&links[i], None).is_some_and(|v| !v.failed))
}

pub(super) fn measured_cap(p: &mut Playing, full: bool) {
    p.seek_ok.insert(p.current, full);
    if sources::is_lazy(&p.links[p.current]) {
        p.links[p.current]["fullRange"] = full.into();
        if p.links[p.current]["cacheProof"] == "torbox" { p.links[p.current]["singleFile"] = true.into(); }
    }
    observation(&p.links[p.current], Some(Observation::new(Some(full))));
}

#[derive(Clone, Copy, Default)]
struct Progress {
    entry: i64,
    epoch: u64,
    first: Option<f64>,
    last: f64,
}

impl Progress {
    fn advancing(&mut self, epoch: u64, pos: f64) -> bool {
        if epoch != self.epoch || pos < self.last || pos - self.last > 3.0 {
            self.first = None;
        }
        self.last = pos;
        self.epoch = epoch;
        pos - *self.first.get_or_insert(pos) >= 3.0
    }
}

thread_local! {
    static PROGRESS: std::cell::Cell<Option<Progress>> = const { std::cell::Cell::new(None) };
}

pub(super) fn loaded(entry: i64) {
    PROGRESS.set(Some(Progress { entry, ..Default::default() }));
}

pub(crate) fn progress(app: &Arc<AppState>, entry: i64, pos: f64) {
    let Some(mut sample) = PROGRESS.get().filter(|v| v.entry == entry) else { return };
    if !sample.advancing(crate::mpv::events::analysis_epoch(), pos) {
        PROGRESS.set(Some(sample));
        return;
    }
    PROGRESS.set(None);
    if !ours(entry) || !FILE_READY.load(Ordering::SeqCst) { return; }
    let Some(ctx) = CTX.get() else { return };
    let st = ctx.st();
    let Some(p) = st.playing.as_ref() else { return };
    let i = p.current;
    if p.failed[i] || st.detail.eps.get(p.detail_ep).is_none() { return; }
    let family = sources::family(&p.links[i], p.labels[i].as_ref().map(|v| v.0.as_str()));
    let changed = app.with(|s, _| {
        let Some(k) = work(&s.profile.name, &st.detail, p.detail_ep) else { return false };
        if s.successful_sources.get(&k) == Some(&family) { return false; }
        s.successful_sources.insert(k, family);
        true
    }).unwrap_or(false);
    drop(st);
    if changed { crate::bridge::persist::save_debounced(app); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_audio_does_not_hide_seekable_alternatives() {
        let mut order = vec![0];
        include_seekable_alternatives(&mut order, vec![2, 1, 0], &[Some(false), None, Some(true)], &[false; 3]);
        assert_eq!(order, [2, 1, 0]);
        let mut order = vec![0];
        include_seekable_alternatives(&mut order, vec![2, 0, 1], &[Some(true), None, Some(true)], &[false; 3]);
        assert_eq!(order, [0, 2, 1]);
    }

    /// A slow source is left only for a link that was asked and is faster.
    #[test]
    fn a_slow_source_is_left_only_for_a_measured_faster_one() {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let (mut rd, mut w) = (BufReader::new(c.try_clone().unwrap()), c);
                let (mut head, mut line) = (String::new(), String::new());
                while rd.read_line(&mut line).unwrap_or(0) > 2 { head.push_str(&line); line.clear(); }
                if head.starts_with("GET /dead") {
                    let _ = w.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                let total = 1_000_000usize;
                let low = head.to_ascii_lowercase();
                let (a, b) = low.split("range: bytes=").nth(1).unwrap().lines().next().unwrap().split_once('-').unwrap();
                let a: usize = a.parse().unwrap();
                let b = b.trim().parse::<usize>().unwrap_or(total - 1).min(total - 1);
                let _ = write!(w, "HTTP/1.1 206 Partial Content\r\nContent-Type: video/x-matroska\r\nConnection: close\r\nContent-Range: bytes {a}-{b}/{total}\r\nContent-Length: {}\r\n\r\n", b - a + 1);
                let _ = w.write_all(&vec![7u8; b - a + 1]);
            });
        });
        let links: Vec<Value> = ["now", "dead", "fast"].iter().map(|n| json!({ "name": n, "url": format!("{base}/{n}.mkv") })).collect();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert_eq!(rt.block_on(faster(&links, &[1, 2], 1000.0)), Some(2), "the refusing one is passed over");
        assert_eq!(rt.block_on(faster(&links, &[1, 2], 1e12)), None, "no gain: stay");
        assert_eq!(rt.block_on(faster(&links, &[1], 0.0)), None, "a slow picture is better than none");
    }

    #[test]
    fn race_ends_when_the_best_remaining_link_answers() {
        let known = |v: [Option<bool>; 3]| move |i: usize| v[i];
        // The leader is still being asked: a later answer does not win yet.
        assert_eq!(settled(&[0, 1, 2], |i| i == 0, known([None, Some(true), None])), None);
        // The leader failed or cannot seek: the next good one wins at once.
        assert_eq!(settled(&[0, 1, 2], |i| i == 2, known([Some(false), Some(true), None])), Some(1));
        // Not asked (no slot): it does not hold the race.
        assert_eq!(settled(&[0, 1, 2], |_| false, known([None, None, Some(true)])), Some(2));
        assert_eq!(settled(&[0, 1, 2], |_| false, known([Some(false); 3])), None);
    }

    #[test]
    fn op109b_resume_seek_is_not_progress() {
        let mut p = Progress::default();
        assert!(!p.advancing(1, 1.0));
        assert!(!p.advancing(2, 900.0));
        assert!(!p.advancing(2, 900.0));
        assert!(!p.advancing(2, 902.0));
        assert!(p.advancing(2, 903.0));
    }

    #[test]
    fn op109b_next_episode_same_work_and_distinct_cuts() {
        let answer = json!({"episodes":[{"name":"Episode 1","data":"a"},{"name":"Episode 2","data":"b"}]});
        let mut d = Detail { title: "Show".into(), series: true, year: Some(2011), eps: episodes::parse(&answer).into(), ..Default::default() };
        d.item.provider = "P".into();
        d.item.url = "card".into();
        assert!(work("A", &d, 0).is_some());
        assert_eq!(work("A", &d, 0), work("A", &d, 1));
        assert_ne!(work("A", &d, 0), work("B", &d, 1));
        let a = json!({"name":"Show S01E01","source":"Direct","url":"same"});
        let b = json!({"name":"Show S01E02","source":"Download","url":"same"});
        assert!(!matches_episode(&d, 1, &a));
        assert!(matches_episode(&d, 1, &b));
        observation(&a, Some(Observation::new(Some(false))));
        assert_eq!(ranged_of(&[a.clone(), b]), vec![Some(false), None]);
        observation(&a, Some(Observation::new(Some(true))));
        assert_eq!(ranged_of(&[a]), vec![Some(true)]);
    }
}
