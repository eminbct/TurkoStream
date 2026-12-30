//! The lobby as one member sees it, the host included.

use std::time::{Duration, Instant};

use crate::proto::{Msg, Refusal};
use crate::{LoadMedia, Member, PeerId, SyncState};

/// Where the lobby's player is, on this computer's clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reference {
    pub playing: bool,
    pub pos_s: f64,
    pub rate: f64,
    pub at: Instant,
}

impl Reference {
    #[must_use]
    pub fn pos_at(&self, now: Instant) -> f64 {
        let run = now.saturating_duration_since(self.at).as_secs_f64();
        if self.playing { run.mul_add(self.rate, self.pos_s) } else { self.pos_s }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub me: PeerId,
    pub host: PeerId,
    pub members: Vec<Member>,
}

impl View {
    #[must_use]
    pub fn hosting(&self) -> bool {
        self.me == self.host
    }

    #[must_use]
    pub fn may_control(&self) -> bool {
        self.hosting() || self.members.iter().any(|m| m.id == self.me && m.can_control)
    }
}

/// What the application asks of the lobby.
#[allow(clippy::large_enum_variant)] // rare, moved once
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Host: this plays now. A new title brings everyone along.
    Load(LoadMedia),
    /// The title with this number has its first picture here, or cannot be opened.
    Ready { gen: u64, ok: bool },
    /// The user pressed something.
    Act { playing: bool, pos_s: f64, rate: f64 },
    /// Host: where the player is.
    Beat { playing: bool, pos_s: f64, rate: f64 },
    SetControl(PeerId, bool),
    Kick(PeerId),
    Chat(String),
    Leave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Left,
    HostLeft,
    Kicked,
    Full,
    WrongCode,
    Lost,
}

#[allow(clippy::large_enum_variant)] // rare, moved once
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// This computer holds the lobby now; the code that leads to it.
    Code(String),
    Room(View),
    /// Everyone goes to this title. The reference that comes with it says where.
    Load(LoadMedia, Reference),
    State(Reference),
    /// The last own action was not allowed.
    Denied(Reference),
    Waiting(usize),
    /// The line to the host broke (`false`) or is back.
    Online(bool),
    Chat { from: String, mine: bool, text: String },
    Closed(Why),
}

/// How far the host's clock is ahead of this one, from the quickest answer.
#[derive(Debug, Default, Clone, Copy)]
struct Clock {
    ahead_ms: i64,
    rtt_ms: Option<u64>,
}

fn signed(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

impl Clock {
    fn pong(&mut self, t0: u64, server: u64, now: u64) {
        let rtt = now.saturating_sub(t0);
        // A little worse with every answer, so that an old one does not count
        // for ever: clocks run apart.
        let limit = self.rtt_ms.map_or(u64::MAX, |r| r + 1 + r / 8);
        if rtt <= limit {
            *self = Self { ahead_ms: signed(server) - signed(t0 + rtt / 2), rtt_ms: Some(rtt) };
        } else {
            self.rtt_ms = Some(limit);
        }
    }

    fn host(&self, mine: u64) -> u64 {
        u64::try_from(signed(mine) + self.ahead_ms).unwrap_or(0)
    }

    fn mine(&self, host: u64) -> i64 {
        signed(host) - self.ahead_ms
    }
}

pub(crate) struct Seat {
    pub view: View,
    pub room_id: String,
    pub media: Option<LoadMedia>,
    state: SyncState,
    clock: Clock,
    /// This computer's zero.
    epoch: Instant,
    /// Own actions the host has not answered yet.
    pending: u32,
}

impl Seat {
    pub fn new(me: PeerId, epoch: Instant) -> Self {
        let state = SyncState { seq: 0, playing: false, pos_s: 0.0, sent_at_ms: 0, rate: 1.0, beat: false };
        Self { view: View { me, host: me, members: Vec::new() }, room_id: String::new(), media: None, state, clock: Clock::default(), epoch, pending: 0 }
    }

    pub fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// A moment of [`Self::now`].
    pub fn instant(&self, ms: u64) -> Instant {
        self.epoch + Duration::from_millis(ms)
    }

    fn reference(&self) -> Reference {
        let mine = self.clock.mine(self.state.sent_at_ms);
        let ms = Duration::from_millis(mine.unsigned_abs());
        let at = if mine < 0 { self.epoch.checked_sub(ms) } else { self.epoch.checked_add(ms) }.unwrap_or(self.epoch);
        // From the future by a wrong clock: count from now.
        Reference { playing: self.state.playing, pos_s: self.state.pos_s, rate: self.state.rate, at: at.min(Instant::now()) }
    }

    /// The state on this computer's own clock, for holding the lobby from here.
    pub fn take_over(&mut self) -> SyncState {
        self.state.sent_at_ms = u64::try_from(self.clock.mine(self.state.sent_at_ms)).unwrap_or(0);
        self.clock = Clock::default();
        self.pending = 0;
        self.state
    }

    /// What to send for a command.
    pub fn message(&mut self, c: Command) -> Msg {
        let now = self.clock.host(self.now());
        let state = |playing, pos_s, rate, seq, beat| Msg::SyncState { state: SyncState { seq, playing, pos_s, sent_at_ms: now, rate, beat }, by: None };
        match c {
            Command::Load(media) => Msg::LoadMedia { media, state: self.state },
            Command::Ready { gen, ok } => Msg::Ready { media_gen: gen, buffered: ok },
            Command::Act { playing, pos_s, rate } => {
                self.pending += 1;
                state(playing, pos_s, rate, 0, false)
            }
            Command::Beat { playing, pos_s, rate } => state(playing, pos_s, rate, self.state.seq, true),
            Command::SetControl(peer_id, can_control) => Msg::SetControl { peer_id, can_control },
            Command::Kick(peer_id) => Msg::Kick { peer_id },
            Command::Chat(text) => Msg::Chat { from: None, text },
            Command::Leave => Msg::Leave,
        }
    }

    pub fn on(&mut self, msg: Msg) -> Vec<Event> {
        match msg {
            Msg::Welcome { room_id, host, members, state, media, now_ms } => {
                self.clock = Clock { ahead_ms: signed(now_ms) - signed(self.now()), rtt_ms: None };
                (self.room_id, self.state, self.pending) = (room_id, state, 0);
                self.view = View { host, members, ..self.view };
                let mut out = vec![Event::Room(self.view.clone())];
                // Back after a broken line: the title is open already.
                let known = matches!((&self.media, &media), (Some(a), Some(b)) if a.gen == b.gen && a.same(b));
                self.media = media;
                match &self.media {
                    Some(m) if !known => out.push(Event::Load(m.clone(), self.reference())),
                    Some(_) => out.push(Event::State(self.reference())),
                    None => {}
                }
                out
            }
            Msg::Members { host, members } => {
                self.view = View { host, members, ..self.view };
                vec![Event::Room(self.view.clone())]
            }
            Msg::LoadMedia { media, state } => {
                (self.state, self.pending, self.media) = (state, 0, Some(media.clone()));
                vec![Event::Load(media, self.reference())]
            }
            Msg::SyncState { state, by } => {
                let own = by == Some(self.view.me);
                self.state = state;
                if own && !state.beat {
                    self.pending = self.pending.saturating_sub(1);
                }
                // While an own action is under way, what arrives is older.
                if own || self.pending > 0 { Vec::new() } else { vec![Event::State(self.reference())] }
            }
            Msg::Denied { state } => {
                (self.state, self.pending) = (state, 0);
                vec![Event::Denied(self.reference())]
            }
            Msg::Waiting { media_gen, left } if self.media.as_ref().is_some_and(|m| m.gen == media_gen) => vec![Event::Waiting(left)],
            Msg::Pong { t0_ms, server_ms } => {
                let now = self.now();
                self.clock.pong(t0_ms, server_ms, now);
                Vec::new()
            }
            Msg::Chat { from: Some(from), text } => {
                let name = self.view.members.iter().find(|m| m.id == from).map(|m| m.name.clone()).unwrap_or_default();
                vec![Event::Chat { from: name, mine: from == self.view.me, text }]
            }
            Msg::Refused { why } => vec![Event::Closed(match why {
                Refusal::Secret => Why::WrongCode,
                Refusal::Full => Why::Full,
                Refusal::Kicked => Why::Kicked,
            })],
            Msg::Closed => vec![Event::Closed(Why::HostLeft)],
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Clock, Command, Event, Msg, PeerId, Seat, SyncState};

    const ME: PeerId = PeerId([1; 32]);
    const OTHER: PeerId = PeerId([2; 32]);

    fn state(seq: u64, playing: bool, beat: bool) -> SyncState {
        SyncState { seq, playing, pos_s: 10.0, sent_at_ms: 0, rate: 1.0, beat }
    }

    #[test]
    fn the_quickest_answer_sets_the_clock() {
        let mut c = Clock::default();
        c.pong(1_000, 501_050, 1_100);
        assert_eq!(c.ahead_ms, 500_000);
        c.pong(2_000, 502_900, 3_000);
        assert_eq!(c.ahead_ms, 500_000, "a slow answer says little");
        c.pong(4_000, 504_030, 4_020);
        assert_eq!((c.ahead_ms, c.host(5_000), c.mine(505_020)), (500_020, 505_020, 5_000));
    }

    #[test]
    fn an_own_action_is_not_undone_by_what_was_under_way() {
        let mut s = Seat::new(ME, Instant::now());
        s.message(Command::Act { playing: false, pos_s: 10.0, rate: 1.0 });
        s.message(Command::Act { playing: true, pos_s: 10.0, rate: 1.0 });
        let say = |st, by| Msg::SyncState { state: st, by: Some(by) };
        assert_eq!(s.on(say(state(1, true, true), OTHER)), []);
        assert_eq!(s.on(say(state(2, false, false), ME)), [], "the pause comes back after play was pressed");
        assert_eq!(s.on(say(state(2, false, true), OTHER)), []);
        assert_eq!(s.on(say(state(3, true, false), ME)), []);
        assert!(matches!(s.on(say(state(4, false, false), OTHER)).as_slice(), [Event::State(r)] if !r.playing));
        s.message(Command::Act { playing: true, pos_s: 10.0, rate: 1.0 });
        assert!(matches!(s.on(Msg::Denied { state: state(4, false, false) }).as_slice(), [Event::Denied(r)] if !r.playing));
        assert_eq!(s.on(say(state(5, true, false), OTHER)).len(), 1);
    }

    #[test]
    fn the_reference_runs_on_this_clock() {
        let epoch = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        let mut s = Seat::new(ME, epoch);
        // The host's clock reads a hour more.
        s.clock.ahead_ms = 3_600_000;
        let sent = SyncState { sent_at_ms: 3_603_000, ..state(1, true, false) };
        let Event::State(r) = s.on(Msg::SyncState { state: sent, by: Some(OTHER) }).remove(0) else { panic!() };
        assert!((r.pos_at(epoch + Duration::from_secs(5)) - 12.0).abs() < 1e-3, "{r:?}");
        assert_eq!(s.take_over().sent_at_ms, 3_000);
    }
}
