//! The lobby as one member sees it, the host included.

use std::time::{Duration, Instant};

use crate::proto::{Msg, Refusal, ReadyStatus};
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
    Report { gen: u64, status: ReadyStatus, buffered_ms: u64, landed_pos: Option<f64> },
    /// The user pressed something.
    Act { playing: bool, pos_s: f64, rate: f64 },
    /// A UI action sampled before the actor dequeues it.
    ActFor { gen: u64, playing: bool, pos_s: f64, rate: f64 },
    /// Host: where the player is.
    Beat { playing: bool, pos_s: f64, rate: f64 },
    /// Like Beat, carrying the mpv sample time across both thread queues.
    BeatAt { gen: u64, playing: bool, pos_s: f64, rate: f64, sampled: Instant },
    SetControl(PeerId, bool),
    Kick(PeerId),
    SubtitleSync { media_gen: u64, source_hint: String, lang: String, translated: bool, delay_ms: i32 },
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
    /// Local actions are already filtered by peer id. A legacy manual
    /// decision may have no actor, whereas automatic updates are silent.
    State { reference: Reference, actor: Option<String>, automatic: bool },
    /// The last own action was not allowed.
    Denied(Reference),
    Waiting(usize),
    /// The line to the host broke (`false`) or is back.
    Online(bool),
    SubtitleSync { media_gen: u64, source_hint: String, lang: String, translated: bool, delay_ms: i32 },
    Chat { from: String, mine: bool, text: String },
    Closed(Why),
}

/// How far the host's clock is ahead of this one, from the quickest answer.
#[derive(Debug, Clone, Copy)]
struct ScheduledStart {
    gen: u64,
    state: SyncState,
}

#[derive(Debug, Default, Clone)]
struct Clock {
    ahead_ms: i64,
    samples: std::collections::VecDeque<(u64, i64)>,
}

fn signed(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

impl Clock {
    /// NTP offset, excluding the time spent in the host's queues. Keep the
    /// median of the low-delay cluster, not a single lucky packet forever.
    fn pong(&mut self, t0: u64, t1: u64, t2: u64, t3: u64) -> bool {
        let Some(rtt) = t3.checked_sub(t0).and_then(|d| d.checked_sub(t2.checked_sub(t1)?)) else { return false };
        if rtt > 10_000 {
            return false;
        }
        let offset = ((i128::from(t1) - i128::from(t0)) + (i128::from(t2) - i128::from(t3))) / 2;
        let Ok(offset) = i64::try_from(offset) else { return false };
        let first = self.samples.is_empty();
        if self.samples.len() == 12 {
            self.samples.pop_front();
        }
        self.samples.push_back((rtt, offset));
        let min = self.samples.iter().map(|p| p.0).min().unwrap_or(rtt);
        let mut group: Vec<_> = self.samples.iter().filter(|p| p.0 <= min + (min / 3).max(5)).map(|p| p.1).collect();
        group.sort_unstable();
        let mid = group.len() / 2;
        self.ahead_ms = if group.len() % 2 == 0 { group[mid - 1].midpoint(group[mid]) } else { group[mid] };
        first
    }

    fn host(&self, mine: u64) -> u64 {
        u64::try_from(signed(mine).saturating_add(self.ahead_ms)).unwrap_or(0)
    }

    fn mine(&self, host: u64) -> i64 {
        signed(host).saturating_sub(self.ahead_ms)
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
    scheduled: Option<ScheduledStart>,
    pub host_capabilities: u32,
}

impl Seat {
    pub fn new(me: PeerId, epoch: Instant) -> Self {
        let state = SyncState { seq: 0, playing: false, pos_s: 0.0, sent_at_ms: 0, rate: 1.0, beat: false };
        Self { view: View { me, host: me, members: Vec::new() }, room_id: String::new(), media: None, state, clock: Clock::default(), epoch, pending: 0, scheduled: None, host_capabilities: 0 }
    }

    pub fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// A moment of [`Self::now`].
    pub fn instant(&self, ms: u64) -> Instant {
        self.epoch + Duration::from_millis(ms)
    }

    pub fn epoch(&self) -> Instant {
        self.epoch
    }

    fn local(&self, host_ms: u64) -> Instant {
        let mine = self.clock.mine(host_ms);
        let ms = Duration::from_millis(mine.unsigned_abs());
        if mine < 0 { self.epoch.checked_sub(ms) } else { self.epoch.checked_add(ms) }.unwrap_or(self.epoch)
    }

    pub fn due(&self) -> Option<Instant> {
        self.scheduled.map(|s| self.local(s.state.sent_at_ms))
    }

    pub fn start_due(&mut self, now: Instant) -> Vec<Event> {
        if self.due().is_none_or(|at| at > now) {
            return Vec::new();
        }
        let Some(s) = self.scheduled.take() else { return Vec::new() };
        if self.media.as_ref().is_none_or(|m| m.gen != s.gen) || s.state.seq <= self.state.seq {
            return Vec::new();
        }
        self.state = s.state;
        if self.pending > 0 { return Vec::new(); }
        vec![self.automatic_state()]
    }

    fn automatic_state(&self) -> Event {
        Event::State { reference: self.reference(), actor: None, automatic: true }
    }

    fn reference(&self) -> Reference {
        let at = self.local(self.state.sent_at_ms);
        // A scheduled state is published only once this local instant arrives.
        Reference { playing: self.state.playing, pos_s: self.state.pos_s, rate: self.state.rate, at }
    }

    /// Reconnecting may advance the room but must never rewind it.
    pub fn accepts_snapshot(&self, room: &str, media: Option<&LoadMedia>, state: &SyncState) -> bool {
        if self.room_id != room || state.seq < self.state.seq { return false; }
        match (&self.media, media) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(old), Some(new)) => new.gen > old.gen || (new.gen == old.gen && old.same(new)),
        }
    }

    pub fn disconnected(&mut self) {
        self.scheduled = None;
        self.pending = 0;
    }

    /// The state on this computer's own clock, for holding the lobby from here.
    pub fn take_over(&mut self) -> SyncState {
        if let Some(start) = self.scheduled.take() {
            self.state = start.state;
        }
        self.state.sent_at_ms = u64::try_from(self.clock.mine(self.state.sent_at_ms)).unwrap_or(0);
        self.clock = Clock::default();
        self.pending = 0;
        self.state
    }

    /// What to send for a command.
    pub fn message(&mut self, c: Command) -> Msg {
        let now = self.clock.host(self.now());
        let media_gen = self.media.as_ref().map(|m| m.gen);
        let state = |playing, pos_s, rate, seq, beat, sent_at_ms, media_gen| Msg::SyncState {
            state: SyncState { seq, playing, pos_s, sent_at_ms, rate, beat }, by: None, media_gen, actor: None };
        match c {
            Command::Load(media) => Msg::LoadMedia { media: media.clean(), state: self.state },
            Command::Ready { gen, ok } => Msg::Ready { media_gen: gen, buffered: ok, status: None, buffered_ms: 0, landed_pos: None },
            Command::Report { gen, status, buffered_ms, landed_pos } => Msg::Ready {
                media_gen: gen, buffered: status == ReadyStatus::Ready, status: Some(status), buffered_ms, landed_pos },
            Command::ActFor { gen, playing, pos_s, rate } => {
                if Some(gen) == media_gen { self.pending = self.pending.saturating_add(1); }
                state(playing, pos_s, rate, 0, false, now, Some(gen))
            }
            Command::Act { playing, pos_s, rate } => {
                self.pending = self.pending.saturating_add(1);
                state(playing, pos_s, rate, 0, false, now, media_gen)
            }
            Command::Beat { playing, pos_s, rate } => state(playing, pos_s, rate, self.state.seq, true, now, media_gen),
            Command::BeatAt { gen, playing, pos_s, rate, sampled } => {
                let ms = u64::try_from(sampled.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX);
                state(playing,pos_s,rate,self.state.seq,true,self.clock.host(ms).min(now),Some(gen))
            }
            Command::SetControl(peer_id, can_control) => Msg::SetControl { peer_id, can_control },
            Command::Kick(peer_id) => Msg::Kick { peer_id },
            Command::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms } =>
                Msg::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms },
            Command::Chat(text) => Msg::Chat { from: None, text },
            Command::Leave => Msg::Leave,
        }
    }

    pub fn on(&mut self, msg: Msg) -> Vec<Event> {
        self.received(msg,self.now())
    }

    pub fn received(&mut self, msg: Msg, received_ms: u64) -> Vec<Event> {
        match msg {
            Msg::Welcome { room_id, host, members, state, media, now_ms, capabilities } => {
                self.host_capabilities = capabilities;
                self.scheduled = None;
                self.clock = Clock { ahead_ms: if host == self.view.me { 0 } else { signed(now_ms) - signed(received_ms) }, ..Clock::default() };
                let mut state = state;
                if capabilities & crate::proto::SCHEDULED != 0 && state.playing && state.sent_at_ms > now_ms
                    && state.sent_at_ms <= now_ms.saturating_add(10_000) && state.seq > 0 {
                    if let Some(m) = &media {
                        self.scheduled = Some(ScheduledStart { gen:m.gen, state });
                        state.playing = false;
                        state.seq -= 1;
                    }
                }
                (self.room_id, self.state, self.pending) = (room_id, state, 0);
                self.view = View { host, members, ..self.view };
                let mut out = vec![Event::Room(self.view.clone())];
                // Back after a broken line: the title is open already.
                let known = matches!((&self.media, &media), (Some(a), Some(b)) if a.gen == b.gen && a.same(b));
                self.media = media;
                match &self.media {
                    Some(m) if !known => out.push(Event::Load(m.clone(), self.reference())),
                    Some(_) => out.push(self.automatic_state()),
                    None => {}
                }
                out
            }
            Msg::Members { host, members } => {
                self.view = View { host, members, ..self.view };
                vec![Event::Room(self.view.clone())]
            }
            Msg::Prepare { .. } | Msg::StartAt { .. } if self.host_capabilities & crate::proto::SCHEDULED == 0 => Vec::new(),
            Msg::LoadMedia { media, state } | Msg::Prepare { media, state } => {
                if self.media.as_ref().is_some_and(|m| m.gen >= media.gen || state.seq <= self.state.seq) {
                    return Vec::new();
                }
                self.scheduled = None;
                (self.state, self.pending, self.media) = (state, 0, Some(media.clone()));
                vec![Event::Load(media, self.reference())]
            }
            Msg::StartAt { media_gen, seq, host_start_ms, pos, rate } => {
                if self.media.as_ref().is_some_and(|m| m.gen == media_gen) && seq > self.state.seq
                    && self.scheduled.is_none_or(|s| seq > s.state.seq)
                    && host_start_ms <= self.clock.host(received_ms).saturating_add(10_000) {
                    let state = SyncState { seq, playing:true, pos_s:pos, sent_at_ms:host_start_ms, rate, beat:false };
                    self.scheduled = Some(ScheduledStart { gen:media_gen,state });
                }
                Vec::new()
            }
            Msg::SyncState { state, by, media_gen, actor } => {
                let current = self.media.as_ref().map(|m| m.gen);
                let legacy = self.host_capabilities & crate::proto::SCHEDULED == 0;
                if (media_gen != current && !(legacy && media_gen.is_none()))
                    || state.seq < self.state.seq
                    || (state.seq == self.state.seq && (!state.beat || state.sent_at_ms < self.state.sent_at_ms))
                    || self.scheduled.is_some_and(|s| state.seq < s.state.seq ||
                        (state.seq == s.state.seq && (!state.beat || state.sent_at_ms < s.state.sent_at_ms))) {
                    return Vec::new();
                }
                self.scheduled = None;
                let own = by == Some(self.view.me);
                self.state = state;
                if (own || (legacy && by.is_none())) && !state.beat {
                    self.pending = self.pending.saturating_sub(1);
                }
                // While an own action is under way, what arrives is older.
                if own || self.pending > 0 { return Vec::new(); }
                if state.beat { return vec![self.automatic_state()]; }
                let actor = match by {
                    Some(sender) => self.view.members.iter().find(|m| m.id == sender)
                        .map(|m| crate::clean_name(&m.name)).or(actor),
                    None => actor,
                };
                vec![Event::State { reference: self.reference(), actor, automatic: false }]
            }
            Msg::Denied { state } => {
                if self.pending == 0 || state.seq < self.state.seq { return Vec::new(); }
                self.pending -= 1;
                if self.pending > 0 { return Vec::new(); }
                if self.scheduled.is_some_and(|s| state.seq <= s.state.seq) { self.pending = 0; return Vec::new(); }
                self.scheduled = None;
                (self.state, self.pending) = (state, 0);
                vec![Event::Denied(self.reference())]
            }
            Msg::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms }
                if !self.view.hosting() && self.host_capabilities & crate::proto::CAP_SUBTITLE_SYNC != 0
                    && self.media.as_ref().is_some_and(|m| m.gen == media_gen)
                    && crate::proto::valid_subtitle(&source_hint, &lang, delay_ms) =>
                vec![Event::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms }],
            Msg::Waiting { media_gen, left } if self.media.as_ref().is_some_and(|m| m.gen == media_gen) => vec![Event::Waiting(left)],
            Msg::Pong { t0_ms, server_ms, sent_ms } => {
                let first = self.clock.pong(t0_ms,server_ms,sent_ms.unwrap_or(server_ms),received_ms);
                if first && self.media.is_some() && self.pending == 0 && self.scheduled.is_none() {
                    vec![self.automatic_state()]
                } else { Vec::new() }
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
        c.pong(1_000, 501_050, 501_080, 1_130);
        assert_eq!(c.ahead_ms, 500_000);
        c.pong(2_000, 502_900, 502_900, 3_000);
        assert_eq!(c.ahead_ms, 500_000, "a slow answer says little");
        c.pong(4_000, 504_030, 504_030, 4_020);
        assert_eq!((c.ahead_ms, c.host(5_000), c.mine(505_020)), (500_020, 505_020, 5_000));
    }

    #[test]
    fn low_rtt_median_and_window_expiry() {
        let mut c = Clock::default();
        assert!(c.pong(0, 104, 124, 28));
        assert!(!c.pong(50, 200, 210, 68));
        c.pong(100, 206, 226, 128);
        assert_eq!(c.ahead_ms, 102);
        for _ in 0..12 {
            c.pong(200, 505, 505, 210);
        }
        assert_eq!((c.samples.len(), c.ahead_ms), (12, 300));
        c.pong(10, 100, 150, 11);
        assert_eq!(c.ahead_ms, 300);
    }

    fn prepared(epoch: Instant) -> Seat {
        let mut s = Seat::new(ME, epoch);
        let media = crate::LoadMedia { gen: 2, identity: Default::default(), title: "A".into(), season: None, episode: None, source: None, start_pos_s: 10. };
        s.host_capabilities = crate::proto::SCHEDULED;
        s.on(Msg::Prepare { media, state: state(3, false, false) });
        s
    }

    #[test]
    fn legacy_welcome_does_not_enable_future_starts() {
        let mut s = prepared(Instant::now());
        let welcome = Msg::Welcome { room_id: "r".into(), host: OTHER, members: Vec::new(), media: s.media.clone(), now_ms: 12, state: state(3, false, false), capabilities: 0 };
        s.on(welcome);
        s.on(Msg::StartAt { media_gen: 2, seq: 4, host_start_ms: 300, pos: 1., rate: 1. });
        assert!(s.due().is_none());
        let msg = Msg::SyncState { state: state(4, true, false), by: None, media_gen: None, actor: None };
        assert!(matches!(s.on(msg).as_slice(),[Event::State { reference: r, actor: None, .. }] if r.playing));
    }

    #[test]
    fn start_at_runs_once_on_the_corrected_clock() {
        let epoch = Instant::now();
        let mut s = prepared(epoch);
        let start = |media_gen, seq| Msg::StartAt { media_gen, seq, host_start_ms: 600, pos: 10., rate: 1.5 };
        s.on(start(1, 4));
        s.on(start(2, 3));
        assert!(s.due().is_none());
        s.on(start(2, 4));
        assert_eq!(s.due(), Some(epoch + Duration::from_millis(600)));
        s.received(Msg::Pong { t0_ms: 0, server_ms: 110, sent_ms: Some(120) }, 30);
        let at = epoch + Duration::from_millis(500);
        assert_eq!(s.due(), Some(at));
        assert!(s.start_due(at - Duration::from_millis(1)).is_empty());
        assert!(matches!(s.start_due(at).as_slice(),[Event::State { reference: r, actor: None, automatic: true }] if r.at==at && r.playing && r.rate==1.5));
        s.on(start(2, 4));
        assert!(s.start_due(at).is_empty());
        assert!(s.on(Msg::SyncState { state: state(9, false, false), by: None, media_gen: Some(1), actor: None }).is_empty());
        assert!(s.state.playing);
    }

    #[test]
    fn a_redial_must_not_rewind_the_room_or_media_generation() {
        let mut s = prepared(Instant::now());
        s.room_id = "current".into();
        let mut m = s.media.clone().unwrap();
        m.identity.title = "Dizi".into();
        s.media = Some(m.clone());
        assert!(s.accepts_snapshot("current", Some(&m), &state(3, false, false)));
        assert!(!s.accepts_snapshot("other", Some(&m), &state(9, true, false)));
        assert!(!s.accepts_snapshot("current", None, &state(9, true, false)));
        assert!(!s.accepts_snapshot("current", Some(&m), &state(2, true, false)));
        m.gen -= 1;
        assert!(!s.accepts_snapshot("current", Some(&m), &state(9, true, false)));
    }

    #[test]
    fn reconnect_and_stale_state_cannot_fire_an_old_start() {
        let epoch = Instant::now();
        let mut s = prepared(epoch);
        let say = |gen, seq, beat, at| Msg::SyncState {
            state: SyncState { sent_at_ms: at, ..state(seq, true, beat) }, by: None, media_gen: gen, actor: None };
        s.on(Msg::StartAt { media_gen: 2, seq: 4, host_start_ms: 500, pos: 10., rate: 1. });
        for msg in [say(None, 8, false, 2), say(Some(1), 8, false, 2), say(Some(2), 4, true, 10)] {
            assert!(s.on(msg).is_empty());
            assert!(s.due().is_some());
        }
        s.disconnected();
        assert!(s.start_due(epoch + Duration::from_secs(1)).is_empty());
        assert_eq!(s.on(say(Some(2), 5, false, 1200)).len(), 1);
        assert!(s.on(say(Some(2), 5, false, 1300)).is_empty());
        assert!(s.on(say(Some(2), 5, true, 1000)).is_empty());
        let mut next = s.media.clone().unwrap();
        next.gen += 1;
        assert!(s.on(Msg::Prepare { media: next, state: state(3, false, false) }).is_empty());
        assert_eq!(s.state.seq, 5);
    }

    #[test]
    fn a_scheduled_start_does_not_overwrite_a_local_pause_in_flight() {
        let epoch = Instant::now();
        let mut s = prepared(epoch);
        s.on(Msg::StartAt { media_gen: 2, seq: 4, host_start_ms: 500, pos: 10., rate: 1. });
        s.message(Command::ActFor { gen: 2, playing: false, pos_s: 10., rate: 1. });
        assert!(s.start_due(epoch + Duration::from_secs(1)).is_empty());
        assert_eq!(s.pending, 1);
        assert!(s.on(Msg::SyncState { state: state(5, false, false), by: Some(ME), media_gen: Some(2), actor: None }).is_empty());
        assert_eq!(s.pending, 0);
        assert!(!s.state.playing);
    }

    #[test]
    fn old_actions_and_denials_do_not_block_the_next_decision() {
        let mut s = prepared(Instant::now());
        s.message(Command::ActFor { gen: 1, playing: true, pos_s: 1., rate: 1. });
        assert_eq!(s.pending, 0);
        for _ in 0..2 { s.message(Command::ActFor { gen: 2, playing: false, pos_s: 1., rate: 1. }); }
        assert!(s.on(Msg::Denied { state: state(3, false, false) }).is_empty());
        assert_eq!(s.on(Msg::Denied { state: state(3, false, false) }).len(), 1);
        assert!(s.on(Msg::Denied { state: state(3, false, false) }).is_empty());
    }

    #[test]
    fn legacy_by_identifies_one_of_several_controllers() {
        let mut s = prepared(Instant::now());
        s.view.members = vec![crate::Member { id: OTHER, name: "Ada".into(), can_control: true },
            crate::Member { id: ME, name: "Ece".into(), can_control: true }];
        let events = s.on(Msg::SyncState { state: state(4, true, false), by: Some(OTHER), media_gen: Some(2), actor: None });
        assert!(matches!(events.as_slice(), [Event::State { actor: Some(name), .. }] if name == "Ada"));
    }

    #[test]
    fn first_pong_rebases_running_reference_and_beat_uses_sample_time() {
        let epoch = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
        let mut s = prepared(epoch);
        s.state = state(4, true, false);
        let pong = Msg::Pong { t0_ms: 10, server_ms: 120, sent_ms: Some(150) };
        assert!(matches!(s.received(pong.clone(),60).as_slice(),[Event::State { reference: r, actor: None, automatic: true }] if r.at==epoch-Duration::from_millis(100)));
        assert!(s.received(pong, 60).is_empty());
        let msg = s.message(Command::BeatAt { gen: 2, playing: true, pos_s: 4., rate: 1., sampled: epoch + Duration::from_millis(500) });
        assert!(matches!(msg,Msg::SyncState{state,media_gen:Some(2),..} if state.sent_at_ms==600 && state.beat));
    }

    #[test]
    fn an_own_action_is_not_undone_by_what_was_under_way() {
        let mut s = Seat::new(ME, Instant::now());
        s.message(Command::Act { playing: false, pos_s: 10.0, rate: 1.0 });
        s.message(Command::Act { playing: true, pos_s: 10.0, rate: 1.0 });
        let say = |st, by| Msg::SyncState { state: st, by: Some(by), media_gen: None, actor: None };
        assert_eq!(s.on(say(state(1, true, true), OTHER)), []);
        assert_eq!(s.on(say(state(2, false, false), ME)), [], "the pause comes back after play was pressed");
        assert_eq!(s.on(say(state(2, false, true), OTHER)), []);
        assert_eq!(s.on(say(state(3, true, false), ME)), []);
        assert!(matches!(s.on(say(state(4, false, false), OTHER)).as_slice(), [Event::State { reference: r, actor: None, automatic: false }] if !r.playing));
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
        let Event::State { reference: r, .. } = s.on(Msg::SyncState { state: sent, by: Some(OTHER), media_gen: None, actor: None }).remove(0) else { panic!() };
        assert!((r.pos_at(epoch + Duration::from_secs(5)) - 12.0).abs() < 1e-3, "{r:?}");
        assert_eq!(s.take_over().sent_at_ms, 3_000);
    }
}
