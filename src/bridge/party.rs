//! "Birlikte İzle": keeps this player where the lobby is, and the lobby where
//! the host's player is.
//!
//! The lobby itself (`turkostream_party`) runs on the async runtime and lives
//! on when the title changes or the player closes. Everything here runs on the
//! UI thread and only when something happens: the player's clock moves, a key
//! is pressed, a message comes in. The user's own actions go to the lobby
//! first; `false` from one of these functions means there is none to ask.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle as _, ModelRc, VecModel, Weak};
use turkostream_party::{self as net, Command, Config, Correction, Event, Follower, LoadMedia, LobbyCode, Party, PeerId, ReadyStatus, Reference, View, Why};

use super::playback::{self, notify};
use super::{catalog, runtime};
use crate::error::LogErr as _;
use crate::services::playback::PlaybackService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, PartyMember, PlayerState, Shell};

/// The host tells where it is this often while playing.
const BEAT: Duration = Duration::from_secs(2);
const TRANSITION: Duration = Duration::from_millis(400);
/// The host's player may be this far from what the lobby believes.
const LOOSE_S: f64 = 0.5;
/// How long the host's player has to do what was asked of it.
const SETTLE: Duration = Duration::from_secs(5);
/// The player is looked at this often at most.
const LOOK: Duration = Duration::from_millis(250);
/// A held key becomes one message.
const ACT_GAP: Duration = Duration::from_millis(150);

/// What the player does right now.
#[derive(Debug, Clone, Copy)]
struct Here {
    pos: f64,
    dur: f64,
    paused: bool,
    stalled: bool,
    seeking: bool,
    eof: bool,
    at: Instant,
}

/// What brings this player to the lobby's place.
#[derive(Debug, Default, PartialEq)]
struct Fix {
    pause: Option<bool>,
    speed: Option<f64>,
    seek: Option<f64>,
}

/// The lobby's position as this computer knows it.
#[derive(Default)]
struct Track {
    reference: Option<Reference>,
    /// Playing, as somebody asked for it: the host's waiting for data is not that.
    want: bool,
    /// Host: something was asked of the player, which is not there yet.
    settle: Option<Instant>,
    beat_at: Option<Instant>,
    follower: Follower,
    factor: Option<f64>,
    changing: Option<Instant>,
    first: bool,
    jump: Option<(Instant, f64)>,
    landing: Option<(f64, f64)>,
    latency: f64,
}

impl Track {
    /// Somebody's decision: the players go there.
    const fn put(&mut self, r: Reference) {
        self.changing = Some(r.at);
        self.want = r.playing;
        self.reference = Some(r);
        self.settle = Some(r.at);
        self.beat_at = None;
    }

    /// Host: what the lobby must be told about the player, if anything.
    fn host(&mut self, here: &Here) -> Option<Reference> {
        let r = self.reference.filter(|_| !here.seeking)?;
        let now = Reference { playing: !here.paused && !here.stalled && !here.eof, pos_s: here.pos, rate: r.rate, at: here.at };
        let off = (here.pos - r.pos_at(here.at)).abs();
        if let Some(since) = self.settle {
            if (now.playing != r.playing || off >= 1.0) && here.at.saturating_duration_since(since) < SETTLE { return None; }
            self.settle = None;
        }
        if now.playing != r.playing || off > LOOSE_S { self.changing = Some(here.at); }
        let transition = self.changing.is_some_and(|t| here.at.saturating_duration_since(t) < BEAT);
        let period = if transition { TRANSITION } else { BEAT };
        let due = self.beat_at.is_none_or(|t| (transition || now.playing) && here.at.saturating_duration_since(t) >= period);
        if !due && now.playing == r.playing && off <= LOOSE_S { return None; }
        self.beat_at = Some(here.at);
        self.reference = Some(now);
        Some(now)
    }

    /// Member: what to do with the player.
    fn member(&mut self, here: &Here, ms: u64) -> Fix {
        let Some(r) = self.reference else { return Fix::default() };
        if here.seeking || here.stalled || here.eof {
            return Fix { speed: self.restore_rate(), ..Fix::default() };
        }
        if let Some(since) = self.settle {
            // An optimistic local pause/seek has not reached the player yet.
            if here.at < since || (here.at.duration_since(since) < TRANSITION &&
                (here.paused == r.playing || (here.pos - r.pos_at(here.at)).abs() > LOOSE_S)) {
                return Fix { speed: self.restore_rate(), ..Fix::default() };
            }
            self.settle = None;
        }
        let goal = r.pos_at(here.at);
        let end = if here.dur > 1.0 { here.dur - 0.5 } else { f64::MAX };
        let mut fix = Fix { pause: (here.paused == r.playing).then_some(!r.playing), ..Fix::default() };
        let drift = if goal > end && here.pos >= end { 0.0 } else { here.pos - goal.clamp(0.0, end) };
        // Paused there is no speed to make it up with.
        let align = std::mem::take(&mut self.first) && drift.abs() > 0.300;
        let drift = if align || (!r.playing && drift.abs() > 0.120) { f64::INFINITY }
            else if !r.playing { 0.0 } else { drift };
        if r.playing && here.paused && !align {
            fix.speed = self.restore_rate();
            return fix;
        }
        let factor = match self.follower.step(drift, ms) {
            Correction::Speed(k) => k,
            Correction::Seek => {
                let lead = if r.playing { self.latency * r.rate } else { 0.0 };
                fix.seek = Some((goal + lead).clamp(0.0, end));
                1.0
            }
        };
        if self.factor.replace(factor).unwrap_or(1.0).to_bits() != factor.to_bits() { fix.speed = Some(r.rate * factor); }
        fix
    }

    /// The player is on its own: the speed to give it back, if it was changed.
    #[allow(clippy::float_cmp)]
    fn restore_rate(&mut self) -> Option<f64> {
        self.follower.stop_correction();
        let factor = self.factor.take()?;
        (factor != 1.).then(|| self.reference.map_or(1., |r| r.rate))
    }

    fn free(&mut self) -> Option<f64> {
        self.settle = None;
        self.follower = Follower::default();
        self.jump = None;
        self.landing = None;
        self.latency = 0.0;
        self.first = false;
        self.restore_rate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Subtitle {
    media_gen: u64,
    source_hint: String,
    lang: String,
    translated: bool,
    delay_ms: i32,
}

fn matches_subtitle(enabled: bool, local: &Subtitle, host: &Subtitle) -> bool {
    enabled && host.media_gen != 0 && host.media_gen == local.media_gen
        && !local.source_hint.is_empty() && local.source_hint == host.source_hint
        && local.lang == host.lang && local.translated == host.translated
        && (-600_000..=600_000).contains(&host.delay_ms)
}

fn subtitle_sample(m: &crate::mpv::player::MpvPlayer) -> Option<(i64, i32)> {
    let delay = m.get::<f64>("sub-delay").ok()?;
    if !delay.is_finite() || delay.abs() > 600. || !m.get::<bool>("sub-visibility").ok()? { return None; }
    Some((m.get::<i64>("sid").ok()?, (delay * 1000.).round() as i32))
}

fn subtitle_identity(m: &crate::mpv::player::MpvPlayer, media_gen: u64) -> Option<(i64, Subtitle)> {
    let (sid, delay_ms) = subtitle_sample(m)?;
    let path = m.get_property_string("path").ok()?;
    // An episode or provider alone does not identify a particular cut.
    // Compare digests of the actual resource and subtitle. Fail closed on
    // local proxies and different signatures. Never put the URL on the wire.
    let url = reqwest::Url::parse(&path).ok()?;
    if !matches!(url.scheme(), "http" | "https") || matches!(url.host_str()?, "localhost" | "127.0.0.1" | "[::1]") {
        return None;
    }
    let track = crate::services::tracks::TracksService::get_all(m).into_iter()
        .find(|t| t.track_type == "sub" && t.id == sid && t.selected)?;
    let lang = crate::util::lang_code(&track.lang).or_else(|| crate::util::lang_code(&track.title))?;
    let key = super::tracks::timing_key(&path, &track);
    let original = super::tracks::translation_source(&key);
    let translated = original.is_some();
    if !translated && super::tracks::is_translation_output(&track.external_filename) { return None; }
    let fingerprint = original.unwrap_or(key.1);
    let source_hint = super::sources::digest((key.0, fingerprint, m.get::<i64>("file-size").ok()));
    Some((sid, Subtitle { media_gen, source_hint, lang, translated, delay_ms }))
}

struct Lobby {
    party: Party,
    code: String,
    view: Option<View>,
    online: bool,
    waiting: usize,
    media: Option<LoadMedia>,
    /// This computer could not open the lobby's title.
    unopened: bool,
    preparing: bool,
    buffered_ms: u64,
    buffering: bool,
    /// Host: why the others cannot have what plays here.
    refused: Option<String>,
    track: Track,
    /// The lobby's title is in the player and has its first picture.
    live: bool,
    /// Host: it played when the player was taken away from it.
    was: bool,
    looked: Option<Instant>,
    looking: bool,
    later: bool,
    act_at: Option<Instant>,
    act_due: bool,
    last_notice: Option<(Action, Instant)>,
    awaiting_start: bool,
    subtitle_enabled: bool,
    subtitle_sample: Option<(i64, i32)>,
    subtitle_pending: Option<Subtitle>,
}

impl Lobby {
    fn hosting(&self) -> bool { self.view.as_ref().is_some_and(View::hosting) }
    fn may(&self) -> bool { self.view.as_ref().is_some_and(View::may_control) }
    fn act_now(&mut self) {
        let Some(r) = self.track.reference else { return };
        self.act_due = false;
        self.act_at = Some(Instant::now());
        if let Some(gen) = self.media.as_ref().map(|m| m.gen).filter(|g| *g > 0) {
            self.party.send(Command::ActFor { gen, playing: r.playing, pos_s: r.pos_at(Instant::now()), rate: r.rate });
        }
    }
}

struct Hub {
    mpv: Arc<MpvState>,
    app: Arc<AppState>,
    w: Weak<MainWindow>,
    epoch: Instant,
    lobby: Option<Lobby>,
    busy: Option<tokio::task::AbortHandle>,
    /// Tells the events of one lobby from those of the one before.
    run: u64,
}

thread_local! {
    static HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
}

/// Never calls into the player or the catalog while the lobby is borrowed:
/// both call back here.
fn lobby<R>(f: impl FnOnce(&mut Lobby) -> R) -> Option<R> {
    HUB.with_borrow_mut(|h| h.as_mut()?.lobby.as_mut().map(f))
}

fn session() -> Option<(u64, u64)> {
    HUB.with_borrow(|h| {
        let h = h.as_ref()?;
        Some((h.run, h.lobby.as_ref()?.media.as_ref().map_or(0, |m| m.gen)))
    })
}

pub(super) fn following(media: &LoadMedia) -> bool {
    lobby(|l| !l.hosting() && l.media.as_ref().is_some_and(|m| m.gen == media.gen && m.same(media))).unwrap_or(false)
}

fn mpv() -> Option<Arc<MpvState>> {
    HUB.with_borrow(|h| h.as_ref().map(|h| h.mpv.clone()))
}

// ───────────────────────────── the user's actions ─────────────────────────────

/// Whether the user's action is the lobby's business, and allowed.
fn may() -> Option<bool> {
    lobby(|l| (l.live && l.online).then(|| l.may())).flatten()
}

/// `true`: the action is not this user's to take, and they were told.
fn refused(ui: &MainWindow) -> bool {
    let no = may() == Some(false);
    if no { notify(ui, "Oynatma kontrolü lobinin liderinde"); }
    no
}

/// Changes the lobby's position and tells it. `None`: nothing to change.
fn decide(change: impl FnOnce(&mut Reference, bool)) -> Option<Reference> {
    let token = session();
    let (r, restore) = lobby(|l| {
        let now = Instant::now();
        let old = l.track.reference?;
        let mut r = Reference { pos_s: old.pos_at(now), at: now, playing: l.track.want, ..old };
        change(&mut r, l.track.want);
        l.track.put(r);
        let restore = l.track.restore_rate();
        l.waiting = 0;
        l.awaiting_start = false;
        l.unopened = false;
        if l.act_at.is_none_or(|t| t.elapsed() >= ACT_GAP) {
            l.act_now();
        } else if !std::mem::replace(&mut l.act_due, true) {
            slint::Timer::single_shot(ACT_GAP, move || {
                if session() == token { lobby(|l| if l.live && l.online && l.act_due { l.act_now(); }); }
            });
        }
        Some((r, restore))
    })??;
    if let Some(rate) = restore { at_speed(rate); }
    look_later();
    Some(r)
}

/// `to`: paused or not; without it, the other way round.
pub(super) fn pause(ui: &MainWindow, to: Option<bool>) -> bool {
    if may().is_none() { return false; }
    if refused(ui) { return true; }
    let Some(r) = decide(|r, want| r.playing = to.map_or(!want, |p| !p)) else { return false };
    set_pause(!r.playing);
    true
}

fn set_pause(paused: bool) {
    let Some(mpv) = mpv() else { return };
    crate::mpv::io::exec(&mpv, move |m| if paused { PlaybackService::pause(m) } else { PlaybackService::play(m) }.log_err("party pause"));
}

pub(super) fn seek(ui: &MainWindow, target: f64) -> bool {
    if may().is_none() { return false; }
    if refused(ui) { return true; }
    let end = f64::from(ui.get_duration());
    let to = if end > 0.0 { target.clamp(0.0, end) } else { target.max(0.0) };
    if decide(|r, _| r.pos_s = to).is_none() { return false; }
    jump(ui, to);
    true
}

pub(super) fn seek_by(ui: &MainWindow, delta: f64) -> bool {
    let Some(from) = lobby(|l| {
        let r = l.track.reference?;
        // Several steps in a row add up, though the player is not there yet.
        Some(l.track.settle.map(|_| r.pos_at(Instant::now())))
    }).flatten() else { return false };
    if !seek(ui, from.unwrap_or_else(|| f64::from(ui.get_current_time())) + delta) { return false; }
    if may() == Some(true) { ui.invoke_flash_seek(delta.round() as i32); }
    true
}

fn jump(ui: &MainWindow, to: f64) {
    if let Some(Ok(m)) = mpv().as_ref().map(|m| m.get()) { playback::seek_to(ui, m, to, true); }
}

pub(super) fn speed(ui: &MainWindow, rate: f32) -> bool {
    if may().is_none() { return false; }
    if refused(ui) { return true; }
    if decide(|r, _| r.rate = f64::from(rate)).is_none() { return false; }
    lobby(|l| l.track.factor = None);
    if let Some(m) = mpv() { playback::apply_speed(ui, &m, rate); }
    true
}

/// Whether this player moves with a lobby now.
pub(super) fn in_step() -> bool { may().is_some() }

/// Something that only makes sense alone (A-B repeat, single frames).
pub(super) fn alone_only(ui: &MainWindow) -> bool {
    let live = may().is_some();
    if live { notify(ui, "Lobideyken bu özellik kapalı"); }
    live
}

/// Whether SmartSkip may jump by itself: for everyone, so only at the host.
pub(super) fn may_skip() -> bool {
    lobby(|l| !(l.live && l.online) || l.hosting()).unwrap_or(true)
}

/// The sleep timer: the others go on without a member who fell asleep.
pub(super) fn sleep(ui: &MainWindow) -> bool {
    match may() {
        Some(true) => pause(ui, Some(true)),
        Some(false) => { away(ui); false }
        None => false,
    }
}

// ───────────────────────────── the player ─────────────────────────────

/// The player is not (or no longer) at the lobby's title.
fn away(ui: &MainWindow) {
    ui.global::<PlayerState>().set_party_action_msg(slint::SharedString::default());
    if lobby(|l| l.refused.take()).flatten().is_some() { push(ui); }
    let Some((speed, act)) = lobby(|l| {
        l.act_due = false;
        l.act_at = None;
        l.waiting = 0;
        l.awaiting_start = false;
        l.last_notice = None;
        l.looked = None;
        l.looking = false;
        l.subtitle_sample = None;
        l.later = false;
        if !std::mem::take(&mut l.live) { return None; }
        let hosting = l.hosting();
        if hosting {
            l.was = l.track.want;
            let now = Instant::now();
            if let Some(r) = l.track.reference.as_mut() { *r = Reference { playing: false, pos_s: r.pos_at(now), at: now, ..*r }; }
            // The others wait where they are.
            l.act_now();
        }
        Some((l.track.free(), hosting))
    }).flatten() else { return };
    tracing::info!(host = act, "party: player left the lobby's title");
    if let Some(s) = speed { at_speed(s); }
    push(ui);
}

/// The catalog hands the player a link.
pub(super) fn opening(ui: &MainWindow) {
    away(ui);
    if lobby(|l| l.hosting()) != Some(true) { return; }
    let Some(media) = catalog::party::preparing() else { return };
    lobby(|l| {
        if l.media.as_ref().is_some_and(|m| m.same(&media)) { return; }
        l.preparing = true;
        l.buffering = false;
        l.act_due = false;
        l.track.reference = None;
        l.media = Some(media.clone());
        l.party.send(Command::Load(media));
    });
}

/// The player closed.
pub(super) fn closed(ui: &MainWindow) {
    lobby(|l| {
        if std::mem::take(&mut l.preparing) || (!l.live && l.waiting > 0) {
            report(l, ReadyStatus::Failed, None);
        }
    });
    away(ui);
    push(ui);
}

/// Whether a file that was just loaded starts paused, for the others.
pub(super) fn hold(ui: &MainWindow) -> bool {
    let Some((hosting, media)) = lobby(|l| (l.hosting(), l.media.clone())) else { return false };
    let here = catalog::party::current();
    match here {
        None => {
            away(ui);
            if hosting { notify(ui, "Bu bilgisayardaki dosyalar lobiyle paylaşılmaz"); }
            false
        }
        Some(_) if hosting => catalog::party::source().is_ok(),
        Some(c) => media.is_some_and(|m| m.same(&c)),
    }
}

/// The catalog's title has its first picture.
pub(super) fn first_frame(ui: &MainWindow) {
    check_first_frame(ui, Instant::now());
}

fn check_first_frame(ui: &MainWindow, since: Instant) {
    if lobby(|_| ()).is_none() {
        return;
    }
    let (Some(mpv), weak) = (mpv(), ui.as_weak()) else { return };
    let entry = crate::mpv::events::current_entry();
    let token = session();
    crate::mpv::io::call(
        &mpv,
        |m| {
            let buffering = m.get::<bool>("paused-for-cache").unwrap_or(false) || m.get::<bool>("seeking").unwrap_or(false);
            let buffered = m.get::<f64>("demuxer-cache-duration").unwrap_or(0.);
            (m.get::<f64>("time-pos").ok(), buffering, (buffered * 1000.) as u64)
        },
        move |(pos, buffering, buffered_ms)| {
            let Some(ui) = weak.upgrade() else { return };
            if crate::mpv::events::stale(entry) || session() != token {
                return;
            }
            lobby(|l| l.buffered_ms = buffered_ms);
            if let Some(pos) = pos.filter(|p| p.is_finite() && !buffering) {
                started(&ui, pos);
            } else if ui.get_has_file() && !ui.global::<Shell>().get_p_loading() {
                if since.elapsed() >= Duration::from_secs(30) {
                    unopened(&ui, "İlk kareden sonra oynatma konumu doğrulanamadı.");
                    return;
                }
                lobby(|l| report(l, ReadyStatus::Buffering, pos));
                let w = ui.as_weak();
                slint::Timer::single_shot(TRANSITION, move || {
                    if !crate::mpv::events::stale(entry) && session() == token {
                        if let Some(ui) = w.upgrade() {
                            check_first_frame(&ui, since);
                        }
                    }
                });
            }
        },
    );
}

fn report(l: &Lobby, status: ReadyStatus, landed_pos: Option<f64>) {
    if let Some(m) = l.media.as_ref().filter(|m| m.gen > 0) {
        l.party.send(Command::Report { gen: m.gen, status, buffered_ms: l.buffered_ms, landed_pos });
    }
}

fn started(ui: &MainWindow, pos: f64) {
    if ui.global::<Shell>().get_p_loading() || !ui.get_has_file() { return; }
    let (Some(here), Some((hosting, media))) = (catalog::party::current(), lobby(|l| (l.hosting(), l.media.clone()))) else { return };
    let same = media.as_ref().is_some_and(|m| m.same(&here));
    if !hosting {
        if same { arrived(ui, pos); }
        return;
    }
    let source = match catalog::party::source() {
        Ok(s) => s,
        Err(e) => {
            notify(ui, e.as_str());
            lobby(|l| {
                if std::mem::take(&mut l.preparing) { report(l, ReadyStatus::Failed, None); }
                l.refused = Some(e);
            });
            push(ui);
            return;
        }
    };
    let now = Instant::now();
    let play = lobby(|l| {
        // A lobby that was handed over plays on; one whose host changed the
        // source goes on from there.
        let prepared = std::mem::take(&mut l.preparing) && same;
        l.awaiting_start = prepared;
        l.last_notice = None;
        let play = same && !prepared && if l.live { l.track.want } else { l.was };
        let rate = l.track.reference.filter(|_| same).map_or_else(|| f64::from(ui.get_speed()), |r| r.rate);
        l.live = true;
        l.unopened = false;
        let media = LoadMedia { source: Some(source), start_pos_s: pos, gen: media.filter(|_| same).map_or(0, |m| m.gen), ..here };
        l.media = Some(media.clone());
        if !prepared { l.party.send(Command::Load(media)); }
        l.track.put(Reference { playing: play, pos_s: pos, rate, at: now });
        if prepared { report(l, ReadyStatus::Ready, Some(pos)); } else if same { l.act_now(); }
        (play, rate)
    });
    tracing::info!(same, "party: title goes to the lobby");
    if let Some((play, rate)) = play {
        to_rate(ui, rate);
        set_pause(!play);
    }
    look_later();
    push(ui);
}

/// Member: the lobby's title is on the screen, at `pos`.
fn arrived(ui: &MainWindow, pos: f64) {
    let Some((r, restore)) = lobby(|l| {
        let r = l.track.reference;
        l.awaiting_start = r.is_some_and(|r| !r.playing);
        l.last_notice = None;
        l.live = true;
        l.unopened = false;
        let restore = l.track.free();
        l.track.reference = Some(Reference { playing: false, pos_s: pos, rate: f64::from(ui.get_speed()), at: Instant::now() });
        l.track.first = true;
        l.buffering = false;
        report(l, ReadyStatus::Ready, Some(pos));
        (r, restore)
    }) else { return };
    tracing::info!("party: with the lobby");
    sync_subtitle();
    if let Some(rate) = restore { at_speed(rate); }
    if let Some(r) = r { apply(ui, r); }
    push(ui);
}

/// The lobby's title cannot be shown here.
pub(super) fn unopened(ui: &MainWindow, why: &str) {
    lobby(|l| {
        l.unopened = true;
        report(l, ReadyStatus::Failed, None);
    });
    tracing::warn!("party: the lobby's title does not open here");
    notify(ui, why);
    push(ui);
}

/// Where the lobby is now.
pub(super) fn position() -> Option<f64> {
    lobby(|l| l.track.reference.map(|r| r.pos_at(Instant::now()))).flatten()
}

/// Per-lobby member preference. A local manual adjustment also opts out.
pub(crate) fn set_subtitle_sync_enabled(enabled: bool) {
    lobby(|l| {
        l.subtitle_enabled = enabled;
        if !enabled { l.subtitle_pending = None; }
    });
}

pub(crate) fn subtitle_delay_changed() {
    if lobby(|l| l.hosting()) == Some(false) {
        set_subtitle_sync_enabled(false);
        return;
    }
    sync_subtitle();
}

fn sync_subtitle() {
    let Some((run, gen)) = session().filter(|(_, gen)| *gen != 0) else { return };
    let Some(hosting) = lobby(|l| {
        (l.live && l.online && (l.hosting() || l.subtitle_enabled && l.subtitle_pending.is_some()))
            .then(|| l.hosting())
    }).flatten() else { return };
    let Some(ms) = mpv() else { return };
    let entry = crate::mpv::events::current_entry();
    let state = ms.clone();
    crate::mpv::io::call(&ms, move |m| subtitle_identity(m, gen), move |sample| {
        if session() != Some((run, gen)) || crate::mpv::events::stale(entry) { return; }
        let Some((sid, local)) = sample else { return };
        let sampled_delay = local.delay_ms;
        let change = lobby(|l| {
            if !l.live || !l.online || l.hosting() != hosting { return None; }
            if hosting {
                l.subtitle_sample = Some((sid, local.delay_ms));
                l.party.send(Command::SubtitleSync { media_gen: gen, source_hint: local.source_hint,
                    lang: local.lang, translated: local.translated, delay_ms: local.delay_ms });
                return None;
            }
            let host = l.subtitle_pending.take()?;
            matches_subtitle(l.subtitle_enabled, &local, &host).then_some(host.delay_ms)
        }).flatten();
        if let (Some(delay), Ok(m)) = (change, state.get()) {
            // A local selection or slider edit while the worker was sampling wins.
            if subtitle_sample(m) == Some((sid, sampled_delay))
                && crate::services::tracks::TracksService::set_subtitle_delay(m, f64::from(delay) / 1000.).is_ok()
            {
                super::tracks::remember_active_timing(m, true);
            }
        }
    });
}

/// The clock moved.
pub(super) fn on_time() {
    if lobby(|l| l.live && l.looked.is_none_or(|t| t.elapsed() >= LOOK)) == Some(true) { look(); }
}

/// Paused, resumed, or waiting for data.
pub(super) fn changed() {
    if lobby(|l| l.live) == Some(true) { look(); }
}

fn look_later() {
    if lobby(|l| l.live && !std::mem::replace(&mut l.later, true)) != Some(true) { return; }
    let token = session();
    slint::Timer::single_shot(LOOK, move || {
        if session() == token && lobby(|l| { l.later = false; l.live }) == Some(true) { look(); }
    });
}

fn look() {
    let entry = crate::mpv::events::current_entry();
    let Some((mpv, w, gen, run, sample)) = HUB.with_borrow_mut(|h| {
        let h = h.as_mut()?;
        let l = h.lobby.as_mut().filter(|l| l.live && !l.looking)?;
        l.looking = true;
        l.looked = Some(Instant::now());
        Some((h.mpv.clone(), h.w.clone(), l.media.as_ref().map(|m| m.gen),h.run,l.looked))
    }) else { return };
    let watch_subtitle = lobby(|l| l.hosting() || l.subtitle_pending.is_some()) == Some(true);
    crate::mpv::io::call(&mpv, move |m| {
        let on = |p: &str| m.get::<bool>(p).unwrap_or(false);
        let (paused, stalled, seeking, eof) = (on("pause"), on("paused-for-cache"), on("seeking"), on("eof-reached"));
        let dur = m.get::<f64>("duration").unwrap_or(0.0);
        let here = m.get::<f64>("time-pos").ok().map(|pos| Here { pos, dur, paused, stalled, seeking, eof, at: Instant::now() });
        let sub = if watch_subtitle && !crate::services::fusion::sync::analysis_active() { subtitle_sample(m) } else { None };
        (here, sub)
    }, move |(here, sub)| {
        if HUB.with_borrow(|h| h.as_ref().is_none_or(|h| h.run != run)) { return; }
        let looking = lobby(|l| l.looked == sample && std::mem::take(&mut l.looking)
            && l.media.as_ref().map(|m| m.gen) == gen && !crate::mpv::events::stale(entry));
        if let (Some(here), Some(ui), Some(true)) = (here, w.upgrade(), looking) {
            seen(&ui, &here);
            if let Some(sample) = sub {
                let changed = lobby(|l| {
                    let previous = l.subtitle_sample.replace(sample);
                    if !l.hosting() { return previous != Some(sample) && l.subtitle_pending.is_some(); }
                    // A fresh zero is just mpv's default. Do not overwrite a
                    // member's own calibration when the host opens a track.
                    previous != Some(sample) && (sample.1 != 0 || previous.is_some_and(|p| p.0 == sample.0))
                });
                if changed == Some(true) { sync_subtitle(); }
            }
        }
    });
}

fn seen(ui: &MainWindow, here: &Here) {
    let ms = HUB.with_borrow(|h| h.as_ref().map_or(0, |h| u64::try_from(h.epoch.elapsed().as_millis()).unwrap_or(0)));
    let Some((fix, again)) = lobby(|l| {
        // Without a line to the host a member's player is their own.
        if !l.live || !l.online || l.act_due { return None; }
        if l.waiting != 0 && !here.seeking && l.buffering != here.stalled {
            l.buffering = here.stalled;
            report(l, if here.stalled { ReadyStatus::Buffering } else { ReadyStatus::Ready }, Some(here.pos));
        }
        if l.hosting() {
            tracing::debug!(pos = here.pos, stalled = here.stalled, "party: the host's place");
            if let (Some(r),Some(m)) = (l.track.host(here),l.media.as_ref()) {
                l.party.send(Command::BeatAt { gen:m.gen, playing:r.playing, pos_s:r.pos_s, rate:r.rate, sampled:r.at });
            }
            return Some((Fix::default(), l.track.settle.is_some()));
        }
        let fix = l.track.member(here, ms);
        if let Some(r) = l.track.reference { tracing::debug!(off_ms = ((here.pos - r.pos_at(here.at)) * 1000.0).round(), pos = here.pos, told = r.pos_s, speed = l.track.factor, playing = r.playing, "party: beside the lobby"); }
        let again = fix.pause.is_some() || l.track.settle.is_some_and(|at| at.elapsed() < TRANSITION);
        Some((fix, again))
    }).flatten() else { return };
    if let Some(p) = fix.pause { set_pause(p); }
    if let Some(s) = fix.speed { at_speed(s); }
    if let Some(t) = fix.seek {
        tracing::info!(off = here.pos - t, "party: jumps to the lobby");
        align_to(ui, t);
    }
    if again { look_later(); }
}

/// RIFE seeks to a keyframe. Do not ask for the same landing over and over
/// when the lobby is paused or still inside the same GOP.
fn align_to(ui: &MainWindow, target: f64) {
    let rife = crate::bridge::motion::rife_active();
    if lobby(|l| {
        let t = &mut l.track;
        if rife && t.landing.is_some_and(|(asked, landed)| (asked - target).abs() < 0.120 || (landed..=asked).contains(&target)) {
            return false;
        }
        if t.jump.is_some_and(|(at, asked)| at.elapsed() < SETTLE && (asked - target).abs() < 0.120) {
            return false;
        }
        t.jump = Some((Instant::now(), target));
        true
    }) == Some(true)
    {
        jump(ui, target);
    }
}

/// Called on the UI thread after mpv reports playback-restart for this entry.
pub(crate) fn landed(entry: i64, pos: f64) {
    if crate::mpv::events::stale(entry) || !pos.is_finite() {
        return;
    }
    let measured = lobby(|l| {
        let Some((at, asked)) = l.track.jump.take() else { return false };
        l.track.landing = Some((asked, pos));
        l.track.latency = at.elapsed().as_secs_f64().min(0.6);
        true
    });
    if measured == Some(true) {
        look();
    }
}

/// The follower's speed, which the speed menu does not show.
fn at_speed(s: f64) {
    if let Some(m) = mpv() { crate::mpv::io::exec(&m, move |m| PlaybackService::set_speed(m, s).log_err("party speed")); }
}

#[allow(clippy::float_cmp)]
fn to_rate(ui: &MainWindow, rate: f64) {
    if ui.get_speed() == rate as f32 { return; }
    if let Some(m) = mpv() { playback::apply_speed(ui, &m, rate as f32); }
}

/// Goes where the lobby says.
#[allow(clippy::float_cmp)]
fn apply(ui: &MainWindow, r: Reference) {
    let ms = HUB.with_borrow(|h| h.as_ref().map_or(0, |h| u64::try_from(h.epoch.elapsed().as_millis()).unwrap_or(0)));
    let Some((live, far, restore, pause)) = lobby(|l| {
        let now = Instant::now();
        // Small differences are the follower's; paused it has no speed for that.
        let near = if !r.playing { 0.120 } else if l.track.first { 0.300 } else { 0.750 };
        let far = l.track.reference.is_none_or(|o| (o.pos_at(now) - r.pos_at(now)).abs() > near);
        let hosting = l.hosting();
        let old = l.track.reference;
        let pause = old.is_none_or(|o| o.playing != r.playing) || l.track.first;
        let reset = far || !r.playing || old.is_some_and(|old| old.rate != r.rate);
        l.track.settle = None;
        l.track.want = r.playing;
        l.track.reference = Some(r);
        if hosting && l.live {
            l.track.changing = Some(now);
            l.track.settle = Some(now);
            l.track.beat_at = None;
        }
        if far && l.live { l.track.first = false; l.track.follower.sought(ms); }
        let restore = if reset { l.track.restore_rate() } else { None };
        (l.live, far, restore, pause)
    }) else { return };
    if !live { return; }
    to_rate(ui, r.rate);
    if let Some(rate) = restore { at_speed(rate); }
    if pause { set_pause(!r.playing); }
    if far {
        let lead = if r.playing { lobby(|l| l.track.latency).unwrap_or_default() * r.rate } else { 0.0 };
        let (to, end) = (r.pos_at(Instant::now()) + lead, f64::from(ui.get_duration()));
        align_to(ui, if end > 1.0 { to.clamp(0.0, end - 0.5) } else { to.max(0.0) });
    }
    look_later();
}

// ───────────────────────────── the lobby ─────────────────────────────

fn on_event(ui: &MainWindow, run: u64, e: Event) {
    if HUB.with_borrow(|h| h.as_ref().is_none_or(|h| h.run != run)) { return; }
    match e {
        Event::Code(c) => { lobby(|l| l.code = c); }
        Event::Room(v) => {
            let Some(promoted) = lobby(|l| {
                let old = l.view.as_ref();
                let promoted = v.hosting() && old.is_some_and(|old| !old.hosting());
                if old != Some(&v) {
                    let joined = old.is_some_and(|old| v.members.iter().any(|m| {
                        m.id != v.me && !old.members.iter().any(|peer| peer.id == m.id)
                    }));
                    push_avatars(ui, &v.members, joined);
                    l.view = Some(v);
                    if !l.may() { l.act_due = false; }
                }
                promoted
            }) else { return };
            if promoted { inherited(ui); }
        }
        Event::Load(m, r) => {
            lobby(|l| { l.subtitle_pending = None; l.subtitle_sample = None; });
            to_title(ui, &m, r);
        }
        Event::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms } => {
            let apply = lobby(|l| {
                if !l.online || l.hosting() || !l.subtitle_enabled
                    || l.media.as_ref().is_none_or(|m| m.gen != media_gen) { return false; }
                l.subtitle_sample = None;
                l.subtitle_pending = Some(Subtitle { media_gen, source_hint, lang, translated, delay_ms });
                l.live
            });
            if apply == Some(true) { sync_subtitle(); }
        }
        // The start is held back until this one comes.
        Event::State { reference: r, actor, automatic } => {
            if lobby(|l| l.act_due && l.live && l.online && l.may()) == Some(true) { return; }
            let notice = lobby(|l| {
                let message = action_notice(l, r, actor.as_deref(), automatic, Instant::now());
                if r.playing || !automatic { l.waiting = 0; }
                message
            }).flatten();
            apply(ui, r);
            if let Some((message, restart)) = notice {
                let state = ui.global::<PlayerState>();
                state.set_party_action_msg(message.into());
                if restart {
                    state.set_party_action_tick(state.get_party_action_tick().wrapping_add(1));
                }
            }
        }
        Event::Denied(r) => {
            lobby(|l| l.act_due = false);
            notify(ui, "Oynatma kontrolü lobinin liderinde");
            apply(ui, r);
        }
        Event::Waiting(n) => { lobby(|l| l.waiting = n); }
        Event::Online(on) => {
            let restore = lobby(|l| {
                l.online = on;
                if on {
                    if let Some(view) = &l.view { push_avatars(ui, &view.members, false); }
                    if l.live && !l.buffering { report(l, ReadyStatus::Ready, None); }
                    return None;
                }
                l.waiting = 0;
                l.act_due = false;
                l.act_at = None;
                l.last_notice = None;
                l.track.free()
            }).flatten();
            if let Some(rate) = restore { at_speed(rate); }
            if on { look_later(); }
            notify(ui, if on { "Lobiye yeniden bağlanıldı" } else { "Liderle bağlantı koptu, yeniden deneniyor…" });
        }
        Event::Chat { .. } => return,
        Event::Closed(why) => {
            away(ui);
            catalog::party::cancel_lookup(ui);
            HUB.with_borrow_mut(|h| if let Some(h) = h.as_mut() { h.lobby = None; h.run += 1; });
            let text = match why {
                Why::Left => "",
                Why::HostLeft => "Lider lobiyi kapattı",
                Why::Kicked => "Lobiden çıkarıldınız",
                Why::Full => "Lobi dolu",
                Why::WrongCode => "Lobi bu kodu kabul etmedi",
                Why::Lost => "Liderle bağlantı yeniden kurulamadı. Lobi kapatıldı.",
            };
            ui.global::<Shell>().set_party_text(text.into());
            if !text.is_empty() { notify(ui, text); }
        }
    }
    push(ui);
}

/// The host left and this member took over.
fn inherited(ui: &MainWindow) {
    notify(ui, "Lobinin yeni lideri sizsiniz");
    let restore = lobby(|l| {
        l.was = l.track.want;
        let restore = l.track.free();
        if l.live { l.track.settle = Some(Instant::now()); }
        restore
    }).flatten();
    if let Some(rate) = restore { at_speed(rate); }
    changed();
}

/// The lobby goes to `m`.
fn to_title(ui: &MainWindow, m: &LoadMedia, r: Reference) {
    let hosting = lobby(|l| l.hosting()).unwrap_or(false);
    if !hosting { catalog::party::cancel_lookup(ui); away(ui); }
    let Some((hosting, live)) = lobby(|l| {
        if l.hosting() && l.preparing && l.media.as_ref().is_some_and(|old| !old.same(m)) { return None; }
        l.media = Some(m.clone());
        if l.hosting() && !l.live { l.track.put(r); }
        l.later = false;
        l.looking = false;
        l.looked = None;
        l.unopened = false;
        l.waiting = 0;
        Some((l.hosting(), l.live))
    }).flatten() else { return };
    if hosting {
        if live { lobby(|l| report(l, ReadyStatus::Ready, l.track.reference.map(|r| r.pos_s))); }
        else {
            let preparing = lobby(|l| {
                report(l, if l.preparing { ReadyStatus::Buffering } else { ReadyStatus::Failed }, None);
                l.preparing
            });
            if preparing == Some(true) && ui.get_has_file() && !ui.global::<Shell>().get_p_loading() { first_frame(ui); }
        }
        return;
    }
    lobby(|l| { l.track.want = r.playing; l.track.reference = Some(r); });
    if ui.get_has_file() && catalog::party::current().is_some_and(|c| c.same(m)) {
        // Still opening: its first picture comes here by itself.
        if !ui.global::<Shell>().get_p_loading() { first_frame(ui); }
        return;
    }
    open(ui, m, r.pos_at(Instant::now()));
}

fn open(ui: &MainWindow, m: &LoadMedia, at: f64) {
    let Some((mpv, app)) = HUB.with_borrow(|h| h.as_ref().map(|h| (h.mpv.clone(), h.app.clone()))) else { return };
    away(ui);
    ui.global::<Shell>().set_party_show(false);
    if let Err(e) = catalog::party::open(ui, &mpv, &app, m, at) { unopened(ui, &e); }
}

/// A member who left the player goes back to the lobby's title.
fn rejoin(ui: &MainWindow) {
    if let Some(Some(m)) = lobby(|l| l.media.clone().filter(|_| l.online && !l.live && !l.hosting())) { open(ui, &m, position().unwrap_or(m.start_pos_s)); }
}

/// Makes a lobby, or goes into the one `code` leads to.
fn start(ui: &MainWindow, code: Option<&str>) {
    let sh = ui.global::<Shell>();
    // What others open is not filtered.
    if sh.get_kids() { return sh.set_party_text("Çocuk modunda lobi kapalıdır.".into()); }
    let code = match code.map(LobbyCode::parse).transpose() {
        Ok(c) => c,
        Err(e) => return sh.set_party_text(e.to_string().into()),
    };
    let Some((run, w, name, relay)) = HUB.with_borrow_mut(|h| {
        let h = h.as_mut().filter(|h| h.lobby.is_none() && h.busy.is_none())?;
        h.run += 1;
        let (name, relay) = h.app.with(|s, _| (own_name(&s.party_name, &s.profile.name), s.party_relay.clone())).unwrap_or_default();
        Some((h.run, h.w.clone(), name, relay))
    }) else { return };
    let cfg = Config { name, app: env!("CARGO_PKG_VERSION").into(), relay: Some(relay).filter(|r| !r.is_empty()), ..Config::default() };
    let task = runtime().spawn(async move {
        let made = match &code {
            Some(c) => net::join(cfg, c).await,
            None => net::host(cfg).await,
        };
        let (party, mut events) = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = w.upgrade_in_event_loop(move |ui| entered(&ui, run, Err(e.to_string())));
                return;
            }
        };
        let _ = w.upgrade_in_event_loop(move |ui| entered(&ui, run, Ok(party)));
        // Outlives the button that started it (`entered` lets go of the task).
        while let Some(e) = events.recv().await {
            if w.upgrade_in_event_loop(move |ui| on_event(&ui, run, e)).is_err() { break; }
        }
    });
    HUB.with_borrow_mut(|h| if let Some(h) = h.as_mut() { h.busy = Some(task.abort_handle()); });
    sh.set_party_text(slint::SharedString::default());
    push(ui);
}

/// The name the others see: the user's choice, else the profile's.
fn own_name(chosen: &str, profile: &str) -> String {
    net::clean_name(if chosen.trim().is_empty() { profile } else { chosen })
}

fn entered(ui: &MainWindow, run: u64, made: Result<Party, String>) {
    let ok = HUB.with_borrow_mut(|h| {
        let h = h.as_mut().filter(|h| h.run == run)?;
        h.busy = None;
        Some(match made {
            Ok(party) => {
                h.lobby = Some(Lobby {
                    party, code: String::new(), view: None, online: true, waiting: 0, media: None, unopened: false, preparing:false, buffered_ms:0, buffering:false, refused: None, track: Track::default(), live: false, was: true,
                    looked: None, looking: false, later: false, act_at: None, act_due: false,
                    last_notice: None, awaiting_start: false,
                    subtitle_enabled: true, subtitle_sample: None, subtitle_pending: None,
                });
                None
            }
            Err(e) => Some(e),
        })
    });
    if let Some(Some(e)) = ok { ui.global::<Shell>().set_party_text(e.into()); }
    push(ui);
}

/// Another profile is in use.
pub(super) fn on_profile(ui: &MainWindow) {
    if ui.global::<Shell>().get_kids() {
        ui.global::<Shell>().set_party_show(false);
        leave(ui);
    }
}

/// Leaves, or gives up on a lobby not reached yet.
fn leave(ui: &MainWindow) {
    catalog::party::cancel_lookup(ui);
    let speed = HUB.with_borrow_mut(|h| {
        let h = h.as_mut()?;
        if let Some(t) = h.busy.take() { t.abort(); }
        h.run += 1;
        // Not through `away`: whoever takes the lobby over plays on.
        let mut l = h.lobby.take()?;
        l.party.send(Command::Leave);
        l.live.then(|| l.track.free()).flatten()
    });
    if let Some(s) = speed { at_speed(s); }
    ui.global::<Shell>().set_party_text(slint::SharedString::default());
    push(ui);
}

// ───────────────────────────── what the user sees ─────────────────────────────

fn avatars<'a>(names: impl ExactSizeIterator<Item = &'a str>) -> (Vec<String>, i32) {
    let extra = i32::try_from(names.len().saturating_sub(3)).unwrap_or(i32::MAX);
    let initials = names.take(3).map(|name| match name.trim().chars().next() {
        None => "?".into(),
        Some('i') => "İ".into(),
        Some(c) => c.to_uppercase().take(1).collect(),
    }).collect();
    (initials, extra)
}

fn push_avatars(ui: &MainWindow, members: &[net::Member], joined: bool) {
    let state = ui.global::<PlayerState>();
    let (names, extra) = avatars(members.iter().map(|m| m.name.as_str()));
    let initials: Vec<slint::SharedString> = names.into_iter().map(Into::into).collect();
    state.set_party_avatars(ModelRc::new(VecModel::from(initials)));
    state.set_party_avatar_extra(extra);
    if joined {
        state.set_party_join_tick(state.get_party_join_tick().wrapping_add(1));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action { Seek(u64), Pause, Play }

fn remote_action(old: Reference, new: Reference, now: Instant) -> Option<Action> {
    if old.playing != new.playing {
        return Some(if new.playing { Action::Play } else { Action::Pause });
    }
    // Compare at the same instant so normal playback and periodic beats
    // don't look like seeks. Ignore drift corrections and speed changes.
    if (old.rate - new.rate).abs() < 0.001 && (old.pos_at(now) - new.pos_at(now)).abs() >= 1.5 {
        return Some(Action::Seek(new.pos_s as u64));
    }
    None
}

fn action_message(name: Option<&str>, action: Action) -> String {
    match action {
        Action::Play => name.map_or_else(|| "Oynatıldı".into(), |n| format!("{n} oynattı")),
        Action::Pause => name.map_or_else(|| "Duraklatıldı".into(), |n| format!("{n} duraklattı")),
        Action::Seek(s) => {
            let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
            let time = if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") };
            let suffix = match s % 10 {
                0 if matches!(s, 20 | 50) => "ye",
                0 | 9 => "a",
                2 | 7 => "ye",
                6 => "ya",
                _ => "e",
            };
            match name {
                Some(n) => format!("{n} {time}'{suffix} sardı"),
                None => format!("{time}'{suffix} sarıldı"),
            }
        }
    }
}

fn remote_message(v: &View, actor: Option<&str>, action: Action) -> Option<String> {
    // Seat filters own echoes by peer id, even if two members share a name.
    if let Some(name) = actor.map(str::trim).filter(|n| !n.is_empty()) {
        return Some(action_message(Some(name), action));
    }
    // Older hosts omit the name. Only infer it for a single remote controller.
    let mut controllers = v.members.iter().filter(|m| m.id != v.me && (m.id == v.host || m.can_control));
    let first = controllers.next()?;
    let name = controllers.next().is_none().then_some(first.name.trim()).filter(|n| !n.is_empty());
    Some(action_message(name, action))
}

fn action_notice(l: &mut Lobby, new: Reference, actor: Option<&str>, automatic: bool, now: Instant) -> Option<(String, bool)> {
    if !l.live || !l.online { return None; }
    // The first scheduled play is room setup, not a manual play command.
    if new.playing && std::mem::take(&mut l.awaiting_start) && actor.is_none() { return None; }
    if automatic || l.waiting > 0 { return None; }
    let action = remote_action(l.track.reference?, new, now)?;
    l.awaiting_start = false;
    let message = remote_message(l.view.as_ref()?, actor, action)?;
    // Keep the last seek target current without restarting the animation
    // for every key repeat.
    let restart = !l.last_notice.is_some_and(|(last, at)| {
        (last == action || matches!((last, action), (Action::Seek(_), Action::Seek(_))))
            && now.saturating_duration_since(at) < TRANSITION
    });
    if restart {
        l.last_notice = Some((action, now));
    }
    Some((message, restart))
}

fn status(l: &Lobby) -> String {
    let title = l.media.as_ref().map(|m| m.title.as_str()).unwrap_or_default();
    match (l.hosting(), l.live) {
        _ if !l.online => "Bağlantı koptu, yeniden deneniyor…".into(),
        (_, true) if l.waiting > 0 => format!("{} kişi bekleniyor…", l.waiting),
        (true, true) if l.view.as_ref().is_some_and(|v| v.members.len() < 2) => "Şimdilik yalnız siz varsınız.".into(),
        (true, true) => "Birlikte izleniyor".into(),
        (false, true) if l.may() => "Birlikte izleniyor · kontrol izniniz var".into(),
        (false, true) => "Birlikte izleniyor · kontrol liderde".into(),
        (true, false) if l.refused.is_some() => l.refused.clone().unwrap_or_default(),
        (true, false) if title.is_empty() => "Bir film ya da bölüm açın; lobidekilerde de açılır.".into(),
        (true, false) => format!("{title} duraklatıldı. Açtığınız içerik lobidekilerde de açılır."),
        (false, false) if title.is_empty() => "Liderin bir şey açması bekleniyor.".into(),
        (false, false) if l.unopened => format!("{title} bu bilgisayarda açılamadı."),
        (false, false) => format!("Lobide {title} oynuyor."),
    }
}

fn push(ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    HUB.with_borrow(|h| {
        let Some(h) = h.as_ref() else { return };
        sh.set_party_busy(h.busy.is_some());
        let Some(l) = h.lobby.as_ref() else {
            let state = ui.global::<PlayerState>();
            state.set_party_avatars(ModelRc::default());
            state.set_party_avatar_extra(0);
            state.set_party_action_msg(slint::SharedString::default());
            sh.set_party_on(false);
            sh.set_party_code(slint::SharedString::default());
            sh.set_party_count(0);
            sh.set_party_host(false);
            sh.set_party_warn(false);
            sh.set_party_return(false);
            sh.set_party_status(slint::SharedString::default());
            sh.set_party_rows(ModelRc::default());
            return;
        };
        if !l.online {
            let state = ui.global::<PlayerState>();
            state.set_party_avatars(ModelRc::default());
            state.set_party_avatar_extra(0);
            state.set_party_action_msg(slint::SharedString::default());
        }
        let rows: Vec<_> = l.view.iter().filter(|_| l.online).flat_map(|v| v.members.iter().map(move |m| PartyMember {
            id: m.id.to_string().into(),
            name: m.name.as_str().into(),
            me: m.id == v.me,
            host: m.id == v.host,
            control: m.id == v.host || m.can_control,
        })).collect();
        sh.set_party_on(true);
        sh.set_party_code(l.code.as_str().into());
        sh.set_party_count(if l.online { i32::try_from(rows.len()).unwrap_or(0).max(1) } else { 0 });
        sh.set_party_host(l.hosting());
        sh.set_party_warn(!l.online || l.unopened || l.refused.is_some());
        sh.set_party_status(status(l).into());
        sh.set_party_return(l.online && !l.hosting() && !l.live && l.media.is_some());
        sh.set_party_rows(ModelRc::new(VecModel::from(rows)));
    });
}

pub(crate) fn wire(ui: &MainWindow, mpv: &Arc<MpvState>, app: &Arc<AppState>) {
    HUB.set(Some(Hub { mpv: mpv.clone(), app: app.clone(), w: ui.as_weak(), epoch: Instant::now(), lobby: None, busy: None, run: 0 }));
    let sh = ui.global::<Shell>();
    let settings = |ui: &MainWindow, app: &AppState| {
        let (name, relay) = app.with(|s, _| (s.party_name.clone(), s.party_relay.clone())).unwrap_or_default();
        ui.global::<Shell>().set_party_name(name.into());
        ui.global::<Shell>().set_party_relay(relay.into());
    };
    settings(ui, app);
    let on = |f: fn(&MainWindow)| { let w = ui.as_weak(); move || if let Some(ui) = w.upgrade() { f(&ui); } };
    sh.on_party_create(on(|ui| start(ui, None)));
    sh.on_party_leave(on(leave));
    sh.on_party_rejoin(on(rejoin));
    let w = ui.as_weak();
    sh.on_party_join(move |code| if let Some(ui) = w.upgrade() { start(&ui, Some(&code)); });
    let to = |id: &str, make: fn(PeerId, bool) -> Command, on: bool| if let Ok(id) = id.parse() { lobby(|l| l.party.send(make(id, on))); };
    sh.on_party_control(move |id, on| to(&id, Command::SetControl, on));
    sh.on_party_kick(move |id| to(&id, |id, _| Command::Kick(id), false));
    let (w, app) = (ui.as_weak(), app.clone());
    sh.on_party_save(move |name, relay| {
        let Some(ui) = w.upgrade() else { return };
        let relay = match relay.trim() {
            "" => String::new(),
            r => match net::check_relay(r) {
                Ok(r) => r,
                Err(e) => return ui.global::<Shell>().set_toast(e.to_string().into()),
            },
        };
        let _ = app.with(|s, _| { s.party_name = net::clean_name(&name); s.party_relay = relay; });
        super::persist::save_debounced(&app);
        settings(&ui, &app);
        ui.global::<Shell>().set_toast("Kaydedildi. Yeni kurulan lobide geçerli olur.".into());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_sync_requires_the_same_resource_generation_track_and_consent() {
        let local = Subtitle { media_gen: 3, source_hint: "a".repeat(64), lang: "en".into(), translated: false, delay_ms: 0 };
        let mut host = Subtitle { delay_ms: -1250, ..local.clone() };
        assert!(matches_subtitle(true, &local, &host));
        assert!(!matches_subtitle(false, &local, &host));
        host.source_hint = "b".repeat(64);
        assert!(!matches_subtitle(true, &local, &host));
        host.source_hint.clone_from(&local.source_hint);
        host.translated = true;
        assert!(!matches_subtitle(true, &local, &host));
        host.translated = false;
        host.lang = "de".into();
        assert!(!matches_subtitle(true, &local, &host));
        host.lang = "en".into();
        host.media_gen = 2;
        assert!(!matches_subtitle(true, &local, &host));
    }

    #[test]
    fn party_avatars_cap_at_three_and_count_the_rest() {
        assert_eq!(avatars([" Ece"].into_iter()), (vec!["E".into()], 0));
        assert_eq!(avatars(["Ece", "Mert", "Ali"].into_iter()), (vec!["E".into(), "M".into(), "A".into()], 0));
        assert_eq!(avatars(["ipek", " ", "şule", "Mert", "Ali"].into_iter()), (vec!["İ".into(), "?".into(), "Ş".into()], 2));
    }

    #[test]
    fn party_actions_use_turkish_time_suffixes() {
        let ece = Some("Ece");
        assert_eq!(action_message(ece, Action::Seek(2530)), "Ece 42:10'a sardı");
        assert_eq!(action_message(ece, Action::Seek(3912)), "Ece 1:05:12'ye sardı");
        assert_eq!(action_message(ece, Action::Pause), "Ece duraklattı");
        assert_eq!(action_message(ece, Action::Play), "Ece oynattı");
        assert_eq!(action_message(None, Action::Pause), "Duraklatıldı");
    }

    #[test]
    fn party_actions_prefer_host_attribution_and_keep_legacy_fallback() {
        let peer = |byte: &str| byte.repeat(32).parse::<net::PeerId>().unwrap();
        let mut view = View {
            me: peer("01"), host: peer("02"),
            members: vec![
                net::Member { id: peer("01"), name: "Ece".into(), can_control: true },
                net::Member { id: peer("02"), name: "Mert".into(), can_control: true },
                net::Member { id: peer("03"), name: "Ece".into(), can_control: true },
            ],
        };
        assert_eq!(remote_message(&view, Some("Ece"), Action::Seek(2530)).as_deref(), Some("Ece 42:10'a sardı"));
        assert_eq!(remote_message(&view, Some("Mert"), Action::Pause).as_deref(), Some("Mert duraklattı"));
        assert_eq!(remote_message(&view, Some("Ece"), Action::Play).as_deref(), Some("Ece oynattı"));
        assert_eq!(remote_message(&view, None, Action::Pause).as_deref(), Some("Duraklatıldı"));
        assert_eq!(remote_message(&view, Some(" "), Action::Pause).as_deref(), Some("Duraklatıldı"));
        view.members[2].can_control = false;
        assert_eq!(remote_message(&view, None, Action::Pause).as_deref(), Some("Mert duraklattı"));
    }

    #[test]
    fn party_actions_ignore_clock_progress_and_minor_corrections() {
        let start = Instant::now();
        let now = start + BEAT;
        let old = playing(10.0, start);
        assert!(remote_action(old, playing(12.2, now), now).is_none());
        assert!(matches!(remote_action(old, playing(2530.0, now), now), Some(Action::Seek(2530))));
    }

    fn at(t0: Instant, s: f64) -> Instant { t0 + Duration::from_secs_f64(s) }
    fn here(pos: f64, at: Instant) -> Here { Here { pos, dur: 3000.0, paused: false, stalled: false, seeking: false, eof: false, at } }
    fn playing(pos_s: f64, at: Instant) -> Reference { Reference { playing: true, pos_s, rate: 1.0, at } }

    #[test]
    fn party_host_tells_only_what_the_others_cannot_know() {
        let t0 = Instant::now();
        let mut t = Track::default();
        assert!(t.host(&here(10.0, t0)).is_none(), "başlık yok");
        t.put(playing(100.0, t0));
        assert!(t.host(&here(40.0, at(t0, 0.3))).is_none(), "atlama sürüyor");
        assert!(t.host(&Here { seeking: true, ..here(100.0, at(t0, 0.5)) }).is_none());
        assert!(t.host(&here(100.6, at(t0, 1.0))).is_some_and(|r| r.playing && (r.pos_s - 100.6).abs() < 1e-9), "vardı");
        assert!(t.host(&here(101.7, at(t0, 2.0))).is_none(), "herkes biliyor");
        let r = t.host(&Here { stalled: true, ..here(102.0, at(t0, 2.5)) }).expect("veri bekliyor");
        assert!(!r.playing && t.want, "duraklatan yok");
        assert!(t.host(&here(102.0, at(t0, 4.0))).is_some_and(|r| r.playing));
        assert!(t.host(&here(102.4, at(t0, 4.4))).is_some(), "geçiş darbesi");
        assert!(t.host(&here(104.3, at(t0, 6.3))).is_none());
        assert!(t.host(&here(104.4, at(t0, 6.4))).is_some(), "iki saniyede bir");
        // A place the server cannot serve: the truth after a while.
        t.put(playing(2000.0, at(t0, 10.0)));
        assert!(t.host(&here(110.0, at(t0, 13.0))).is_none());
        assert!(t.host(&here(112.0, at(t0, 15.0))).is_some_and(|r| (r.pos_s - 112.0).abs() < 1e-9));
    }

    #[test]
    fn party_paused_host_is_quiet() {
        let t0 = Instant::now();
        let mut t = Track::default();
        t.put(Reference { playing: false, ..playing(50.0, t0) });
        let paused = |s: f64| Here { paused: true, ..here(50.0, at(t0, s)) };
        assert!(t.host(&paused(1.0)).is_some());
        assert!(t.host(&paused(60.0)).is_none());
    }

    #[test]
    fn party_member_follows() {
        let t0 = Instant::now();
        let mut t = Track { reference: Some(playing(100.0, t0)), ..Track::default() };
        assert_eq!(t.member(&here(101.0, at(t0, 1.0)), 1_000), Fix::default());
        assert_eq!(t.member(&here(101.5, at(t0, 2.0)), 2_000), Fix { speed: Some(1.075), ..Fix::default() });
        assert!((t.member(&here(102.6, at(t0, 3.0)), 3_000).speed.unwrap()-1.06).abs() < 1e-9);
        assert_eq!(t.member(&here(103.95, at(t0, 4.0)), 4_000), Fix { speed: Some(1.0), ..Fix::default() });
        assert_eq!(t.member(&here(90.0, at(t0, 5.0)), 5_000), Fix { seek: Some(105.0), ..Fix::default() });
        assert_eq!(t.member(&here(90.0, at(t0, 6.0)), 6_000), Fix::default(), "atlamanın inmesi beklenir");
        assert_eq!(t.member(&Here { stalled: true, ..here(10.0, at(t0, 20.0)) }, 20_000), Fix::default());
        assert_eq!(t.member(&Here { paused: true, ..here(105.0, at(t0, 21.0)) }, 21_000), Fix { pause: Some(false), ..Fix::default() });
        // A shorter version of the film ends before the lobby does.
        t.reference = Some(playing(5000.0, at(t0, 30.0)));
        assert_eq!(t.member(&here(2999.6, at(t0, 31.0)), 31_000), Fix::default());
    }

    #[test]
    fn correction_is_released_on_every_interruption_at_the_room_rate() {
        let now = Instant::now();
        for sample in [
            Here { seeking: true, ..here(42., now) },
            Here { stalled: true, ..here(42., now) },
            Here { eof: true, ..here(42., now) },
            Here { paused: true, ..here(42., now) },
        ] {
            let mut t = Track { factor: Some(1.08), reference: Some(Reference { rate: 1.25, ..playing(42., now) }), ..Track::default() };
            assert_eq!(t.member(&sample, 0).speed, Some(1.25));
            assert_eq!(t.free(), None);
        }
    }

    #[test]
    fn local_seek_and_pause_ignore_pre_command_samples() {
        let now = Instant::now();
        let mut t = Track::default();
        t.put(Reference { playing: false, ..playing(500., now) });
        assert_eq!(t.member(&here(42., now), 0), Fix::default());
        assert_eq!(t.member(&here(42., at(now, 0.2)), 200), Fix::default());
        assert_eq!(t.member(&Here { paused: true, ..here(500., at(now, 0.3)) }, 300), Fix::default());
        assert!(t.settle.is_none());
        assert_eq!(t.member(&here(42., at(now, 1.)), 1000).seek, Some(500.));
    }

    #[test]
    fn party_member_stands_where_the_lobby_paused() {
        let t0 = Instant::now();
        let mut t = Track { reference: Some(Reference { playing: false, ..playing(60.0, t0) }), factor: Some(0.97), ..Track::default() };
        let f = t.member(&here(60.1, at(t0, 1.0)), 1_000);
        assert_eq!(f, Fix { pause: Some(true), speed: Some(1.0), seek: None });
        let f = t.member(&Here { paused: true, ..here(61.0, at(t0, 2.0)) }, 2_000);
        assert_eq!(f, Fix { seek: Some(60.0), ..Fix::default() });
        t.factor = Some(1.03);
        t.reference = Some(Reference { rate: 1.5, ..playing(60.0, t0) });
        assert_eq!((t.free(), t.free()), (Some(1.5), None), "kendi hızına döner");
    }

    #[test]
    fn first_alignment_and_predictive_seek_follow_the_host_rate() {
        let t0 = Instant::now();
        let mut t = Track { reference: Some(Reference { rate: 1.5, ..playing(60.0, t0) }), first: true, latency: 0.2, ..Track::default() };
        let f = t.member(&here(59.65, t0), 0);
        assert!((f.seek.unwrap() - 60.3).abs() < 1e-9);
        let mut paused = Track { reference: Some(Reference { playing: false, ..playing(60., t0) }), ..Track::default() };
        assert_eq!(paused.member(&here(59.87, t0), 0).seek, Some(60.));
    }

    #[test]
    fn party_name_falls_back_to_the_profile() {
        assert_eq!(own_name(" ", "Ada"), "Ada");
        assert_eq!(own_name("Deniz", "Ada"), "Deniz");
        assert_eq!(own_name("", ""), "Misafir");
    }
}
