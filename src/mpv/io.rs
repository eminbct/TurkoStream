//! Single-threaded FIFO worker (`mpv-io`) for off-UI-thread libmpv calls.
//!
//! With `vo=libmpv`, the Slint UI thread is also mpv's render thread: any
//! blocking `MpvPlayer` property read/write or command on the UI thread can
//! deadlock against `vo_libmpv`'s flip timeout. Callers dispatch mpv I/O here
//! and receive results back on the Slint event loop.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};

use crate::mpv::player::MpvPlayer;
use crate::state::MpvState;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Single-thread FIFO job queue. Factored out so unit tests can verify FIFO
/// ordering without a live libmpv instance.
struct Worker {
    tx: Sender<Job>,
}

impl Worker {
    fn start(name: &str) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            // Blocks on channel recv; exits cleanly if all senders are dropped.
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        if let Err(e) = spawned {
            tracing::error!(name, error = %e, "mpv-io worker thread spawn failed");
        }
        Self { tx }
    }

    fn send(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.tx.send(Box::new(job));
    }
}

static WORKER: OnceLock<Worker> = OnceLock::new();

fn worker() -> &'static Worker {
    WORKER.get_or_init(|| Worker::start("mpv-io"))
}

/// Fire-and-forget mpv operation on the `mpv-io` worker thread (FIFO).
/// Skipped if `mpv` is not initialized.
pub(crate) fn exec(mpv: &Arc<MpvState>, job: impl FnOnce(&MpvPlayer) + Send + 'static) {
    let mpv = mpv.clone();
    worker().send(move || {
        let Ok(player) = mpv.get() else { return };
        job(player);
    });
}

/// Run an mpv operation on the `mpv-io` worker thread (FIFO), then run `then`
/// on the Slint event loop with its return value. Skipped (`then` not called)
/// if `mpv` is not initialized.
pub(crate) fn call<R: Send + 'static>(
    mpv: &Arc<MpvState>,
    job: impl FnOnce(&MpvPlayer) -> R + Send + 'static,
    then: impl FnOnce(R) + Send + 'static,
) {
    let mpv = mpv.clone();
    worker().send(move || {
        let Ok(player) = mpv.get() else { return };
        let res = job(player);
        let _ = slint::invoke_from_event_loop(move || then(res));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn worker_runs_jobs_strictly_fifo() {
        let w = Worker::start("mpv-io-test-fifo");
        let log = Arc::new(Mutex::new(Vec::<usize>::new()));
        let (done_tx, done_rx) = mpsc::channel();

        for i in 0..32 {
            let log = log.clone();
            w.send(move || {
                log.lock().unwrap().push(i);
            });
        }
        w.send(move || {
            let _ = done_tx.send(());
        });

        done_rx.recv_timeout(Duration::from_secs(2)).expect("worker drained");
        let expected: Vec<usize> = (0..32).collect();
        assert_eq!(*log.lock().unwrap(), expected);
    }

    #[test]
    fn uninitialized_mpv_skips_exec_and_call() {
        let mpv = Arc::new(MpvState::default());
        let ran = Arc::new(AtomicBool::new(false));
        let then_ran = Arc::new(AtomicBool::new(false));

        {
            let ran = ran.clone();
            exec(&mpv, move |_| {
                ran.store(true, Ordering::SeqCst);
            });
        }
        {
            let ran = ran.clone();
            let then_ran = then_ran.clone();
            call(
                &mpv,
                move |_| {
                    ran.store(true, Ordering::SeqCst);
                    42
                },
                move |_| {
                    then_ran.store(true, Ordering::SeqCst);
                },
            );
        }

        // Queue a barrier on the shared worker to ensure prior jobs have been processed.
        let (tx, rx) = mpsc::channel();
        worker().send(move || {
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2)).expect("barrier processed");

        assert!(!ran.load(Ordering::SeqCst));
        assert!(!then_ran.load(Ordering::SeqCst));
    }
}
