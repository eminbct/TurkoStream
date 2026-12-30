//! Tells the system media controls and Discord what plays, and carries their
//! commands back to the player. Runs on the UI thread and only when something
//! changes; both listeners do their work on threads of their own.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use slint::ComponentHandle as _;

use crate::error::LogErr as _;
use crate::services::discord_rpc::{self, DiscordRpc};
use crate::services::media_controls::{self as controls, Action, MediaCommand, MediaControls, MediaMetadata, MediaPlaybackState, NowPlaying};
use crate::services::{playback::PlaybackService, playlist::PlaylistService};
use crate::state::{AppState, MpvState};
use crate::{MainWindow, Shell};

/// A position this far from where the listeners count it to be is told again.
const DRIFT_S: f64 = 2.0;

/// What the catalog knows about the title on screen.
pub(super) struct Title {
    pub name: String,
    pub series: bool,
    pub episode: Option<(i64, i64)>,
    pub poster: String,
    pub kind: String,
}

struct Hub {
    mpv: Arc<MpvState>,
    app: Arc<AppState>,
    /// Made with the first file, once; stays `None` where the system has none.
    system: Option<Box<dyn MediaControls>>,
    asked: bool,
    discord: DiscordRpc,
    /// The file on screen has started: position and length are its own.
    ready: bool,
    /// What mpv has open: the playlist moves on without the window being told.
    path: String,
    /// Files before and after this one in the playlist.
    around: (bool, bool),
    told: (NowPlaying, Instant),
}

thread_local! {
    static HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
}

/// Whether the listeners' own count still holds.
fn same(old: &NowPlaying, new: &NowPlaying, elapsed_s: f64) -> bool {
    let run = if old.state == MediaPlaybackState::Playing { elapsed_s * old.speed } else { 0.0 };
    let steady = NowPlaying { position_s: old.position_s, ..new.clone() } == *old;
    steady && (new.state == MediaPlaybackState::Stopped || (old.position_s + run - new.position_s).abs() < DRIFT_S)
}

fn describe(t: &Title, cached: impl Fn(&str) -> Option<PathBuf>, duration_s: f64) -> MediaMetadata {
    if t.kind == "NSFW" { return MediaMetadata { duration_s, ..MediaMetadata::new("", false, None, "", None, duration_s) }; }
    let mut m = MediaMetadata::new(&t.name, t.series, t.episode, &t.poster, cached(&t.poster), duration_s);
    if t.kind == "Live" { m.subtitle = "Canlı".into(); }
    m
}

fn snapshot(ui: &MainWindow, hub: &Hub) -> NowPlaying {
    if !ui.get_has_file() { return NowPlaying::default(); }
    let sh = ui.global::<Shell>();
    let duration = f64::from(ui.get_duration());
    let (meta, can_prev, can_next) = if let Some(t) = super::catalog::now_playing() {
        (describe(&t, super::images::cached_file, duration), sh.get_p_has_prev(), sh.get_p_has_next())
    } else {
        (MediaMetadata::local(&hub.path, duration), hub.around.0, hub.around.1)
    };
    NowPlaying {
        meta: Some(meta),
        state: if ui.get_playing() { MediaPlaybackState::Playing } else { MediaPlaybackState::Paused },
        position_s: f64::from(ui.get_current_time()),
        speed: f64::from(ui.get_speed()),
        can_next,
        can_prev,
    }
}

/// Play, pause, speed, length or the file itself may have changed.
pub(crate) fn changed(ui: &MainWindow) {
    HUB.with_borrow_mut(|h| {
        let Some(h) = h.as_mut() else { return };
        // Between two files the window still holds the last one's numbers.
        if ui.get_has_file() && !h.ready { return; }
        let now = snapshot(ui, h);
        if same(&h.told.0, &now, h.told.1.elapsed().as_secs_f64()) { return; }
        if !std::mem::replace(&mut h.asked, true) { h.system = open_system(ui); }
        // Paused or ended: the place reached goes to the user's other devices.
        if h.told.0.state == MediaPlaybackState::Playing && now.state != MediaPlaybackState::Playing { super::catalog::sync::soon(); }
        if let Some(s) = &h.system { s.publish(&now); }
        h.discord.publish(&now);
        h.told = (now, Instant::now());
    });
}

/// The file ended or another one opens: silent until it starts.
pub(crate) fn unready(ui: &MainWindow) {
    HUB.with_borrow_mut(|h| if let Some(h) = h.as_mut() { h.ready = false; });
    changed(ui);
}

/// mpv started or landed after a seek: the one moment the position jumps.
pub(crate) fn on_restart(ui: &MainWindow, mpv: &Arc<MpvState>, entry: i64) {
    let weak = ui.as_weak();
    crate::mpv::io::exec(mpv, move |m| {
        let at = m.get::<f64>("time-pos").ok();
        let path = m.get_property_string("path").unwrap_or_default();
        let (pos, count) = (m.get::<i64>("playlist-pos").unwrap_or(0), m.get::<i64>("playlist-count").unwrap_or(1));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if crate::mpv::events::stale(entry) { return; }
            if let Some(t) = at { ui.set_current_time(t as f32); }
            HUB.with_borrow_mut(|h| if let Some(h) = h.as_mut() {
                h.ready = true;
                h.path = path;
                h.around = (pos > 0, pos + 1 < count);
            });
            changed(&ui);
        });
    });
}

fn open_system(ui: &MainWindow) -> Option<Box<dyn MediaControls>> {
    #[cfg(windows)]
    let window = crate::win::host_handle()?.get();
    #[cfg(not(windows))]
    let window = 0;
    let weak = ui.as_weak();
    controls::system(window, move |cmd| {
        let _ = weak.upgrade_in_event_loop(move |ui| run(&ui, cmd));
    })
}

fn run(ui: &MainWindow, cmd: MediaCommand) {
    let Some((action, mpv)) = HUB.with_borrow(|h| {
        let h = h.as_ref()?;
        let catalog = ui.global::<Shell>().get_p_catalog();
        Some((controls::action(cmd, &snapshot(ui, h), catalog)?, h.mpv.clone()))
    }) else { return };
    let Ok(m) = mpv.get() else { return };
    tracing::info!(?action, "media key");
    match action {
        Action::SetPause(p) if super::party::pause(ui, Some(p)) => {}
        Action::SeekTo(t) if super::party::seek(ui, t) => {}
        Action::SetPause(true) => PlaybackService::pause(m).log_err("media pause"),
        Action::SetPause(false) => PlaybackService::play(m).log_err("media play"),
        Action::TogglePause => super::playback::toggle_pause(ui, m),
        Action::NextEpisode => ui.global::<Shell>().invoke_next_episode(),
        Action::PrevEpisode => ui.global::<Shell>().invoke_prev_episode(),
        Action::NextFile => PlaylistService::next(m).log_err("media next"),
        Action::PrevFile => PlaylistService::prev(m).log_err("media previous"),
        Action::Close => ui.global::<Shell>().invoke_player_back(),
        Action::SeekTo(t) => super::playback::seek_to(ui, m, t, true),
    }
}

/// Follows the Discord settings; what plays now is told at once.
fn sync_discord(ui: &MainWindow) {
    HUB.with_borrow_mut(|h| {
        let Some(h) = h.as_mut() else { return };
        let (on, id) = h.app.with(|s, _| (s.discord_rpc, s.discord_app_id.clone())).unwrap_or_default();
        h.discord.configure(on, &id);
        if h.discord.active() && h.ready { h.discord.publish(&snapshot(ui, h)); }
        let sh = ui.global::<Shell>();
        sh.set_discord_rpc(on);
        sh.set_discord_status(match (on, discord_rpc::valid_app_id(&id)) {
            (false, _) => "",
            (true, true) => "Application ID kayıtlı. Bir şey oynatınca Discord profilinizde görünür.",
            (true, false) => "Bağlanmak için geçerli bir Application ID kaydedin.",
        }.into());
        sh.set_discord_app_id(id.into());
    });
}

/// The switch in the settings.
pub(super) fn set_discord(ui: &MainWindow, on: bool) {
    HUB.with_borrow(|h| if let Some(h) = h { let _ = h.app.with(|s, _| s.discord_rpc = on); });
    sync_discord(ui);
}

pub(crate) fn wire(ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>) {
    let hub = Hub {
        mpv: mpv.clone(),
        app: app.clone(),
        system: None,
        asked: false,
        discord: DiscordRpc::default(),
        ready: false,
        path: String::new(),
        around: (false, false),
        told: (NowPlaying::default(), Instant::now()),
    };
    HUB.set(Some(hub));
    sync_discord(ui);
    let sh = ui.global::<Shell>();
    sh.on_discord_app_page(crate::update::open_discord_apps_page);
    let (weak, app) = (ui.as_weak(), app.clone());
    sh.on_discord_save(move |id| {
        let Some(ui) = weak.upgrade() else { return };
        let id = id.trim();
        if !id.is_empty() && !discord_rpc::valid_app_id(id) {
            ui.global::<Shell>().set_discord_status("Application ID 17–20 rakamdan oluşur.".into());
            return;
        }
        let _ = app.with(|s, _| id.clone_into(&mut s.discord_app_id));
        super::persist::save_debounced(&app);
        sync_discord(&ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_change_is_told() {
        let a = NowPlaying { meta: Some(MediaMetadata::new("A", false, None, "", None, 100.0)), state: MediaPlaybackState::Playing, position_s: 10.0, speed: 2.0, can_next: false, can_prev: false };
        assert!(same(&a, &NowPlaying { position_s: 20.0, ..a.clone() }, 5.0), "kendi sayacı doğru");
        assert!(!same(&a, &NowPlaying { position_s: 60.0, ..a.clone() }, 5.0), "atlama");
        assert!(!same(&a, &NowPlaying { state: MediaPlaybackState::Paused, position_s: 20.0, ..a.clone() }, 5.0));
        assert!(!same(&a, &NowPlaying { can_next: true, position_s: 20.0, ..a.clone() }, 5.0));
        let p = NowPlaying { state: MediaPlaybackState::Paused, ..a };
        assert!(same(&p, &p, 500.0), "duraklatılmışken sayaç durur");
        assert!(same(&NowPlaying::default(), &NowPlaying::default(), 9e9));
    }

    #[test]
    fn adult_titles_stay_unnamed() {
        let t = |kind: &str| Title { name: "Ad".into(), series: false, episode: None, poster: "https://image.tmdb.org/t/p/w500/a.jpg".into(), kind: kind.into() };
        let cached = |_: &str| Some(PathBuf::from("p"));
        let m = describe(&t("NSFW"), cached, 5.0);
        assert_eq!((m.title.as_str(), m.poster_url, m.poster_file), (controls::GENERIC_TITLE, None, None));
        let m = describe(&t("Movie"), cached, 5.0);
        assert_eq!((m.title.as_str(), m.subtitle.as_str(), m.poster_url.is_some()), ("Ad", "Film", true));
        assert_eq!(describe(&t("Live"), cached, 0.0).subtitle, "Canlı");
    }
}
