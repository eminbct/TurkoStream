//! Requests to the TorBox API.

use std::collections::{HashMap, HashSet};

use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{redirect, Client, RequestBuilder, Url};
use serde_json::{json, Value};

use super::types::{Account, Cached, Item, Kind, TorBoxError};
use crate::json::{flag, shape, text, whole};
use crate::stremio::{info_hash, is_local, Limits};
use crate::{http, Secret, SourceError};

const API: &str = "https://api.torbox.app/";
const PAGE: usize = 200;
/// Stops a server that keeps sending new rows for ever.
const MAX_PAGES: usize = 100;
const HASHES: usize = 100;
/// The form holds a magnet built here and fixed words, never this line.
const BOUNDARY: &str = "turkostream-form-5b0c1f";

/// One TorBox account. `Debug` does not show its key.
#[derive(Clone, Debug)]
pub struct TorBox {
    http: Client,
    base: Url,
    key: Secret,
    /// `Bearer …`, marked sensitive.
    bearer: HeaderValue,
    body: usize,
}

impl TorBox {
    /// # Errors
    /// `BadKey` when the key cannot be one; the TLS stack could not be set up.
    pub fn new(key: &Secret, limits: Limits) -> Result<Self, TorBoxError> {
        Self::at(API, key, limits)
    }

    /// Another server that speaks this API. Plain http is for this machine and
    /// the local network only.
    ///
    /// # Errors
    /// As [`TorBox::new`]; `Insecure` and `BadAddress` for `base`.
    pub fn at(base: &str, key: &Secret, limits: Limits) -> Result<Self, TorBoxError> {
        let base = Url::parse(base).map_err(|_| SourceError::BadAddress)?;
        if base.scheme() != "https" && !(base.scheme() == "http" && is_local(&base)) {
            return Err(SourceError::Insecure.into());
        }
        let key = key.expose().trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(TorBoxError::BadKey);
        }
        let mut bearer = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| TorBoxError::BadKey)?;
        bearer.set_sensitive(true);
        // The key is in the header and, for links, in the query: no redirect
        // may carry it to another address.
        let http = http::client(limits.connect, limits.total, redirect::Policy::none())?;
        Ok(Self { http, base, key: Secret::new(key), bearer, body: limits.body })
    }

    /// Also the check for a newly entered key.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn account(&self) -> Result<Account, TorBoxError> {
        let v = self.get("user/me", &[]).await?;
        Account::read(&v).ok_or_else(|| odd("user/me", "plan", &v))
    }

    /// Everything in one library, in the order TorBox lists it. `fresh`
    /// skips TorBox's own short-lived copy of the list.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn library(&self, kind: Kind, fresh: bool) -> Result<Vec<Item>, TorBoxError> {
        let path = format!("{}/mylist", kind.path());
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for page in 0..MAX_PAGES {
            let query = [("offset", (page * PAGE).to_string()), ("limit", PAGE.to_string()), ("bypass_cache", fresh.to_string())];
            let rows = match self.get(&path, &query).await {
                Ok(Value::Array(rows)) => rows,
                // An empty library is `null`, or "not found".
                Ok(Value::Null) | Err(TorBoxError::NotFound) => break,
                Ok(v) => return Err(odd(&path, "data: list", &v)),
                Err(e) => return Err(e),
            };
            let before = seen.len();
            // Pages may overlap: a page can hold one row more than asked, and
            // the list moves when something is added meanwhile.
            items.extend(rows.iter().filter_map(|r| Item::read(kind, r)).filter(|i| seen.insert(i.id)));
            if rows.len() < PAGE || seen.len() == before {
                break;
            }
        }
        Ok(items)
    }

    /// `None`: it is not in the library (any more).
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn item(&self, kind: Kind, id: u64) -> Result<Option<Item>, TorBoxError> {
        let query = [("id", id.to_string()), ("bypass_cache", "true".to_owned())];
        let path = format!("{}/myitem", kind.path());
        match self.get(&path, &query).await {
            Ok(Value::Null) | Err(TorBoxError::NotFound) => Ok(None),
            Ok(v) => Item::read(kind, &v).map(Some).ok_or_else(|| odd(&path, "id", &v)),
            Err(e) => Err(e),
        }
    }

    /// Which of these torrents TorBox holds, by lower-case hash. What is
    /// missing from the answer is not cached. Adds nothing to the account.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn cached(&self, hashes: &[&str], files: bool) -> Result<HashMap<String, Cached>, TorBoxError> {
        let mut wanted: Vec<String> = hashes.iter().filter_map(|h| info_hash(h)).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let mut found = HashMap::new();
        for part in wanted.chunks(HASHES) {
            let path = "torrents/checkcached";
            let url = self.url(path, &[("format", "list".to_owned()), ("list_files", files.to_string())]);
            match self.send(path, self.http.post(url).json(&json!({ "hashes": part }))).await? {
                Value::Array(rows) => found.extend(rows.iter().filter_map(Cached::read).map(|c| (c.hash.clone(), c))),
                Value::Null => {}
                // Nothing cached may come as `{}` in either format.
                Value::Object(rows) => found.extend(rows.values().filter_map(Cached::read).map(|c| (c.hash.clone(), c))),
                v => return Err(odd(path, "data: list or object", &v)),
            }
        }
        Ok(found)
    }

    /// Puts a torrent TorBox already holds into the library. One it does not
    /// hold is `NotCached` and nothing is downloaded; there is no way to ask
    /// for more here.
    ///
    /// Trackers are not sent: a cached torrent needs none, and theirs can hold
    /// a private passkey.
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn add_cached(&self, hash: &str) -> Result<Item, TorBoxError> {
        let hash = info_hash(hash).ok_or(TorBoxError::Refused)?;
        let magnet = format!("magnet:?xt=urn:btih:{hash}");
        let form = form(&[("magnet", &magnet), ("add_only_if_cached", "true"), ("as_queued", "false"), ("allow_zip", "false"), ("details", "true")]);
        let path = "torrents/createtorrent";
        let request = self.http.post(self.url(path, &[])).header(CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}")).body(form);
        let v = match self.send(path, request).await {
            // Already in the library.
            Err(TorBoxError::Other(code)) if code == "DUPLICATE_ITEM" => {
                return self.library(Kind::Torrent, true).await?.into_iter().find(|i| i.hash.as_deref() == Some(&hash)).ok_or(TorBoxError::NotFound);
            }
            other => other?,
        };
        let id = whole(&v, "torrent_id").ok_or_else(|| odd(path, "torrent_id", &v))?;
        if let Some(item) = v.get("details").and_then(|d| Item::read(Kind::Torrent, d)).filter(|i| i.id == id && i.ready && !i.files.is_empty()) {
            return Ok(item);
        }
        self.item(Kind::Torrent, id).await?.ok_or(TorBoxError::NotFound)
    }

    /// A download link for one file. It works for a limited time and holds the
    /// API key itself (`https://….tb-cdn.st/dl/<id>?token=<key>`).
    ///
    /// # Errors
    /// See [`TorBoxError`].
    pub async fn link(&self, kind: Kind, item: u64, file: u64) -> Result<Secret, TorBoxError> {
        // This endpoint takes the key in the query only, so its address never
        // leaves this function; `redirect` stays off for the same reason.
        let query = [
            ("token", self.key.expose().to_owned()),
            (kind.id_field(), item.to_string()),
            ("file_id", file.to_string()),
            ("zip_link", "false".to_owned()),
            ("redirect", "false".to_owned()),
        ];
        let path = format!("{}/requestdl", kind.path());
        let v = self.get(&path, &query).await?;
        let url = v.as_str().and_then(|s| Url::parse(s.trim()).ok()).ok_or_else(|| odd(&path, "data: address", &v))?;
        // The player gets this address: it must be a file on a server. It
        // holds the key: the file server takes it as `token` and answers 400
        // without it.
        let safe = url.scheme() == "https" || (url.scheme() == "http" && is_local(&url) && is_local(&self.base));
        if !safe {
            return Err(odd(&path, "data: https address", &v));
        }
        // TorBox's own address for the item, not the file server's.
        if url.path().ends_with("/requestdl") {
            return Err(odd(&path, "data: address of the file", &v));
        }
        Ok(Secret::new(url))
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!("/v1/api/{path}"));
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, TorBoxError> {
        self.send(path, self.http.get(self.url(path, query))).await
    }

    /// Sends with the key and unwraps `{success, error, detail, data}`.
    /// `detail` is the server's own prose and is never passed on.
    async fn send(&self, path: &str, request: RequestBuilder) -> Result<Value, TorBoxError> {
        let res = request.header(AUTHORIZATION, self.bearer.clone()).send().await.map_err(SourceError::from)?;
        let status = res.status();
        if status.is_redirection() {
            return Err(SourceError::Redirect.into());
        }
        let retry_after = http::retry_after(&res);
        let body = http::body(res, self.body).await?;
        let mut v = match serde_json::from_slice::<Value>(&body) {
            Ok(v) => v,
            Err(e) => {
                // serde names the place and the kind of error, not the text.
                tracing::warn!(endpoint = path, status = status.as_u16(), bytes = body.len(), "torbox: not JSON: {e}");
                return Err(TorBoxError::from_status(status.as_u16(), retry_after));
            }
        };
        // "Nothing there" is a 404 with `success: true`.
        if flag(&v, "success") {
            tracing::debug!(endpoint = path, status = status.as_u16(), "torbox: {}", shape(&v));
            return Ok(v.get_mut("data").map(Value::take).unwrap_or_default());
        }
        let e = TorBoxError::from_code(&text(&v, "error").unwrap_or_default(), status.as_u16(), retry_after);
        tracing::warn!(endpoint = path, status = status.as_u16(), "torbox: {e}: {}", shape(&v));
        Err(e)
    }
}

/// An answer that is not as described. The log gets the endpoint, what was
/// looked for and the types that came, never a value.
fn odd(path: &str, wanted: &str, v: &Value) -> TorBoxError {
    tracing::warn!(endpoint = path, wanted, "torbox: unexpected answer: {}", shape(v));
    SourceError::BadResponse.into()
}

fn form(fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (name, value) in fields {
        out.push_str(&format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"));
    }
    out + &format!("--{BOUNDARY}--\r\n")
}
