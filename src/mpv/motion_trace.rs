//! Numeric-only, opt-in flight history. Only Media Info writes a snapshot.
use super::player::MpvPlayer;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst},
        LazyLock, Mutex,
    },
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(25);
const LIMIT: usize = 256;
type Counts = [Option<u64>; 4];
#[derive(Default)]
struct History {
    rows: VecDeque<(Instant, String)>,
    prev: Option<Counts>,
    boundary: u64,
    truncated: Option<Instant>,
}
impl History {
    fn push(&mut self, now: Instant, line: String) {
        while self
            .rows
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > WINDOW)
        {
            self.rows.pop_front();
        }
        if self.rows.len() == LIMIT {
            self.truncated = self.rows.pop_front().map(|p| p.0);
        }
        self.rows.push_back((now, line));
    }
    fn delta(&mut self, counts: Counts, stable: bool, boundary: u64) -> String {
        let prev = self.prev.take();
        if stable {
            self.prev = Some(counts);
        }
        let changed = self.boundary != boundary;
        self.boundary = boundary;
        if !stable || prev.is_none() {
            return "transition".into();
        }
        let p = prev.unwrap();
        if (0..4).any(|i| matches!((p[i],counts[i]),(Some(a),Some(b)) if b<a)) {
            return "reset".into();
        }
        let differences = (0..4)
            .map(|i| number(counts[i].zip(p[i]).map(|(b, a)| b - a)))
            .collect::<Vec<_>>()
            .join("/");
        if changed {
            format!("{differences} transition")
        } else {
            differences
        }
    }
    fn report(&self, now: Instant) -> String {
        let mut s = format!(
            "mark=0 ms, window=25s, truncated={}, delta=decoder/VO/delayed/mistimed, ?=unknown\n",
            self.truncated
                .is_some_and(|t| now.duration_since(t) <= WINDOW)
        );
        for (at, line) in &self.rows {
            let age = now.duration_since(*at);
            if age <= WINDOW {
                s.push_str(&format!("-{} {line}\n", age.as_millis()))
            }
        }
        s
    }
}
static HISTORY: LazyLock<Mutex<History>> = LazyLock::new(Default::default);
static EPOCH: AtomicU64 = AtomicU64::new(0);
static UI: AtomicUsize = AtomicUsize::new(4);
pub fn ui_state(overlay: bool, fusion: bool) {
    let code = overlay as usize + 2 * fusion as usize;
    if UI.swap(code, SeqCst) != code {
        push(format!("overlay={overlay} fusion={fusion}"));
    }
}
static BUSY: AtomicUsize = AtomicUsize::new(0);
pub fn enabled() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| crate::services::video::ab("trace") == Some("yes"));
    *ON
}
pub fn epoch() -> u64 {
    EPOCH.load(SeqCst)
}
pub fn busy() -> bool {
    BUSY.load(SeqCst) > 0
}
fn number<T: ToString>(n: Option<T>) -> String {
    n.map_or_else(|| "?".into(), |x| x.to_string())
}
pub fn event(name: &'static str) {
    if enabled() {
        push(name.into());
    }
}
fn push(s: String) {
    if let Ok(mut h) = HISTORY.lock() {
        h.push(Instant::now(), s);
    }
}
pub fn discontinuity(name: &'static str) {
    EPOCH.fetch_add(1, SeqCst);
    if !enabled() {
        return;
    }
    if let Ok(mut h) = HISTORY.lock() {
        h.prev = None;
        h.push(Instant::now(), name.into());
    }
}
pub fn change(name: &'static str) {
    EPOCH.fetch_add(1, SeqCst);
    event(name)
}
pub struct Task(&'static str, Instant);
pub fn task(name: &'static str) -> Task {
    BUSY.fetch_add(1, SeqCst);
    EPOCH.fetch_add(1, SeqCst);
    if enabled() {
        push(format!("{name} start"))
    }
    Task(name, Instant::now())
}
impl Drop for Task {
    fn drop(&mut self) {
        if enabled() {
            push(format!(
                "{} end ms={}",
                self.0,
                self.1.elapsed().as_millis()
            ))
        }
        EPOCH.fetch_add(1, SeqCst);
        BUSY.fetch_sub(1, SeqCst);
    }
}
pub fn dump(bytes: Option<u64>) {
    if enabled() {
        push(format!("dump bytes={}", number(bytes)))
    }
}
pub fn sample(m: &MpvPlayer) {
    if !enabled() {
        return;
    }
    let before = epoch();
    let n = |k: &str| m.get::<f64>(k).ok().filter(|x| x.is_finite());
    let flag = |k: &str| m.get::<bool>(k).ok();
    let sync = flag("display-sync-active");
    let clock = match m.get_property_string("video-sync").as_deref() {
        Ok("audio") => "audio",
        Ok("display-resample") => "display-resample",
        _ => "?",
    };
    let [pause, cache, seek] = ["pause", "paused-for-cache", "seeking"].map(flag);
    let counts = [
        "decoder-frame-drop-count",
        "frame-drop-count",
        "vo-delayed-frame-count",
        "mistimed-frame-count",
    ]
    .map(|k| m.get::<i64>(k).ok().and_then(|n| n.try_into().ok()));
    let [src, vf, speed, hz, av, buffer] = [
        "container-fps",
        "estimated-vf-fps",
        "speed",
        "display-fps",
        "avsync",
        "demuxer-cache-duration",
    ]
    .map(n);
    let src = src
        .filter(|x| *x > 0.)
        .or_else(|| n("current-tracks/video/demux-fps").filter(|x| *x > 0.));
    #[cfg(windows)]
    let (fs, dwm) = (
        Some(crate::win::is_fullscreen()),
        crate::win::dwm_refresh_hz().filter(|x| x.is_finite() && *x > 1.),
    );
    #[cfg(not(windows))]
    let (fs, dwm) = (None::<bool>, None::<f64>);
    let valid_sync = |k| if sync == Some(true) { n(k) } else { None };
    let ui = UI.load(SeqCst);
    let line = format!(
        "src={} vf={} speed={} Hz={} DWM={} F11={} motion={} clock={clock} sync={} interp={} ratio={} jitter={} av_s={} buffer_s={} pause={} cache={} seek={} tasks={} overlay={} fusion={}",
        number(src),
        number(vf),
        number(speed),
        number(hz.filter(|x| *x > 1.)),
        number(dwm),
        number(fs),
        crate::bridge::motion::active(),
        number(sync),
        number(m.get_property_string("interpolation").ok()),
        number(valid_sync("vsync-ratio")),
        number(valid_sync("vsync-jitter")),
        number(av),
        number(buffer),
        number(pause),
        number(cache),
        number(seek),
        BUSY.load(SeqCst),
        number((ui < 4).then_some(ui & 1 != 0)),
        number((ui < 4).then_some(ui & 2 != 0))
    );
    if let Ok(mut h) = HISTORY.lock() {
        let stable = [pause, cache, seek] == [Some(false); 3]
            && before == epoch()
            && hz.is_some_and(|v| v > 1.);
        let delta = h.delta(counts, stable, before);
        h.push(Instant::now(), format!("{line} delta={delta}"));
    }
}
pub fn mark() {
    if !enabled() {
        return;
    }
    let Ok(h) = HISTORY.lock() else { return };
    static MARK: AtomicU64 = AtomicU64::new(0);
    static WRITER: Mutex<()> = Mutex::new(());
    let id = MARK.fetch_add(1, SeqCst) + 1;
    let report = h.report(Instant::now());
    drop(h);
    crate::bridge::runtime().spawn_blocking(move || {
        let Ok(_writer) = WRITER.lock() else { return };
        if MARK.load(SeqCst) != id {
            return;
        }
        let dir = crate::brand::data_dir();
        if std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(dir.join("motion-last.txt"), report))
            .is_err()
        {
            tracing::warn!("motion snapshot unavailable");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn motion_history_boundaries_unknown_overlay_and_expiry() {
        let mut h = History::default();
        let now = Instant::now();
        let a = [Some(2), None, Some(3), Some(0)];
        assert_eq!(h.delta(a, true, 1), "transition");
        h.push(now, "overlay".into());
        assert_eq!(h.delta(a, true, 1), "0/?/0/0");
        assert_eq!(h.delta([Some(0); 4], true, 1), "reset");
        assert_eq!(h.delta(a, true, 2), "2/?/3/0 transition");
        assert_eq!(h.delta(a, false, 2), "transition");
        assert_eq!(h.delta(a, true, 2), "transition");
        for _ in 0..LIMIT {
            h.push(now, "sample".into());
        }
        assert_eq!(h.rows.len(), LIMIT);
        assert!(h.report(now).contains("truncated=true"));
        assert!(!h.report(now + Duration::from_secs(26)).contains("sample"));
    }
}
