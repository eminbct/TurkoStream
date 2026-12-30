//! The lobby as its host keeps it: who is in, who may decide, what plays.
//! Takes messages and answers with messages; knows no network and no clock.

use std::collections::{HashMap, HashSet};

use crate::proto::{Msg, Place, Refusal};
use crate::{LoadMedia, Member, PeerId, SyncState};

pub const MAX_MEMBERS: usize = 16;
/// How long a start waits for the slowest member once the host has a picture.
pub const GATE_MS: u64 = 10_000;
const CHAT_EVERY_MS: u64 = 1_000;
const CHAT_BURST: u64 = 5;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Out {
    To(PeerId, Msg),
    All(Msg),
    /// End this connection once it has what was sent before.
    Drop(PeerId),
    /// The host is done; the lobby went with it or on to someone else.
    Over,
}

/// The first picture of everyone, or enough of them.
#[derive(Debug)]
struct Gate {
    waiting: HashSet<PeerId>,
    until: Option<u64>,
}

#[derive(Debug)]
pub struct Room {
    id: String,
    host: PeerId,
    members: Vec<Member>,
    /// Kept when a member drops out and comes back.
    granted: HashSet<PeerId>,
    banned: HashSet<PeerId>,
    places: HashMap<PeerId, Place>,
    chat: HashMap<PeerId, u64>,
    media: Option<LoadMedia>,
    state: SyncState,
    gate: Option<Gate>,
}

impl Room {
    #[must_use]
    pub fn new(id: String, host: PeerId, name: &str) -> Self {
        let state = SyncState { seq: 0, playing: false, pos_s: 0.0, sent_at_ms: 0, rate: 1.0, beat: false };
        Self::adopt(id, vec![Member { id: host, name: name.to_owned(), can_control: true }], host, None, state)
    }

    /// Goes on with a lobby another member held. Everyone else has to come
    /// back in, and finds the rights they had.
    pub(crate) fn adopt(id: String, members: Vec<Member>, host: PeerId, media: Option<LoadMedia>, state: SyncState) -> Self {
        let granted = members.iter().filter(|m| m.can_control).map(|m| m.id).collect();
        let members = members.into_iter().filter(|m| m.id == host).collect();
        Self { id, host, members, granted, banned: HashSet::new(), places: HashMap::new(), chat: HashMap::new(), media, state, gate: None }
    }

    fn list(&self) -> Out {
        Out::All(Msg::Members { host: self.host, members: self.members.clone() })
    }

    pub(crate) fn welcome(&self, now: u64) -> Msg {
        Msg::Welcome { room_id: self.id.clone(), host: self.host, members: self.members.clone(), state: self.state, media: self.media.clone(), now_ms: now }
    }

    fn may(&self, who: PeerId) -> bool {
        who == self.host || self.granted.contains(&who)
    }

    /// Someone with the right secret wants in.
    pub(crate) fn join(&mut self, who: PeerId, name: String, now: u64) -> Result<Vec<Out>, Refusal> {
        if self.banned.contains(&who) {
            return Err(Refusal::Kicked);
        }
        self.members.retain(|m| m.id != who || who == self.host);
        if self.members.len() >= MAX_MEMBERS || who == self.host {
            return Err(Refusal::Full);
        }
        self.members.push(Member { id: who, name, can_control: self.may(who) });
        Ok(vec![Out::To(who, self.welcome(now)), self.list()])
    }

    /// The member left or the line broke.
    pub(crate) fn gone(&mut self, who: PeerId, now: u64) -> Vec<Out> {
        if who == self.host || !self.members.iter().any(|m| m.id == who) {
            return Vec::new();
        }
        self.members.retain(|m| m.id != who);
        self.places.remove(&who);
        let mut out = vec![self.list()];
        out.extend(self.passed(who, now));
        out
    }

    pub(crate) fn handle(&mut self, from: PeerId, msg: Msg, now: u64) -> Vec<Out> {
        if !self.members.iter().any(|m| m.id == from) {
            return Vec::new();
        }
        let hosting = from == self.host;
        match msg {
            Msg::Here { place } if place.id == from => {
                self.places.insert(from, place);
                Vec::new()
            }
            Msg::Ping { t0_ms } => vec![Out::To(from, Msg::Pong { t0_ms, server_ms: now })],
            Msg::Leave if hosting => self.leave(),
            Msg::Leave => {
                let mut out = self.gone(from, now);
                out.push(Out::Drop(from));
                out
            }
            Msg::Ready { media_gen, .. } if self.media.as_ref().is_some_and(|m| m.gen == media_gen) => self.passed(from, now),
            Msg::SyncState { state, .. } => self.decide(from, state, now),
            Msg::LoadMedia { media, .. } if hosting => self.load(media, now),
            Msg::Chat { text, .. } if !text.is_empty() && self.may_speak(from, now) => vec![Out::All(Msg::Chat { from: Some(from), text })],
            Msg::SetControl { peer_id, can_control } if hosting && peer_id != self.host => {
                let Some(m) = self.members.iter_mut().find(|m| m.id == peer_id) else { return Vec::new() };
                m.can_control = can_control;
                if can_control { self.granted.insert(peer_id) } else { self.granted.remove(&peer_id) };
                vec![self.list()]
            }
            Msg::Kick { peer_id } if hosting && peer_id != self.host => {
                self.banned.insert(peer_id);
                self.granted.remove(&peer_id);
                let mut out = vec![Out::To(peer_id, Msg::Refused { why: Refusal::Kicked }), Out::Drop(peer_id)];
                out.extend(self.gone(peer_id, now));
                out
            }
            _ => Vec::new(),
        }
    }

    /// The host goes: the first member who may decide takes over, and with
    /// none the lobby ends.
    fn leave(&mut self) -> Vec<Out> {
        let heir = self.members.iter().filter(|m| m.id != self.host && m.can_control).find_map(|m| self.places.get(&m.id));
        let last = heir.map_or(Msg::Closed, |p| Msg::TransferHost { peer_id: p.id, place: p.clone() });
        vec![Out::All(last), Out::Over]
    }

    fn load(&mut self, media: LoadMedia, now: u64) -> Vec<Out> {
        let gen = self.media.as_ref().map_or(0, |m| m.gen);
        if self.media.as_ref().is_some_and(|m| m.same(&media)) {
            // Another source of what everyone already has: for those to come.
            self.media = Some(LoadMedia { gen, ..media });
            return Vec::new();
        }
        let media = LoadMedia { gen: gen + 1, ..media };
        self.state = SyncState { seq: self.state.seq + 1, playing: false, pos_s: media.start_pos_s, sent_at_ms: now, rate: 1.0, beat: false };
        self.gate = Some(Gate { waiting: self.members.iter().map(|m| m.id).collect(), until: None });
        self.media = Some(media.clone());
        vec![Out::All(Msg::LoadMedia { media, state: self.state })]
    }

    /// `who` has a picture, or will not get one: the start does not wait for them.
    fn passed(&mut self, who: PeerId, now: u64) -> Vec<Out> {
        let Some(g) = &mut self.gate else { return Vec::new() };
        if !g.waiting.remove(&who) {
            return Vec::new();
        }
        if who == self.host {
            g.until = Some(now + GATE_MS);
        }
        if g.waiting.is_empty() {
            return self.open(now);
        }
        vec![Out::All(Msg::Waiting { media_gen: self.media.as_ref().map_or(0, |m| m.gen), left: g.waiting.len() })]
    }

    fn open(&mut self, now: u64) -> Vec<Out> {
        self.gate = None;
        self.state = SyncState { seq: self.state.seq + 1, playing: true, sent_at_ms: now, ..self.state };
        vec![Out::All(Msg::SyncState { state: self.state, by: None })]
    }

    /// When [`Self::tick`] wants to be called next.
    pub(crate) fn due(&self) -> Option<u64> {
        self.gate.as_ref()?.until
    }

    pub(crate) fn tick(&mut self, now: u64) -> Vec<Out> {
        if self.due().is_some_and(|t| t <= now) { self.open(now) } else { Vec::new() }
    }

    fn decide(&mut self, from: PeerId, s: SyncState, now: u64) -> Vec<Out> {
        if s.beat {
            // Older than the last decision: it tells of a place already left.
            if from == self.host && s.seq == self.state.seq && self.gate.is_none() {
                self.state = SyncState { sent_at_ms: s.sent_at_ms.min(now), ..s };
                return vec![Out::All(Msg::SyncState { state: self.state, by: Some(from) })];
            }
            return Vec::new();
        }
        if !self.may(from) {
            return vec![Out::To(from, Msg::Denied { state: self.state })];
        }
        if s.playing {
            self.gate = None;
        }
        self.state = SyncState { seq: self.state.seq + 1, sent_at_ms: s.sent_at_ms.clamp(now.saturating_sub(2_000), now), ..s };
        vec![Out::All(Msg::SyncState { state: self.state, by: Some(from) })]
    }

    fn may_speak(&mut self, who: PeerId, now: u64) -> bool {
        // The time up to which this member has used what they may say.
        let used = self.chat.entry(who).or_default();
        let next = (*used).max(now) + CHAT_EVERY_MS;
        let ok = next <= now + CHAT_EVERY_MS * CHAT_BURST;
        if ok {
            *used = next;
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::{Msg, Out, Place, Refusal, Room, GATE_MS, MAX_MEMBERS};
    use crate::{LoadMedia, PeerId, SyncState};
    use turkostream_sources::MediaIdentity;

    const HOST: PeerId = PeerId([1; 32]);
    const ANA: PeerId = PeerId([2; 32]);
    const BO: PeerId = PeerId([3; 32]);

    fn room() -> Room {
        let mut r = Room::new("oda".into(), HOST, "Lider");
        r.join(ANA, "Ana".into(), 0).unwrap();
        r.join(BO, "Bo".into(), 0).unwrap();
        r
    }

    fn episode(e: u32) -> LoadMedia {
        LoadMedia { gen: 0, identity: MediaIdentity { title: "Dizi".into(), series: true, ..MediaIdentity::default() }, title: "Dizi".into(), season: Some(1), episode: Some(e), source: None, start_pos_s: 30.0 }
    }

    fn act(playing: bool, pos_s: f64) -> Msg {
        Msg::SyncState { state: SyncState { seq: 0, playing, pos_s, sent_at_ms: 0, rate: 1.0, beat: false }, by: None }
    }

    fn load(r: &mut Room, e: u32, now: u64) -> u64 {
        let out = r.handle(HOST, Msg::LoadMedia { media: episode(e), state: r.state }, now);
        let [Out::All(Msg::LoadMedia { media, state })] = out.as_slice() else { panic!("{out:?}") };
        assert!(!state.playing);
        media.gen
    }

    #[test]
    fn only_those_allowed_decide() {
        let mut r = room();
        let before = r.state;
        for m in [act(true, 50.0), act(false, 0.0)] {
            assert_eq!(r.handle(ANA, m, 10), [Out::To(ANA, Msg::Denied { state: before })]);
        }
        assert_eq!(r.state, before);
        // Neither can a member give themselves the right, or speak for the host.
        for m in [Msg::SetControl { peer_id: ANA, can_control: true }, Msg::Kick { peer_id: BO }, Msg::LoadMedia { media: episode(1), state: before }, Msg::Closed] {
            assert_eq!(r.handle(ANA, m, 10), []);
        }
        r.handle(HOST, Msg::SetControl { peer_id: ANA, can_control: true }, 10);
        let out = r.handle(ANA, act(true, 50.0), 20);
        assert!(matches!(out.as_slice(), [Out::All(Msg::SyncState { state, by: Some(ANA) })] if state.playing && state.seq == before.seq + 1), "{out:?}");
        r.handle(HOST, Msg::SetControl { peer_id: ANA, can_control: false }, 30);
        assert!(matches!(r.handle(ANA, act(false, 1.0), 40).as_slice(), [Out::To(ANA, Msg::Denied { .. })]));
        assert!(r.state.playing);
    }

    #[test]
    fn a_right_survives_a_broken_line_but_a_kick_does_not() {
        let mut r = room();
        r.handle(HOST, Msg::SetControl { peer_id: ANA, can_control: true }, 0);
        r.gone(ANA, 1);
        r.join(ANA, "Ana".into(), 2).unwrap();
        assert!(r.members.iter().any(|m| m.id == ANA && m.can_control));
        let out = r.handle(HOST, Msg::Kick { peer_id: ANA }, 3);
        assert_eq!(out[..2], [Out::To(ANA, Msg::Refused { why: Refusal::Kicked }), Out::Drop(ANA)]);
        assert_eq!(r.join(ANA, "Ana".into(), 4), Err(Refusal::Kicked));
        for i in 0..MAX_MEMBERS - 2 {
            r.join(PeerId([u8::try_from(i + 10).unwrap(); 32]), "x".into(), 5).unwrap();
        }
        assert_eq!(r.join(PeerId([200; 32]), "x".into(), 5), Err(Refusal::Full));
    }

    #[test]
    fn everyone_starts_together() {
        let mut r = room();
        let gen = load(&mut r, 1, 100);
        assert_eq!(r.due(), None, "nothing to wait for before the host has a picture");
        assert_eq!(r.handle(HOST, Msg::Ready { media_gen: gen, buffered: true }, 200), [Out::All(Msg::Waiting { media_gen: gen, left: 2 })]);
        assert_eq!(r.handle(ANA, Msg::Ready { media_gen: gen + 1, buffered: true }, 200), [], "of another title");
        // One who cannot open it holds nobody up either.
        r.handle(ANA, Msg::Ready { media_gen: gen, buffered: false }, 300);
        let out = r.handle(BO, Msg::Ready { media_gen: gen, buffered: true }, 400);
        assert!(matches!(out.as_slice(), [Out::All(Msg::SyncState { state, by: None })] if state.playing && (state.pos_s - 30.0).abs() < 1e-9 && state.sent_at_ms == 400), "{out:?}");
        assert_eq!(r.due(), None);
    }

    #[test]
    fn a_slow_member_is_waited_for_ten_seconds() {
        let mut r = room();
        let gen = load(&mut r, 1, 0);
        r.handle(ANA, Msg::Ready { media_gen: gen, buffered: true }, 0);
        r.handle(HOST, Msg::Ready { media_gen: gen, buffered: true }, 500);
        assert_eq!(r.due(), Some(500 + GATE_MS));
        assert_eq!(r.tick(GATE_MS), []);
        assert!(matches!(r.tick(500 + GATE_MS).as_slice(), [Out::All(Msg::SyncState { state, .. })] if state.playing));
        // Someone who leaves is not waited for.
        let gen = load(&mut r, 2, 20_000);
        for who in [HOST, ANA] {
            r.handle(who, Msg::Ready { media_gen: gen, buffered: true }, 20_000);
        }
        assert!(matches!(r.gone(BO, 20_100).last(), Some(Out::All(Msg::SyncState { state, .. })) if state.playing));
    }

    #[test]
    fn a_beat_never_undoes_a_decision() {
        let mut r = room();
        r.handle(HOST, Msg::SetControl { peer_id: ANA, can_control: true }, 0);
        let beat = |seq, pos_s| Msg::SyncState { state: SyncState { seq, playing: true, pos_s, sent_at_ms: 0, rate: 1.0, beat: true }, by: None };
        r.handle(ANA, act(true, 600.0), 10);
        assert_eq!(r.handle(HOST, beat(0, 100.0), 20), [], "from before the seek");
        assert_eq!(r.handle(HOST, beat(1, 601.0), 30).len(), 1);
        assert_eq!(r.handle(ANA, beat(1, 5.0), 40), [], "only the host's player is the measure");
        assert!((r.state.pos_s - 601.0).abs() < 1e-9 && r.state.seq == 1);
    }

    #[test]
    fn another_source_of_the_same_episode_moves_nobody() {
        let mut r = room();
        let gen = load(&mut r, 1, 0);
        assert_eq!(r.handle(HOST, Msg::LoadMedia { media: LoadMedia { start_pos_s: 99.0, ..episode(1) }, state: r.state }, 10), []);
        assert_eq!(r.media.as_ref().map(|m| (m.gen, m.start_pos_s)), Some((gen, 99.0)));
        assert_eq!(load(&mut r, 2, 20), gen + 1);
    }

    #[test]
    fn the_lobby_passes_to_the_first_who_may_decide() {
        let mut r = room();
        assert_eq!(r.handle(HOST, Msg::Leave, 0), [Out::All(Msg::Closed), Out::Over]);
        r.handle(HOST, Msg::SetControl { peer_id: BO, can_control: true }, 0);
        let place = Place { id: BO, relay: None, direct: Vec::new() };
        assert_eq!(r.handle(ANA, Msg::Here { place: place.clone() }, 0), []);
        assert_eq!(r.handle(HOST, Msg::Leave, 0), [Out::All(Msg::Closed), Out::Over], "a place told by someone else does not count");
        r.handle(BO, Msg::Here { place: place.clone() }, 0);
        assert_eq!(r.handle(HOST, Msg::Leave, 0), [Out::All(Msg::TransferHost { peer_id: BO, place }), Out::Over]);
        let mut next = Room::adopt(r.id.clone(), r.members.clone(), BO, r.media.clone(), r.state);
        next.join(ANA, "Ana".into(), 0).unwrap();
        assert_eq!(next.members.iter().map(|m| (m.id, m.can_control)).collect::<Vec<_>>(), [(BO, true), (ANA, false)]);
    }

    #[test]
    fn nobody_can_flood_the_chat() {
        let mut r = room();
        let mut say = |now| r.handle(ANA, Msg::Chat { from: Some(BO), text: "selam".into() }, now);
        assert_eq!(say(0), [Out::All(Msg::Chat { from: Some(ANA), text: "selam".into() })], "the name is the lobby's, not the sender's word");
        assert_eq!((1..50).filter(|_| !say(0).is_empty()).count(), 4);
        assert_eq!(say(500), []);
        assert_eq!(say(1_000).len(), 1);
    }
}
