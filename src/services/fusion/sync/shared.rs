//! Only successful, timestamp-checked PCM is shared. Each reader keeps its
//! own budget, failures and player callbacks. Old readers cannot repopulate
//! a new playback session, even when the same URL is opened again.
use super::*;
use std::sync::Weak;
use tokio::sync::watch;

const LIMIT: usize = 16 * 1024 * 1024;
static CURRENT: Mutex<Option<Arc<Windows>>> = Mutex::new(None);
static ACTIVE: AtomicU32 = AtomicU32::new(0);

static IDLE: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(crate) async fn wait_for_analysis() {
    loop {
        let idle = IDLE.notified();
        if !analysis_active() { return; }
        idle.await;
    }
}

pub(crate) struct ActiveAnalysis;
impl ActiveAnalysis {
    pub(crate) fn start() -> Self {
        ACTIVE.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for ActiveAnalysis {
    fn drop(&mut self) {
        if ACTIVE.fetch_sub(1, Ordering::Release) == 1 { IDLE.notify_waiters(); }
    }
}
pub(crate) fn analysis_active() -> bool {
    ACTIVE.load(Ordering::Acquire) != 0
}

pub(crate) fn new_media() {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take();
}
pub(super) fn current() -> Arc<Windows> {
    CURRENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .clone()
}

#[derive(Default)]
pub(super) struct Windows {
    data: Mutex<Vec<(Key, Arc<Pcm>)>>,
    flights: Mutex<Vec<(Vec<Key>, Weak<watch::Sender<()>>)>>,
}

pub(super) fn contains(k: &Key, w: &Key) -> bool {
    k.0 == w.0 && k.1 == w.1 && k.2 <= w.2 && k.2 + k.3 >= w.2 + w.3
}

impl Windows {
    // Enumerate only decoded, available samples. Never bridge two pieces
    // across a seek or infer a continuous timeline from adjacent entries.
    pub(super) fn ranges(&self, id: u64, stream: Option<u32>) -> Vec<(f64, f64)> {
        let Ok(data) = self.data.lock() else { return Vec::new() };
        data.iter().rev().filter(|(k, _)| k.0 == id && k.1 == stream).map(|(k, pcm)| {
            let start = k.2 as f64 / 1000. + pcm.lead;
            let end = start + pcm.mid.len().min(pcm.side.len()) as f64 / f64::from(super::RATE);
            (start, end.min((k.2 + k.3) as f64 / 1000.))
        }).collect()
    }

    fn usable(k: &Key, p: &Pcm, want: &Key) -> bool {
        k == want || (contains(k, want) && slice_bounds(p, k, want).is_some())
    }

    pub(super) fn has(&self, want: &Key) -> bool {
        self.data.lock().is_ok_and(|data| data.iter().rev().any(|(k, p)| Self::usable(k, p, want)))
    }

    pub(super) fn get(&self, want: &Key) -> Option<Arc<Pcm>> {
        let mut data = self.data.lock().ok()?;
        let pos = data.iter().rposition(|(k, p)| Self::usable(k, p, want))?;
        let (key, p) = data.remove(pos);
        data.push((key, p.clone()));
        drop(data);
        if key == *want {
            return Some(p);
        }
        slice(&p, &key, want)
    }

    pub(super) fn put(&self, key: Key, p: Arc<Pcm>) {
        let size = |p: &Pcm| 4 * (p.mid.capacity() + p.side.capacity());
        if size(&p) > LIMIT {
            return;
        }
        let Ok(mut data) = self.data.lock() else {
            return;
        };
        data.retain(|(k, _)| *k != key);
        data.push((key, p));
        let mut total = 0;
        let keep = data
            .iter()
            .rev()
            .take_while(|(_, p)| {
                total += size(p);
                total <= LIMIT
            })
            .count();
        let excess = data.len() - keep;
        data.drain(..excess);
    }

    // A batch reserves all its windows in one critical section. Dropping
    // the owner (including cancellation) wakes waiters to recheck/retry.
    pub(super) async fn reserve(
        &self,
        keys: Vec<Key>,
        end: Instant,
    ) -> Result<Arc<watch::Sender<()>>, String> {
        loop {
            let mut wait = {
                let mut flights = self.flights.lock().map_err(|_| "analiz kilidi")?;
                flights.retain(|(_, s)| s.strong_count() > 0);
                let wait = flights.iter().find_map(|(running, s)| {
                    running
                        .iter()
                        .any(|k| keys.iter().any(|w| contains(k, w)))
                        .then(|| s.upgrade().map(|tx| tx.subscribe()))
                        .flatten()
                });
                let Some(wait) = wait else {
                    let sender = Arc::new(watch::channel(()).0);
                    flights.push((keys, Arc::downgrade(&sender)));
                    return Ok(sender);
                };
                wait
            };
            let _ = tokio::time::timeout_at(end.into(), wait.changed())
                .await
                .map_err(|_| "analiz süresi doldu")?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn op108_short_recent_window_does_not_mask_valid_pcm() {
        let windows = Windows::default();
        let samples = |n| Arc::new(Pcm { mid: vec![1.; n], side: vec![2.; n], lead: 0. });
        let want = (1, Some(2), 3000, 1000);
        windows.put((1, Some(2), 0, 5000), samples(8000));
        assert!(!windows.has(&want));
        windows.put((1, Some(2), 0, 6000), samples(48000));
        windows.put((1, Some(2), 1000, 4000), samples(8000));
        assert!(windows.has(&want));
        assert_eq!(windows.get(&want).unwrap().mid.len(), 8000);
        assert!(!windows.has(&(1, Some(3), 3000, 1000)));
    }

    #[test]
    fn op102_ranges_context_and_memory_bound() {
        let windows = Windows::default();
        let p = Arc::new(Pcm {
            mid: vec![1.; 80000],
            side: vec![2.; 80000],
            lead: 0.,
        });
        let id = |url: &str, h: &str| {
            identity(&HttpCtx::from_pairs(
                url,
                [("x-test".into(), h.into())],
                None,
            ))
        };
        let a = id("https://media.invalid/a?rev=1", "a");
        windows.put((a, Some(1), 5000, 10000), p.clone());
        assert!(Arc::ptr_eq(
            &windows.get(&(a, Some(1), 5000, 10000)).unwrap(),
            &p
        ));
        assert_eq!(
            windows.get(&(a, Some(1), 6000, 2000)).unwrap().mid.len(),
            16000
        );
        assert!(windows.get(&(a, Some(1), 6000, 10000)).is_none());
        assert!(windows.get(&(a, Some(2), 6000, 2000)).is_none());
        for other in [
            id("https://media.invalid/a?rev=2", "a"),
            id("https://media.invalid/a?rev=1", "b"),
        ] {
            assert!(windows.get(&(other, Some(1), 6000, 2000)).is_none());
        }
        for i in 1..32 {
            windows.put((a, Some(1), 15000 * i, 10000), p.clone());
        }
        assert!(windows.get(&(a, Some(1), 5000, 10000)).is_none());
        assert!(windows.data.lock().unwrap().len() * 640000 <= LIMIT);
    }

    #[tokio::test]
    async fn op102_batch_join_and_cancel() {
        let cache = Windows::default();
        let a = (1, None, 0, 10000);
        let b = (1, None, 20000, 10000);
        let end = Instant::now() + Duration::from_secs(2);
        let owner = cache.reserve(vec![a, b], end).await.unwrap();
        use std::future::Future;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut waiter = Box::pin(cache.reserve(vec![(1, None, 21000, 5000)], end));
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        let mut cancelled = Box::pin(cache.reserve(vec![a], end));
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        drop(cancelled);
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        drop(owner);
        assert!(waiter.await.is_ok());
    }
}
