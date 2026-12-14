//! One command at a time per player. Only blocking analysis workers wait.
//! Concurrent readers share a piece, never a caller-owned temporary directory.
use super::stream::{parse_cache_state, TempDir};
use crate::mpv::{events::analysis_epoch, motion_trace, player::MpvPlayer};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::Duration,
};

#[derive(PartialEq, Eq, Clone)]
struct Key {
    epoch: u64,
    range: [String; 2],
    tracks: [Option<String>; 4],
}
struct Request {
    key: Key,
    result: OnceLock<Result<TempDir, String>>,
}
#[derive(Default)]
struct Queue {
    jobs: VecDeque<Arc<Request>>,
    clients: usize,
    running: bool,
}
#[derive(Default)]
pub(crate) struct Dumps {
    queue: Mutex<Queue>,
    wake: Condvar,
}
impl Dumps {
    fn run(
        &self,
        key: Key,
        preview: bool,
        valid: impl Fn() -> bool,
        write: impl FnOnce() -> Result<TempDir, String>,
    ) -> Result<Arc<Request>, String> {
        if !valid() {
            return Err("stale".into());
        }
        let mut q = self.queue.lock().unwrap();
        let same = q.jobs.iter().find(|r| r.key == key).cloned();
        if q.clients >= 4
            || (same.is_none() && (q.jobs.len() >= 3 || (preview && !q.jobs.is_empty())))
        {
            return Err("dump busy".into());
        }
        let r = same.unwrap_or_else(|| {
            let r = Arc::new(Request {
                key,
                result: OnceLock::new(),
            });
            q.jobs.push_back(r.clone());
            r
        });
        q.clients += 1;
        drop(q);
        loop {
            let alive = valid();
            let mut q = self.queue.lock().unwrap();
            if !alive || r.result.get().is_some() {
                q.clients -= 1;
                if Arc::strong_count(&r) == 2 {
                    q.jobs.retain(|j| !Arc::ptr_eq(j, &r));
                }
                self.wake.notify_all();
                if !alive {
                    drop(r);
                    return Err("stale".into());
                }
                drop(q);
                if let Some(Err(e)) = r.result.get() {
                    return Err(e.clone());
                }
                return Ok(r);
            }
            if !q.running && q.jobs.front().is_some_and(|j| Arc::ptr_eq(j, &r)) {
                q.running = true;
                drop(q);
                // OnceLock waiters would be uncancellable. Claim the writer
                // under the queue lock instead (see running flag).
                break;
            }
            drop(
                self.wake
                    .wait_timeout(q, Duration::from_millis(60))
                    .unwrap(),
            );
        }
        let _ = r.result.set(write());
        let mut q = self.queue.lock().unwrap();
        q.running = false;
        q.jobs.pop_front();
        q.clients -= 1;
        self.wake.notify_all();
        drop(q);
        if !valid() {
            return Err("stale".into());
        }
        if let Some(Err(e)) = r.result.get() {
            return Err(e.clone());
        }
        Ok(r)
    }
}

fn tracks(m: &MpvPlayer) -> [Option<String>; 4] {
    ["vid", "aid", "sid", "secondary-sid"].map(|k| m.get_property_string(k).ok())
}

pub(crate) fn piece(
    m: &MpvPlayer,
    path: &Path,
    a: f64,
    b: f64,
    epoch: u64,
    preview: bool,
    alive: &dyn Fn() -> bool,
) -> Result<(), String> {
    if epoch != analysis_epoch() || !alive() {
        return Err("stale".into());
    }
    let selected = tracks(m);
    let key = Key {
        epoch,
        range: [format!("{a:.3}"), format!("{b:.3}")],
        tracks: selected.clone(),
    };
    // A timed-out async owner drops its private directory, even if
    // spawn_blocking has already begun and cannot itself be aborted.
    // Never query the demuxer repeatedly while another dump owns it.
    let valid = || epoch == analysis_epoch() && path.parent().is_some_and(Path::is_dir);
    let r = m.dumps.run(key.clone(), preview, valid, || {
        let dir = TempDir::new("piece").map_err(|e| e.to_string())?;
        let output = dir.0.join("piece.mkv");
        if !m
            .get_property_string("demuxer-cache-state")
            .ok()
            .as_deref()
            .and_then(parse_cache_state)
            .is_some_and(|c| c.covers(a, b))
            || !valid()
            || !alive()
            || tracks(m) != selected
        {
            return Err("uncached or stale".into());
        }
        let _task = motion_trace::task("dump");
        let ok = m
            .command(&[
                "dump-cache",
                &key.range[0],
                &key.range[1],
                &output.to_string_lossy(),
            ])
            .is_ok();
        let bytes = output.metadata().ok().map(|m| m.len());
        motion_trace::dump(bytes);
        if !ok || bytes.is_none_or(|n| n == 0) {
            return Err("dump failed".into());
        }
        Ok(dir)
    })?;
    if !alive() || tracks(m) != selected {
        return Err("track changed".into());
    }
    let dir = r.result.get().unwrap().as_ref().map_err(Clone::clone)?;
    let source = dir.0.join("piece.mkv");
    std::fs::hard_link(&source, path)
        .or_else(|_| std::fs::copy(&source, path).map(|_| ()))
        .map_err(|e| e.to_string())?;
    if !valid() || !alive() {
        return Err("stale".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    fn key(n: u64) -> Key {
        Key {
            epoch: 1,
            range: [n.to_string(), (n + 1).to_string()],
            tracks: Default::default(),
        }
    }

    #[test]
    fn motion_dump_shares_success_and_releases_waiting_command() {
        let gate = Dumps::default();
        let (entered, started) = channel();
        let (release, wait) = channel();
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                gate.run(
                    key(1),
                    false,
                    || true,
                    move || {
                        entered.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(4)).unwrap();
                        let tmp = std::env::temp_dir().join(format!(
                            "ks-dump-test-{}-{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_nanos()
                        ));
                        std::fs::create_dir(&tmp).unwrap();
                        Ok(TempDir(tmp))
                    },
                )
                .unwrap()
            });
            started.recv_timeout(Duration::from_secs(2)).unwrap();
            let (tx, rx) = channel();
            let ref_gate = &gate;
            let other = s.spawn(move || {
                let seen = std::cell::Cell::new(false);
                ref_gate.run(
                    key(2),
                    false,
                    || {
                        if seen.replace(true) {
                            let _ = tx.send(());
                        }
                        true
                    },
                    || Err("next".into()),
                )
            });
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let count = std::cell::Cell::new(false);
            let duplicate = gate
                .run(
                    key(1),
                    false,
                    || {
                        if count.replace(true) {
                            let _ = release.send(());
                        }
                        true
                    },
                    || panic!("duplicate write"),
                )
                .unwrap();
            assert!(Arc::ptr_eq(&writer.join().unwrap(), &duplicate));
            assert_eq!(other.join().unwrap().err().as_deref(), Some("next"));
        });
    }

    #[test]
    fn motion_dump_coalesces_bounds_and_cancels() {
        let gate = Dumps::default();
        let (entered, started) = channel();
        let (release, wait) = channel();
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                gate.run(
                    key(1),
                    false,
                    || true,
                    move || {
                        entered.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(4)).unwrap();
                        Err("shared".into())
                    },
                )
            });
            started.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(gate.run(key(2), true, || true, || panic!()).is_err());
            let (tx, rx) = channel();
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let join = |n, tx: std::sync::mpsc::Sender<()>| {
                let g = &gate;
                let cancel = cancel.clone();
                s.spawn(move || {
                    let checks = std::cell::Cell::new(0);
                    g.run(
                        key(n),
                        false,
                        || {
                            let check = checks.get();
                            checks.set(check + 1);
                            if check == 1 {
                                tx.send(()).unwrap()
                            }
                            n == 1 || !cancel.load(std::sync::atomic::Ordering::SeqCst)
                        },
                        || panic!("duplicate or stale write"),
                    )
                })
            };
            let same = join(1, tx.clone());
            let other = join(2, tx.clone());
            let last = join(3, tx);
            for _ in 0..3 {
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            }
            assert!(gate.run(key(4), false, || true, || panic!()).is_err());
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            gate.wake.notify_all();
            assert_eq!(other.join().unwrap().err().as_deref(), Some("stale"));
            assert_eq!(last.join().unwrap().err().as_deref(), Some("stale"));
            release.send(()).unwrap();
            for result in [first.join(), same.join()] {
                assert_eq!(result.unwrap().err().as_deref(), Some("shared"));
            }
            assert!(gate.queue.lock().unwrap().jobs.is_empty());
        });
    }
}
