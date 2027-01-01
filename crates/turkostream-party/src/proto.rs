//! What travels between the members, version 1.

use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use turkostream_sources::{identity, MediaIdentity};

use crate::SharedPublicSource;

pub(crate) const ALPN: &[u8] = b"turkostream/party/1";
const VERSION: u8 = 1;
pub(crate) const SCHEDULED: u32 = 1;
pub(crate) const CAP_SUBTITLE_SYNC: u32 = 1 << 1;

pub(crate) fn valid_subtitle(hint: &str, lang: &str, delay_ms: i32) -> bool {
    hint.len() == 64 && hint.bytes().all(|b| b.is_ascii_hexdigit())
        && (2..=3).contains(&lang.len()) && lang.bytes().all(|b| b.is_ascii_lowercase())
        && (-600_000..=600_000).contains(&delay_ms)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadyStatus { Ready, Buffering, Failed }
/// Far above any real message: a title with its addresses.
const MAX_FRAME: usize = 24 * 1024;
const MAX_NAME: usize = 32;
const MAX_TITLE: usize = 300;
/// Longest chat line, in characters.
pub const MAX_CHAT: usize = 280;

/// A member's public key on the network. Made anew for every lobby.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PeerId(pub(crate) [u8; 32]);

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PeerId({:02x}{:02x}…)", self.0[0], self.0[1])
    }
}

impl From<PeerId> for String {
    fn from(p: PeerId) -> Self {
        p.to_string()
    }
}

impl TryFrom<String> for PeerId {
    type Error = &'static str;

    fn try_from(t: String) -> Result<Self, Self::Error> {
        t.parse()
    }
}

impl std::str::FromStr for PeerId {
    type Err = &'static str;

    fn from_str(t: &str) -> Result<Self, Self::Err> {
        let mut out = [0; 32];
        if t.len() != 64 || !t.is_ascii() {
            return Err("not a peer id");
        }
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| "not a peer id")?;
        }
        Ok(Self(out))
    }
}

/// How a member is reached.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Place {
    pub id: PeerId,
    pub relay: Option<String>,
    /// Only where there is no relay: they tell the member's own network.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct: Vec<SocketAddr>,
}

impl Place {
    fn clean(mut self) -> Self {
        self.relay = self.relay.and_then(|r| crate::check_relay(&r).ok());
        self.direct.retain(|addr| addr.ip().is_loopback());
        self.direct.truncate(16);
        self
    }
}

impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Place({:?})", self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: PeerId,
    pub name: String,
    /// May play, pause and seek for everyone. The host always may.
    pub can_control: bool,
}

/// What everyone watches. `gen` counts the titles of this lobby.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadMedia {
    #[serde(default)]
    pub gen: u64,
    pub identity: MediaIdentity,
    /// As shown on the host's screen.
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub source: Option<SharedPublicSource>,
    pub start_pos_s: f64,
}

impl LoadMedia {
    /// The same film or episode, whatever the source.
    #[must_use]
    pub fn same(&self, o: &Self) -> bool {
        let key = |m: &Self| (m.identity.series, m.season, m.episode);
        let work = match (&self.identity.imdb_id, &o.identity.imdb_id) {
            (Some(a), Some(b)) => a == b,
            _ => match (&self.identity.tmdb_id, &o.identity.tmdb_id) {
                (Some(a), Some(b)) => a == b,
                _ => !self.identity.title.trim().is_empty() && self.identity.title.trim().to_lowercase() == o.identity.title.trim().to_lowercase()
                    && self.identity.year == o.identity.year,
            },
        };
        work && key(self) == key(o)
    }

    pub(crate) fn clean(mut self) -> Self {
        let id = &mut self.identity;
        id.imdb_id = id.imdb_id.take().and_then(|i| identity::imdb(&i));
        id.tmdb_id = id.tmdb_id.take().and_then(|i| identity::tmdb(&i));
        id.title = line(&id.title, MAX_TITLE);
        id.original_title = id.original_title.take().map(|t| line(&t, MAX_TITLE)).filter(|t| !t.is_empty());
        // Names the file, not the title: may hold the user's own words.
        id.release_filename = None;
        self.season = self.season.or(id.season);
        self.episode = self.episode.or(id.episode);
        id.season = self.season;
        id.episode = self.episode;
        self.title = line(&self.title, MAX_TITLE);
        self.start_pos_s = position(self.start_pos_s);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    /// Counts the decisions. A beat repeats the one it reports on.
    pub seq: u64,
    pub playing: bool,
    pub pos_s: f64,
    /// On the host's clock.
    pub sent_at_ms: u64,
    pub rate: f64,
    /// Only tells where the host's player is; nobody pressed anything.
    #[serde(default)]
    pub beat: bool,
}

impl SyncState {
    fn clean(self) -> Self {
        let rate = if self.rate.is_finite() { self.rate.clamp(0.25, 4.0) } else { 1.0 };
        Self { pos_s: position(self.pos_s), rate, ..self }
    }

    /// Where the player should be at `now_ms`.
    #[must_use]
    pub fn at(&self, now_ms: u64) -> f64 {
        let run = std::time::Duration::from_millis(now_ms.saturating_sub(self.sent_at_ms)).as_secs_f64();
        if self.playing { run.mul_add(self.rate, self.pos_s) } else { self.pos_s }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum Msg {
    // From a member to the host.
    Join { display_name: String, app_version: String, secret: String, #[serde(default)] capabilities: u32 },
    /// Where this member would host, should it come to that.
    Here { place: Place },
    Leave,
    Ready { media_gen: u64, buffered: bool, #[serde(default)] status: Option<ReadyStatus>,
        #[serde(default)] buffered_ms: u64, #[serde(default)] landed_pos: Option<f64> },
    Ping { t0_ms: u64 },
    // Both ways.
    SyncState {
        state: SyncState,
        #[serde(default)]
        by: Option<PeerId>,
        #[serde(default)]
        media_gen: Option<u64>,
        /// Display name supplied by the host for manual decisions only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<String>,
    },
    Chat { from: Option<PeerId>, text: String },
    // From the host.
    SubtitleSync { media_gen: u64, source_hint: String, lang: String, translated: bool, delay_ms: i32 },
    Welcome { room_id: String, host: PeerId, members: Vec<Member>, state: SyncState, media: Option<LoadMedia>, now_ms: u64, #[serde(default)] capabilities: u32 },
    Refused { why: Refusal },
    Members { host: PeerId, members: Vec<Member> },
    LoadMedia { media: LoadMedia, state: SyncState },
    /// How many the start still waits for.
    Waiting { media_gen: u64, left: usize },
    /// That was not theirs to decide; this is how it stands.
    Denied { state: SyncState },
    Pong { t0_ms: u64, server_ms: u64, #[serde(default)] sent_ms: Option<u64> },
    Prepare { media: LoadMedia, state: SyncState },
    StartAt { media_gen: u64, seq: u64, host_start_ms: u64, pos: f64, rate: f64 },
    TransferHost { peer_id: PeerId, place: Place },
    Closed,
    // The host's own window, to the lobby it holds. Refused from the network.
    Kick { peer_id: PeerId },
    SetControl { peer_id: PeerId, can_control: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Refusal {
    Secret,
    Full,
    Kicked,
}

impl Msg {
    fn clean(self) -> Self {
        let members = |m: Vec<Member>| m.into_iter().map(|m| Member { name: clean_name(&m.name), ..m }).collect();
        match self {
            Self::Join { display_name, app_version, secret, capabilities } => Self::Join { capabilities, display_name: clean_name(&display_name), app_version: line(&app_version, 32), secret },
            Self::SyncState { state, by, media_gen, actor } => Self::SyncState {
                state: state.clean(), by, media_gen,
                actor: actor.filter(|_| !state.beat).map(|name| line(&name, MAX_NAME)).filter(|s| !s.is_empty()),
            },
            Self::SubtitleSync { media_gen, source_hint, lang, translated, delay_ms } => {
                // Reject the entire value rather than trimming a URL or token.
                let valid = valid_subtitle(&source_hint, &lang, delay_ms);
                Self::SubtitleSync { media_gen, translated, delay_ms,
                    source_hint: if valid { source_hint } else { String::new() },
                    lang: if valid { lang } else { String::new() } }
            }
            Self::Here { place } => Self::Here { place: place.clean() },
            Self::TransferHost { peer_id, place } => Self::TransferHost { peer_id, place: place.clean() },
            Self::Denied { state } => Self::Denied { state: state.clean() },
            Self::Chat { from, text } => Self::Chat { from, text: line(&text, MAX_CHAT) },
            Self::LoadMedia { media, state } => Self::LoadMedia { media: media.clean(), state: state.clean() },
            Self::Prepare { media, state } => Self::Prepare { media: media.clean(), state: state.clean() },
            Self::StartAt { media_gen, seq, host_start_ms, pos, rate } => Self::StartAt {
                media_gen, seq, host_start_ms, pos: position(pos), rate: rate.clamp(0.25,4.0) },
            Self::Welcome { room_id, host, members: m, state, media, now_ms, capabilities } => {
                Self::Welcome { capabilities, room_id: line(&room_id, 64), host, members: members(m), state: state.clean(), media: media.map(LoadMedia::clean), now_ms }
            }
            Self::Members { host, members: m } => Self::Members { host, members: members(m) },
            other => other,
        }
    }
}

/// One line without control or direction characters.
fn line(t: &str, max: usize) -> String {
    let hidden = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    let t: String = t.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).filter(|c| !hidden(*c)).collect();
    if crate::source::private_text(&t) { return String::new(); }
    t.trim().chars().take(max).collect::<String>().trim_end().to_owned()
}

/// A name as the others see it.
#[must_use]
pub fn clean_name(t: &str) -> String {
    let t = line(t, MAX_NAME);
    if t.is_empty() { "Misafir".to_owned() } else { t }
}

fn position(s: f64) -> f64 {
    if s.is_finite() { s.clamp(0.0, 1e6) } else { 0.0 }
}

#[derive(Serialize, Deserialize)]
struct Frame {
    v: u8,
    #[serde(flatten)]
    msg: Msg,
}

pub(crate) fn encode(msg: Msg) -> std::io::Result<Vec<u8>> {
    let body = serde_json::to_vec(&Frame { v: VERSION, msg: msg.clean() })?;
    let len = u32::try_from(body.len()).ok().filter(|_| body.len() <= MAX_FRAME).ok_or(std::io::ErrorKind::InvalidData)?;
    let mut out = len.to_be_bytes().to_vec();
    out.extend(body);
    Ok(out)
}

pub(crate) async fn write(to: &mut (impl AsyncWrite + Unpin), msg: Msg) -> std::io::Result<()> {
    // Only our outgoing handshake advertises local features. Decoding an
    // old Join never adds a capability on behalf of the remote peer.
    let mut msg = msg;
    if let Msg::Join { capabilities, .. } = &mut msg {
        *capabilities |= CAP_SUBTITLE_SYNC;
    }
    to.write_all(&encode(msg)?).await?;
    to.flush().await
}

/// The next message, `None` for one this version does not know.
pub(crate) async fn read(from: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Option<Msg>> {
    let mut len = [0; 4];
    from.read_exact(&mut len).await?;
    let len = usize::try_from(u32::from_be_bytes(len)).unwrap_or(usize::MAX);
    if len > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; len];
    from.read_exact(&mut body).await?;
    // The error would repeat what was sent; it is not looked at.
    Ok(serde_json::from_slice::<Frame>(&body).ok().filter(|f| f.v == VERSION).map(|f| f.msg.clean()))
}

#[cfg(test)]
mod tests {
    use super::{clean_name, encode, read, LoadMedia, MediaIdentity, Msg, PeerId, SyncState, MAX_CHAT, MAX_FRAME};

    fn media(title: &str, e: u32) -> LoadMedia {
        LoadMedia {
            gen: 1,
            identity: MediaIdentity { imdb_id: Some("tt0944947".into()), title: title.into(), series: true, season: Some(1), episode: Some(e), release_filename: Some("benim.mkv".into()), ..MediaIdentity::default() },
            title: title.into(), season: Some(1), episode: Some(e), source: None, start_pos_s: f64::MAX,
        }
    }

    #[tokio::test]
    async fn sync_actor_is_optional_bounded_and_ignored_by_legacy_readers() {
        let old = br#"{"v":1,"t":"sync_state","state":{"seq":7,"playing":true,"pos_s":2530.0,"sent_at_ms":5,"rate":1.0}}"#;
        let mut bytes = u32::try_from(old.len()).unwrap().to_be_bytes().to_vec();
        bytes.extend_from_slice(old);
        let Some(Msg::SyncState { state, actor: None, .. }) = read(&mut bytes.as_slice()).await.unwrap() else { panic!() };
        let frame = |actor| encode(Msg::SyncState { state, by: None, media_gen: None, actor }).unwrap();
        assert!(!String::from_utf8_lossy(&frame(None)).contains("\"actor\""));

        let bytes = frame(Some(format!("\u{202e}{}", "ş".repeat(40))));
        let Some(Msg::SyncState { actor, .. }) = read(&mut bytes.as_slice()).await.unwrap() else { panic!() };
        assert_eq!(actor, Some("ş".repeat(super::MAX_NAME)));

        #[derive(serde::Deserialize)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum Legacy { SyncState { state: SyncState, by: Option<PeerId>, media_gen: Option<u64> } }
        let Legacy::SyncState { state: received, by, media_gen } = serde_json::from_slice(&bytes[4..]).unwrap();
        assert_eq!((received, by, media_gen), (state, None, None));
    }

    #[tokio::test]
    async fn messages_arrive_cleaned_and_bounded() {
        let state = SyncState { seq: 3, playing: true, pos_s: -4.0, sent_at_ms: 5, rate: 900.0, beat: false };
        let sent = Msg::LoadMedia { media: media("Dizi\u{202e}\n1", 2), state };
        let bytes = encode(sent).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("benim.mkv"));
        let Some(Msg::LoadMedia { media: m, state: s }) = read(&mut bytes.as_slice()).await.unwrap() else { panic!() };
        assert_eq!((m.title.as_str(), m.start_pos_s, s.pos_s, s.rate), ("Dizi 1", 1e6, 0.0, 4.0));

        let raw = |t: &str| [&u32::try_from(t.len()).unwrap().to_be_bytes()[..], t.as_bytes()].concat();
        assert_eq!(read(&mut raw(r#"{"v":1,"t":"leave"}"#).as_slice()).await.unwrap(), Some(Msg::Leave));
        let old = raw(r#"{"v":1,"t":"join","display_name":"A","app_version":"1","secret":""}"#);
        assert!(matches!(read(&mut old.as_slice()).await.unwrap(), Some(Msg::Join { capabilities: 0, .. })));
        let old = raw(r#"{"v":1,"t":"ready","media_gen":1,"buffered":false}"#);
        assert!(matches!(read(&mut old.as_slice()).await.unwrap(), Some(Msg::Ready { status:None, buffered:false, .. })));
        let old = raw(r#"{"v":1,"t":"pong","t0_ms":11,"server_ms":40}"#);
        assert!(matches!(read(&mut old.as_slice()).await.unwrap(), Some(Msg::Pong { sent_ms:None, .. })));
        // Unknown messages and versions are passed over, not fatal.
        for t in [r#"{"v":1,"t":"later"}"#, r#"{"v":2,"t":"leave"}"#, "[]"] {
            assert_eq!(read(&mut raw(t).as_slice()).await.unwrap(), None, "{t}");
        }
        let too_long = u32::try_from(MAX_FRAME + 1).unwrap().to_be_bytes();
        assert!(read(&mut too_long.as_slice()).await.is_err());
        let Some(Msg::Chat { text, .. }) = read(&mut encode(Msg::Chat { from: None, text: "ş".repeat(9_000) }).unwrap().as_slice()).await.unwrap() else { panic!() };
        assert_eq!(text.chars().count(), MAX_CHAT);
        assert_eq!(clean_name(" \n\u{200b} "), "Misafir");
    }

    #[test]
    fn metadata_never_carries_hidden_links_or_credentials() {
        let state = SyncState { seq: 1, playing: false, pos_s: 0., sent_at_ms: 0, rate: 1., beat: false };
        for raw in ["https://cdn.example/v", "https%3A%2F%2Fcdn.example", "Coo\u{200b}kie: test", "API-Key: test", "Bearer test"] {
            assert_eq!(clean_name(raw), "Misafir");
            let m = media(raw, 1).clean();
            assert!(m.title.is_empty() && m.identity.title.is_empty());
            for frame in [Msg::Chat { from: None, text: raw.into() },
                Msg::SyncState { state, by: None, media_gen: None, actor: Some(raw.into()) }] {
                let bytes = encode(frame).unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains(raw));
            }
        }
    }

    #[test]
    fn conflicting_ids_are_not_the_same_episode() {
        let mut a = media("Film", 1);
        a.identity.imdb_id = None;
        a.identity.tmdb_id = Some("1".into());
        let mut b = a.clone();
        b.identity.tmdb_id = Some("2".into());
        assert!(!a.same(&b));
    }

    #[test]
    fn the_same_episode_is_recognised_from_another_source() {
        assert!(media("Game of Thrones", 1).same(&media("Taht Oyunları", 1)));
        assert!(!media("Game of Thrones", 1).same(&media("Game of Thrones", 2)));
        let plain = |t: &str| LoadMedia { identity: MediaIdentity { title: t.into(), ..MediaIdentity::default() }, season: None, episode: None, ..media(t, 0) };
        assert!(plain("Film").same(&plain("film")) && !plain("Film").same(&plain("Film 2")));
    }

    #[test]
    fn positions_run_only_while_playing() {
        let s = SyncState { seq: 0, playing: true, pos_s: 10.0, sent_at_ms: 1_000, rate: 1.5, beat: false };
        assert!((s.at(3_000) - 13.0).abs() < 1e-9 && (s.at(500) - 10.0).abs() < 1e-9);
        assert!((SyncState { playing: false, ..s }.at(3_000) - 10.0).abs() < 1e-9);
        let id = PeerId([7; 32]);
        assert_eq!(id.to_string().parse(), Ok(id));
        assert!("7".parse::<PeerId>().is_err() && "ş".repeat(32).parse::<PeerId>().is_err());
    }
}
