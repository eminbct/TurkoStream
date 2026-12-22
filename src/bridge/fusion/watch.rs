//! A dub that plays on one picture match has no proof for the rest of the
//! file. Compare a few more scenes while it plays: enough agreement makes it
//! verified, a repeated other offset around the playing position corrects it.
//! A failed or empty read changes nothing. Bounded reads, long computed waits.
use super::*;

const READS: u8 = 10;
const MISSES: u8 = 4;
/// Playback seconds between checks once a scene agreed.
const APART: f64 = 600.;
/// Playback seconds before looking again after an unclear scene.
const SOON: f64 = 45.;
const WINDOW: f64 = 16.;
/// How long one check waits for spare network.
const ROOM: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Ahead,
    Behind,
    Far,
    /// Ahead again after this much more playback.
    Later(f64),
    Proven,
    Moved(f64),
    Stop,
}

struct Drift {
    offset: f64,
    duration: f64,
    good: Vec<f64>,
    odd: Option<f64>,
    misses: u8,
    reads: u8,
    far: usize,
}

impl Drift {
    fn new(offset: f64, duration: f64) -> Self {
        Self { offset, duration, good: Vec::new(), odd: None, misses: 0, reads: 0, far: 0 }
    }

    fn apart(&self, at: f64) -> bool {
        self.good.iter().any(|g| (g - at).abs() >= REMOTE.max(0.4 * self.duration))
    }

    /// The next untried scene far from one that agreed.
    fn far_spot(&mut self) -> Option<f64> {
        const SPOTS: [f64; 4] = [0.5, 0.6, 0.2, 0.8];
        while let Some(f) = SPOTS.get(self.far) {
            self.far += 1;
            if self.apart(f * self.duration) { return Some(f * self.duration); }
        }
        None
    }

    fn note(&mut self, at: f64, look: Look, seen: Option<f64>) -> Look {
        self.reads += 1;
        if self.reads >= READS { return Look::Stop; }
        let Some(v) = seen else {
            self.misses += 1;
            return if self.misses >= MISSES { Look::Stop } else if look == Look::Far { Look::Far } else { Look::Later(SOON) };
        };
        self.misses = 0;
        if (v - self.offset).abs() <= VIS_AGREE {
            let proven = self.apart(at);
            self.good.push(at);
            // Behind agrees, ahead did not: a cut lies between them.
            if self.odd.take().is_some() { return Look::Later(SOON); }
            return if proven { Look::Proven } else { Look::Far };
        }
        // Elsewhere in the file it says nothing about what plays now.
        if look == Look::Far { return Look::Later(APART); }
        if self.odd.is_some_and(|o| (o - v).abs() <= VIS_AGREE) {
            self.offset = v;
            self.odd = None;
            self.good = vec![at];
            return Look::Moved(v);
        }
        self.odd = Some(v);
        if look == Look::Behind { Look::Ahead } else { Look::Behind }
    }
}

pub(super) struct Watch {
    pub w: Weak<MainWindow>,
    pub gen: u64,
    pub ms: Arc<MpvState>,
    pub row: usize,
    pub main: HttpCtx,
    pub cand: HttpCtx,
    pub video: u32,
    pub duration: f64,
    pub offset: f64,
    pub scalers: Vec<(&'static str, String)>,
    pub key: Option<u64>,
    pub provider: String,
    pub work: String,
    pub took_ms: u64,
}

impl Watch {
    async fn on_ui<T: Send + 'static>(&self, f: impl FnOnce(&MainWindow) -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        ui_do(&self.w, self.gen, move |ui| { let _ = tx.send(f(ui)); });
        rx.await.ok()
    }

    /// Still this dub, selected, at this offset, not touched by the user.
    async fn ours(&self, offset: f64) -> bool {
        let row = self.row;
        self.on_ui(move |_| playing(row, offset)).await == Some(true)
    }

    fn pos(&self) -> Option<(f64, f64)> {
        let m = self.ms.get().ok()?;
        Some((m.get::<f64>("time-pos").ok()?, m.get_num::<f64>("speed", 1.).max(0.1)))
    }

    /// Waits until playback is `apart` seconds away from `from`.
    async fn wait(&self, from: f64, apart: f64) -> bool {
        loop {
            if CUR_GEN.load(Ordering::SeqCst) != self.gen { return false; }
            let left = self.pos().map_or(60., |(p, speed)| (apart - (p - from).abs()) / speed);
            if left <= 0. { return true; }
            tokio::time::sleep(Duration::from_secs_f64(left.clamp(5., 300.))).await;
        }
    }

    async fn room(&self) -> bool {
        let end = Instant::now() + ROOM;
        while Instant::now() < end && CUR_GEN.load(Ordering::SeqCst) == self.gen {
            if !sync::analysis_active() && self.ms.get().is_ok_and(|m| !m.get::<bool>("seeking").unwrap_or(false)
                && crate::bridge::playback::may_read(m, crate::bridge::playback::Helper::Verify)) { return true; }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        false
    }

    async fn compare(&self, at: f64, offset: f64) -> Option<f64> {
        let (main, cand, scalers) = (self.main.clone(), self.cand.clone(), self.scalers.clone());
        let (ms, gen, video, duration) = (self.ms.clone(), self.gen, self.video, self.duration);
        let r = runtime().spawn_blocking(move || {
            let _active = sync::ActiveAnalysis::start();
            let end = Instant::now() + Duration::from_secs(25);
            let read = |ctx: &HttpCtx, a: f64, b: f64, want| {
                let budget = reference_budget(&ms, gen);
                let alive = || CUR_GEN.load(Ordering::SeqCst) == gen && budget() && Instant::now() < end;
                far_frames(ctx, a, b, want, duration, &scalers, &alive, end)
            };
            let main_fr = read(&main, at, at + WINDOW, Some(video))?;
            let cand_fr = read(&cand, at + offset - 4., at + offset + WINDOW + 4., None)?;
            Some(visual::analyse(&main_fr, &cand_fr, &visual::Params::default()).0)
        }).await.ok().flatten();
        tracing::info!(at, offset, outcome = ?r, "fusion: playing dub checked");
        match r {
            Some(visual::Outcome::Lock { offset, .. }) => Some(offset),
            _ => None,
        }
    }

    pub(super) async fn run(self) {
        let mut d = Drift::new(self.offset, self.duration);
        let mut look = Look::Ahead;
        loop {
            if !self.ours(d.offset).await { return; }
            if !self.room().await { look = Look::Later(SOON); }
            let Some((pos, _)) = self.pos() else { return };
            let at = match look {
                Look::Ahead => pos + 20.,
                Look::Behind => pos - WINDOW - 6.,
                Look::Far => match d.far_spot() {
                    Some(at) => at,
                    None => { look = Look::Later(APART); continue; }
                },
                Look::Later(apart) => {
                    if !self.wait(pos, apart).await { return; }
                    look = Look::Ahead;
                    continue;
                }
                Look::Proven | Look::Moved(_) | Look::Stop => return,
            };
            if at + WINDOW + 30. > self.duration && look == Look::Ahead { return; }
            if at < 0. || at + d.offset < 4. { look = Look::Later(SOON); continue; }
            let before = d.offset;
            let seen = self.compare(at, d.offset).await;
            look = d.note(at, look, seen);
            let (row, ms) = (self.row, self.ms.clone());
            match look {
                Look::Proven => {
                    let offset = d.offset;
                    let done = self.on_ui(move |ui| proven(ui, &ms, row, offset)).await == Some(true);
                    tracing::info!(offset, done, "fusion: playing dub verified later");
                    if done && !self.provider.is_empty() {
                        crate::bridge::catalog::record_dub_verified(&self.provider, self.took_ms, &self.work);
                    }
                    return;
                }
                Look::Moved(to) => {
                    let done = self.on_ui(move |ui| moved(ui, &ms, row, before, to)).await == Some(true);
                    tracing::info!(before, to, done, "fusion: playing dub re-timed");
                    if !done { return; }
                    if let (Some(k), Ok(mut c)) = (self.key, DUB_OFFSETS.lock()) { c.put(k, to); }
                    look = Look::Later(APART);
                }
                _ => (),
            }
        }
    }
}

fn playing(row: usize, offset: f64) -> bool {
    S.with(|s| s.borrow().applied.as_ref().is_some_and(|a| a.on && !a.manual && a.row == row && (a.offset - offset).abs() < 1e-6))
}

fn proven(ui: &MainWindow, ms: &MpvState, row: usize, offset: f64) -> bool {
    if !playing(row, offset) { return false; }
    let duration = ms.get().ok().and_then(|m| m.get::<f64>("duration").ok());
    S.with(|s| {
        let mut s = s.borrow_mut();
        let main = s.main.clone();
        let Some(r) = s.rows.get_mut(row) else { return };
        let v = Verdict::Verified { offset, matched: 2, max_error: VIS_AGREE };
        r.verdict = Some(v.clone());
        r.note.push_str(" · oynatırken iki uzak sahnede doğrulandı");
        if let (Some(key), true) = (r.cache_key, r.auto) {
            cache_put(key, main.as_ref().zip(duration).map(|(main, d)| cache_key(main, &r.cand.ctx, d)), v);
        }
    });
    playing_status(ui);
    refresh_rows(ui);
    true
}

fn moved(ui: &MainWindow, ms: &MpvState, row: usize, from: f64, to: f64) -> bool {
    if !playing(row, from) { return false; }
    let Ok(mpv) = ms.get() else { return false };
    if !set_fusion(mpv, fu::delay_for_offset(to)) { return false; }
    S.with(|s| {
        let mut s = s.borrow_mut();
        if let Some(a) = s.applied.as_mut() { a.offset = to; }
        if let Some(r) = s.rows.get_mut(row) {
            // One offset does not hold for the whole file: never kept.
            r.cache_key = None;
            if let Some(Verdict::Visual { offset, .. }) = r.verdict.as_mut() { *offset = to; }
            r.note.push_str(&format!(" · oynatırken senkron düzeltildi ({from:+.3} → {to:+.3} s)"));
        }
    });
    playing_status(ui);
    refresh_rows(ui);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: f64 = 8700.;

    #[test]
    fn two_distant_scenes_verify_the_playing_dub() {
        let mut d = Drift::new(0.042, D);
        assert_eq!(d.note(320., Look::Ahead, Some(0.05)), Look::Far);
        let at = d.far_spot().unwrap();
        assert!(at - 320. >= 0.4 * D);
        assert_eq!(d.note(at, Look::Far, Some(0.04)), Look::Proven);
    }

    #[test]
    fn unread_scenes_never_touch_it() {
        let mut d = Drift::new(0.042, D);
        for _ in 1..MISSES { assert_eq!(d.note(320., Look::Ahead, None), Look::Later(SOON)); }
        assert_eq!(d.note(320., Look::Ahead, None), Look::Stop);
        assert_eq!(d.offset, 0.042);
    }

    /// One other offset is not enough, two scenes around the position are.
    #[test]
    fn a_repeated_other_offset_re_times_it() {
        let mut d = Drift::new(0., D);
        assert_eq!(d.note(320., Look::Ahead, Some(1.5)), Look::Behind);
        assert_eq!(d.note(290., Look::Behind, Some(1.52)), Look::Moved(1.52));
        assert_eq!(d.offset, 1.52);
        let mut d = Drift::new(0., D);
        assert_eq!(d.note(320., Look::Ahead, Some(1.5)), Look::Behind);
        assert_eq!(d.note(290., Look::Behind, Some(-2.)), Look::Ahead);
        assert_eq!(d.offset, 0.);
    }

    /// The cut is still ahead: keep the offset, look again after it.
    #[test]
    fn a_cut_ahead_waits_for_playback_to_pass_it() {
        let mut d = Drift::new(0., D);
        assert_eq!(d.note(320., Look::Ahead, Some(1.5)), Look::Behind);
        assert_eq!(d.note(290., Look::Behind, Some(0.01)), Look::Later(SOON));
        assert_eq!(d.offset, 0.);
    }

    #[test]
    fn a_far_scene_of_another_cut_changes_nothing_now() {
        let mut d = Drift::new(0., D);
        assert_eq!(d.note(320., Look::Ahead, Some(0.)), Look::Far);
        assert_eq!(d.note(4350., Look::Far, Some(3.)), Look::Later(APART));
        assert_eq!(d.offset, 0.);
    }

    #[test]
    fn reads_are_bounded() {
        let mut d = Drift::new(0., D);
        let mut look = Look::Ahead;
        for i in 0..READS { look = d.note(320. + f64::from(i), Look::Ahead, Some(0.)); }
        assert_eq!(look, Look::Stop);
    }
}
