//! Stremio addons and the TorBox library, shown as two providers beside the
//! `.cs3` ones and answering in the same shapes.
//!
//! A stream here is *lazy*: opening one can start work on the user's debrid
//! account and spend its limits. The answer to `loadLinks` therefore holds
//! `lazy:<key>` in place of an address. Nothing probes or warms such a link;
//! `open` turns the one that is about to play into a real address. Addresses
//! and headers stay in memory, behind [`Secret`].

use std::time::Instant;

use tokio::task::JoinSet;
use turkostream_sources::secret::SecretStore;
use turkostream_sources::stremio::{AddonClient, AddonUrl, Cache, Catalog, Limits, Manifest, Meta, MetaPreview, Origin, Stream, Streams, Subtitle, SubtitleQuery};
use turkostream_sources::torbox::{self, Account, File, Item as Entry, Kind as Library, Plan, Playable, Resolver, Source, TorBox, TorBoxError, Want};
use turkostream_sources::{media_id, MediaIdentity, Secret};

use super::home_cache::sensitive;
use super::pipeline::Found;
use super::sources::digest;
use super::{json, Arc, Ctx, Duration, HashMap, HashSet, Mutex, Path, PathBuf, Prov, Value, VecDeque};
use crate::catalog::database::{Database, StremioAddon};
use crate::services::opensubtitles::{self as os, Fit, SubResult};
use crate::services::secret_store::SealedSecrets;
use crate::state::AppState;
use crate::util::same_language;

pub(super) const STREMIO: &str = "Stremio eklentileri";
pub(super) const TORBOX: &str = "TorBox kütüphanem";
const STREMIO_PATH: &str = "stremio:";
const TORBOX_PATH: &str = "torbox:";
const TORBOX_KEY: &str = "torbox";
/// Links kept for playback; the oldest go first.
const LAZY_KEPT: usize = 8192;
/// Episodes whose streams came with the details of their show.
const EMBEDDED_KEPT: usize = 2048;
/// Subtitles taken per language from one addon.
const SUBS_PER_LANGUAGE: usize = 5;
const LIBRARY_KEEP: Duration = Duration::from_secs(60);

pub(super) fn names() -> [String; 2] {
    [STREMIO.to_owned(), TORBOX.to_owned()]
}

pub(super) fn handles(p: &Prov) -> bool {
    [STREMIO_PATH, TORBOX_PATH].iter().any(|r| p.path.as_path() == Path::new(r))
}

struct Addon {
    id: String,
    name: String,
    host: String,
    enabled: bool,
    /// `None`: the sealed address could not be read on this computer.
    url: Option<AddonUrl>,
    manifest: Manifest,
}

#[derive(Clone)]
enum Target {
    TorBox(Source),
    Link { url: Secret, headers: Vec<(String, Secret)> },
}

#[derive(Clone)]
struct Lazy {
    target: Target,
    last: Option<Playable>,
}

#[derive(Default)]
struct State {
    addons: Vec<Arc<Addon>>,
    resolver: Option<Arc<Resolver>>,
    account: Option<Result<Account, TorBoxError>>,
    /// The key is there but could not be read.
    locked: bool,
    lazy: HashMap<String, Lazy>,
    order: VecDeque<String>,
    runtimes: HashMap<String, i64>,
    embedded: HashMap<String, (Arc<Addon>, Streams)>,
    library: Option<(Instant, Vec<Entry>)>,
    /// Counts the user's changes of the TorBox account. What was asked for
    /// before one must not be written after it.
    generation: u64,
}

impl State {
    fn uses(&self, r: &Arc<Resolver>) -> bool {
        self.resolver.as_ref().is_some_and(|now| Arc::ptr_eq(now, r))
    }
}

/// An address the player can open now.
pub(super) struct Ready {
    pub url: Secret,
    pub headers: Vec<(String, Secret)>,
    pub seekable: Option<bool>,
    /// Known for certain only once TorBox chose the file.
    pub file: Option<File>,
}

pub(super) struct Fail {
    pub text: String,
    /// The account itself refuses: trying other sources is of no use.
    pub account: bool,
}

impl From<TorBoxError> for Fail {
    fn from(e: TorBoxError) -> Self {
        Self { text: e.to_string(), account: matches!(e, TorBoxError::BadKey | TorBoxError::Plan | TorBoxError::Quota { .. }) }
    }
}

/// One line of the addon list in the settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AddonRow {
    pub id: String,
    pub name: String,
    pub host: String,
    pub detail: String,
    pub enabled: bool,
    pub broken: bool,
}

/// An addon as the sync sees it. No address: it could not be read here.
#[derive(Debug)]
pub(super) struct SyncRow {
    pub id: String,
    pub name: String,
    pub host: String,
    pub enabled: bool,
    pub address: Option<Secret>,
}

/// The same address has the same id on every device.
pub(super) fn addon_id(url: &AddonUrl) -> String {
    digest(url.manifest_address().expose())[..24].to_owned()
}

pub(super) struct Remote {
    db: Database,
    secrets: SealedSecrets,
    client: Result<AddonClient, String>,
    st: Mutex<State>,
    /// The player's settings, for the subtitle languages.
    app: std::sync::OnceLock<Arc<AppState>>,
}

impl Remote {
    pub(super) fn new(db: Database) -> Self {
        let me = Self {
            secrets: SealedSecrets(db.clone()),
            db,
            client: AddonClient::new(Limits::default()).map_err(|e| e.to_string()),
            st: Mutex::default(),
            app: std::sync::OnceLock::new(),
        };
        me.read_addons();
        match me.secrets.get(TORBOX_KEY) {
            Ok(Some(key)) => me.st().resolver = TorBox::new(&key, Limits::default()).ok().map(|t| Arc::new(Resolver::new(t))),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("torbox key: {e}");
                me.st().locked = true;
            }
        }
        me
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn client(&self) -> Result<AddonClient, String> {
        self.client.clone()
    }

    fn resolver(&self) -> Option<Arc<Resolver>> {
        self.st().resolver.clone()
    }

    fn read_addons(&self) {
        let rows = self.db.stremio_addons().unwrap_or_else(|e| {
            tracing::warn!("addon list: {e}");
            Vec::new()
        });
        let addons = rows
            .into_iter()
            .map(|a| {
                let url = self.secrets.get(&secret_key(&a.id)).ok().flatten().and_then(|u| AddonUrl::parse(u.expose()).ok());
                let manifest = serde_json::from_str(&a.manifest_json).unwrap_or_default();
                Arc::new(Addon { id: a.id, name: a.name, host: a.host, enabled: a.enabled, url, manifest })
            })
            .collect();
        let mut st = self.st();
        st.addons = addons;
        st.embedded.clear();
    }

    /// The addons in use, in the user's order.
    fn active(&self) -> Vec<Arc<Addon>> {
        self.st().addons.iter().filter(|a| a.enabled && a.url.is_some()).cloned().collect()
    }

    /// The two providers, as far as there is something behind them.
    pub(super) fn provs(&self) -> Vec<Prov> {
        let prov = |name: &str, path: &str, sections: Vec<String>, has_main| Prov {
            name: name.to_owned(),
            engine: name.to_owned(),
            path: PathBuf::from(path),
            plugin: name.to_owned(),
            repo: String::new(),
            lang: String::new(),
            types: vec!["Movie".to_owned(), "TvSeries".to_owned()],
            has_main,
            sections,
        };
        let mut out = Vec::new();
        if !self.active().is_empty() {
            let sections: Vec<String> = self.sections().into_iter().map(|(n, ..)| n).collect();
            out.push(prov(STREMIO, STREMIO_PATH, sections.clone(), !sections.is_empty()));
        }
        if self.resolver().is_some() {
            out.push(prov(TORBOX, TORBOX_PATH, Vec::new(), true));
        }
        out
    }

    pub(super) fn prov(&self, name: &str) -> Option<Prov> {
        self.provs().into_iter().find(|p| p.name == name)
    }

    /// Catalogs that can be opened without a choice, each under its own title.
    fn sections(&self) -> Vec<(String, Arc<Addon>, Catalog)> {
        let mut out: Vec<(String, Arc<Addon>, Catalog)> = Vec::new();
        for a in self.active() {
            for c in a.manifest.catalogs.iter().filter(|c| c.browsable()) {
                let title = if c.name.is_empty() { &c.id } else { &c.name };
                let mut name = format!("{title} · {}", kind_name(&c.kind));
                for tail in [a.name.clone(), a.host.clone(), c.id.clone()] {
                    if out.iter().any(|(n, ..)| *n == name) {
                        name = format!("{name} · {tail}");
                    }
                }
                if out.iter().all(|(n, ..)| *n != name) {
                    out.push((name, a.clone(), c.clone()));
                }
            }
        }
        out
    }

    // ── Settings ────────────────────────────────────────────────────────────

    pub(super) fn addon_rows(&self) -> Vec<AddonRow> {
        self.st()
            .addons
            .iter()
            .map(|a| {
                let m = &a.manifest;
                let has = |r: &str| m.resources.iter().any(|x| x.name == r);
                let what = [(!m.catalogs.is_empty(), "Katalog"), (has("meta"), "Bilgi"), (has("stream"), "Kaynak"), (has("subtitles"), "Altyazı")];
                let detail = if a.url.is_none() {
                    "Adres bu bilgisayarda okunamadı, eklentiyi yeniden ekleyin".to_owned()
                } else {
                    what.iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect::<Vec<_>>().join(" · ")
                };
                AddonRow { id: a.id.clone(), name: a.name.clone(), host: a.host.clone(), detail, enabled: a.enabled, broken: a.url.is_none() }
            })
            .collect()
    }

    /// Adds the addon at `input`, or refreshes the one already there. Its name.
    pub(super) async fn add_addon(&self, input: &str) -> Result<String, String> {
        let url = AddonUrl::parse(input).map_err(|e| e.to_string())?;
        let manifest = self.client()?.manifest(&url).await.map_err(|e| e.to_string())?;
        if manifest.configuration_required {
            return Err("Bu eklenti önce kendi sitesinde ayarlanmalı. Ayarladıktan sonra verdiği adresi ekleyin.".to_owned());
        }
        let (address, id) = (url.manifest_address(), addon_id(&url));
        self.secrets.set(&secret_key(&id), &address).map_err(|e| e.to_string())?;
        self.save(&id, &url, &manifest)?;
        Ok(manifest.name)
    }

    fn save(&self, id: &str, url: &AddonUrl, m: &Manifest) -> Result<(), String> {
        let row = StremioAddon {
            id: id.to_owned(),
            name: m.name.clone(),
            host: url.host(),
            manifest_json: serde_json::to_string(m).map_err(|e| e.to_string())?,
            enabled: true,
            refreshed_at: chrono::Utc::now().timestamp(),
        };
        self.db.save_stremio_addon(&row, &m.id, &m.version).map_err(|e| e.to_string())?;
        self.read_addons();
        Ok(())
    }

    pub(super) async fn refresh_addon(&self, id: &str) -> Result<String, String> {
        let url = self.st().addons.iter().find(|a| a.id == id).and_then(|a| a.url.clone()).ok_or("Eklenti adresi okunamadı")?;
        let manifest = self.client()?.manifest(&url).await.map_err(|e| e.to_string())?;
        self.save(id, &url, &manifest)?;
        Ok(manifest.name)
    }

    pub(super) fn enable_addon(&self, id: &str, on: bool) -> Result<(), String> {
        self.db.set_stremio_addon_enabled(id, on).map_err(|e| e.to_string())?;
        self.read_addons();
        Ok(())
    }

    /// The addons with their addresses, for the encrypted sync only.
    pub(super) fn sync_rows(&self) -> Vec<SyncRow> {
        let row = |a: &Arc<Addon>| SyncRow { id: a.id.clone(), name: a.name.clone(), host: a.host.clone(), enabled: a.enabled, address: a.url.as_ref().map(AddonUrl::manifest_address) };
        self.st().addons.iter().map(row).collect()
    }

    /// The addons of `ids` first, in that order; the others keep theirs after them.
    pub(super) fn reorder(&self, ids: &[String]) -> Result<bool, String> {
        let now: Vec<String> = self.st().addons.iter().map(|a| a.id.clone()).collect();
        let mut new = now.clone();
        new.sort_by_key(|id| ids.iter().position(|x| x == id).unwrap_or(usize::MAX));
        if new == now { return Ok(false); }
        self.db.order_stremio_addons(&new).map_err(|e| e.to_string())?;
        self.read_addons();
        Ok(true)
    }

    /// The TorBox key as stored, for the encrypted sync only.
    pub(super) fn torbox_key(&self) -> Result<Option<Secret>, String> {
        self.secrets.get(TORBOX_KEY).map_err(|e| e.to_string())
    }

    /// The key as stored and the account's generation, of the same moment.
    pub(super) fn torbox_seen(&self) -> (Option<Secret>, u64) {
        let st = self.st();
        (self.secrets.get(TORBOX_KEY).ok().flatten(), st.generation)
    }

    /// Moves an addon one place up or down.
    pub(super) fn move_addon(&self, id: &str, down: bool) -> Result<(), String> {
        let Some(i) = self.st().addons.iter().position(|a| a.id == id) else { return Ok(()) };
        if down { self.place_addon(id, i + 1) } else { i.checked_sub(1).map_or(Ok(()), |to| self.place_addon(id, to)) }
    }

    /// Puts an addon at a place in the list. Its answers come first when it is first.
    pub(super) fn place_addon(&self, id: &str, to: usize) -> Result<(), String> {
        let mut ids: Vec<String> = self.st().addons.iter().map(|a| a.id.clone()).collect();
        let Some(i) = ids.iter().position(|x| x == id).filter(|&i| i != to && to < ids.len()) else { return Ok(()) };
        let moved = ids.remove(i);
        ids.insert(to, moved);
        self.db.order_stremio_addons(&ids).map_err(|e| e.to_string())?;
        self.read_addons();
        Ok(())
    }

    pub(super) fn remove_addon(&self, id: &str) -> Result<(), String> {
        self.db.delete_stremio_addon(id, &secret_key(id)).map_err(|e| e.to_string())?;
        self.read_addons();
        Ok(())
    }

    /// Checks a key with TorBox and keeps it only when it works.
    pub(super) async fn connect_torbox(&self, key: &str) -> Result<(), String> {
        let (key, api) = torbox_of(key)?;
        self.connect(&key, api).await
    }

    /// The user's own choice of an account: it wins over a sync under way.
    async fn connect(&self, key: &Secret, api: TorBox) -> Result<(), String> {
        let seen = {
            let mut st = self.st();
            st.generation += 1;
            st.generation
        };
        if !self.connect_if(key, api, seen).await? {
            return Err("TorBox hesabı bu sırada değiştirildi.".to_owned());
        }
        Ok(())
    }

    /// The same for the sync: `false`, and nothing written, when the user
    /// changed the account after `seen` (`torbox_seen`).
    pub(super) async fn connect_torbox_if(&self, key: &str, seen: u64) -> Result<bool, String> {
        let (key, api) = torbox_of(key)?;
        self.connect_if(&key, api, seen).await
    }

    async fn connect_if(&self, key: &Secret, api: TorBox, seen: u64) -> Result<bool, String> {
        let account = api.account().await.map_err(|e| e.to_string())?;
        // Checked and written under one lock.
        let mut st = self.st();
        if st.generation != seen {
            return Ok(false);
        }
        self.secrets.set(TORBOX_KEY, key).map_err(|e| e.to_string())?;
        st.generation += 1;
        st.resolver = Some(Arc::new(Resolver::new(api)));
        st.account = Some(Ok(account));
        st.locked = false;
        st.library = None;
        Ok(true)
    }

    pub(super) fn disconnect_torbox(&self) -> Result<(), String> {
        let mut st = self.st();
        st.generation += 1;
        self.secrets.delete(TORBOX_KEY).map_err(|e| e.to_string())?;
        (st.resolver, st.account, st.library, st.locked) = (None, None, None, false);
        st.lazy.retain(|_, l| matches!(l.target, Target::Link { .. }));
        Ok(())
    }

    /// Asks TorBox about the account again.
    pub(super) async fn check_account(&self) {
        let Some(r) = self.resolver() else { return };
        let account = r.api().account().await;
        let mut st = self.st();
        if st.uses(&r) {
            st.account = Some(account);
        }
    }

    /// Whether a key is stored, and what to say about it.
    pub(super) fn torbox_status(&self) -> (bool, String) {
        let st = self.st();
        if st.locked {
            return (false, "Kayıtlı anahtar bu bilgisayarda okunamadı, yeniden girin.".to_owned());
        }
        if st.resolver.is_none() {
            return (false, String::new());
        }
        let text = match &st.account {
            None => "Bağlı".to_owned(),
            Some(Err(e)) => e.to_string(),
            Some(Ok(a)) => account_text(a),
        };
        (true, text)
    }

    // ── Playback ────────────────────────────────────────────────────────────

    fn keep(&self, key: &str, target: Target) {
        let mut st = self.st();
        if st.lazy.insert(key.to_owned(), Lazy { target, last: None }).is_none() {
            st.order.push_back(key.to_owned());
        }
        while st.order.len() > LAZY_KEPT {
            if let Some(old) = st.order.pop_front() {
                st.lazy.remove(&old);
            }
        }
    }

    /// Whether TorBox can make a new address for this source. Any other
    /// address is the addon's: only a new list has the next one.
    pub(super) fn renewable(&self, key: &str) -> bool {
        self.st().lazy.get(key).is_some_and(|l| matches!(l.target, Target::TorBox(_)))
    }

    /// Only checkcached(list_files=true) for the selected torrent. Direct
    /// addon addresses may spend quota on a GET, so they are never touched.
    pub(super) async fn inspect(&self, link: &Value) -> Result<Option<File>, TorBoxError> {
        let Some(key) = link["lazy"].as_str() else { return Ok(None) };
        let (resolver, lazy) = {
            let st = self.st();
            (st.resolver.clone(), st.lazy.get(key).cloned())
        };
        match (resolver, lazy) {
            (Some(r), Some(Lazy { target: Target::TorBox(source), .. })) => r.inspect(&source).await,
            _ => Ok(None),
        }
    }

    /// The address of one source. With `renew`, the last one was refused by its
    /// server (it expired) and a new one is asked for.
    pub(super) async fn open(&self, key: &str, renew: bool) -> Result<Ready, Fail> {
        let lazy = self.st().lazy.get(key).cloned();
        let Some(lazy) = lazy else { return Err(Fail { text: "Kaynak listesi eskidi, bölümü yeniden açın.".to_owned(), account: false }) };
        match lazy.target {
            Target::TorBox(source) => {
                let Some(r) = self.resolver() else { return Err(Fail { text: "TorBox hesabı bağlı değil.".to_owned(), account: true }) };
                let p = match lazy.last.filter(|_| renew) {
                    Some(dead) => r.renew(&source, &dead).await?,
                    None => r.resolve(&source).await?,
                };
                let (url, file) = (p.url.clone(), Some(p.file.clone()));
                if let Some(l) = self.st().lazy.get_mut(key) {
                    l.last = Some(p);
                }
                Ok(Ready { url, headers: Vec::new(), seekable: None, file })
            }
            Target::Link { url, mut headers } => {
                let fail = |text| Fail { text, account: false };
                let to = self.client().map_err(fail)?.open(&url, &headers).await.map_err(|e| fail(e.to_string()))?;
                if to.moved {
                    // Meant for the first server only; these three name no user.
                    headers.retain(|(n, _)| ["user-agent", "referer", "origin"].iter().any(|k| n.eq_ignore_ascii_case(k)));
                }
                Ok(Ready { url: to.url, headers, seekable: Some(to.seekable), file: None })
            }
        }
    }

    // ── Answers ─────────────────────────────────────────────────────────────

    async fn stremio_page(&self, section: Option<&str>) -> Result<Value, String> {
        let all = self.sections();
        let Some((name, a, c)) = all.into_iter().find(|(n, ..)| section.is_none_or(|s| s == n)) else { return Ok(json!({ "sections": [] })) };
        let url = a.url.as_ref().ok_or("Eklenti adresi okunamadı")?;
        let items = self.client()?.catalog(url, &c.kind, &c.id, &[]).await.map_err(|e| format!("{}: {e}", a.name))?;
        let items: Vec<Value> = items.iter().map(|m| card(url, m)).collect();
        Ok(json!({ "sections": [{ "name": name, "items": items, "error": null }] }))
    }

    async fn stremio_search(&self, query: &str) -> Result<Value, String> {
        let client = self.client()?;
        let jobs = self
            .active()
            .into_iter()
            .flat_map(|a| a.manifest.catalogs.iter().filter(|c| c.searchable()).cloned().map(|c| (a.clone(), c)).collect::<Vec<_>>())
            .map(|(a, c)| {
                let (client, query) = (client.clone(), query.to_owned());
                async move {
                    let Some(url) = a.url.as_ref() else { return Err(String::new()) };
                    let found = client.catalog(url, &c.kind, &c.id, &[("search", &query)]).await.map_err(|e| format!("{}: {e}", a.name))?;
                    Ok(found.iter().map(|m| card(url, m)).collect::<Vec<_>>())
                }
            });
        let (mut lists, mut error) = (Vec::new(), None);
        for r in all(jobs).await {
            match r {
                Ok(found) => lists.push(found),
                Err(e) => error = error.or(Some(e)),
            }
        }
        let items = in_turn(lists, query);
        match error {
            Some(e) if items.is_empty() => Err(e),
            _ => Ok(json!({ "items": items })),
        }
    }

    async fn stremio_detail(&self, url: &str) -> Result<Value, String> {
        let (kind, id) = stremio_id(url).ok_or("Bilinmeyen içerik")?;
        let client = self.client()?;
        let mut error = "İçerik bilgisi veren bir eklenti yok (ör. Cinemeta).".to_owned();
        for a in self.active().into_iter().filter(|a| a.manifest.serves("meta", kind, id)) {
            let Some(base) = a.url.as_ref() else { continue };
            match client.meta(base, kind, id).await {
                Ok(Some(mut m)) => {
                    let v = detail(base, kind, id, &m);
                    if kind == "movie" {
                        if let Some(min) = m.runtime.as_deref().and_then(minutes) {
                            let mut st = self.st();
                            if st.runtimes.len() >= EMBEDDED_KEPT { st.runtimes.clear(); }
                            st.runtimes.insert(id.to_owned(), min * 60);
                        }
                    }
                    self.embed(&a, &mut m);
                    return Ok(v);
                }
                Ok(None) => error = "Eklenti bu içeriği bulamadı.".to_owned(),
                Err(e) => error = format!("{}: {e}", a.name),
            }
        }
        Err(error)
    }

    pub(super) fn follow(&self, app: &Arc<AppState>) {
        let _ = self.app.set(app.clone());
    }

    /// The subtitle languages worth a download: Turkish, English (what a
    /// translation starts from) and the ones chosen in the settings.
    fn sub_langs(&self) -> Vec<String> {
        let own = self.app.get().and_then(|a| a.with(|s, _| [s.preferred_subtitle_lang.clone(), s.remembered_sub_lang.clone()]).ok());
        ["tr", "en"].into_iter().map(str::to_owned).chain(own.into_iter().flatten().filter(|l| !l.is_empty() && l != "off")).collect()
    }

    /// The user lets file names go along with a subtitle search.
    fn shares_filename(&self) -> bool {
        self.app.get().is_some_and(|a| a.with(|s, _| s.smart_sub.share_filename).unwrap_or(false))
    }

    /// Streams that came with the details belong to their episodes.
    fn embed(&self, a: &Arc<Addon>, m: &mut Meta) {
        let mut st = self.st();
        if st.embedded.len() + m.videos.len() > EMBEDDED_KEPT {
            st.embedded.clear();
        }
        for v in &mut m.videos {
            if let Some(s) = v.streams.take() {
                st.embedded.insert(v.id.clone(), (a.clone(), s));
            }
        }
    }

    /// The addons that give streams for this title, in the user's order.
    pub(super) fn stream_addons(&self, kind: &str, id: &str) -> Vec<(String, String)> {
        self.active().iter().filter(|a| a.manifest.serves("stream", kind, id)).map(|a| (a.id.clone(), a.name.clone())).collect()
    }

    /// The id and the name of every addon in use.
    pub(super) fn addon_names(&self) -> Vec<(String, String)> {
        self.active().iter().map(|a| (a.id.clone(), a.name.clone())).collect()
    }

    /// `only`: one addon, by its id. `lead`: the user's order of the addons
    /// counts before the quality of what they list.
    pub(super) async fn stremio_links(self: Arc<Self>, data: &str, only: Option<&str>, lead: bool, found: Arc<Found>) -> Result<Value, String> {
        let (kind, id) = stremio_id(data).ok_or("Bilinmeyen içerik")?;
        let client = self.client()?;
        let identity = MediaIdentity::from_video_id(kind, id);
        let mut jobs: JoinSet<(Vec<Value>, Vec<String>)> = JoinSet::new();
        let embedded = self.st().embedded.get(id).cloned();
        // The one file this title has, when its details named it. Which of many
        // streams will play is not known yet, and none is waited for.
        let file = embedded.as_ref().and_then(|(_, s)| <&[Stream; 1]>::try_from(s.streams.as_slice()).ok()).map(|[s]| s.hints.clone());
        for (rank, (a, given)) in embedded
            .map(|(a, s)| (a, Some(s)))
            .into_iter()
            .chain(self.active().into_iter().filter(|a| a.manifest.serves("stream", kind, id)).map(|a| (a, None)))
            .filter(|(a, _)| only.is_none_or(|o| o == a.id))
            .enumerate()
        {
            let (me, client, found, identity) = (self.clone(), client.clone(), found.clone(), identity.clone());
            let (kind, id) = (kind.to_owned(), id.to_owned());
            jobs.spawn(async move {
                let Some(base) = a.url.as_ref() else { return Default::default() };
                let streams = match given {
                    Some(s) => s,
                    None => match client.streams(base, &kind, &id).await {
                        Ok(s) => s,
                        Err(e) => return (Vec::new(), vec![format!("{}: {e}", a.name)]),
                    },
                };
                let mut notices: Vec<String> = streams.notices.iter().map(|n| format!("{}: {}", a.name, one_line(&n.text))).collect();
                let mut links = me.links_of(&a, base, streams.streams, identity.as_ref(), &found, &mut notices).await;
                let duration = me.st().runtimes.get(&id).copied();
                for l in &mut links {
                    if l["duration_s"].is_null() && duration.is_some() { l["duration_s"] = json!(duration); }
                    l["rank"] = rank.into();
                    l["via"] = STREMIO.into();
                    if lead { l["lead"] = true.into(); }
                    found.add(false, l.clone());
                }
                (links, notices)
            });
        }
        if jobs.is_empty() {
            return Err("Kaynak veren bir eklenti yok (ör. AIOStreams, Torrentio, Comet).".to_owned());
        }
        let mut subs: JoinSet<()> = JoinSet::new();
        let langs = Arc::new(self.sub_langs());
        let fit = Arc::new(sub_fit(identity.as_ref(), file.as_ref().and_then(|h| h.filename.as_deref())));
        let query = Arc::new(file.map_or_else(SubtitleQuery::default, |h| SubtitleQuery {
            video_hash: h.video_hash,
            video_size: h.video_size,
            filename: h.filename.filter(|_| self.shares_filename()).map(|f| os::shareable_name(&f)).filter(|f| !f.is_empty()),
        }));
        for a in self.active().into_iter().filter(|a| a.manifest.serves("subtitles", kind, id)) {
            let (client, found, langs, kind, id) = (client.clone(), found.clone(), langs.clone(), kind.to_owned(), id.to_owned());
            let (fit, query) = (fit.clone(), query.clone());
            subs.spawn(async move {
                let Some(base) = a.url.as_ref() else { return };
                match client.subtitles(base, &kind, &id, &query).await {
                    Ok(list) => add_best_subs(&found, &list, &langs, &fit),
                    Err(e) => tracing::info!(addon = %a.name, "subtitles: {e}"),
                }
            });
        }
        let (mut links, mut notices) = (Vec::new(), Vec::new());
        while let Some(r) = jobs.join_next().await {
            let (l, n) = r.unwrap_or_default();
            links.extend(l);
            notices.extend(n);
        }
        while subs.join_next().await.is_some() {}
        if links.is_empty() {
            notices.dedup();
            return Err(if notices.is_empty() { "Eklentiler bu içerik için kaynak bulamadı.".to_owned() } else { notices.join("\n") });
        }
        let mut v = found.answer();
        v["completed"] = json!(true);
        Ok(v)
    }

    /// The playable streams of one addon as lazy links.
    async fn links_of(&self, a: &Addon, base: &AddonUrl, streams: Vec<Stream>, identity: Option<&MediaIdentity>, found: &Found, notices: &mut Vec<String>) -> Vec<Value> {
        let hashes: Vec<&str> = streams.iter().filter_map(|s| if let Origin::Torrent { info_hash, .. } = &s.origin { Some(info_hash.as_str()) } else { None }).collect();
        let resolver = self.resolver();
        // One request for the whole list. It adds nothing to the account.
        let held = match (&resolver, hashes.is_empty()) {
            (Some(r), false) => match r.available(&hashes).await {
                Ok(h) => Some(h),
                Err(e) => {
                    notices.push(e.to_string());
                    None
                }
            },
            _ => None,
        };
        if resolver.is_none() && !hashes.is_empty() {
            notices.push(format!("{}: torrent kaynakları için TorBox hesabı gerekir (Eklentiler > Stremio).", a.name));
        }
        let mut out = Vec::new();
        for s in streams {
            let h = &s.hints;
            let (key, target, cache) = match &s.origin {
                Origin::Link(url) => {
                    let key = digest(("link", &a.id, url.expose()));
                    (key, Target::Link { url: url.clone(), headers: h.request_headers.clone() }, s.cache)
                }
                Origin::Torrent { info_hash, file_idx, .. } => {
                    if resolver.is_none() {
                        continue;
                    }
                    let mut identity = identity.cloned().unwrap_or_default();
                    identity.release_filename.clone_from(&h.filename);
                    let want = Want::of(&identity, *file_idx);
                    let key = digest(("torrent", &a.id, info_hash, want.season, want.episode, &want.filename, want.file_idx));
                    let cache = held.as_ref().map_or(Cache::Unknown, |m| if m.contains(info_hash) { Cache::Ready } else { Cache::Missing });
                    (key, Target::TorBox(Source::Torrent { hash: info_hash.clone(), want }), cache)
                }
            };
            add_best_subs(found, &s.subtitles, &self.sub_langs(), &sub_fit(identity, h.filename.as_deref()));
            self.keep(&key, target);
            let about = format!("{} {}", s.name, s.description);
            let name = h.filename.as_deref().map(|f| base.clean(f)).filter(|f| !f.is_empty()).unwrap_or_else(|| one_line(&about));
            let mut l = link(&key, &name, &a.name, height_in(&[&name, &about]), cache, h.video_size, h.video_hash.as_deref());
            l["about"] = base.clean(&one_line(&about)).into();
            if let Some(release) = s.description.lines().next().map(str::trim).filter(|v| v.len() >= 8 && !v.contains("://")) {
                l["release"] = base.clean(release).into();
            }
            if h.drm { l["protected"] = true.into(); }
            if h.range_hint { l["rangeHint"] = true.into(); }
            if h.hls_vod { l["hlsVod"] = true.into(); }
            if let Some(seconds) = h.duration_s { l["duration_s"] = seconds.into(); }
            if let Some(filename) = &h.filename { l["filename"] = base.clean(filename).into(); }
            let (season, episode) = torbox::episode_of(&name);
            if let Some(id) = identity.filter(|id| id.series) {
                if id.episode.zip(episode).is_some_and(|(a,b)| i64::from(a) != b) ||
                    id.season.zip(season).is_some_and(|(a,b)| i64::from(a) != b) {
                    l["wrongEpisode"] = true.into();
                }
            }
            // The pack total is not evidence for an episode bitrate.
            let pack = identity.is_some_and(|id| id.series) && (episode.is_none() || h.filename.is_none() ||
                about.to_ascii_lowercase().split(|c: char| !c.is_alphanumeric()).any(|s| matches!(s,"complete"|"pack"|"collection")));
            l["singleFile"] = (!pack && h.video_size.is_some()).into();
            if let Origin::Torrent { info_hash, file_idx, .. } = &s.origin {
                // Only for telling copies apart: the hash itself stays out of the caches.
                l["torrent"] = digest(("same torrent", info_hash)).into();
                l["fileIdx"] = json!(file_idx);
                l["cacheProof"] = "torbox".into();
            } else if h.structured_cache { l["cacheProof"] = "structured".into(); }
            // A direct link of an addon without settings: anyone gets the same.
            if matches!(s.origin, Origin::Link(_)) && base.is_open() { l["open"] = true.into(); }
            out.push(l);
        }
        out
    }

    /// Everything TorBox has ready in the account.
    async fn library(&self) -> Result<Vec<Entry>, String> {
        if let Some((at, items)) = &self.st().library {
            if at.elapsed() < LIBRARY_KEEP {
                return Ok(items.clone());
            }
        }
        let (r, seen) = {
            let st = self.st();
            (st.resolver.clone().ok_or("TorBox hesabı bağlı değil.")?, st.generation)
        };
        let (mut items, mut error) = (Vec::new(), None);
        for part in all(Library::ALL.into_iter().map(|k| {
            let r = r.clone();
            async move { r.api().library(k, false).await }
        }))
        .await
        {
            match part {
                Ok(list) => items.extend(list.into_iter().filter(|i| i.ready)),
                Err(e) => error = Some(e),
            }
        }
        // Another account by now: this list is nobody's.
        let mut st = self.st();
        if !st.uses(&r) {
            return Err("TorBox hesabı bu sırada değiştirildi.".to_owned());
        }
        match error {
            Some(e) if items.is_empty() => Err(e.to_string()),
            _ => {
                if st.generation == seen {
                    st.library = Some((Instant::now(), items.clone()));
                }
                Ok(items)
            }
        }
    }

    async fn torbox_item(&self, url: &str) -> Result<(Entry, Option<u64>), String> {
        let (kind, id, file) = torbox_id(url).ok_or("Bilinmeyen içerik")?;
        let r = self.resolver().ok_or("TorBox hesabı bağlı değil.")?;
        let item = r.api().item(kind, id).await.map_err(|e| e.to_string())?.ok_or("Bu içerik artık TorBox kütüphanenizde yok.")?;
        Ok((item, file))
    }

    async fn torbox_links(&self, data: &str, found: &Found) -> Result<Value, String> {
        let (item, file) = self.torbox_item(data).await?;
        let file = item.files.iter().find(|f| Some(f.id) == file).ok_or("Dosya bulunamadı.")?;
        let key = digest(("library", library_name(item.kind), item.id, file.id));
        self.keep(&key, Target::TorBox(Source::Library { kind: item.kind, item: item.id, file: file.clone() }));
        let name = file_name(&file.name);
        let mut l = link(&key, name, "TorBox", height_in(&[name, &item.name]), Cache::Ready, Some(file.size), file.video_hash.as_deref());
        l["cacheProof"] = "torbox".into();
        l["singleFile"] = true.into();
        found.add(false, l);
        let mut v = found.answer();
        v["completed"] = json!(true);
        Ok(v)
    }
}

/// Answers for the engine: the same methods and shapes as a `.cs3` provider.
pub(super) async fn call(ctx: &Arc<Ctx>, p: &Prov, method: &str, params: Value, found: Option<Arc<Found>>) -> Result<Value, String> {
    let me = ctx.remote.clone();
    let text = |k: &str| params.get(k).and_then(Value::as_str).unwrap_or_default();
    let found = found.unwrap_or_default();
    let stremio = p.path.as_path() == Path::new(STREMIO_PATH);
    match (stremio, method) {
        (true, "mainPage") => me.stremio_page(params.get("section").and_then(Value::as_str)).await,
        (true, "search") => me.stremio_search(text("query")).await,
        (true, "load") => me.stremio_detail(text("url")).await,
        (true, "loadLinks") => me.stremio_links(text("data"), None, false, found).await,
        (false, "mainPage") => {
            let items: Vec<Value> = me.library().await?.iter().map(entry_card).collect();
            Ok(json!({ "sections": [{ "name": "Hazır dosyalar", "items": items, "error": null }] }))
        }
        (false, "search") => {
            let want = plain(text("query"));
            let items: Vec<Value> = me.library().await?.iter().filter(|i| plain(&i.name).contains(&want)).map(entry_card).collect();
            Ok(json!({ "items": items }))
        }
        (false, "load") => entry_detail(&me.torbox_item(text("url")).await?.0),
        (false, "loadLinks") => me.torbox_links(text("data"), &found).await,
        _ => Err("Bu sağlayıcı bunu desteklemiyor".to_owned()),
    }
}

fn torbox_of(key: &str) -> Result<(Secret, TorBox), String> {
    let key = Secret::new(key.trim());
    if key.is_empty() {
        return Err("API anahtarı boş".to_owned());
    }
    let api = TorBox::new(&key, Limits::default()).map_err(|e| e.to_string())?;
    Ok((key, api))
}

fn secret_key(id: &str) -> String {
    format!("addon:{id}")
}

/// Runs the jobs at once; the answers in the order of the jobs. Dropped with
/// the caller.
async fn all<T: Send + 'static>(jobs: impl IntoIterator<Item = impl std::future::Future<Output = T> + Send + 'static>) -> Vec<T> {
    let mut set = JoinSet::new();
    for (i, job) in jobs.into_iter().enumerate() {
        set.spawn(async move { (i, job.await) });
    }
    let mut out = Vec::new();
    while let Some(r) = set.join_next().await {
        out.extend(r.ok());
    }
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

fn link(key: &str, name: &str, source: &str, height: i64, cache: Cache, size: Option<u64>, hash: Option<&str>) -> Value {
    let cache = match cache {
        Cache::Ready => "ready",
        Cache::Missing => "missing",
        Cache::Unknown => "unknown",
    };
    json!({ "lazy": key, "url": format!("lazy:{key}"), "name": name, "source": source, "quality": height, "cache": cache, "size": size, "videoHash": hash })
}

/// What a subtitle is ranked against: the title, and the file when it is known.
fn sub_fit(identity: Option<&MediaIdentity>, filename: Option<&str>) -> Fit {
    Fit {
        season: identity.and_then(|i| i.season).unwrap_or(0),
        episode: identity.and_then(|i| i.episode).unwrap_or(0),
        series: identity.is_some_and(|i| i.series),
        release: filename.unwrap_or_default().to_owned(),
        ..Default::default()
    }
}

/// How well a listed subtitle suits the file, on the scale of every other
/// Turkish search. A cinema copy or half a film ends up last.
fn sub_score(s: &Subtitle, fit: &Fit) -> i32 {
    let name = s.label.clone().unwrap_or_else(|| s.id.clone());
    os::fit_score(&SubResult { release: name.clone(), name, lang: os::norm_lang3(&s.lang), ..Default::default() }, fit)
}

/// [`add_best_subs`] with nothing known about the file.
#[cfg(test)]
fn add_subs(found: &Found, list: &[Subtitle], langs: &[String]) {
    add_best_subs(found, list, langs, &Fit::default());
}

/// OpenSubtitles answers with over a hundred files in some forty languages and
/// the player downloads all it is given: only `langs` go on, the best fitting
/// ones of each. When none of them is there, the first language is kept, for
/// the translation.
fn add_best_subs(found: &Found, list: &[Subtitle], langs: &[String], fit: &Fit) {
    let wanted = |s: &&Subtitle| langs.iter().any(|l| same_language(&s.lang, l));
    let mut keep: Vec<&Subtitle> = list.iter().filter(wanted).collect();
    if keep.is_empty() {
        keep = list.iter().filter(|s| s.lang == list[0].lang).collect();
    }
    let mut best: HashMap<&str, VecDeque<&Subtitle>> = HashMap::new();
    let mut ranked: Vec<(i32, &Subtitle)> = keep.iter().map(|s| (sub_score(s, fit), *s)).collect();
    // Stable: equals stay in the order of the addon.
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    for (_, s) in ranked {
        let of = best.entry(s.lang.as_str()).or_default();
        if of.len() < SUBS_PER_LANGUAGE { of.push_back(s); }
    }
    // The languages keep their places; each place gets the next best of its own.
    for slot in keep {
        if let Some(s) = best.get_mut(slot.lang.as_str()).and_then(VecDeque::pop_front) {
            found.add(true, json!({ "url": s.url.expose(), "lang": s.lang, "name": s.label.as_deref().unwrap_or_default() }));
        }
    }
}

/// `stremio:<type>:<id>`; the id has colons of its own.
fn stremio_id(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix(STREMIO_PATH)?.split_once(':').filter(|(k, id)| !k.is_empty() && !id.is_empty())
}

const fn library_name(kind: Library) -> &'static str {
    match kind {
        Library::Torrent => "torrent",
        Library::Usenet => "usenet",
        Library::Web => "web",
    }
}

/// `torbox:<library>:<item>[:<file>]`
fn torbox_id(url: &str) -> Option<(Library, u64, Option<u64>)> {
    let mut parts = url.strip_prefix(TORBOX_PATH)?.split(':');
    let kind = parts.next()?;
    let kind = Library::ALL.into_iter().find(|k| library_name(*k) == kind)?;
    Some((kind, parts.next()?.parse().ok()?, parts.next().and_then(|f| f.parse().ok())))
}

fn kind_name(kind: &str) -> &str {
    match kind {
        "movie" => "Film",
        "series" => "Dizi",
        "anime" => "Anime",
        "channel" | "tv" => "Kanal",
        other => other,
    }
}

fn content_type(kind: &str) -> &'static str {
    match kind {
        "movie" => "Movie",
        "series" => "TvSeries",
        "anime" => "Anime",
        _ => "Live",
    }
}

/// Artwork that carries no key of the user. Poster services put it in the
/// address, and a poster address is kept in the history and the home screen;
/// such a picture gives way to the public one of the same title.
fn art(base: &AddonUrl, id: &str, what: &str, url: Option<&str>) -> String {
    match url {
        None => String::new(),
        Some(u) if !base.leaks_in(u) && !sensitive(u) && !keyed(u) => u.to_owned(),
        Some(_) => turkostream_sources::identity::imdb(id).map(|tt| format!("https://images.metahub.space/{what}/medium/{tt}/img")).unwrap_or_default(),
    }
}

/// A folder in the address that reads like a key (`/t0-abc…/`, a long mix of
/// letters and digits, a configuration). The file's own name is not looked at.
fn keyed(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let mut parts = path.split_once("://").map_or(path, |(_, p)| p).split('/');
    let host = parts.next().unwrap_or_default().to_ascii_lowercase();
    let dirs: Vec<&str> = parts.collect();
    let dirs = &dirs[..dirs.len().saturating_sub(1)];
    host.contains("ratingposterdb") || dirs.iter().any(|d| {
        let mut c = d.chars();
        let tier = c.next() == Some('t') && c.next().is_some_and(|c| c.is_ascii_digit()) && c.next() == Some('-');
        let mixed = d.bytes().any(|b| b.is_ascii_digit()) && d.bytes().any(|b| b.is_ascii_alphabetic());
        tier || d.contains(['=', '{', '|', ',', '%']) || d.len() >= 24 || (d.len() >= 12 && mixed)
    })
}

fn card(base: &AddonUrl, m: &MetaPreview) -> Value {
    json!({
        "url": format!("{STREMIO_PATH}{}:{}", m.kind, m.id),
        "name": m.name,
        "posterUrl": art(base, &m.id, "poster", m.poster.as_deref()),
        "type": content_type(&m.kind),
        "year": m.year,
        "score": score(m),
    })
}

fn score(m: &MetaPreview) -> Option<f64> {
    m.rating.as_deref().and_then(|r| r.trim().parse::<f64>().ok()).filter(|r| *r > 0.0)
}

/// `kind` and `id` are those asked for: an addon may answer with another id of
/// the same title.
fn detail(base: &AddonUrl, kind: &str, id: &str, m: &Meta) -> Value {
    let p = &m.preview;
    let data = |video: &str| format!("{STREMIO_PATH}{kind}:{video}");
    let mut v = json!({
        "url": data(id),
        "name": p.name,
        "posterUrl": art(base, id, "poster", p.poster.as_deref()),
        "backgroundPosterUrl": art(base, id, "background", p.background.as_deref()),
        "logoUrl": art(base, id, "logo", p.logo.as_deref()),
        "type": content_type(kind),
        "year": p.year,
        "duration": m.runtime.as_deref().and_then(minutes),
        "score": score(p),
        "tags": p.genres,
        "plot": p.description,
        "actors": m.cast.iter().map(|c| json!({ "name": c })).collect::<Vec<_>>(),
        "syncIds": { "imdb": turkostream_sources::identity::imdb(id), "tmdb": turkostream_sources::identity::tmdb(id) },
    });
    let numbered = m.videos.iter().any(|x| x.episode.is_some());
    if m.videos.is_empty() || (kind == "movie" && !numbered) {
        v["dataUrl"] = json!(data(m.default_video.as_deref().unwrap_or(id)));
    } else {
        v["episodes"] = m
            .videos
            .iter()
            .map(|x| {
                json!({
                    "name": x.title,
                    "season": x.season,
                    "episode": x.episode,
                    "data": data(&x.id),
                    "date": x.released,
                    "description": x.overview,
                    "posterUrl": x.thumbnail.as_deref().filter(|u| !base.leaks_in(u) && !sensitive(u)),
                })
            })
            .collect();
    }
    v
}

/// "2h 14min", "134 min", "2:14".
fn minutes(text: &str) -> Option<i64> {
    let numbers: Vec<i64> = text.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
    let hours = text.contains(':') || text.to_lowercase().contains('h');
    match numbers[..] {
        [h, m, ..] if hours => Some(h * 60 + m),
        [h] if hours => Some(h * 60),
        [m, ..] => Some(m),
        [] => None,
    }
    .filter(|m| (1..=1000).contains(m))
}

/// The greatest resolution the first telling text names.
fn height_in(texts: &[&str]) -> i64 {
    const SIZES: [(i64, &[&str]); 6] =
        [(2160, &["2160p", "4k", "uhd"]), (1440, &["1440p", "2k"]), (1080, &["1080p", "1080i", "fhd"]), (720, &["720p"]), (576, &["576p"]), (480, &["480p"])];
    texts
        .iter()
        .find_map(|t| {
            let t = t.to_lowercase();
            let words: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).collect();
            SIZES.iter().find(|(_, names)| names.iter().any(|n| words.contains(n))).map(|(h, _)| *h)
        })
        .unwrap_or(0)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// One list out of the answers of several catalogs. Films and series are
/// separate catalogs, so they take turns: one after the other would leave a
/// series behind every film. A title that is exactly the query comes first.
fn in_turn(lists: Vec<Vec<Value>>, query: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut lists: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut items = Vec::new();
    loop {
        let round: Vec<Value> = lists.iter_mut().filter_map(Iterator::next).collect();
        if round.is_empty() { break; }
        items.extend(round.into_iter().filter(|v| seen.insert(v["url"].to_string())));
    }
    let want = plain(query);
    items.sort_by_key(|v| plain(v["name"].as_str().unwrap_or_default()) != want);
    items
}

/// Letters and digits only, for comparing titles.
fn plain(text: &str) -> String {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn entry_url(i: &Entry) -> String {
    format!("{TORBOX_PATH}{}:{}", library_name(i.kind), i.id)
}

/// The work a library entry is about. Its name is a release or a file name:
/// "Some.Show.S01.1080p-GRP", which the title reader wants with spaces.
fn entry_title(i: &Entry) -> (String, media_id::Title) {
    let name = i.name.trim();
    let name = match name.rsplit_once('.') {
        Some((stem, ext)) if ["mkv", "mp4", "avi", "m4v", "ts", "m2ts", "webm", "mov"].iter().any(|e| ext.eq_ignore_ascii_case(e)) => stem,
        _ => name,
    };
    let t = if name.contains(' ') { media_id::parse_title(name) } else { media_id::parse_title(&name.replace(['.', '_'], " ")) };
    (if t.name.trim().is_empty() { i.name.clone() } else { t.name.clone() }, t)
}

/// One file is an episode when its name says so. "Part 1" of a film with a
/// year is not one.
fn is_episode(path: &str, t: &media_id::Title) -> bool {
    let (season, episode) = torbox::episode_of(path);
    episode.is_some() && (season.is_some() || t.year.is_none())
}

fn entry_card(i: &Entry) -> Value {
    let (name, t) = entry_title(i);
    let series = t.season.is_some() || is_episode(&i.name, &t);
    json!({ "url": entry_url(i), "name": name, "posterUrl": "", "type": if series { "TvSeries" } else { "Movie" }, "year": t.year })
}

fn entry_detail(i: &Entry) -> Result<Value, String> {
    let videos = torbox::videos(&i.files);
    let data = |f: &File| format!("{}:{}", entry_url(i), f.id);
    let (name, t) = entry_title(i);
    let mut v = json!({ "url": entry_url(i), "name": name, "year": t.year, "plot": i.name });
    match videos[..] {
        [] => return Err(TorBoxError::NoVideo.to_string()),
        [one] if !is_episode(&one.name, &t) => {
            v["type"] = json!("Movie");
            v["dataUrl"] = json!(data(one));
        }
        _ => {
            v["type"] = json!("TvSeries");
            v["episodes"] = videos
                .iter()
                .map(|f| {
                    let (season, episode) = torbox::episode_of(&f.name);
                    json!({ "name": file_name(&f.name), "season": season.or(t.season), "episode": episode, "data": data(f) })
                })
                .collect();
        }
    }
    Ok(v)
}

fn account_text(a: &Account) -> String {
    let plan = match a.plan {
        Plan::Free => "Ücretsiz".to_owned(),
        Plan::Essential => "Essential".to_owned(),
        Plan::Pro => "Pro".to_owned(),
        Plan::Standard => "Standard".to_owned(),
        Plan::Other => "Bilinmeyen plan".to_owned(),
    };
    let day = |d: &Option<String>| d.as_deref().and_then(|d| d.get(..10)).map(str::to_owned);
    let mut out = vec![format!("Bağlı · {plan}")];
    out.extend(day(&a.expires_at).map(|d| format!("{d} tarihine kadar")));
    out.extend(day(&a.cooldown_until).map(|d| format!("{d} tarihine kadar sınırlı")));
    out.join(" · ")
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
