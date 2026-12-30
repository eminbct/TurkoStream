//! Discord Rich Presence, off by default. Discord gets a clean title, the
//! episode, the time left and a public poster (`services::media_controls`), and
//! only while the user has it on.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use discord_rich_presence::activity::{Activity, ActivityType, Assets, StatusDisplayType, Timestamps};
use discord_rich_presence::{DiscordIpc, DiscordIpcClient};

use super::media_controls::{MediaPlaybackState, NowPlaying};

/// Everything Discord is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presence {
    pub details: String,
    pub state: String,
    /// When it started and ends (Unix seconds); only while playing.
    pub span: Option<(i64, i64)>,
    pub image: Option<String>,
}

/// `None`: nothing plays, so nothing is shown.
pub fn presence(now: &NowPlaying, unix: i64) -> Option<Presence> {
    let m = now.meta.as_ref()?;
    let playing = match now.state {
        MediaPlaybackState::Stopped => return None,
        s => s == MediaPlaybackState::Playing,
    };
    let state = match (playing, m.subtitle.as_str()) {
        (true, "") => "İzliyor".into(),
        (true, s) => s.to_owned(),
        (false, "") => "Duraklatıldı".into(),
        (false, s) => format!("{s} · Duraklatıldı"),
    };
    let speed = if now.speed > 0.0 { now.speed } else { 1.0 };
    let span = (playing && m.duration_s > now.position_s)
        .then(|| (unix - (now.position_s / speed) as i64, unix + ((m.duration_s - now.position_s) / speed) as i64));
    // Discord refuses texts of one letter.
    let details = if m.title.chars().count() < 2 { format!("{}\u{200b}", m.title) } else { m.title.clone() };
    Some(Presence { details, state, span, image: m.poster_url.clone() })
}

fn activity(p: &Presence) -> Activity<'_> {
    let mut a = Activity::new()
        .activity_type(ActivityType::Watching)
        .status_display_type(StatusDisplayType::Details)
        .details(p.details.as_str())
        .state(p.state.as_str());
    if let Some((start, end)) = p.span { a = a.timestamps(Timestamps::new().start(start * 1000).end(end * 1000)); }
    if let Some(i) = &p.image { a = a.assets(Assets::new().large_image(i.as_str())); }
    a
}

/// Application ids are Discord snowflakes.
pub fn valid_app_id(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// The one thing the worker needs of Discord; tests put a double in its place.
trait Link: Sized {
    fn open(app_id: &str) -> Option<Self>;
    fn show(&mut self, p: Option<&Presence>) -> bool;
}

struct Pipe(DiscordIpcClient);

impl Link for Pipe {
    fn open(app_id: &str) -> Option<Self> {
        let mut c = DiscordIpcClient::new(app_id);
        c.connect().ok()?;
        Some(Self(c))
    }
    fn show(&mut self, p: Option<&Presence>) -> bool {
        let sent = match p {
            Some(p) => self.0.set_activity(activity(p)),
            None => self.0.clear_activity(),
        };
        // The answer is read so that the pipe does not fill; opcode 2 is Discord
        // closing it (an unknown application id).
        sent.is_ok() && self.0.recv().is_ok_and(|(op, v)| {
            if v["evt"] == "ERROR" { tracing::warn!(code = %v["data"]["code"], "discord: activity refused"); }
            op != 2
        })
    }
}

#[derive(Clone, Copy)]
struct Pace {
    /// Between two updates; Discord allows five in twenty seconds.
    gap: Duration,
    retry: Duration,
    retry_max: Duration,
    /// While something plays it is told again this often, so that a Discord
    /// started or restarted meanwhile shows it.
    keep: Duration,
}

const PACE: Pace = Pace { gap: Duration::from_secs(4), retry: Duration::from_secs(5), retry_max: Duration::from_secs(300), keep: Duration::from_secs(120) };

/// Runs until the sender is dropped. It sleeps while there is nothing to tell;
/// without Discord it tries again ever more rarely, and only while something
/// plays.
fn work<L: Link>(app_id: &str, rx: &mpsc::Receiver<Option<Presence>>, pace: Pace) {
    let (mut want, mut told): (Option<Presence>, Option<Presence>) = (None, None);
    let mut link: Option<L> = None;
    let mut next = Instant::now();
    let mut retry = pace.retry;
    loop {
        let got = if want == told {
            if told.as_ref().is_some_and(|p| p.span.is_some()) {
                let got = rx.recv_timeout(pace.keep);
                if got == Err(RecvTimeoutError::Timeout) { told = None; }
                got
            } else {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            }
        } else {
            rx.recv_timeout(next.saturating_duration_since(Instant::now()))
        };
        match got {
            Ok(p) => want = rx.try_iter().last().unwrap_or(p),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if want == told || Instant::now() < next { continue; }
        // Nothing was ever shown on a lost connection.
        if want.is_none() && link.is_none() {
            told = None;
            continue;
        }
        if link.is_none() { link = L::open(app_id); }
        if link.as_mut().is_some_and(|l| l.show(want.as_ref())) {
            told.clone_from(&want);
            retry = pace.retry;
            next = Instant::now() + pace.gap;
        } else {
            link = None;
            told = None;
            next = Instant::now() + retry;
            retry = (retry * 2).min(pace.retry_max);
        }
    }
    if let Some(mut l) = link { l.show(None); }
}

/// The presence as the settings have it.
#[derive(Default)]
pub struct DiscordRpc {
    tx: Option<mpsc::Sender<Option<Presence>>>,
    app_id: String,
}

impl DiscordRpc {
    /// Off, or without a valid id: no thread and no connection.
    pub fn configure(&mut self, on: bool, app_id: &str) {
        self.start::<Pipe>(on, app_id, PACE);
    }

    pub const fn active(&self) -> bool {
        self.tx.is_some()
    }

    pub fn publish(&self, now: &NowPlaying) {
        let Some(tx) = &self.tx else { return };
        let _ = tx.send(presence(now, chrono::Utc::now().timestamp()));
    }

    fn start<L: Link>(&mut self, on: bool, app_id: &str, pace: Pace) {
        let on = on && valid_app_id(app_id);
        if on == self.active() && (!on || app_id == self.app_id) { return; }
        // The old worker clears what it showed and ends.
        self.tx = None;
        if !on { return; }
        app_id.clone_into(&mut self.app_id);
        let (tx, rx) = mpsc::channel();
        let id = app_id.to_owned();
        let spawned = std::thread::Builder::new().name("discord-rpc".into()).spawn(move || work::<L>(&id, &rx, pace));
        self.tx = spawned.is_ok().then_some(tx);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::services::media_controls::MediaMetadata;

    const ID: &str = "123456789012345678";

    fn now(state: MediaPlaybackState) -> NowPlaying {
        let meta = MediaMetadata::new("Dexter: Resurrection", true, Some((1, 1)), "https://image.tmdb.org/t/p/w500/a.jpg?api_key=SIR", None, 3000.0);
        NowPlaying { meta: Some(meta), state, position_s: 600.0, speed: 1.0, can_next: false, can_prev: false }
    }

    #[test]
    fn the_payload_holds_a_title_an_episode_and_the_time_left() {
        let p = presence(&now(MediaPlaybackState::Playing), 10_000).unwrap();
        assert_eq!((p.details.as_str(), p.state.as_str(), p.span), ("Dexter: Resurrection", "S01 · B01", Some((9_400, 12_400))));
        assert_eq!(p.image.as_deref(), Some("https://image.tmdb.org/t/p/w500/a.jpg"));
        let fast = presence(&NowPlaying { speed: 2.0, ..now(MediaPlaybackState::Playing) }, 10_000).unwrap();
        assert_eq!(fast.span, Some((9_700, 11_200)));
        let paused = presence(&now(MediaPlaybackState::Paused), 10_000).unwrap();
        assert_eq!((paused.state.as_str(), paused.span), ("S01 · B01 · Duraklatıldı", None));
        assert_eq!(presence(&now(MediaPlaybackState::Stopped), 0), None);
        assert_eq!(presence(&NowPlaying::default(), 0), None);
    }

    #[test]
    fn nothing_secret_reaches_the_wire() {
        let metas = [
            MediaMetadata::new("https://cdn.torbox.app/dl?token=SIR", false, None, "https://api.ratingposterdb.com/SIR/tt1.jpg?api_key=SIR", Some(r"C:\Users\emin\cache\SIR".into()), 60.0),
            MediaMetadata::local(r"C:\Users\emin\Videos\Film.2024.1080p.mkv", 60.0),
            MediaMetadata::local("https://addon.example/SIR/manifest.json", 60.0),
        ];
        for m in metas {
            let p = presence(&NowPlaying { meta: Some(m), state: MediaPlaybackState::Playing, speed: 1.0, ..Default::default() }, 5).unwrap();
            let wire = serde_json::to_string(&activity(&p)).unwrap();
            for s in ["SIR", "emin", "Users", "torbox", "addon", "ratingposterdb", "manifest", ".mkv", "token"] { assert!(!wire.contains(s), "{s}: {wire}"); }
        }
    }

    static OPENS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static SHOWN: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());

    /// Refuses the first two connections, then takes everything.
    struct Fake;
    impl Link for Fake {
        fn open(id: &str) -> Option<Self> {
            let mut o = OPENS.lock().unwrap();
            o.push(id.into());
            (o.len() > 2).then_some(Self)
        }
        fn show(&mut self, p: Option<&Presence>) -> bool {
            SHOWN.lock().unwrap().push(p.map(|p| p.state.clone()));
            true
        }
    }

    #[test]
    fn off_makes_no_call_and_on_comes_back_by_itself() {
        let pace = Pace { gap: Duration::from_millis(80), retry: Duration::from_millis(5), retry_max: Duration::from_millis(20), keep: Duration::from_secs(9) };
        let mut d = DiscordRpc::default();
        // The default settings, and an id that is none.
        let s = crate::services::settings::PlayerSettings::default();
        assert!(!s.discord_rpc);
        for (on, id) in [(s.discord_rpc, s.discord_app_id.as_str()), (false, ID), (true, ""), (true, "abc"), (true, "12345678901234567x")] {
            d.start::<Fake>(on, id, pace);
            assert!(!d.active(), "{on} {id}");
            d.publish(&now(MediaPlaybackState::Playing));
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(OPENS.lock().unwrap().is_empty());

        d.start::<Fake>(true, ID, pace);
        d.publish(&NowPlaying::default());
        std::thread::sleep(Duration::from_millis(30));
        assert!(OPENS.lock().unwrap().is_empty(), "bir şey çalmadan bağlanılmaz");
        d.publish(&now(MediaPlaybackState::Playing));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(*OPENS.lock().unwrap(), [ID, ID, ID]);
        // Quick changes become one update.
        for s in [MediaPlaybackState::Paused, MediaPlaybackState::Playing, MediaPlaybackState::Paused] { d.publish(&now(s)); }
        std::thread::sleep(Duration::from_millis(150));
        d.start::<Fake>(false, ID, pace);
        std::thread::sleep(Duration::from_millis(30));
        let shown = SHOWN.lock().unwrap();
        let text: Vec<_> = shown.iter().map(|s| s.as_deref()).collect();
        assert_eq!(text, [Some("S01 · B01"), Some("S01 · B01 · Duraklatıldı"), None], "kapatınca silinir");
        assert_eq!(OPENS.lock().unwrap().len(), 3);
    }
}
