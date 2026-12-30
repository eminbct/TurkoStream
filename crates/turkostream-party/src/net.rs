//! The connections. One task holds the lobby or the seat in it and works off
//! what arrives; everything it decides is in `room` and `seat`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use iroh::endpoint::{presets, Connection, Incoming, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};
use url::{Host, Url};

use crate::proto::{clean_name, read, write, Msg, Place, Refusal, ALPN};
use crate::room::Out;
use crate::seat::{Command, Event, Seat, Why};
use crate::{LobbyCode, PeerId, Room};

const DIAL: Duration = Duration::from_secs(15);
const HELLO: Duration = Duration::from_secs(10);
const ONLINE: Duration = Duration::from_secs(12);
/// How long a lost host is looked for.
const LOST: Duration = Duration::from_secs(45);
const PING: Duration = Duration::from_secs(10);
/// The first ones come close together, to know the clock soon.
const FIRST_PINGS: u32 = 5;
const FIRST_PING: Duration = Duration::from_millis(300);
/// Strangers at the door at the same time.
const HANDSHAKES: usize = 8;
/// Messages a member may send at once, and per second after that.
const BURST: f64 = 60.0;
const PER_SECOND: f64 = 20.0;
const QUEUE: usize = 64;

/// None of these names an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PartyError {
    #[error("Bu bilgisayarda ağ bağlantısı açılamadı.")]
    Bind,
    #[error("Aktarma sunucusuna ulaşılamadı. İnternet bağlantısını denetleyin.")]
    Relay,
    #[error("Aktarma sunucusu adresi geçersiz. https:// ile başlamalı.")]
    BadRelay,
    #[error("Lobiye ulaşılamadı. Kod eskimiş ya da lider çevrimdışı olabilir.")]
    Unreachable,
    #[error("Lobi bu kodu kabul etmedi.")]
    WrongCode,
    #[error("Lobi dolu.")]
    Full,
    #[error("Bu lobiden çıkarıldınız.")]
    Kicked,
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub name: String,
    pub app: String,
    /// The user's own `iroh-relay`; without one the public relays are used.
    pub relay: Option<String>,
    /// No relay, reachable from this computer only.
    pub loopback: bool,
}

/// The user's own relay, made uniform.
///
/// # Errors
/// Not an `https` address, `http` being for this computer only.
pub fn check_relay(text: &str) -> Result<String, PartyError> {
    let url = Url::parse(text.trim()).map_err(|_| PartyError::BadRelay)?;
    let here = match url.host() {
        Some(Host::Domain(d)) => d == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    let ok = (url.scheme() == "https" || (url.scheme() == "http" && here)) && url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none();
    let url = String::from(url);
    if ok && url.len() < 200 { Ok(url) } else { Err(PartyError::BadRelay) }
}

/// A place in a lobby. Dropping it leaves.
#[derive(Debug, Clone)]
pub struct Party {
    commands: UnboundedSender<Command>,
}

impl Party {
    pub fn send(&self, c: Command) {
        // Fails only when the lobby is closed already; its last event said so.
        let _ = self.commands.send(c);
    }
}

/// Opens a lobby. The first event is its code.
///
/// # Errors
/// No network, or no relay can be reached.
pub async fn host(cfg: Config) -> Result<(Party, UnboundedReceiver<Event>), PartyError> {
    let (mut a, party, events) = Actor::start(&cfg).await?;
    a.place = a.placed().await.ok_or(PartyError::Relay)?;
    getrandom::fill(&mut a.secret).map_err(|_| PartyError::Bind)?;
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|_| PartyError::Bind)?;
    a.hold(Room::new(id.iter().map(|b| format!("{b:02x}")).collect(), a.me, &a.name));
    tokio::spawn(a.run());
    Ok((party, events))
}

/// Enters a lobby.
///
/// # Errors
/// The host is not there, or does not let this member in.
pub async fn join(cfg: Config, code: &LobbyCode) -> Result<(Party, UnboundedReceiver<Event>), PartyError> {
    let (mut a, party, events) = Actor::start(&cfg).await?;
    a.secret = code.secret;
    a.host_place = Some(code.place.clone());
    let door = a.door(&code.place)?;
    let line = match door.dial().await {
        Ok(line) => line,
        Err(e) => {
            a.ep.close().await;
            return Err(e);
        }
    };
    a.seated(line);
    tokio::spawn(a.run());
    Ok((party, events))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// All a dial needs, so that it can go on beside the task.
#[derive(Clone)]
struct Door {
    ep: Endpoint,
    to: EndpointAddr,
    name: String,
    app: String,
    secret: String,
}

struct Line {
    peer: PeerId,
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    /// The host's answer, or what the member said at the door.
    first: Msg,
}

impl Door {
    async fn dial(&self) -> Result<Line, PartyError> {
        let gone = PartyError::Unreachable;
        let conn = timeout(DIAL, self.ep.connect(self.to.clone(), ALPN)).await.map_err(|_| gone)?.map_err(|_| gone)?;
        let hello = async {
            let (mut send, mut recv) = conn.open_bi().await.ok()?;
            let join = Msg::Join { display_name: self.name.clone(), app_version: self.app.clone(), secret: self.secret.clone() };
            write(&mut send, join).await.ok()?;
            let first = read(&mut recv).await.ok()??;
            Some((send, recv, first))
        };
        let (send, recv, first) = timeout(HELLO, hello).await.ok().flatten().ok_or(gone)?;
        match first {
            Msg::Welcome { .. } => Ok(Line { peer: PeerId(*conn.remote_id().as_bytes()), conn, send, recv, first }),
            Msg::Refused { why } => Err(match why {
                Refusal::Secret => PartyError::WrongCode,
                Refusal::Full => PartyError::Full,
                Refusal::Kicked => PartyError::Kicked,
            }),
            _ => Err(gone),
        }
    }

    /// Until the host answers or is given up.
    async fn redial(self, back: UnboundedSender<Net>) {
        let end = Instant::now() + LOST;
        let mut rest = Duration::from_secs(1);
        let r = loop {
            match self.dial().await {
                Err(PartyError::Unreachable) if Instant::now() + rest < end => {
                    tokio::time::sleep(rest).await;
                    rest = (rest * 2).min(Duration::from_secs(8));
                }
                r => break r,
            }
        };
        let _ = back.send(Net::Dialed(r.map(Box::new)));
    }
}

async fn greet(inc: Incoming, back: UnboundedSender<Net>) {
    let hello = async {
        let conn = inc.await.ok()?;
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        let first = read(&mut recv).await.ok()??;
        Some(Line { peer: PeerId(*conn.remote_id().as_bytes()), conn, send, recv, first })
    };
    let line = timeout(HELLO, hello).await.ok().flatten().filter(|l| matches!(l.first, Msg::Join { .. }));
    let _ = back.send(Net::Greeted(line.map(Box::new)));
}

// A few a second at most and moved once or twice: a box would buy nothing.
#[allow(clippy::large_enum_variant)]
enum Net {
    Greeted(Option<Box<Line>>),
    Dialed(Result<Box<Line>, PartyError>),
    Msg(PeerId, u64, Msg),
    Gone(PeerId, u64),
    Placed(Place),
}

struct Link {
    id: u64,
    out: mpsc::Sender<Msg>,
    writer: JoinHandle<()>,
    reader: JoinHandle<()>,
}

async fn send_all(conn: Connection, mut send: SendStream, mut rx: mpsc::Receiver<Msg>) {
    while let Some(m) = rx.recv().await {
        if write(&mut send, m).await.is_err() {
            break;
        }
    }
    let _ = send.finish();
    let _ = timeout(Duration::from_secs(1), send.stopped()).await;
    conn.close(0_u32.into(), b"");
}

async fn read_all(peer: PeerId, id: u64, mut recv: RecvStream, back: UnboundedSender<Net>) {
    let (mut left, mut at) = (BURST, Instant::now());
    while let Ok(m) = read(&mut recv).await {
        let now = Instant::now();
        left = now.duration_since(at).as_secs_f64().mul_add(PER_SECOND, left).min(BURST) - 1.0;
        at = now;
        if left < 0.0 {
            tracing::warn!(?peer, "party: too many messages");
            break;
        }
        if let Some(m) = m {
            if back.send(Net::Msg(peer, id, m)).is_err() {
                return;
            }
        }
    }
    let _ = back.send(Net::Gone(peer, id));
}

struct Actor {
    ep: Endpoint,
    me: PeerId,
    name: String,
    app: String,
    secret: [u8; 10],
    place: Place,
    /// Where the host was last reached.
    host_place: Option<Place>,
    loopback: bool,
    /// Held by the host; everyone else has one link, to the host.
    room: Option<Room>,
    seat: Seat,
    links: HashMap<PeerId, Link>,
    next_link: u64,
    /// Links on their way out that still have something to deliver.
    closing: Vec<JoinHandle<()>>,
    greeting: usize,
    pings: u32,
    ping_at: Instant,
    commands: UnboundedReceiver<Command>,
    events: UnboundedSender<Event>,
    net: (UnboundedSender<Net>, UnboundedReceiver<Net>),
    over: bool,
}

impl Actor {
    async fn start(cfg: &Config) -> Result<(Self, Party, UnboundedReceiver<Event>), PartyError> {
        let relay = match (&cfg.relay, cfg.loopback) {
            (_, true) => RelayMode::Disabled,
            (Some(r), _) => RelayMode::custom([check_relay(r)?.parse::<RelayUrl>().map_err(|_| PartyError::BadRelay)?]),
            _ => RelayMode::Default,
        };
        // Nothing is published: only the code leads here.
        let builder = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).alpns(vec![ALPN.to_vec()]).relay_mode(relay);
        let ep = builder.bind().await.map_err(|_| PartyError::Bind)?;
        let me = PeerId(*ep.id().as_bytes());
        let (commands, rx) = mpsc::unbounded_channel();
        let (events, out) = mpsc::unbounded_channel();
        let now = Instant::now();
        let a = Self {
            ep, me,
            name: clean_name(&cfg.name),
            app: cfg.app.clone(),
            secret: [0; 10],
            place: Place { id: me, relay: None, direct: Vec::new() },
            host_place: None,
            loopback: cfg.loopback,
            room: None,
            seat: Seat::new(me, now),
            links: HashMap::new(),
            next_link: 0,
            closing: Vec::new(),
            greeting: 0,
            pings: 0,
            ping_at: now,
            commands: rx,
            events,
            net: mpsc::unbounded_channel(),
            over: false,
        };
        Ok((a, Party { commands }, out))
    }

    /// Where others reach this computer; waits for the relay.
    async fn placed(&self) -> Option<Place> {
        place_of(self.ep.clone(), self.loopback).await
    }

    fn door(&self, to: &Place) -> Result<Door, PartyError> {
        let id = EndpointId::from_bytes(&to.id.0).map_err(|_| PartyError::Unreachable)?;
        let mut addr = EndpointAddr::new(id);
        if let Some(r) = &to.relay {
            addr = addr.with_relay_url(check_relay(r)?.parse().map_err(|_| PartyError::BadRelay)?);
        }
        if self.loopback {
            addr = to.direct.iter().filter(|a| a.ip().is_loopback()).fold(addr, |a, d| a.with_ip_addr(*d));
        }
        Ok(Door { ep: self.ep.clone(), to: addr, name: self.name.clone(), app: self.app.clone(), secret: hex(&self.secret) })
    }

    fn tell(&self, e: impl IntoIterator<Item = Event>) {
        for e in e {
            let _ = self.events.send(e);
        }
    }

    /// The lobby is here from now on.
    fn hold(&mut self, room: Room) {
        let code = LobbyCode { place: self.place.clone(), secret: self.secret };
        self.tell([Event::Code(code.text())]);
        let welcome = room.welcome(self.seat.now());
        self.room = Some(room);
        let e = self.seat.on(welcome);
        self.tell(e);
    }

    /// The host let this member in.
    fn seated(&mut self, line: Line) {
        let first = line.first.clone();
        self.link(line);
        (self.pings, self.ping_at) = (0, Instant::now());
        let e = self.seat.on(first);
        self.tell(e);
        let (ep, loopback, back) = (self.ep.clone(), self.loopback, self.net.0.clone());
        tokio::spawn(async move {
            if let Some(p) = place_of(ep, loopback).await {
                let _ = back.send(Net::Placed(p));
            }
        });
    }

    fn link(&mut self, l: Line) {
        self.unlink(l.peer);
        self.next_link += 1;
        let (out, rx) = mpsc::channel(QUEUE);
        let writer = tokio::spawn(send_all(l.conn, l.send, rx));
        let reader = tokio::spawn(read_all(l.peer, self.next_link, l.recv, self.net.0.clone()));
        self.links.insert(l.peer, Link { id: self.next_link, out, writer, reader });
    }

    /// Ends a link after it delivered what it holds.
    fn unlink(&mut self, peer: PeerId) {
        if let Some(Link { out, writer, reader, .. }) = self.links.remove(&peer) {
            drop(out);
            reader.abort();
            self.closing.retain(|t| !t.is_finished());
            self.closing.push(writer);
        }
    }

    fn write(&mut self, to: PeerId, m: Msg) {
        // A full queue is a member who stopped reading.
        if self.links.get(&to).is_some_and(|l| l.out.try_send(m).is_err()) {
            if let Some(l) = self.links.get(&to) {
                let _ = self.net.0.send(Net::Gone(to, l.id));
            }
        }
    }

    fn carry(&mut self, out: Vec<Out>) {
        let over = out.contains(&Out::Over);
        for o in out {
            match o {
                Out::To(p, m) if p == self.me => {
                    let e = self.seat.on(m);
                    self.tell(e);
                }
                Out::To(p, m) => self.write(p, m),
                Out::All(m) => {
                    for p in self.links.keys().copied().collect::<Vec<_>>() {
                        self.write(p, m.clone());
                    }
                    if !over {
                        let e = self.seat.on(m);
                        self.tell(e);
                    }
                }
                Out::Drop(p) => self.unlink(p),
                Out::Over => self.finish(Why::Left),
            }
        }
    }

    fn finish(&mut self, why: Why) {
        if !std::mem::replace(&mut self.over, true) {
            self.tell([Event::Closed(why)]);
        }
    }

    fn command(&mut self, c: Command) {
        let leave = c == Command::Leave;
        let m = self.seat.message(c);
        let now = self.seat.now();
        if let Some(r) = &mut self.room {
            let out = r.handle(self.me, m, now);
            self.carry(out);
        } else {
            self.write(self.seat.view.host, m);
            if leave {
                self.finish(Why::Left);
            }
        }
    }

    fn greeted(&mut self, l: Line) {
        let Msg::Join { display_name, app_version, secret } = &l.first else { return };
        let (peer, name, now) = (l.peer, display_name.clone(), self.seat.now());
        let Some(room) = &mut self.room else { return };
        let own = hex(&self.secret);
        let same = own.len() == secret.len() && own.bytes().zip(secret.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0;
        let r = if same { room.join(peer, name, now) } else { Err(Refusal::Secret) };
        tracing::info!(?peer, app = %app_version, ok = r.is_ok(), "party: join");
        self.link(l);
        match r {
            Ok(out) => self.carry(out),
            Err(why) => {
                self.write(peer, Msg::Refused { why });
                self.unlink(peer);
            }
        }
    }

    /// The host said something.
    fn heard(&mut self, m: Msg) {
        if let Msg::TransferHost { peer_id, place } = m {
            self.unlink(self.seat.view.host);
            if peer_id == self.me {
                let state = self.seat.take_over();
                let (id, members, media) = (self.seat.room_id.clone(), self.seat.view.members.clone(), self.seat.media.clone());
                self.hold(Room::adopt(id, members, self.me, media, state));
            } else if place.id == peer_id {
                self.seek_host(&place);
            }
            return;
        }
        for e in self.seat.on(m) {
            if let Event::Closed(why) = e { self.finish(why) } else { self.tell([e]) }
        }
    }

    fn seek_host(&mut self, at: &Place) {
        let Ok(door) = self.door(at) else { return self.finish(Why::Lost) };
        self.seat.view.host = at.id;
        self.host_place = Some(at.clone());
        self.tell([Event::Online(false)]);
        tokio::spawn(door.redial(self.net.0.clone()));
    }

    fn on_net(&mut self, n: Net) {
        match n {
            Net::Greeted(l) => {
                self.greeting -= 1;
                if let Some(l) = l {
                    self.greeted(*l);
                }
            }
            Net::Dialed(Ok(l)) => {
                self.seated(*l);
                self.tell([Event::Online(true)]);
            }
            Net::Dialed(Err(e)) => self.finish(match e {
                PartyError::Kicked => Why::Kicked,
                PartyError::Full => Why::Full,
                PartyError::WrongCode => Why::WrongCode,
                _ => Why::Lost,
            }),
            Net::Placed(p) => {
                self.place = p.clone();
                if self.room.is_none() {
                    self.write(self.seat.view.host, Msg::Here { place: p });
                }
            }
            // From a link replaced by a newer one: no longer of interest.
            Net::Msg(p, id, _) | Net::Gone(p, id) if self.links.get(&p).is_none_or(|l| l.id != id) => {}
            Net::Msg(p, _, m) => {
                let now = self.seat.now();
                match &mut self.room {
                    Some(r) => {
                        let out = r.handle(p, m, now);
                        self.carry(out);
                    }
                    None => self.heard(m),
                }
            }
            Net::Gone(p, _) => {
                self.unlink(p);
                let now = self.seat.now();
                if let Some(r) = &mut self.room {
                    let out = r.gone(p, now);
                    self.carry(out);
                } else if let Some(at) = self.host_place.clone() {
                    self.seek_host(&at);
                }
            }
        }
    }

    fn due(&self) -> Option<Instant> {
        match &self.room {
            Some(r) => r.due().map(|ms| self.seat.instant(ms)),
            None => Some(self.ping_at),
        }
    }

    fn on_time(&mut self) {
        let now = self.seat.now();
        if let Some(r) = &mut self.room {
            let out = r.tick(now);
            return self.carry(out);
        }
        self.pings += 1;
        self.ping_at = Instant::now() + if self.pings < FIRST_PINGS { FIRST_PING } else { PING };
        self.write(self.seat.view.host, Msg::Ping { t0_ms: now });
    }

    async fn run(mut self) {
        while !self.over {
            let due = self.due();
            let at = due.unwrap_or_else(Instant::now);
            tokio::select! {
                n = self.net.1.recv() => if let Some(n) = n { self.on_net(n) },
                c = self.commands.recv() => self.command(c.unwrap_or(Command::Leave)),
                i = self.ep.accept(), if self.room.is_some() => match i {
                    Some(i) if self.greeting < HANDSHAKES => {
                        self.greeting += 1;
                        tokio::spawn(greet(i, self.net.0.clone()));
                    }
                    Some(i) => i.refuse(),
                    None => self.finish(Why::Lost),
                },
                () = sleep_until(at.into()), if due.is_some() => self.on_time(),
            }
        }
        for p in self.links.keys().copied().collect::<Vec<_>>() {
            self.unlink(p);
        }
        for t in self.closing {
            let _ = timeout(Duration::from_secs(2), t).await;
        }
        let _ = timeout(Duration::from_secs(3), self.ep.close()).await;
    }
}

async fn place_of(ep: Endpoint, loopback: bool) -> Option<Place> {
    let id = PeerId(*ep.id().as_bytes());
    if loopback {
        let direct = ep.bound_sockets().iter().filter(|a| a.is_ipv4()).map(|a| ([127, 0, 0, 1], a.port()).into()).collect();
        return Some(Place { id, relay: None, direct });
    }
    timeout(ONLINE, ep.online()).await.ok()?;
    let relay = ep.addr().relay_urls().next().map(ToString::to_string)?;
    Some(Place { id, relay: Some(relay), direct: Vec::new() })
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;
