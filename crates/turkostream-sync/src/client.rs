//! Talks to the server, which knows a vault's address, its revision and nothing else.

use std::time::Duration;

use reqwest::header::{CONTENT_LENGTH, IF_MATCH, IF_NONE_MATCH};
use reqwest::{StatusCode, Url};

use crate::{State, SyncEnvelope, SyncError, SyncSnapshot, VaultKeys, MAX_ENVELOPE};

/// Times another device may write first before giving up for now.
const TRIES: usize = 5;

/// The server's address in its plain form. Only this computer may do without TLS.
///
/// # Errors
/// It is not such an address.
pub fn check_endpoint(text: &str) -> Result<Url, SyncError> {
    let mut u = Url::parse(text.trim()).map_err(|_| SyncError::BadEndpoint)?;
    let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let safe = u.scheme() == "https" || (u.scheme() == "http" && local);
    if !safe || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() || u.query().is_some() || u.fragment().is_some() {
        return Err(SyncError::BadEndpoint);
    }
    let path = u.path().trim_end_matches('/').to_owned();
    u.set_path(&path);
    Ok(u)
}

/// Which server and vault. Nothing of it is shown by `Debug`.
pub struct Client {
    http: reqwest::Client,
    vault: Url,
    keys: VaultKeys,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Client(gizli)")
    }
}

/// What a sync ended with.
#[derive(Debug, Clone, PartialEq)]
pub struct Synced {
    pub rev: u64,
    pub snapshot: SyncSnapshot,
    /// Something of this device's went up.
    pub pushed: bool,
}

enum Fetched {
    Unchanged,
    Missing,
    Found(u64, Box<SyncSnapshot>),
}

fn status(s: StatusCode) -> SyncError {
    match s {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => SyncError::Refused,
        StatusCode::PAYLOAD_TOO_LARGE => SyncError::TooLarge,
        s => SyncError::Status(s.as_u16()),
    }
}

/// The error's own text names the address, which is the vault's.
fn lost(_: reqwest::Error) -> SyncError {
    SyncError::Unreachable
}

impl Client {
    /// # Errors
    /// The address is not usable.
    pub fn new(endpoint: &str, keys: VaultKeys) -> Result<Self, SyncError> {
        let mut vault = check_endpoint(endpoint)?;
        let path = format!("{}/v1/vault/{}", vault.path().trim_end_matches('/'), keys.vault_id);
        vault.set_path(&path);
        let http = reqwest::Client::builder()
            // The token goes to the server the user named, nowhere else.
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(lost)?;
        Ok(Self { http, vault, keys })
    }

    async fn get(&self, known: u64) -> Result<Fetched, SyncError> {
        let mut req = self.http.get(self.vault.clone()).bearer_auth(&self.keys.auth_token);
        if known > 0 {
            req = req.header(IF_NONE_MATCH, format!("\"{known}\""));
        }
        let mut res = req.send().await.map_err(lost)?;
        match res.status() {
            StatusCode::NOT_MODIFIED if known > 0 => return Ok(Fetched::Unchanged),
            StatusCode::NOT_FOUND => return Ok(Fetched::Missing),
            StatusCode::OK => {}
            s => return Err(status(s)),
        }
        let mut body = Vec::new();
        while let Some(part) = res.chunk().await.map_err(lost)? {
            if body.len() + part.len() > MAX_ENVELOPE {
                return Err(SyncError::TooLarge);
            }
            body.extend_from_slice(&part);
        }
        let e: SyncEnvelope = serde_json::from_slice(&body).map_err(|_| SyncError::Unreadable)?;
        Ok(Fetched::Found(e.rev, Box::new(e.open(&self.keys)?)))
    }

    /// Writes revision `over + 1`. `false`: another device was faster.
    async fn put(&self, over: u64, s: &SyncSnapshot) -> Result<bool, SyncError> {
        let body = serde_json::to_vec(&SyncEnvelope::seal(&self.keys, over + 1, s)?).map_err(|_| SyncError::Crypto)?;
        let res = self
            .http
            .put(self.vault.clone())
            .bearer_auth(&self.keys.auth_token)
            .header(IF_MATCH, format!("\"{over}\""))
            .header(CONTENT_LENGTH, body.len())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(lost)?;
        match res.status() {
            s if s.is_success() => Ok(true),
            StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => Ok(false),
            s => Err(status(s)),
        }
    }
}

/// Brings `mine` (from [`State::collect`]) and the vault together. `joining`: the
/// code came from another device, so its vault has to be there already.
///
/// # Errors
/// The server cannot be used, or the vault cannot be read. Nothing was changed.
pub async fn sync(client: &Client, state: &State, mine: &SyncSnapshot, now: i64, joining: bool) -> Result<Synced, SyncError> {
    let mut known = state.rev;
    for _ in 0..TRIES {
        let (rev, theirs) = match client.get(known).await? {
            Fetched::Unchanged => (known, state.merged.clone()),
            Fetched::Missing if joining => return Err(SyncError::NoVault),
            Fetched::Missing => (0, SyncSnapshot::default()),
            Fetched::Found(rev, s) => (rev, *s),
        };
        let mut snapshot = mine.merge(&theirs);
        snapshot.prune(now);
        if rev > 0 && snapshot == theirs {
            return Ok(Synced { rev, snapshot, pushed: false });
        }
        if client.put(rev, &snapshot).await? {
            return Ok(Synced { rev: rev + 1, snapshot, pushed: true });
        }
        known = 0;
    }
    Err(SyncError::Busy)
}

#[cfg(test)]
mod tests {
    use super::{check_endpoint, sync, Client};
    use crate::{Local, PairingCode, State, SyncError, SyncSnapshot, Times};
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The Worker's rules in a few lines, plus a log of what it was asked.
    #[derive(Default)]
    struct Server {
        rev: u64,
        body: Vec<u8>,
        auth: String,
        log: Vec<String>,
        /// Written by "another device" just before the next PUT.
        ambush: Option<Vec<u8>>,
    }

    fn answer(s: &mut Server, head: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let find = |name: &str| head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_owned())).unwrap_or_default();
        let method = head.split(' ').next().unwrap_or_default().to_owned();
        let auth = find("authorization");
        if !s.auth.is_empty() && s.auth != auth { return (401, Vec::new()); }
        let code = if method == "GET" {
            if s.rev == 0 { 404 } else if find("if-none-match") == format!("\"{}\"", s.rev) { 304 } else { 200 }
        } else {
            if let Some(b) = s.ambush.take() {
                s.rev += 1;
                s.body = b;
            }
            if find("if-match") == format!("\"{}\"", s.rev) {
                s.rev += 1;
                s.auth = auth;
                s.body = body.to_vec();
                200
            } else { 409 }
        };
        s.log.push(format!("{method} {code}"));
        (code, if code == 200 && method == "GET" { s.body.clone() } else { Vec::new() })
    }

    async fn serve(state: Arc<Mutex<Server>>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let state = state.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let end = loop {
                        let mut part = [0; 4096];
                        let n = c.read(&mut part).await.unwrap_or(0);
                        if n == 0 { return; }
                        buf.extend_from_slice(&part[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break i + 4; }
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let len: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|n| n.trim().parse().ok())).unwrap_or(0);
                    while buf.len() < end + len {
                        let mut part = [0; 4096];
                        let n = c.read(&mut part).await.unwrap_or(0);
                        if n == 0 { return; }
                        buf.extend_from_slice(&part[..n]);
                    }
                    let (code, body) = answer(&mut state.lock().unwrap(), &head, &buf[end..]);
                    let _ = c.write_all(format!("HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()).as_bytes()).await;
                    let _ = c.write_all(&body).await;
                });
            }
        });
        at
    }

    fn pref(k: &str) -> Local {
        Local { preferences: [(k.to_owned(), json!(true))].into(), ..Local::default() }
    }

    fn at(now: i64) -> Times {
        Times { now, first: now, ..Times::default() }
    }

    #[tokio::test]
    async fn a_conflict_is_fetched_merged_and_written_again() {
        let server = Arc::new(Mutex::new(Server::default()));
        let url = serve(server.clone()).await;
        let keys = PairingCode::generate().unwrap().keys().unwrap();
        let client = Client::new(&url, keys.clone()).unwrap();
        let mine = State::default().collect(&pref("a"), &at(10));
        assert_eq!(sync(&client, &State::default(), &mine, 10, true).await, Err(SyncError::NoVault), "a code nobody has used");
        let first = sync(&client, &State::default(), &mine, 10, false).await.unwrap();
        assert_eq!((first.rev, first.pushed), (1, true));

        // Another device writes between this one's GET and PUT.
        let theirs = SyncSnapshot::merge(&first.snapshot, &State::default().collect(&pref("b"), &at(11)));
        server.lock().unwrap().ambush = Some(serde_json::to_vec(&crate::SyncEnvelope::seal(&keys, 2, &theirs).unwrap()).unwrap());
        let state = State::settled(1, first.snapshot, &pref("a"), &pref("a"));
        let mut has = pref("a");
        has.preferences.extend(pref("c").preferences);
        let mine = state.collect(&has, &at(12));
        server.lock().unwrap().log.clear();
        let done = sync(&client, &state, &mine, 12, false).await.unwrap();
        assert_eq!(server.lock().unwrap().log, ["GET 304", "PUT 409", "GET 200", "PUT 200"]);
        assert_eq!(done.rev, 3);
        assert_eq!(done.snapshot.preferences.keys().collect::<Vec<_>>(), ["a", "b", "c"]);

        // Nothing new: one small question.
        let state = State::settled(3, done.snapshot.clone(), &has, &has);
        server.lock().unwrap().log.clear();
        let again = sync(&client, &state, &state.collect(&has, &at(13)), 13, false).await.unwrap();
        assert_eq!((again.pushed, again.snapshot), (false, done.snapshot));
        assert_eq!(server.lock().unwrap().log, ["GET 304"]);

        // The server saw neither names nor values.
        let s = server.lock().unwrap();
        assert!(!String::from_utf8_lossy(&s.body).contains("preferences"));
    }

    #[tokio::test]
    async fn errors_do_not_name_the_vault() {
        let server = Arc::new(Mutex::new(Server { rev: 1, auth: "Bearer x".into(), ..Server::default() }));
        let url = serve(server).await;
        let keys = PairingCode::generate().unwrap().keys().unwrap();
        let empty = SyncSnapshot::default();
        let refused = sync(&Client::new(&url, keys.clone()).unwrap(), &State::default(), &empty, 1, false).await.unwrap_err();
        assert_eq!(refused, SyncError::Refused);
        let gone = Client::new("http://127.0.0.1:9", keys.clone()).unwrap();
        let lost = sync(&gone, &State::default(), &empty, 1, false).await.unwrap_err();
        for text in [refused.to_string(), format!("{refused:?}"), lost.to_string(), format!("{lost:?}"), format!("{gone:?}")] {
            assert!(!text.contains(&keys.vault_id) && !text.contains(&keys.auth_token) && !text.contains("127.0.0.1"), "{text}");
        }
    }

    #[test]
    fn only_this_computer_may_do_without_tls() {
        for ok in ["https://sync.example.workers.dev", " https://h.example/alt/yol/ ", "http://localhost:8787", "http://127.0.0.1:1", "http://[::1]:8787"] {
            assert!(check_endpoint(ok).is_ok(), "{ok}");
        }
        for bad in ["", "sync.example", "http://sync.example", "http://192.168.1.5", "http://localhost.example", "ftp://localhost", "https://a:b@h.example", "https://h.example/?x=1", "file:///c:/x"] {
            assert_eq!(check_endpoint(bad), Err(SyncError::BadEndpoint), "{bad}");
        }
        let keys = PairingCode::generate().unwrap().keys().unwrap();
        let c = Client::new("https://h.example/alt/", keys.clone()).unwrap();
        assert_eq!(c.vault.as_str(), format!("https://h.example/alt/v1/vault/{}", keys.vault_id));
    }
}
