//! Real endpoints on this computer, no relay and nothing outside it.

use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use turkostream_sources::MediaIdentity;

use super::{check_relay, host, join, Config, Party, PartyError};
use crate::{Command, Event, LoadMedia, LobbyCode, Offer, PeerId, Reference, SharedPublicSource, View, Why};

struct Seat {
    party: Party,
    events: UnboundedReceiver<Event>,
}

fn config(name: &str) -> Config {
    Config { name: name.into(), app: "test".into(), relay: None, loopback: true }
}

impl Seat {
    /// The first event `f` takes; the others are passed over.
    async fn until<T>(&mut self, what: &str, mut f: impl FnMut(Event) -> Option<T>) -> T {
        let wait = async {
            loop {
                let e = self.events.recv().await.unwrap_or_else(|| panic!("{what}: the lobby is gone"));
                if let Some(t) = f(e) {
                    return t;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait).await.unwrap_or_else(|_| panic!("{what}: nothing came"))
    }

    async fn room(&mut self, n: usize) -> View {
        self.until("room", |e| if let Event::Room(v) = e { (v.members.len() == n).then_some(v) } else { None }).await
    }

    async fn load(&mut self) -> (LoadMedia, Reference) {
        self.until("load", |e| if let Event::Load(m, r) = e { Some((m, r)) } else { None }).await
    }

    async fn state(&mut self, playing: bool) -> Reference {
        self.until("state", |e| if let Event::State { reference: r, .. } = e { (r.playing == playing).then_some(r) } else { None }).await
    }

    async fn closed(&mut self) -> Why {
        self.until("closed", |e| if let Event::Closed(w) = e { Some(w) } else { None }).await
    }
}

async fn open(name: &str) -> (Seat, LobbyCode) {
    let (party, events) = host(config(name)).await.unwrap();
    let mut s = Seat { party, events };
    let code = s.until("code", |e| if let Event::Code(c) = e { Some(c) } else { None }).await;
    (s, LobbyCode::parse(&code).unwrap())
}

async fn enter(name: &str, code: &LobbyCode) -> Seat {
    let (party, events) = join(config(name), code).await.unwrap();
    Seat { party, events }
}

fn episode(e: u32, url: &str) -> LoadMedia {
    LoadMedia {
        gen: 0,
        identity: MediaIdentity { imdb_id: Some("tt0944947".into()), title: "Dizi".into(), series: true, season: Some(1), episode: Some(e), ..MediaIdentity::default() },
        title: "Dizi".into(),
        season: Some(1),
        episode: Some(e),
        source: Some(SharedPublicSource::try_new(&Offer { url, provider: Some("Örnek"), ..Offer::default() }).unwrap()),
        start_pos_s: 12.0,
    }
}

fn id_of(v: &View, name: &str) -> PeerId {
    v.members.iter().find(|m| m.name == name).unwrap().id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lobby_lives_on_from_one_episode_to_the_next() {
    let (mut lead, code) = open("Lider").await;
    let mut ana = enter("Ana", &code).await;
    let v = lead.room(2).await;
    assert!(v.hosting() && v.may_control());
    let mine = ana.room(2).await;
    assert!(!mine.hosting() && !mine.may_control());

    for (e, url) in [(1, "https://cdn.example.com/1.m3u8"), (2, "https://cdn.example.com/2.m3u8")] {
        lead.party.send(Command::Load(episode(e, url)));
        for s in [&mut lead, &mut ana] {
            let (m, r) = s.load().await;
            assert_eq!((m.gen, m.episode, m.source.as_ref().and_then(|s| s.url())), (u64::from(e), Some(e), Some(url)));
            assert!(!r.playing && (r.pos_s - 12.0).abs() < 1e-9);
            s.party.send(Command::Ready { gen: m.gen, ok: true });
        }
        // Both begin at the same moment by the same clock.
        let (a, b) = (lead.state(true).await, ana.state(true).await);
        let now = std::time::Instant::now();
        assert!((a.pos_at(now) - b.pos_at(now)).abs() < 0.15, "{a:?} {b:?}");
    }

    // Not hers to decide, until the host says so.
    ana.party.send(Command::Act { playing: false, pos_s: 1.0, rate: 1.0 });
    let kept = ana.until("denied", |e| if let Event::Denied(r) = e { Some(r) } else { None }).await;
    assert!(kept.playing && kept.pos_s > 11.0);
    lead.party.send(Command::SetControl(id_of(&v, "Ana"), true));
    ana.until("right", |e| matches!(e, Event::Room(v) if v.may_control()).then_some(())).await;
    ana.party.send(Command::Act { playing: false, pos_s: 100.0, rate: 1.0 });
    assert!((lead.state(false).await.pos_s - 100.0).abs() < 1e-9);

    ana.party.send(Command::Leave);
    assert_eq!(ana.closed().await, Why::Left);
    lead.room(1).await;
    lead.party.send(Command::Leave);
    assert_eq!(lead.closed().await, Why::Left);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_door_is_kept() {
    let (mut lead, code) = open("Lider").await;
    let wrong = LobbyCode { secret: [0; 10], ..code.clone() };
    assert_eq!(join(config("Yabancı"), &wrong).await.err(), Some(PartyError::WrongCode));
    let mut ana = enter("Ana", &code).await;
    let v = lead.room(2).await;
    lead.party.send(Command::Kick(id_of(&v, "Ana")));
    assert_eq!(ana.closed().await, Why::Kicked);
    lead.room(1).await;
    // Dropping the handle leaves; with nobody allowed to go on, that ends it.
    let mut bo = enter("Bo", &code).await;
    bo.room(2).await;
    drop(lead.party);
    assert_eq!(bo.closed().await, Why::HostLeft);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_with_control_takes_over_from_the_host() {
    let (mut lead, code) = open("Lider").await;
    let mut ana = enter("Ana", &code).await;
    lead.room(2).await;
    let mut bo = enter("Bo", &code).await;
    let v = lead.room(3).await;
    lead.party.send(Command::Load(episode(1, "https://cdn.example.com/1.m3u8")));
    for s in [&mut lead, &mut ana, &mut bo] {
        s.load().await;
    }
    lead.party.send(Command::SetControl(id_of(&v, "Bo"), true));
    bo.until("right", |e| matches!(e, Event::Room(v) if v.may_control()).then_some(())).await;
    // Her place is told right after joining.
    tokio::time::sleep(Duration::from_millis(300)).await;
    lead.party.send(Command::Act { playing: true, pos_s: 500.0, rate: 1.0 });
    ana.state(true).await;
    lead.party.send(Command::Leave);
    assert_eq!(lead.closed().await, Why::Left);

    let fresh = bo.until("code", |e| if let Event::Code(c) = e { Some(LobbyCode::parse(&c).unwrap()) } else { None }).await;
    assert_ne!(fresh, code);
    // Ana moves over by herself, keeps the title and goes on where it was.
    let v = ana.until("moved", |e| if let Event::Room(v) = e { (v.members.len() == 2 && v.host == fresh.place.id).then_some(v) } else { None }).await;
    assert_eq!(v.members.iter().map(|m| (m.name.as_str(), m.can_control)).collect::<Vec<_>>(), [("Bo", true), ("Ana", false)]);
    let r = ana.state(true).await;
    assert!((500.0..510.0).contains(&r.pos_at(std::time::Instant::now())), "{r:?}");
    let mut cem = enter("Cem", &fresh).await;
    assert_eq!(cem.load().await.0.episode, Some(1), "who comes later gets what is on");
    bo.party.send(Command::Leave);
    assert_eq!(ana.closed().await, Why::HostLeft);
}

#[test]
fn only_a_secure_relay_is_taken() {
    assert_eq!(check_relay(" https://relay.example.org ").as_deref(), Ok("https://relay.example.org/"));
    assert!(check_relay("http://127.0.0.1:3340").is_ok());
    for bad in ["", "relay.example.org", "http://relay.example.org", "https://u:p@relay.example.org", "https://relay.example.org/?a=1", "https://relay.example.org/credential", "ftp://relay.example.org"] {
        assert_eq!(check_relay(bad), Err(PartyError::BadRelay), "{bad}");
    }
}

/// Goes out to the public relays, so only on request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the internet"]
async fn two_members_meet_through_the_public_relay() {
    let cfg = |name: &str| Config { loopback: false, ..config(name) };
    let (party, events) = host(cfg("Lider")).await.unwrap();
    let mut lead = Seat { party, events };
    let code = lead.until("code", |e| if let Event::Code(c) = e { Some(c) } else { None }).await;
    assert!(code.len() < 90);
    let t = std::time::Instant::now();
    let (party, events) = join(cfg("Ana"), &LobbyCode::parse(&code).unwrap()).await.unwrap();
    println!("joined in {:?}", t.elapsed());
    let mut ana = Seat { party, events };
    lead.room(2).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    lead.party.send(Command::Act { playing: true, pos_s: 5.0, rate: 1.0 });
    let r = ana.state(true).await;
    let drift = r.pos_at(std::time::Instant::now()) - 5.0;
    println!("the state is {drift:.3} s old");
    assert!((0.0..1.0).contains(&drift));
    ana.party.send(Command::Leave);
    lead.room(1).await;
}


#[tokio::test]
async fn heartbeat_expires_only_the_current_link_and_removes_its_member() {
    use super::{Actor, Link, Net};
    use std::time::Instant;
    let (mut actor, _party, mut events) = Actor::start(&config("Host")).await.unwrap();
    actor.hold(crate::Room::new("room".into(), actor.me, "Host"));
    let other = PeerId([7; 32]);
    actor.room.as_mut().unwrap().join(other, "Guest".into(), 1).unwrap();
    let (out, _rx) = tokio::sync::mpsc::channel(2);
    actor.links.insert(other, Link {
        id: 2, out, heartbeat: Instant::now(),
        writer: tokio::spawn(async {}), reader: tokio::spawn(async {}),
    });
    actor.on_net(Net::Gone(other, 1));
    assert!(actor.links.contains_key(&other));
    actor.on_net(Net::Msg(other, 2, crate::proto::Msg::Ping { t0_ms: 0 }, Instant::now()));
    assert!(actor.due().unwrap() > Instant::now());
    actor.links.get_mut(&other).unwrap().heartbeat = Instant::now();
    actor.on_time();
    assert!(actor.links.is_empty() && actor.due().is_none());
    assert!(matches!(events.try_recv(), Ok(Event::Code(_))));
    assert!(matches!(events.try_recv(), Ok(Event::Room(_))));
    assert!(matches!(events.try_recv(), Ok(Event::Room(v)) if v.members.len() == 1 && v.members[0].id == actor.me));
    actor.ep.close().await;
}

#[tokio::test]
async fn invalid_transfer_closes_instead_of_waiting_for_a_missing_host() {
    let (mut actor, _party, mut events) = super::Actor::start(&config("Guest")).await.unwrap();
    actor.heard(crate::proto::Msg::TransferHost {
        peer_id: PeerId([9; 32]),
        place: crate::proto::Place { id: PeerId([8; 32]), relay: None, direct: Vec::new() },
    }, 0);
    assert_eq!(events.try_recv().unwrap(), Event::Closed(Why::HostLeft));
    assert!(actor.over);
    actor.ep.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_action_from_a_previous_episode_is_ignored() {
    let (mut lead, code) = open("Lider").await;
    let mut ana = enter("Ana", &code).await;
    lead.room(2).await;
    for e in [1, 2] {
        lead.party.send(Command::Load(episode(e, "https://cdn.example.com/v.m3u8")));
        lead.load().await;
        ana.load().await;
    }
    lead.party.send(Command::ActFor { gen: 1, playing: true, pos_s: 900., rate: 1. });
    lead.party.send(Command::ActFor { gen: 2, playing: true, pos_s: 10., rate: 1.25 });
    let got = ana.state(true).await;
    assert_eq!((got.pos_s, got.rate), (10., 1.25));
    lead.party.send(Command::Leave);
    assert_eq!(ana.closed().await, Why::HostLeft);
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_loss_redials_with_the_same_identity_and_no_ghost_seat() {
    use super::Actor;
    let (mut lead, code) = open("Lider").await;
    let (mut a, _party, mut events) = Actor::start(&config("Ana")).await.unwrap();
    a.secret = code.secret;
    a.host_place = Some(code.place.clone());
    let line = a.door(&code.place).unwrap().dial().await.unwrap();
    a.seated(line);
    let before = lead.room(2).await;
    assert_eq!(id_of(&before, "Ana"), a.me);
    a.links.get_mut(&code.place.id).unwrap().heartbeat = std::time::Instant::now();
    a.on_time();
    assert!(a.redial.is_some() && a.due().is_none());
    let mut offline = false;
    let mut online = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        while !online {
            tokio::select! {
                Some(n) = a.net.1.recv() => a.on_net(n),
                Some(e) = events.recv() => match e {
                    Event::Online(false) => offline = true,
                    Event::Online(true) => online = true,
                    Event::Closed(why) => panic!("unexpected closure {why:?}"),
                    _ => {}
                }
            }
        }
    }).await.unwrap();
    assert!(offline && a.redial.is_none());
    let after = lead.room(2).await;
    assert_eq!(id_of(&after, "Ana"), a.me);
    assert_eq!(a.seat.view.members.len(), 2);
    a.command(Command::Leave);
    a.run().await;
    lead.room(1).await;
    lead.party.send(Command::Leave);
}

#[tokio::test]
async fn subtitle_sync_is_host_only_and_never_sent_to_legacy_peers() {
    use crate::proto::{self, Msg, CAP_SUBTITLE_SYNC, SCHEDULED};
    use crate::room::Out;
    let (host, old, new) = (PeerId([1; 32]), PeerId([2; 32]), PeerId([3; 32]));
    let mut room = crate::Room::new("test".into(), host, "Host");
    room.join_with(old, "Old".into(), 0, SCHEDULED).unwrap();
    room.join_with(new, "New".into(), 0, SCHEDULED | CAP_SUBTITLE_SYNC).unwrap();
    let Msg::Welcome { state, capabilities, .. } = room.welcome(0) else { panic!() };
    assert_ne!(capabilities & CAP_SUBTITLE_SYNC, 0);
    room.handle(host, Msg::LoadMedia { media: episode(1, "https://cdn.example.com/a.m3u8"), state }, 0);
    let make = |media_gen, source_hint| Msg::SubtitleSync {
        media_gen, source_hint, lang: "en".into(), translated: false, delay_ms: -1250,
    };
    let message = make(1, "a".repeat(64));
    assert!(room.handle(new, message.clone(), 1).is_empty());
    assert!(room.handle(host, make(2, "a".repeat(64)), 2).is_empty());
    assert_eq!(room.handle(host, message.clone(), 3), [Out::To(new, message.clone())]);
    let bytes = proto::encode(message.clone()).unwrap();
    assert_eq!(proto::read(&mut bytes.as_slice()).await.unwrap(), Some(message.clone()));
    let invalid = make(1, "https://private.invalid/path".into());
    assert!(room.handle(host, invalid.clone(), 4).is_empty());
    assert!(!String::from_utf8_lossy(&proto::encode(invalid).unwrap()).contains("private.invalid"));
    room.join_with(new, "Old now".into(), 5, 0).unwrap();
    assert!(room.handle(host, message, 6).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subtitle_sync_survives_the_v1_handshake() {
    let (mut lead, code) = open("Host").await;
    let mut member = enter("Member", &code).await;
    lead.room(2).await;
    member.room(2).await;
    lead.party.send(Command::Load(episode(1, "https://cdn.example.com/b.m3u8")));
    let (m, _) = lead.load().await;
    member.load().await;
    lead.party.send(Command::SubtitleSync {
        media_gen: m.gen, source_hint: "f".repeat(64), lang: "tr".into(), translated: true, delay_ms: 350,
    });
    let result = member.until("subtitle", |event| match event {
        Event::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms } =>
            Some((media_gen, source_hint, lang, translated, delay_ms)),
        _ => None,
    }).await;
    assert_eq!(result, (m.gen, "f".repeat(64), "tr".into(), true, 350));
}
