//! Keeps the user's own devices alike, without an account (`turkostream-sync`).
//!
//! Runs a few seconds after the start, half a minute after playback stops and
//! when asked; nothing polls. The pairing code and what was last synced are
//! sealed to the Windows user (`SealedSecrets`). Neither the code, the vault
//! nor an address is ever logged or put in a message.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use turkostream_sources::secret::{SecretError, SecretStore};
use turkostream_sources::stremio::AddonUrl;
use turkostream_sources::Secret;
use turkostream_sync::{check_endpoint, link, order_with_missing, read_link, AddonRecord, Client, Hidden, Kind, Local, Lww, PairingCode, State, SyncError, SyncSnapshot, Times};

use super::home_cache::sensitive;
use super::plugin_settings::seal;
use super::remote::{addon_id, SyncRow};
use super::{
    discover, forget_preload, json, load_home, metadata, refresh_plugins, remote_ui, runtime, ui_do, AppState, Arc, ComponentHandle, Ctx, Duration, HashSet,
    History, HistorySender, Image, MainWindow, Mutex, OnceLock, SharedString, Shell, Value, Weak,
};
use crate::services::secret_store::SealedSecrets;
use crate::services::settings::PlayerSettings;
use crate::state::MpvState;

/// Used unless the user names a server of their own.
const SERVER: &str = "https://turkostream-sync.turkostream.workers.dev";
const CODE: &str = "sync-code";
const MEMORY: &str = "sync-state";
const AFTER_START: Duration = Duration::from_secs(5);
/// After playback stops: one sync for a run of pauses.
const QUIET: Duration = Duration::from_secs(30);
const ORDER: &str = "addons_order";
const LANGUAGES: [&str; 5] = ["audio", "subtitle", "audio_last", "subtitle_last", "second"];
const NO_SERVER: &str = "Önce aşağıya kendi eşitleme sunucunuzun adresini yazın.";

/// The user's own server, or the official one when they named none.
const fn server_or_default(own: &str) -> &str {
    if own.is_empty() { SERVER } else { own }
}

/// What is kept between two syncs, sealed.
#[derive(Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    server: String,
    state: State,
}

enum How {
    /// By itself; says nothing when it cannot reach the server.
    Quiet,
    Asked,
    Create,
    Join(PairingCode),
}

struct Sync {
    ctx: Arc<Ctx>,
    app: Arc<AppState>,
    mpv: Arc<MpvState>,
    history: HistorySender,
    w: Weak<MainWindow>,
    secrets: SealedSecrets,
    /// Held while one runs.
    running: tokio::sync::Mutex<()>,
    /// Repositories, addons and keys that did not work since the start. Tried
    /// again only when the user asks.
    failed: Mutex<HashSet<String>>,
    on: AtomicBool,
}

static SYNC: OnceLock<Arc<Sync>> = OnceLock::new();

thread_local! {
    static TIMER: slint::Timer = slint::Timer::default();
}

/// Playback paused or ended: syncs once it has been quiet for a while.
pub(crate) fn soon() {
    later(QUIET);
}

/// UI thread only, like the timer.
fn later(wait: Duration) {
    let Some(me) = SYNC.get().filter(|s| s.on.load(Ordering::Relaxed)) else { return };
    TIMER.with(|t| t.start(slint::TimerMode::SingleShot, wait, move || start(me, How::Quiet)));
}

fn start(me: &Arc<Sync>, how: How) {
    let me = me.clone();
    runtime().spawn(async move { me.run(how).await });
}

// ── What this device has ────────────────────────────────────────────────────

/// An address with nothing of the user's in it: no path, no query, no name.
fn is_public(address: &str) -> bool {
    reqwest::Url::parse(address).is_ok_and(|u| u.path() == "/manifest.json" && u.query().is_none() && u.username().is_empty() && u.password().is_none())
}

fn short(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| s.len() <= 200 && !s.chars().any(char::is_control))
}

/// The languages of a profile: its own fields when in use, else those put aside.
fn languages(s: &mut PlayerSettings, profile: &str) -> [String; 5] {
    language_fields(s, profile).map(|f| f.clone())
}

fn language_fields<'a>(s: &'a mut PlayerSettings, profile: &str) -> [&'a mut String; 5] {
    if s.active_profile_id == profile {
        [&mut s.preferred_audio_lang, &mut s.preferred_subtitle_lang, &mut s.remembered_audio_lang, &mut s.remembered_sub_lang, &mut s.secondary_sub_lang]
    } else {
        let p = s.profile_prefs.entry(profile.to_owned()).or_default();
        [&mut p.preferred_audio_lang, &mut p.preferred_subtitle_lang, &mut p.remembered_audio_lang, &mut p.remembered_sub_lang, &mut p.secondary_sub_lang]
    }
}

/// The choices that follow the user, not the device. An empty one is left out.
fn read_preferences<'a>(s: &PlayerSettings, profiles: impl Iterator<Item = &'a String>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (key, v) in [("home_view", &s.home_view), ("source_order", &s.source_order), ("discover_source", &s.discover_source)] {
        if !v.is_empty() {
            out.insert(key.to_owned(), json!(v));
        }
    }
    out.insert("auto_next".to_owned(), json!(s.smartskip.auto_next));
    out.insert("credits_card".to_owned(), json!(s.credits_card));
    let mut s = s.clone();
    for id in profiles {
        for (field, v) in LANGUAGES.iter().zip(languages(&mut s, id)) {
            if !v.is_empty() {
                out.insert(format!("lang/{id}/{field}"), json!(v));
            }
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Changed {
    home: bool,
    sources: bool,
    languages: bool,
    auto_next: Option<bool>,
    credits_card: Option<bool>,
}

/// Puts the preferences of `merged` into the settings, except those the user
/// changed since `before` was read. The two switches are only reported: the
/// page has its own way to set them.
fn write_preferences(s: &mut PlayerSettings, profiles: &BTreeSet<String>, merged: &BTreeMap<String, Lww<Value>>, before: &BTreeMap<String, Value>) -> Changed {
    let now = read_preferences(s, profiles.iter());
    let mut out = Changed::default();
    for (key, e) in merged {
        if now.get(key) != before.get(key) || now.get(key) == e.v.as_ref() {
            continue;
        }
        let text = match &e.v {
            Some(v) => short(v).map(str::to_owned),
            None => Some(String::new()),
        };
        let switch = e.v.as_ref().and_then(Value::as_bool);
        match (key.as_str(), text) {
            ("auto_next", _) => out.auto_next = switch,
            ("credits_card", _) => out.credits_card = switch,
            ("home_view", Some(t)) => (s.home_view, out.home) = (t, true),
            ("source_order", Some(t)) => (s.source_order, out.sources) = (t, true),
            ("discover_source", Some(t)) => (s.discover_source, out.sources) = (t, true),
            (key, Some(t)) => {
                let Some((id, field)) = key.strip_prefix("lang/").and_then(|k| k.rsplit_once('/')) else { continue };
                let Some(i) = LANGUAGES.iter().position(|f| *f == field).filter(|_| profiles.contains(id)) else { continue };
                *language_fields(s, id)[i] = t;
                out.languages |= s.active_profile_id == id;
            }
            _ => {}
        }
    }
    out
}

fn texts(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn known_order(m: &SyncSnapshot) -> Vec<String> {
    texts(m.preferences.get(ORDER).and_then(|e| e.v.as_ref()))
}

/// Adds the addons to `out`. One whose address cannot be read here is told as
/// it was last seen. Returns how many addresses stay on this device.
fn read_addons(out: &mut Local, rows: &[SyncRow], state: &State, with_secrets: bool) -> usize {
    let mut kept = 0;
    for a in rows {
        let key = format!("addon:{}", a.id);
        let public = a.address.as_ref().is_some_and(|u| is_public(u.expose()));
        let url = match &a.address {
            Some(u) => public.then(|| Hidden(u.expose().to_owned())),
            None => state.seen.addons.get(&a.id).and_then(|r| r.url.clone()),
        };
        if with_secrets && !public {
            let secret = a.address.as_ref().map(|u| Hidden(u.expose().to_owned())).or_else(|| state.seen.secrets.get(&key).cloned());
            if let Some(s) = secret {
                out.secrets.insert(key, s);
            }
        } else if !public {
            kept += 1;
        }
        out.addons.insert(a.id.clone(), AddonRecord { name: a.name.clone(), host: a.host.clone(), enabled: a.enabled, url });
    }
    if !rows.is_empty() {
        let own: Vec<String> = rows.iter().map(|a| a.id.clone()).collect();
        out.preferences.insert(ORDER.to_owned(), json!(order_with_missing(&own, &known_order(&state.merged))));
    }
    kept
}

/// Where the addon `id` can be had from, checked against the id it goes by.
fn address_of(id: &str, r: &AddonRecord, merged: &SyncSnapshot, with_secrets: bool) -> Option<Secret> {
    let secret = || merged.secrets.get(&format!("addon:{id}")).filter(|_| with_secrets).and_then(|e| e.v.as_ref());
    let text = &r.url.as_ref().or_else(secret)?.0;
    let url = AddonUrl::parse(text).ok()?;
    (addon_id(&url) == id).then(|| url.manifest_address())
}

fn qr(text: &str) -> Option<Image> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    // Readers need four empty modules around it.
    let (inner, colors) = (code.width(), code.to_colors());
    let side = inner + 8;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(u32::try_from(side).ok()?, u32::try_from(side).ok()?);
    for (i, px) in buf.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i % side, i / side);
        let inside = (4..inner + 4).contains(&x) && (4..inner + 4).contains(&y);
        let dark = inside && colors[(y - 4) * inner + x - 4] == qrcode::Color::Dark;
        *px = if dark { slint::Rgb8Pixel::new(0, 0, 0) } else { slint::Rgb8Pixel::new(255, 255, 255) };
    }
    Some(Image::from_rgb8(buf))
}

/// What a finished sync has to say.
struct Report {
    /// Private addon addresses this device keeps to itself.
    kept: usize,
    /// Addons of the vault that cannot be set up here yet.
    missing: usize,
}

impl Report {
    fn text(&self) -> String {
        let mut t = format!("Son eşitleme: {}", chrono::Local::now().format("%d.%m %H:%M"));
        if self.kept + self.missing > 0 {
            t += &format!(" · {} eklentinin adresi anahtar içerdiği veya açılamadığı için taşınmadı", self.kept + self.missing);
        }
        t
    }
}

// ── One sync ────────────────────────────────────────────────────────────────

/// Runs on a thread that may wait for the disk.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|_| "Eşitleme yarıda kaldı.".to_owned())?
}

impl Sync {
    async fn run(self: Arc<Self>, how: How) {
        let quiet = matches!(how, How::Quiet);
        let _one = if quiet {
            // One is at work already, and it will do.
            let Ok(one) = self.running.try_lock() else { return };
            one
        } else {
            self.running.lock().await
        };
        if !quiet {
            self.failed().clear();
        }
        self.show(true, None);
        let text = match self.clone().once(how).await {
            Ok(r) => Some(r.text()),
            Err(e) => {
                tracing::info!("sync: {e}");
                // Without a connection the last good time stays on the page.
                (!quiet || e != SyncError::Unreachable.to_string()).then_some(e)
            }
        };
        self.show(false, text);
    }

    async fn once(self: Arc<Self>, how: How) -> Result<Report, String> {
        let quiet = matches!(how, How::Quiet);
        let (server, with_secrets) = self.app.with(|s, _| (s.sync_server.clone(), s.sync_secrets)).map_err(|e| e.to_string())?;
        let server = server_or_default(&server).to_owned();
        if server.is_empty() {
            return Err(NO_SERVER.to_owned());
        }
        let me = self.clone();
        let joining = matches!(how, How::Join(_));
        let (code, old) = blocking(move || match how {
            How::Create => Ok((PairingCode::generate().map_err(|e| e.to_string())?, Memory::default())),
            How::Join(code) => Ok((code, Memory::default())),
            How::Quiet | How::Asked => me.remembered(),
        })
        .await?;
        let mut state = old.state.clone();
        if old.server != server {
            // Another server has other revisions, or nothing yet.
            state.rev = 0;
        }

        let me = self.clone();
        let (before, marks, state) = blocking(move || {
            let (local, marks, _) = me.collect(&state, with_secrets)?;
            Ok((local, marks, state))
        })
        .await?;
        let now = chrono::Utc::now().timestamp_millis();
        // What a new device merely has by default does not replace the vault's.
        let times = Times { now, first: if joining { 1 } else { now }, marks };
        let client = Client::new(&server, code.keys().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let mine = state.collect(&before, &times);
        let done = turkostream_sync::sync(&client, &state, &mine, now, joining).await.map_err(|e| e.to_string())?;

        let missing = self.clone().take_in(&done.snapshot, &before, with_secrets, quiet).await?;
        let me = self.clone();
        let kept = blocking(move || {
            let (after, _, kept) = me.collect(&State { merged: done.snapshot.clone(), ..state }, with_secrets)?;
            let new = Memory { server, state: State::settled(done.rev, done.snapshot, &before, &after) };
            if new != old {
                me.remember(&code, &new)?;
            }
            me.on.store(true, Ordering::Relaxed);
            Ok(kept)
        })
        .await?;
        Ok(Report { kept, missing })
    }

    fn failed(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn code(&self) -> Result<Option<PairingCode>, SecretError> {
        let Some(text) = self.secrets.get(CODE)? else { return Ok(None) };
        PairingCode::parse(text.expose()).map(Some).map_err(|_| SecretError::Unreadable)
    }

    fn remembered(&self) -> Result<(PairingCode, Memory), String> {
        let code = self.code().map_err(|e| e.to_string())?.ok_or("Eşitleme kapalı.")?;
        // Without it everything is compared from the start; nothing is lost.
        let memory = self.secrets.get(MEMORY).ok().flatten().and_then(|m| serde_json::from_str(m.expose()).ok()).unwrap_or_default();
        Ok((code, memory))
    }

    fn remember(&self, code: &PairingCode, m: &Memory) -> Result<(), String> {
        let text = Secret::new(serde_json::to_string(m).map_err(|_| "Eşitleme kaydı yazılamadı.")?);
        self.secrets.set(MEMORY, &text).and_then(|()| self.secrets.set(CODE, &Secret::new(code.text()))).map_err(|e| e.to_string())
    }

    /// Everything of this device that is synced, when it changed, and how many
    /// addon addresses are left out. Blocks on the disk.
    fn collect(&self, state: &State, with_secrets: bool) -> Result<(Local, BTreeMap<(Kind, String), i64>, usize), String> {
        let (mut local, marks) = self.ctx.db.sync_read().map_err(|_| "Kitaplık okunamadı.")?;
        let settings = self.app.with(|s, _| s.clone()).map_err(|e| e.to_string())?;
        local.preferences = read_preferences(&settings, local.profiles.keys());
        let kept = read_addons(&mut local, &self.ctx.remote.sync_rows(), state, with_secrets);
        let repos = self.ctx.db.get_repositories().map_err(|_| "Depolar okunamadı.")?;
        local.cs3_repos = repos.into_iter().filter(|r| !sensitive(&r.url)).map(|r| (r.url, r.name)).collect();
        local.dub_offsets = crate::bridge::fusion::offsets();
        if with_secrets {
            let sealed = &settings.tmdb_sealed;
            let tmdb = if sealed.is_empty() { Ok(None) } else { seal::open(sealed).and_then(|b| String::from_utf8(b).ok()).map(Some).ok_or(()) };
            let torbox = self.ctx.remote.torbox_key().map(|k| k.map(|k| k.expose().to_owned())).map_err(|_| ());
            for (key, value) in [("tmdb", tmdb), ("torbox", torbox)] {
                // Unreadable here is not the same as gone.
                let value = value.map_or_else(|()| state.seen.secrets.get(key).cloned(), |v| v.map(Hidden));
                if let Some(v) = value {
                    local.secrets.insert(key.to_owned(), v);
                }
            }
        }
        Ok((local, marks, kept))
    }

    /// Makes this device like `merged`, except where the user changed something
    /// since `before`. Returns how many addons could not be added.
    async fn take_in(self: Arc<Self>, merged: &SyncSnapshot, before: &Local, with_secrets: bool, quiet: bool) -> Result<usize, String> {
        let (me, m, b) = (self.clone(), merged.clone(), before.clone());
        let library = blocking(move || {
            crate::bridge::fusion::learn_offsets(m.dub_offsets.iter().filter_map(|(k, e)| Some((k, e.v?))), &b.dub_offsets);
            me.ctx.db.sync_write(&m, &b).map_err(|_| "Kitaplık yazılamadı.".to_owned())
        })
        .await?;
        let (addons, missing) = self.take_addons(merged, before, with_secrets, quiet).await;
        let repos = self.take_repos(merged, before, quiet).await;
        let torbox = with_secrets && self.take_torbox(merged, before, quiet).await;
        let tmdb = merged.secrets.get("tmdb").filter(|_| with_secrets).and_then(|e| e.v.clone()).filter(|v| before.secrets.get("tmdb") != Some(v));

        let profiles = self.ctx.db.profiles().map_err(|_| "Profiller okunamadı.")?.into_iter().map(|p| p.id).collect();
        let (tell, told) = tokio::sync::oneshot::channel();
        let (me, prefs, old) = (self.clone(), merged.preferences.clone(), before.preferences.clone());
        ui_do(&self.w, move |ui| {
            me.take_settings(ui, &profiles, &prefs, &old, tmdb, library);
            if addons || torbox {
                remote_ui::changed(&me.ctx);
                remote_ui::show(&me.ctx, ui);
            }
            if repos {
                refresh_plugins(&me.ctx, ui);
            }
            let _ = tell.send(());
        });
        // The window may be gone: then there is nothing to remember either.
        told.await.map_err(|_| "Uygulama kapanıyor.".to_owned())?;
        Ok(missing)
    }

    /// Whether anything changed, and how many addons of the vault are not here.
    async fn take_addons(&self, merged: &SyncSnapshot, before: &Local, with_secrets: bool, quiet: bool) -> (bool, usize) {
        let remote = &self.ctx.remote;
        let (mut changed, mut missing) = (false, 0);
        for (id, e) in &merged.addons {
            let rows = remote.sync_rows();
            let here = rows.iter().find(|a| a.id == *id);
            let same = here.is_some() == before.addons.contains_key(id) && here.is_none_or(|a| before.addons.get(id).is_some_and(|b| b.enabled == a.enabled));
            if !same {
                continue;
            }
            let Some(r) = &e.v else {
                changed |= here.is_some() && remote.remove_addon(id).is_ok();
                continue;
            };
            if here.is_none_or(|a| a.address.is_none()) {
                let Some(address) = address_of(id, r, merged, with_secrets) else {
                    missing += usize::from(here.is_none());
                    continue;
                };
                if quiet && self.failed().contains(id) {
                    missing += 1;
                    continue;
                }
                if remote.add_addon(address.expose()).await.is_err() {
                    self.failed().insert(id.clone());
                    missing += 1;
                    continue;
                }
                changed = true;
            }
            if remote.sync_rows().iter().any(|a| a.id == *id && a.enabled != r.enabled) {
                changed |= remote.enable_addon(id, r.enabled).is_ok();
            }
        }
        // Moved by the user meanwhile: theirs stays, and is told next time.
        let own: Vec<String> = remote.sync_rows().into_iter().map(|a| a.id).collect();
        let was = texts(before.preferences.get(ORDER));
        let mine = |ids: &[String], among: &[String]| ids.iter().filter(|id| among.contains(id)).cloned().collect::<Vec<_>>();
        if mine(&own, &was) == mine(&was, &own) {
            changed |= remote.reorder(&known_order(merged)).unwrap_or(false);
        }
        (changed, missing)
    }

    async fn take_repos(&self, merged: &SyncSnapshot, before: &Local, quiet: bool) -> bool {
        let Ok(now) = self.ctx.db.get_repositories() else { return false };
        let now: HashSet<String> = now.into_iter().map(|r| r.url).collect();
        let mut changed = false;
        for (url, e) in &merged.cs3_repos {
            let here = now.contains(url);
            if here != before.cs3_repos.contains_key(url) || here == e.v.is_some() {
                continue;
            }
            if e.v.is_none() {
                changed |= self.ctx.db.delete_repository(url).is_ok();
            } else if !(quiet && self.failed().contains(url)) {
                // Only the list: plugins are installed by the user, as always.
                if self.ctx.add_repo(url).await.is_ok() {
                    changed = true;
                } else {
                    self.failed().insert(url.clone());
                }
            }
        }
        changed
    }

    /// Connects the account of the vault. One removed elsewhere stays here.
    async fn take_torbox(&self, merged: &SyncSnapshot, before: &Local, quiet: bool) -> bool {
        let Some(key) = merged.secrets.get("torbox").and_then(|e| e.v.as_ref()) else { return false };
        let was = before.secrets.get("torbox");
        let (now, seen) = self.ctx.remote.torbox_seen();
        if was == Some(key) || now.as_ref().map(Secret::expose) != was.map(|h| h.0.as_str()) || (quiet && self.failed().contains("torbox")) {
            return false;
        }
        // `false`: the user chose an account or removed it meanwhile. Theirs
        // stays, and is told next time.
        self.ctx.remote.connect_torbox_if(&key.0, seen).await.unwrap_or_else(|_| {
            self.failed().insert("torbox".to_owned());
            false
        })
    }

    /// The part that lives in the settings. UI thread.
    fn take_settings(&self, ui: &MainWindow, profiles: &BTreeSet<String>, merged: &BTreeMap<String, Lww<Value>>, before: &BTreeMap<String, Value>, tmdb: Option<Hidden>, library: bool) {
        let (ctx, app, sh) = (&self.ctx, &self.app, ui.global::<Shell>());
        let view = app.with(|s, _| s.home_view.clone()).unwrap_or_default();
        let c = app.with(|s, _| write_preferences(s, profiles, merged, before)).unwrap_or_default();
        if let Some(v) = c.auto_next {
            sh.invoke_sk_set("auto-next".into(), v);
        }
        if let Some(v) = c.credits_card {
            sh.invoke_set_flag("credits-card".into(), v);
        }
        let blob = tmdb.and_then(|k| metadata::protect(&k.0)).filter(|b| !b.is_empty());
        let new_key = blob.is_some();
        if let Some(blob) = blob {
            let _ = app.with(|s, _| s.tmdb_sealed.clone_from(&blob));
            metadata::configure(blob);
            sh.set_tmdb_enabled(true);
        }
        if c.home || c.sources {
            let to = app.with(|s, _| s.home_view.clone()).unwrap_or_default();
            discover::adopt(ctx, app, ui, &view, &to);
            ctx.st().warm = None;
            ctx.st().detail_ready = None;
            forget_preload();
        }
        if c.home || new_key {
            load_home(ctx, &self.w, sh.get_home_recs());
        }
        if c != Changed::default() || new_key {
            crate::bridge::persist::save_debounced(app);
        }
        if library || c.languages {
            // Reads the profile in use again, with all that shows it. The one in
            // use may have been deleted on another device: then the first one.
            let _ = self.history.send(History::Profile(ctx.db.active_profile(), app.clone(), self.mpv.clone()));
        }
    }

    // ── The page ────────────────────────────────────────────────────────────

    /// `text`: what to say; `None` leaves the last one.
    fn show(&self, busy: bool, text: Option<String>) {
        let on = self.on.load(Ordering::Relaxed);
        ui_do(&self.w, move |ui| {
            let sh = ui.global::<Shell>();
            sh.set_sync_busy(busy);
            sh.set_sync_on(on);
            if let Some(t) = text {
                sh.set_sync_text(t.into());
            }
        });
    }

    /// Stops syncing here. The vault and the other devices stay as they are.
    async fn forget(self: Arc<Self>) {
        let _one = self.running.lock().await;
        let me = self.clone();
        let r = blocking(move || me.secrets.delete(CODE).and_then(|()| me.secrets.delete(MEMORY)).map_err(|e| e.to_string())).await;
        if r.is_ok() {
            self.on.store(false, Ordering::Relaxed);
        }
        self.show(false, Some(r.err().unwrap_or_else(|| "Bu cihazda eşitleme kapatıldı, kod silindi. Diğer cihazlar etkilenmez.".to_owned())));
    }

    /// Keeps the address of the server. `false`: it is no address to use.
    fn set_server(&self, ui: &MainWindow, text: &str) -> bool {
        let sh = ui.global::<Shell>();
        let server = if text.trim().is_empty() { String::new() } else {
            match check_endpoint(text) {
                Ok(u) => u.as_str().trim_end_matches('/').to_owned(),
                Err(e) => {
                    sh.set_sync_text(e.to_string().into());
                    return false;
                }
            }
        };
        sh.set_sync_server(server.as_str().into());
        let _ = self.app.with(|s, _| s.sync_server = server);
        crate::bridge::persist::save_debounced(&self.app);
        true
    }
}

fn hide_code(ui: &MainWindow) {
    let sh = ui.global::<Shell>();
    sh.set_sync_code(SharedString::new());
    sh.set_sync_qr(Image::default());
}

pub(super) fn wire(ctx: &Arc<Ctx>, app: &Arc<AppState>, mpv: &Arc<MpvState>, ui: &MainWindow, history: &HistorySender) {
    let secrets = SealedSecrets(ctx.db.clone());
    let me = Arc::new(Sync {
        ctx: ctx.clone(),
        app: app.clone(),
        mpv: mpv.clone(),
        history: history.clone(),
        w: ui.as_weak(),
        secrets,
        running: tokio::sync::Mutex::default(),
        failed: Mutex::default(),
        on: AtomicBool::new(false),
    });
    if SYNC.set(me.clone()).is_err() {
        return;
    }
    let sh = ui.global::<Shell>();
    let (server, with_secrets) = app.with(|s, _| (s.sync_server.clone(), s.sync_secrets)).unwrap_or_default();
    sh.set_sync_server(server.into());
    sh.set_sync_secrets(with_secrets);
    match me.code() {
        Ok(code) => me.on.store(code.is_some(), Ordering::Relaxed),
        Err(_) => sh.set_sync_text("Kayıtlı kod bu bilgisayarda okunamadı. Kodu diğer cihazınızdan yeniden girin.".into()),
    }
    sh.set_sync_on(me.on.load(Ordering::Relaxed));
    sh.on_sync_create({
        let me = me.clone();
        move || start(&me, How::Create)
    });
    sh.on_sync_join({
        let me = me.clone();
        move |text| {
            let Some(ui) = me.w.upgrade() else { return false };
            match read_link(&text) {
                Ok((code, server)) => {
                    if server.is_some_and(|s| !me.set_server(&ui, &s)) { return false; }
                    start(&me, How::Join(code));
                    true
                }
                Err(e) => {
                    ui.global::<Shell>().set_sync_text(e.to_string().into());
                    false
                }
            }
        }
    });
    sh.on_sync_now({
        let me = me.clone();
        move || start(&me, How::Asked)
    });
    sh.on_sync_show({
        let me = me.clone();
        move |on| {
            let Some(ui) = me.w.upgrade() else { return };
            hide_code(&ui);
            let Some(code) = me.code().ok().flatten().filter(|_| on) else { return };
            let sh = ui.global::<Shell>();
            let own = sh.get_sync_server();
            sh.set_sync_code(code.text().into());
            sh.set_sync_qr(qr(&link(&code, server_or_default(&own))).unwrap_or_default());
        }
    });
    sh.on_sync_forget({
        let me = me.clone();
        move || {
            if let Some(ui) = me.w.upgrade() { hide_code(&ui); }
            runtime().spawn(me.clone().forget());
        }
    });
    sh.on_sync_set_secrets({
        let me = me.clone();
        move |on| {
            let _ = me.app.with(|s, _| s.sync_secrets = on);
            crate::bridge::persist::save_debounced(&me.app);
            if let Some(ui) = me.w.upgrade() { ui.global::<Shell>().set_sync_secrets(on); }
            if me.on.load(Ordering::Relaxed) { start(&me, How::Asked); }
        }
    });
    sh.on_sync_save_server(move |text| {
        let Some(ui) = me.w.upgrade() else { return };
        if !me.set_server(&ui, &text) { return; }
        hide_code(&ui);
        if me.on.load(Ordering::Relaxed) {
            start(&me, How::Asked);
        } else {
            ui.global::<Shell>().set_sync_text("Sunucu adresi kaydedildi.".into());
        }
    });
    later(AFTER_START);
}

#[cfg(test)]
mod tests {
    use super::{address_of, check_endpoint, is_public, json, known_order, qr, read_addons, read_preferences, server_or_default, write_preferences, AddonRecord, BTreeMap, BTreeSet, Changed, Hidden, Local, Lww, Memory, PlayerSettings, Secret, State, SyncRow, SyncSnapshot, Value, CODE, MEMORY, ORDER, SERVER};
    use crate::catalog::database::Database;
    use crate::services::secret_store::SealedSecrets;
    use turkostream_sources::secret::SecretStore;
    use turkostream_sources::stremio::AddonUrl;
    use turkostream_sync::{link, PairingCode};

    fn told(all: &[(&str, Value)]) -> BTreeMap<String, Lww<Value>> {
        all.iter().map(|(k, v)| ((*k).to_owned(), Lww { at: 5, v: Some(v.clone()).filter(|v| !v.is_null()) })).collect()
    }

    #[test]
    fn sync_needs_no_server_address() {
        assert_eq!(PlayerSettings::default().sync_server, "");
        assert_eq!(server_or_default(""), SERVER);
        assert_eq!(check_endpoint(SERVER).unwrap().as_str().trim_end_matches('/'), SERVER);
        assert_eq!(server_or_default("https://sync.example"), "https://sync.example");
    }

    #[test]
    fn sync_preferences_go_to_the_right_profile() {
        let ids: BTreeSet<String> = ["default".into(), "p1".into()].into();
        let mut s = PlayerSettings { active_profile_id: "default".into(), home_view: "stremio".into(), source_order: "auto".into(), preferred_subtitle_lang: "tr".into(), ..PlayerSettings::default() };
        let before = read_preferences(&s, ids.iter());
        assert_eq!(before["lang/default/subtitle"], json!("tr"));
        assert!(!before.contains_key("discover_source") && !before.contains_key("lang/p1/subtitle"));
        // The user picks another order while the sync runs.
        s.source_order = "stremio".into();
        let new = told(&[
            ("home_view", Value::Null), ("source_order", json!("cloudstream")), ("auto_next", json!(!s.smartskip.auto_next)),
            ("credits_card", json!("evet")), ("lang/default/subtitle", json!("en")), ("lang/p1/second", json!("de")),
            ("lang/gone/second", json!("de")), ("lang/p1/what", json!("x")), ("lang/p1/audio", json!("x".repeat(300))), ("later", json!([1])),
        ]);
        let c = write_preferences(&mut s, &ids, &new, &before);
        assert_eq!(c, Changed { home: true, languages: true, auto_next: Some(!s.smartskip.auto_next), ..Changed::default() });
        assert_eq!((s.home_view.as_str(), s.source_order.as_str(), s.preferred_subtitle_lang.as_str()), ("", "stremio", "en"));
        let p1 = &s.profile_prefs["p1"];
        assert_eq!((p1.secondary_sub_lang.as_str(), p1.preferred_audio_lang.as_str()), ("de", ""));
        assert!(!s.profile_prefs.contains_key("gone"));
        s.use_profile("p1");
        assert_eq!(s.secondary_sub_lang, "de");
    }

    #[test]
    fn sync_keeps_private_addon_addresses_unless_asked() {
        const KEYED: &str = "https://torrentio.example/torbox=7f3c9a51/manifest.json";
        assert!(is_public("https://v3-cinemeta.strem.io/manifest.json"));
        for private in [KEYED, "https://a.example/manifest.json?k=1", "https://u:p@a.example/manifest.json", "bozuk"] {
            assert!(!is_public(private), "{private}");
        }
        let id = |u: &str| super::addon_id(&AddonUrl::parse(u).unwrap());
        let row = |u: &str| SyncRow { id: id(u), name: "A".into(), host: "h".into(), enabled: true, address: Some(Secret::new(u)) };
        let open = "https://v3-cinemeta.strem.io/manifest.json";
        let rows = [row(open), row(KEYED)];
        let mut out = Local::default();
        assert_eq!(read_addons(&mut out, &rows, &State::default(), false), 1);
        assert!(out.secrets.is_empty() && !serde_json::to_string(&out).unwrap().contains("7f3c9a51"));
        assert_eq!(out.addons[&id(open)].url, Some(Hidden(open.into())));
        assert_eq!(out.preferences[ORDER], json!([id(open), id(KEYED)]));

        let mut out = Local::default();
        assert_eq!(read_addons(&mut out, &rows, &State::default(), true), 0);
        assert_eq!(out.secrets[&format!("addon:{}", id(KEYED))], Hidden(KEYED.into()));
        assert!(!format!("{out:?}").contains("7f3c9a51"));
        let merged = State::default().collect(&out, &turkostream_sync::Times::default());
        assert_eq!(known_order(&merged), [id(open), id(KEYED)]);
        let r = &out.addons[&id(KEYED)];
        assert_eq!(address_of(&id(KEYED), r, &merged, true).unwrap().expose(), KEYED);
        assert!(address_of(&id(KEYED), r, &merged, false).is_none());
        // An address that is not the one its id stands for is not opened.
        let other = AddonRecord { url: Some(Hidden("https://b.example/manifest.json".into())), ..AddonRecord::default() };
        assert!(address_of(&id(open), &other, &SyncSnapshot::default(), true).is_none());

        // Unreadable here: told as last seen, not as deleted.
        let state = State { seen: out.clone(), ..State::default() };
        let lost = [SyncRow { address: None, ..row(open) }, SyncRow { address: None, ..row(KEYED) }];
        let mut again = Local::default();
        read_addons(&mut again, &lost, &state, true);
        assert_eq!((again.addons, again.secrets), (out.addons, out.secrets));
    }

    #[cfg(windows)]
    #[test]
    fn sync_code_is_never_plain_on_disk() {
        let dir = std::env::temp_dir().join(format!("turkostream-sync-code-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = SealedSecrets(Database::new(dir.join("catalog.db")).unwrap());
        let code = PairingCode::generate().unwrap();
        let mut memory = Memory { server: "https://sync.example.org".into(), ..Memory::default() };
        memory.state.seen.cs3_repos.insert("https://depo.example/liste.json".into(), "Depo".into());
        store.set(CODE, &Secret::new(code.text())).unwrap();
        store.set(MEMORY, &Secret::new(serde_json::to_string(&memory).unwrap())).unwrap();
        for f in std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|f| !f.to_string_lossy().ends_with("-shm")) {
            let bytes = std::fs::read(&f).unwrap();
            for plain in [code.text(), code.text().replace('-', ""), "sync.example.org".into(), "depo.example".into()] {
                assert!(!bytes.windows(plain.len()).any(|w| w == plain.as_bytes()), "{f:?}");
            }
        }
        assert_eq!(PairingCode::parse(store.get(CODE).unwrap().unwrap().expose()), Ok(code));
        let back: Memory = serde_json::from_str(store.get(MEMORY).unwrap().unwrap().expose()).unwrap();
        assert!(back == memory);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_qr_has_a_quiet_zone() {
        let code = PairingCode::generate().unwrap();
        let img = qr(&link(&code, "https://sync.example.org")).unwrap();
        let px = img.to_rgb8().unwrap();
        let side = px.width() as usize;
        assert!(side >= 21 + 8 && px.width() == px.height());
        let dark = |x: usize, y: usize| px.as_slice()[y * side + x].r == 0;
        assert!((0..side).all(|i| !dark(i, 3) && !dark(3, i)));
        // The corner of the finder pattern.
        assert!(dark(4, 4) && !dark(5, 5) && dark(6, 6));
    }
}
