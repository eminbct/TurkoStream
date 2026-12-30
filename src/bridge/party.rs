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
use turkostream_party::{self as net, Command, Config, Correction, Event, Follower, LoadMedia, LobbyCode, Party, PeerId, Reference, View, Why};

use super::playback::{self, notify};
use super::{catalog, runtime};
use crate::error::LogErr as _;
use crate::services::playback::PlaybackService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, PartyMember, Shell};

/// The host tells where it is this often while playing.
const BEAT: Duration = Duration::from_secs(5);
/// The host's player may be this far from what the lobby believes.
const LOOSE_S: f64 = 0.5;
/// How long the host's player has to do what was asked of it.
const SETTLE: Duration = Duration::from_secs(5);
/// The player is looked at this often at most.
const LOOK: Duration = Duration::from_secs(1);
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
}

impl Track {
    /// Somebody's decision: the players go there.
    const fn put(&mut self, r: Reference) {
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
        let due = self.beat_at.is_none_or(|t| now.playing && here.at.saturating_duration_since(t) >= BEAT);
        if !due && now.playing == r.playing && off <= LOOSE_S { return None; }
        self.beat_at = Some(here.at);
        self.reference = Some(now);
        Some(now)
    }

    /// Member: what to do with the player.
    fn member(&mut self, here: &Here, ms: u64) -> Fix {
        let Some(r) = self.reference.filter(|_| !(here.seeking || here.stalled || here.eof)) else { return Fix::default() };
        let goal = r.pos_at(here.at);
        let end = if here.dur > 1.0 { here.dur - 0.5 } else { f64::MAX };
        let mut fix = Fix { pause: (here.paused == r.playing).then_some(!r.playing), ..Fix::default() };
        let drift = here.pos - goal.clamp(0.0, end);
        // Paused there is no speed to make it up with.
        let drift = if r.playing { drift } else if drift.abs() > 0.4 { f64::INFINITY } else { 0.0 };
        if r.playing && here.paused { return fix; }
        let factor = match self.follower.step(drift, ms) {
            Correction::Speed(k) => k,
            Correction::Seek => { fix.seek = Some(goal.clamp(0.0, end)); 1.0 }
        };
        if self.factor.replace(factor).unwrap_or(1.0).to_bits() != factor.to_bits() { fix.speed = Some(r.rate * factor); }
        fix
    }

    /// The player is on its own: the speed to give it back, if it was changed.
    fn free(&mut self) -> Option<f64> {
        self.settle = None;
        self.follower = Follower::default();
        let rate = self.reference.map_or(1.0, |r| r.rate);
        self.factor.take().filter(|f| f.to_bits() != 1f64.to_bits()).map(|_| rate)
    }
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
}

impl Lobby {
    fn hosting(&self) -> bool { self.view.as_ref().is_some_and(View::hosting) }
    fn may(&self) -> bool { self.view.as_ref().is_some_and(View::may_control) }
    fn act_now(&mut self) {
        let Some(r) = self.track.reference else { return };
        self.act_due = false;
        self.act_at = Some(Instant::now());
        self.party.send(Command::Act { playing: r.playing, pos_s: r.pos_at(Instant::now()), rate: r.rate });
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
    let r = lobby(|l| {
        let now = Instant::now();
        let old = l.track.reference?;
        let mut r = Reference { pos_s: old.pos_at(now), at: now, playing: l.track.want, ..old };
        change(&mut r, l.track.want);
        l.track.put(r);
        l.unopened = false;
        if l.act_at.is_none_or(|t| t.elapsed() >= ACT_GAP) {
            l.act_now();
        } else if !std::mem::replace(&mut l.act_due, true) {
            slint::Timer::single_shot(ACT_GAP, || { lobby(|l| if l.act_due { l.act_now(); }); });
        }
        Some(r)
    })??;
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
    if lobby(|l| l.refused.take()).flatten().is_some() { push(ui); }
    let Some((speed, act)) = lobby(|l| {
        if !std::mem::take(&mut l.live) { return None; }
        let hosting = l.hosting();
        l.looking = false;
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
pub(super) fn opening(ui: &MainWindow) { away(ui); }

/// The player closed.
pub(super) fn closed(ui: &MainWindow) { away(ui); push(ui); }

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
    if lobby(|_| ()).is_none() { return; }
    let (Some(mpv), weak) = (mpv(), ui.as_weak()) else { return };
    crate::mpv::io::call(&mpv, |m| m.get::<f64>("time-pos").unwrap_or(0.0), move |pos| {
        if let Some(ui) = weak.upgrade() { started(&ui, pos); }
    });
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
            lobby(|l| l.refused = Some(e));
            push(ui);
            return;
        }
    };
    let now = Instant::now();
    let play = lobby(|l| {
        // A lobby that was handed over plays on; one whose host changed the
        // source goes on from there.
        let play = same && if l.live { l.track.want } else { l.was };
        let rate = l.track.reference.filter(|_| same).map_or(1.0, |r| r.rate);
        l.live = true;
        l.unopened = false;
        let media = LoadMedia { source: Some(source), start_pos_s: pos, gen: media.map_or(0, |m| m.gen), ..here };
        l.media = Some(media.clone());
        l.party.send(Command::Load(media));
        l.track.put(Reference { playing: play, pos_s: pos, rate, at: now });
        if same { l.act_now(); }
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
    let Some(r) = lobby(|l| {
        let r = l.track.reference;
        l.live = true;
        l.unopened = false;
        l.track.free();
        l.track.reference = Some(Reference { playing: false, pos_s: pos, rate: f64::from(ui.get_speed()), at: Instant::now() });
        if let Some(m) = &l.media { l.party.send(Command::Ready { gen: m.gen, ok: true }); }
        r
    }) else { return };
    tracing::info!("party: with the lobby");
    if let Some(r) = r { apply(ui, r); }
    push(ui);
}

/// The lobby's title cannot be shown here.
pub(super) fn unopened(ui: &MainWindow, why: &str) {
    lobby(|l| {
        l.unopened = true;
        if let Some(m) = l.media.as_ref() { l.party.send(Command::Ready { gen: m.gen, ok: false }); }
    });
    tracing::warn!("party: the lobby's title does not open here");
    notify(ui, why);
    push(ui);
}

/// Where the lobby is now.
pub(super) fn position() -> Option<f64> {
    lobby(|l| l.track.reference.map(|r| r.pos_at(Instant::now()))).flatten()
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
    slint::Timer::single_shot(LOOK, || {
        if lobby(|l| { l.later = false; l.live }) == Some(true) { look(); }
    });
}

fn look() {
    let Some((mpv, w)) = HUB.with_borrow_mut(|h| {
        let h = h.as_mut()?;
        let l = h.lobby.as_mut().filter(|l| l.live && !l.looking)?;
        l.looking = true;
        l.looked = Some(Instant::now());
        Some((h.mpv.clone(), h.w.clone()))
    }) else { return };
    crate::mpv::io::call(&mpv, |m| {
        let on = |p: &str| m.get::<bool>(p).unwrap_or(false);
        let (paused, stalled, seeking, eof) = (on("pause"), on("paused-for-cache"), on("seeking"), on("eof-reached"));
        let dur = m.get::<f64>("duration").unwrap_or(0.0);
        m.get::<f64>("time-pos").ok().map(|pos| Here { pos, dur, paused, stalled, seeking, eof, at: Instant::now() })
    }, move |here| {
        let looking = lobby(|l| std::mem::take(&mut l.looking));
        if let (Some(here), Some(ui), Some(true)) = (here, w.upgrade(), looking) { seen(&ui, &here); }
    });
}

fn seen(ui: &MainWindow, here: &Here) {
    let ms = HUB.with_borrow(|h| h.as_ref().map_or(0, |h| u64::try_from(h.epoch.elapsed().as_millis()).unwrap_or(0)));
    let Some((fix, again)) = lobby(|l| {
        // Without a line to the host a member's player is their own.
        if !l.live || !l.online { return None; }
        if l.hosting() {
            tracing::debug!(pos = here.pos, stalled = here.stalled, "party: the host's place");
            if let Some(r) = l.track.host(here) { l.party.send(Command::Beat { playing: r.playing, pos_s: r.pos_s, rate: r.rate }); }
            return Some((Fix::default(), l.track.settle.is_some()));
        }
        let fix = l.track.member(here, ms);
        if let Some(r) = l.track.reference { tracing::debug!(off_ms = ((here.pos - r.pos_at(here.at)) * 1000.0).round(), pos = here.pos, told = r.pos_s, speed = l.track.factor, playing = r.playing, "party: beside the lobby"); }
        let again = fix.pause.is_some();
        Some((fix, again))
    }).flatten() else { return };
    if let Some(p) = fix.pause { set_pause(p); }
    if let Some(s) = fix.speed { at_speed(s); }
    if let Some(t) = fix.seek {
        tracing::info!(off = here.pos - t, "party: jumps to the lobby");
        jump(ui, t);
    }
    if again { look_later(); }
}

/// The follower's speed, which the speed menu does not show.
fn at_speed(s: f64) {
    if let Some(m) = mpv() { crate::mpv::io::exec(&m, move |m| PlaybackService::set_speed(m, s).log_err("party speed")); }
}

fn to_rate(ui: &MainWindow, rate: f64) {
    if (f64::from(ui.get_speed()) - rate).abs() < 0.005 { return; }
    if let Some(m) = mpv() { playback::apply_speed(ui, &m, rate as f32); }
}

/// Goes where the lobby says.
fn apply(ui: &MainWindow, r: Reference) {
    let ms = HUB.with_borrow(|h| h.as_ref().map_or(0, |h| u64::try_from(h.epoch.elapsed().as_millis()).unwrap_or(0)));
    let Some((live, far)) = lobby(|l| {
        let now = Instant::now();
        // Small differences are the follower's; paused it has no speed for that.
        let near = if r.playing { 2.0 } else { 0.4 };
        let far = l.track.reference.is_none_or(|o| (o.pos_at(now) - r.pos_at(now)).abs() > near);
        let hosting = l.hosting();
        l.track.want = r.playing;
        l.track.reference = Some(r);
        if hosting && l.live {
            l.track.settle = Some(now);
            l.track.beat_at = None;
        }
        if far && l.live { l.track.follower.sought(ms); }
        (l.live, far)
    }) else { return };
    if !live { return; }
    to_rate(ui, r.rate);
    set_pause(!r.playing);
    if far {
        let (to, end) = (r.pos_at(Instant::now()), f64::from(ui.get_duration()));
        jump(ui, if end > 1.0 { to.clamp(0.0, end - 0.5) } else { to.max(0.0) });
    }
    look_later();
}

// ───────────────────────────── the lobby ─────────────────────────────

fn on_event(ui: &MainWindow, run: u64, e: Event) {
    if HUB.with_borrow(|h| h.as_ref().is_none_or(|h| h.run != run)) { return; }
    match e {
        Event::Code(c) => { lobby(|l| l.code = c); }
        Event::Room(v) => {
            let (before, now) = (lobby(|l| l.view.replace(v).map(|v| v.hosting())).flatten(), lobby(|l| l.hosting()));
            if (before, now) == (Some(false), Some(true)) { inherited(ui); }
        }
        Event::Load(m, r) => to_title(ui, &m, r),
        // The start is held back until this one comes.
        Event::State(r) => { lobby(|l| l.waiting = 0); apply(ui, r); }
        Event::Denied(r) => {
            notify(ui, "Oynatma kontrolü lobinin liderinde");
            apply(ui, r);
        }
        Event::Waiting(n) => { lobby(|l| l.waiting = n); }
        Event::Online(on) => { lobby(|l| l.online = on); }
        Event::Chat { .. } => return,
        Event::Closed(why) => {
            away(ui);
            HUB.with_borrow_mut(|h| if let Some(h) = h.as_mut() { h.lobby = None; });
            let text = match why {
                Why::Left => "",
                Why::HostLeft => "Lider lobiyi kapattı",
                Why::Kicked => "Lobiden çıkarıldınız",
                Why::Full => "Lobi dolu",
                Why::WrongCode => "Lobi bu kodu kabul etmedi",
                Why::Lost => "Lobiyle bağlantı kurulamıyor",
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
    lobby(|l| {
        l.was = l.track.want;
        if l.live { l.track.settle = Some(Instant::now()); }
    });
    changed();
}

/// The lobby goes to `m`.
fn to_title(ui: &MainWindow, m: &LoadMedia, r: Reference) {
    let Some((hosting, live)) = lobby(|l| {
        l.media = Some(m.clone());
        l.unopened = false;
        l.waiting = 0;
        (l.hosting(), l.live)
    }) else { return };
    if hosting {
        if live { lobby(|l| l.party.send(Command::Ready { gen: m.gen, ok: true })); }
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
    if let Some(Some(m)) = lobby(|l| l.media.clone().filter(|_| !l.live && !l.hosting())) { open(ui, &m, position().unwrap_or(m.start_pos_s)); }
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
                    party, code: String::new(), view: None, online: true, waiting: 0, media: None, unopened: false, refused: None, track: Track::default(), live: false, was: true,
                    looked: None, looking: false, later: false, act_at: None, act_due: false,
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
            sh.set_party_on(false);
            sh.set_party_rows(ModelRc::default());
            return;
        };
        let rows: Vec<_> = l.view.iter().flat_map(|v| v.members.iter().map(move |m| PartyMember {
            id: m.id.to_string().into(),
            name: m.name.as_str().into(),
            me: m.id == v.me,
            host: m.id == v.host,
            control: m.id == v.host || m.can_control,
        })).collect();
        sh.set_party_on(true);
        sh.set_party_code(l.code.as_str().into());
        sh.set_party_count(i32::try_from(rows.len()).unwrap_or(0).max(1));
        sh.set_party_host(l.hosting());
        sh.set_party_warn(!l.online || l.unopened || l.refused.is_some());
        sh.set_party_status(status(l).into());
        sh.set_party_return(!l.hosting() && !l.live && l.media.is_some());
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
        assert!(t.host(&here(106.9, at(t0, 8.9))).is_none());
        assert!(t.host(&here(107.0, at(t0, 9.0))).is_some(), "beş saniyede bir");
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
        assert_eq!(t.member(&here(101.5, at(t0, 2.0)), 2_000), Fix { speed: Some(1.03), ..Fix::default() });
        assert_eq!(t.member(&here(102.6, at(t0, 3.0)), 3_000), Fix::default(), "hız zaten değişti");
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
    fn party_member_stands_where_the_lobby_paused() {
        let t0 = Instant::now();
        let mut t = Track { reference: Some(Reference { playing: false, ..playing(60.0, t0) }), factor: Some(0.97), ..Track::default() };
        let f = t.member(&here(60.2, at(t0, 1.0)), 1_000);
        assert_eq!(f, Fix { pause: Some(true), speed: Some(1.0), seek: None });
        let f = t.member(&Here { paused: true, ..here(61.0, at(t0, 2.0)) }, 2_000);
        assert_eq!(f, Fix { seek: Some(60.0), ..Fix::default() });
        t.factor = Some(1.03);
        t.reference = Some(Reference { rate: 1.5, ..playing(60.0, t0) });
        assert_eq!((t.free(), t.free()), (Some(1.5), None), "kendi hızına döner");
    }

    #[test]
    fn party_name_falls_back_to_the_profile() {
        assert_eq!(own_name(" ", "Ada"), "Ada");
        assert_eq!(own_name("Deniz", "Ada"), "Deniz");
        assert_eq!(own_name("", ""), "Misafir");
    }
}
