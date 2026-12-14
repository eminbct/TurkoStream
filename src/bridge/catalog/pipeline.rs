//! Share an in-flight plugin request while at least one consumer needs it.
//! Request digests and unsanitized answers stay in memory.
use super::*;
use std::time::Instant;
use tokio::sync::watch;

type Reply = Result<Value, String>;
pub(super) struct Flight {
    answer: watch::Receiver<Option<Arc<Reply>>>,
    task: tokio::task::AbortHandle,
    started: Instant,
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
}

fn shared(key: String, job: impl std::future::Future<Output = Reply> + Send + 'static) -> Arc<Flight> {
    static ACTIVE: OnceLock<Mutex<HashMap<String, std::sync::Weak<Flight>>>> = OnceLock::new();
    let mut map = ACTIVE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = map.get(&key).and_then(std::sync::Weak::upgrade) { return f; }
    map.retain(|_, task| task.strong_count() > 0);
    let (tx, answer) = watch::channel(None);
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let result = job.await;
        let _ = tx.send(Some(Arc::new(result)));
    });
    let flight = Arc::new(Flight { answer, started, task: task.abort_handle() });
    map.insert(key, Arc::downgrade(&flight));
    flight
}

pub(super) fn request(ctx: &Arc<Ctx>, p: &Prov, cid: Option<u64>, method: &'static str, params: Value) -> Arc<Flight> {
    let params = p.with(params);
    let key = sources::digest((Arc::as_ptr(&ctx.engine) as usize, cid, method, &params));
    let (engine, path) = (ctx.engine.clone(), p.path.clone());
    shared(key, async move {
        let start = Instant::now();
        let result = match cid {
            Some(id) => engine.call_on(id, method, params).await,
            None => engine.call(Some(&path), method, params).await,
        };
        tracing::info!(method, rpc_ms = start.elapsed().as_millis() as u64, ok = result.is_ok(), "perf: plugin round trip");
        result
    })
}

pub(super) async fn detail(ctx: &Arc<Ctx>, p: &Prov, url: &str) -> Reply {
    request(ctx, p, None, "load", json!({"url": url})).result().await
}

pub(super) struct Warm {
    gen: u64,
    idx: usize,
    provider: PathBuf,
    flight: Arc<Flight>,
    full: bool,
}

pub(super) fn warm(ctx: &Arc<Ctx>, p: &Prov, gen: u64, idx: usize, full: bool) -> Option<Arc<Flight>> {
    let mut st = ctx.st();
    if st.detail_gen != gen || st.resolving || st.playing.is_some() != full { return None; }
    let data = &st.detail.eps.get(idx)?.data;
    let timeout = if full { 30000 } else { EARLY_LINKS_MS };
    let flight = request(ctx, p, None, "loadLinks", json!({"data": data, "timeoutMs": timeout}));
    st.warm = Some(Warm { gen, idx, provider: p.path.clone(), flight: flight.clone(), full });
    // Never retain an unclaimed response for the life of a detail page.
    let owner = Arc::downgrade(ctx);
    let weak = Arc::downgrade(&flight);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(45)).await;
        if let (Some(ctx), Some(f)) = (owner.upgrade(), weak.upgrade()) {
            let mut st = ctx.st();
            if st.warm.as_ref().is_some_and(|w| Arc::ptr_eq(&w.flight, &f)) {
                st.warm = None;
            }
        }
    });
    Some(flight)
}

pub(super) async fn first(ctx: &Arc<Ctx>, p: &Prov, gen: u64, idx: usize, data: &str) -> Reply {
    let warm = ctx.st().warm.take().filter(|w| w.gen == gen && w.idx == idx && w.provider == p.path
        && w.flight.started.elapsed() < Duration::from_secs(45)
        && w.flight.answer.borrow().as_deref().is_none_or(|r|
            r.as_ref().is_ok_and(|v| v["links"].as_array().is_some_and(|a| a.iter().any(link_ok)))));
    let (flight, limit) = match warm {
        Some(w) => (w.flight, if w.full { LOAD_LINKS_TIMEOUT } else { EARLY_LINKS_TIMEOUT }),
        None => (request(ctx, p, None, "loadLinks", json!({"data": data, "timeoutMs": EARLY_LINKS_MS})), EARLY_LINKS_TIMEOUT),
    };
    let deadline = (flight.started + limit).into();
    tokio::time::timeout_at(deadline, flight.result()).await.unwrap_or_else(|_| Err("zaman aşımı".into()))
}

pub(super) async fn full(ctx: &Arc<Ctx>, p: &Prov, data: &str) -> Reply {
    let flight = request(ctx, p, None, "loadLinks", json!({"data": data,"timeoutMs":30000}));
    tokio::time::timeout(LOAD_LINKS_TIMEOUT, flight.result()).await.unwrap_or_else(|_| Err("zaman aşımı".into()))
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
        assert_eq!(early_outcome(&b.result().await), Early::Partial);
        drop(b);
        assert_eq!(shared("slow-test".into(), async { Ok(json!(2)) }).result().await.unwrap(), json!(2));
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
