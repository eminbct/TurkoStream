use super::*;
use crate::services::stream_caps;

#[derive(Clone, Copy)]
struct Observation {
    at: std::time::Instant,
    seek: Option<bool>,
    failed: bool,
}

fn observation(l: &Value, new: Option<Observation>) -> Option<Observation> {
    // Exact request and release, including headers. Only a digest lives in RAM.
    static CACHE: Mutex<VecDeque<(String, Observation)>> = Mutex::new(VecDeque::new());
    let key = sources::digest(l);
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
    let ranged = ranged_of(links);
    let mut order = sources::ranked(links, labels, saved_pref(app, d).as_deref(), pin.as_ref(), last.as_deref(), &ranged, &bad);
    // A remembered audio group can contain only non-seekable mirrors.
    // Probe alternatives too, without changing explicit audio menu choices.
    if order.len() < links.len() {
        let all = sources::ranked(links, labels, None, pin.as_ref(), last.as_deref(), &ranged, &bad);
        include_seekable_alternatives(&mut order, all, &ranged, &bad);
    }
    (order, last)
}

fn include_seekable_alternatives(order: &mut Vec<usize>, all: Vec<usize>, ranged: &[Option<bool>], bad: &[bool]) {
    let preferred: HashSet<_> = order.iter().copied().collect();
    order.extend(all.into_iter().filter(|i| !preferred.contains(i)));
    order.sort_by_key(|&i| (bad[i], ranged[i] == Some(false)));
}

/// One shared deadline. Dropping JoinSet cancels all outstanding requests.
pub(super) async fn prepare(app: &Arc<AppState>, d: &Detail, idx: usize, links: &[Value], preload: bool, alive: impl Fn() -> bool) -> Option<usize> {
    if links.is_empty() || !alive() { return None; }
    let labels = link_labels(app, d, links);
    let order = ranked(app, d, idx, links, &labels);
    if (!preload && order.len() <= 1) || order.first().is_some_and(|&i|
        observation(&links[i], None).is_some_and(|o| !o.failed && o.seek == Some(true))) {
        return order.first().copied();
    }
    let mut jobs = tokio::task::JoinSet::new();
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
    for i in distinct.into_iter().chain(candidates).take(PRELOAD_LINK_TRIES) {
        let spec = spec_of(&links[i], String::new());
        jobs.spawn(async move {
            let result = stream_caps::probe_seek(&spec.url, &spec.headers, spec.referer.as_deref()).await;
            (i, result)
        });
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(if preload { 2000 } else { 1200 });
    while !jobs.is_empty() {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = tokio::time::sleep(Duration::from_millis(75)) => {},
            Some(Ok((i, result))) = jobs.join_next() => {
                if !alive() { return None; }
                let failed = result.is_err();
                let best = order.first() == Some(&i) && matches!(result, Ok(Some(true)));
                observation(&links[i], Some(Observation { at: std::time::Instant::now(), seek: result.ok().flatten(), failed }));
                // The leader already won every tie before gaining seek support.
                if best { return Some(i); }
            }
        }
        if !alive() { return None; }
    }
    ranked(app, d, idx, links, &labels).into_iter().find(|&i| !preload || observation(&links[i], None).is_some_and(|v| !v.failed))
}

pub(super) fn measured_cap(p: &mut Playing, full: bool) {
    p.seek_ok.insert(p.current, full);
    observation(&p.links[p.current], Some(Observation { at: std::time::Instant::now(), seek: Some(full), failed: false }));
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
        observation(&a, Some(Observation { at: std::time::Instant::now(), seek: Some(false), failed: false }));
        assert_eq!(ranged_of(&[a.clone(), b]), vec![Some(false), None]);
        observation(&a, Some(Observation { at: std::time::Instant::now(), seek: Some(true), failed: false }));
        assert_eq!(ranged_of(&[a]), vec![Some(true)]);
    }
}
