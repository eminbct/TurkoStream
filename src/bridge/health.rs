//! Plugin health: one probe walks a plugin through what playing needs
//! (manifest/providers, icon, mainPage, search, load, loadLinks) with a timeout
//! per step, and the result is classified and kept on disk.
//!
//! The classification is pure and unit-tested; the probe only talks to the
//! sandboxed engine (same AppContainer path as normal use). Nothing is played:
//! loadLinks is resolved and its links counted, no stream is opened.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bridge::images::{self, Kind};
use crate::engine::Engine;

/// A step slower than this marks the plugin slow (a step that answers but
/// keeps the user waiting this long is the user-visible problem).
pub const SLOW_MS: u64 = 6_000;
/// No regular RPC step waits longer than this.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(12);
const CONTENT_BUDGET: Duration = Duration::from_secs(30);
/// Icon fetch is cosmetic and capped tightly so it never stalls the probe.
pub const ICON_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Health {
    Untested,
    Healthy,
    Partial,
    Slow,
    Broken,
    /// Finds nothing until the user signs in or sets a key/domain.
    NeedsConfig,
    /// Answers, but its main page and search came back empty.
    Empty,
    /// Network/server trouble at test time (timeout, 5xx, DNS): retry later.
    Transient,
    /// Built against an API this engine does not provide.
    Incompatible,
}

impl Health {
    pub const UI_COUNT: usize = 9;

    /// Index the UI uses (0 = untested … 4 = broken, 5 config · 6 empty · 7 transient · 8 incompatible).
    pub fn ui(self) -> i32 {
        match self {
            Health::Untested => 0,
            Health::Healthy => 1,
            Health::Partial => 2,
            Health::Slow => 3,
            Health::Broken => 4,
            Health::NeedsConfig => 5,
            Health::Empty => 6,
            Health::Transient => 7,
            Health::Incompatible => 8,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Health::Untested => "Test edilmedi",
            Health::Healthy => "Sağlıklı",
            Health::Partial => "Kısmen çalışıyor",
            Health::Slow => "Yavaş",
            Health::Broken => "Bozuk",
            Health::NeedsConfig => "Ayar gerekli",
            Health::Empty => "Boş sonuç",
            Health::Transient => "Geçici hata",
            Health::Incompatible => "Uyumsuz",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    Manifest,
    Icon,
    MainPage,
    Search,
    Load,
    LoadLinks,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Manifest => "manifest",
            Step::Icon => "simge",
            Step::MainPage => "ana sayfa",
            Step::Search => "arama",
            Step::Load => "içerik",
            Step::LoadLinks => "bağlantılar",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Ok,
    /// Answered, but with nothing in it.
    Empty,
    Failed,
    Timeout,
    /// The engine process died during the step.
    Crash,
    /// Not applicable (no main page, no icon) or not reachable (nothing to load).
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub step: Step,
    pub outcome: Outcome,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub health: Health,
    /// Unix seconds.
    pub checked_at: i64,
    pub total_ms: u64,
    /// Slowest step that answered.
    pub max_ms: u64,
    #[serde(default)]
    pub last_error: String,
    pub steps: Vec<StepResult>,
}

fn ok(steps: &[StepResult], s: Step) -> Option<Outcome> {
    steps.iter().find(|r| r.step == s).map(|r| r.outcome)
}

/// What an error text says about the cause, when it says anything.
fn cause(e: &str) -> Option<Health> {
    let l = e.to_lowercase();
    let has = |w: &[&str]| w.iter().any(|w| l.contains(w));
    if has(&["nosuchmethod", "noclassdef", "abstractmethod", "incompatibleclasschange", "unsupportedclassversion", "classnotfound", "nosuchfield", "linkageerror", "verifyerror"]) {
        return Some(Health::Incompatible);
    }
    if has(&["login", "giriş", "api key", "apikey", "api_key", "unauthorized", "401", "configure", "yapılandır", "ayarla", "token gerekli", "credentials", "not configured", "no sections yet", "authentication failed"]) {
        return Some(Health::NeedsConfig);
    }
    if has(&["zaman aşımı", "timeout", "timed out", "unknownhost", "unknown host", "unresolvedaddress", "no address associated", "dns", "connect", "connection reset", "reset by peer", "sockettimeout", "ssl", "eof", " 500", " 502", " 503", " 504", " 520", " 521", " 522", " 523", " 524", "cloudflare", "429", "too many requests"]) {
        return Some(Health::Transient);
    }
    None
}

/// Why the plugin itself did not load, when the plugin is not to blame: the
/// load took too long (`hung` included) or something it fetched on the way was
/// not there.
fn load_trouble(e: &str) -> bool {
    let l = e.to_lowercase();
    ["içinde yüklenmedi", "motoru kilitledi"].iter().any(|w| l.contains(w))
        // As a status of its own, not as part of a longer number.
        || l.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "403" || w == "404")
        || cause(e) == Some(Health::Transient)
}

/// Whether a probe is worth repeating alone before it is kept: a crash or a
/// timeout may be another plugin's doing, an unexplained error a passing one.
pub fn worth_retry(steps: &[StepResult]) -> bool {
    if steps.iter().any(|r| r.outcome == Outcome::Crash) {
        return true;
    }
    match steps.iter().find(|r| r.step == Step::Manifest) {
        Some(m) if m.outcome == Outcome::Timeout => true,
        Some(m) if m.outcome == Outcome::Failed => !matches!(cause(&m.error), Some(Health::Incompatible)),
        // It answered that it has no provider: asking again changes nothing.
        Some(m) if m.outcome == Outcome::Empty => false,
        _ => classify(steps) == Health::Broken,
    }
}

/// Broken: the engine crashes, the manifest/providers do not load for a reason
/// of the plugin's own, or finding content fails for no recognisable reason. When nothing can be found but
/// the reason is known, the plugin is not called broken: it needs config
/// (login/key), is incompatible (missing engine API), had a transient
/// network/server error, or simply answered empty (an empty home page is a
/// fact, not a fault). Partial: content can be found but a later step (or the
/// other way of finding it) fails or comes back empty. Slow: everything works
/// but a step took longer than `SLOW_MS`. The icon is cosmetic: it is
/// reported, never a reason for a lower state.
pub fn classify(steps: &[StepResult]) -> Health {
    if steps.is_empty() {
        return Health::Untested;
    }
    if steps.iter().any(|r| r.outcome == Outcome::Crash) {
        return Health::Broken;
    }
    if let Some(m) = steps.iter().find(|r| r.step == Step::Manifest) {
        if m.outcome != Outcome::Ok {
            return match cause(&m.error) {
                Some(Health::Incompatible) => Health::Incompatible,
                _ if m.outcome == Outcome::Timeout || load_trouble(&m.error) => Health::Transient,
                _ => Health::Broken,
            };
        }
    } else {
        return Health::Broken;
    }
    let finders: Vec<&StepResult> = steps.iter().filter(|r| matches!(r.step, Step::MainPage | Step::Search)).collect();
    let found = finders.iter().any(|r| r.outcome == Outcome::Ok);
    if !found {
        // The most telling known cause wins; an unexplained failure is broken.
        let mut causes = Vec::new();
        for r in &finders {
            match r.outcome {
                Outcome::Timeout => causes.push(Some(Health::Transient)),
                Outcome::Failed => causes.push(cause(&r.error)),
                _ => {}
            }
        }
        for h in [Health::Incompatible, Health::NeedsConfig] {
            if causes.contains(&Some(h)) {
                return h;
            }
        }
        if causes.contains(&None) {
            return Health::Broken;
        }
        if causes.contains(&Some(Health::Transient)) {
            return Health::Transient;
        }
        return Health::Empty;
    }
    let essential = [Step::MainPage, Step::Search, Step::Load, Step::LoadLinks];
    let bad = steps
        .iter()
        .filter(|r| essential.contains(&r.step))
        .any(|r| matches!(r.outcome, Outcome::Empty | Outcome::Failed | Outcome::Timeout))
        // A chain that stopped early (load/links never reached) is not a pass.
        || ok(steps, Step::Load) != Some(Outcome::Ok)
        || ok(steps, Step::LoadLinks) != Some(Outcome::Ok);
    if bad {
        return Health::Partial;
    }
    if steps.iter().filter(|r| r.step != Step::Icon && r.outcome == Outcome::Ok).any(|r| r.ms > SLOW_MS) {
        return Health::Slow;
    }
    Health::Healthy
}

/// Error texts are kept and shown, so any URL in them is cut to its host
/// (tokens, signed paths and credentials never reach disk or the screen).
pub fn redact(e: &str) -> String {
    turkostream_sources::redact(e)
}

/// The first problem worth showing, in step order.
pub fn first_error(steps: &[StepResult]) -> String {
    steps
        .iter()
        .find(|r| !matches!(r.outcome, Outcome::Ok | Outcome::Skipped))
        .map(|r| {
            let what = match r.outcome {
                Outcome::Empty => "boş sonuç".to_string(),
                Outcome::Timeout => "zaman aşımı".to_string(),
                Outcome::Crash => {
                    // The engine's own words ("motor kapandı: …") add nothing but its detail.
                    let d = ["motor kapandı", "motor yanıt vermedi"].iter().fold(r.error.trim(), |s, p| s.strip_prefix(p).unwrap_or(s)).trim_start_matches(':').trim();
                    if d.is_empty() { "motor çöktü".to_string() } else { format!("motor çöktü: {d}") }
                }
                _ => r.error.clone(),
            };
            format!("{}: {}", r.step.name(), what)
        })
        .unwrap_or_default()
}

pub fn report(steps: Vec<StepResult>, now: i64) -> Report {
    Report {
        health: classify(&steps),
        checked_at: now,
        total_ms: steps.iter().map(|r| r.ms).sum(),
        max_ms: steps.iter().filter(|r| r.outcome == Outcome::Ok && r.step != Step::Icon).map(|r| r.ms).max().unwrap_or(0),
        last_error: first_error(&steps),
        steps,
    }
}

/// One line for the plugin row: when, how fast, what failed.
pub fn summary(r: &Report) -> String {
    let when = chrono::DateTime::from_timestamp(r.checked_at, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%d.%m %H:%M").to_string())
        .unwrap_or_default();
    let mut s = format!("Son test {when} · en yavaş adım {:.1} sn", r.max_ms as f64 / 1000.0);
    if !r.last_error.is_empty() {
        s.push_str(" · ");
        s.push_str(&r.last_error);
    }
    s
}

// ───────────────────────────── Storage ─────────────────────────────

/// Reports by plugin key (repo-scoped), in `plugin_health.json`.
#[derive(Default, Serialize, Deserialize)]
pub struct Store {
    pub reports: HashMap<String, Report>,
}

pub fn store_path(dir: &Path) -> PathBuf {
    dir.join("plugin_health.json")
}

/// Older reports are brought up to date on load: classified again by the
/// current rules (an empty home page is no longer "broken") and any URL in
/// a stored error cut to its host.
pub fn load_store(dir: &Path) -> Store {
    let mut s: Store = std::fs::read(store_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut redacted = false;
    for r in s.reports.values_mut() {
        for st in &mut r.steps {
            let clean = redact(&st.error);
            redacted |= clean != st.error;
            st.error = clean;
        }
        let last = first_error(&r.steps);
        redacted |= redact(&r.last_error) != r.last_error;
        r.health = classify(&r.steps);
        r.last_error = last;
    }
    // A url found in an older file is gone from disk now, not at the next scan.
    if redacted {
        if let Err(e) = save_store(dir, &s) {
            tracing::warn!("plugin health: rewrite without urls failed: {e}");
        }
    }
    s
}

/// Written to a temporary file and renamed, so a crash never leaves half a file.
pub fn save_store(dir: &Path, s: &Store) -> Result<(), String> {
    let p = store_path(dir);
    let tmp = p.with_extension("json.tmp");
    let b = serde_json::to_vec(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, b).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

// ───────────────────────────── Probe ─────────────────────────────

fn crashed(e: &str) -> bool {
    // "motor kapandı: başka bir eklenti motoru kilitledi" is that other plugin's hang.
    (e.starts_with("motor kapandı") && !e.contains("motoru kilitledi")) || e.contains("motor yanıt vermedi")
}

async fn timed_with<F: std::future::Future<Output = Result<Value, String>>>(limit: Duration, f: F) -> (Result<Value, String>, u64, bool) {
    let t = Instant::now();
    match tokio::time::timeout(limit, f).await {
        Ok(r) => (r, t.elapsed().as_millis() as u64, false),
        Err(_) => (Err("zaman aşımı".into()), t.elapsed().as_millis() as u64, true),
    }
}

fn result(step: Step, r: &Result<Value, String>, ms: u64, timeout: bool, empty: impl Fn(&Value) -> bool) -> StepResult {
    let (outcome, error) = match r {
        _ if timeout => (Outcome::Timeout, String::new()),
        Err(e) if crashed(e) => (Outcome::Crash, redact(e).chars().take(160).collect()),
        Err(e) => (Outcome::Failed, redact(e).chars().take(160).collect()),
        Ok(v) if v.is_null() || empty(v) => (Outcome::Empty, String::new()),
        Ok(_) => (Outcome::Ok, String::new()),
    };
    StepResult { step, outcome, ms, error }
}

fn skipped(step: Step) -> StepResult {
    StepResult { step, outcome: Outcome::Skipped, ms: 0, error: String::new() }
}

fn items(v: &Value) -> Vec<Value> {
    v.get("items").and_then(Value::as_array).cloned().unwrap_or_default()
}

#[cfg(test)]
pub fn cause_for_tests(e: &str) -> Option<Health> {
    cause(e)
}

#[cfg(test)]
pub fn section_error_for_tests(v: &Value) -> Option<String> {
    section_error(v)
}

/// The first section error of a main page whose sections all failed.
fn section_error(v: &Value) -> Option<String> {
    let secs = v.get("sections").and_then(Value::as_array)?;
    if secs.is_empty() || secs.iter().any(|x| x.get("error").is_none()) {
        return None;
    }
    secs.iter().find_map(|x| x.get("error").and_then(Value::as_str)).map(str::to_string)
}

fn main_items(v: &Value) -> Vec<Value> {
    v.get("sections").and_then(Value::as_array).map(|a| a.iter().flat_map(items).collect()).unwrap_or_default()
}

/// A search term taken from a real title of the provider (its first word of
/// three or more letters), so the search is one the site can answer.
pub fn query_from(title: &str) -> Option<String> {
    title.split(|c: char| !c.is_alphanumeric()).find(|w| w.chars().count() >= 3).map(str::to_string)
}

/// What `loadLinks` is given: the first episode's data, else the film's.
pub fn links_data(load: &Value, url: &str) -> Option<String> {
    let ep = load
        .get("episodes")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().filter_map(|e| e.get("data").and_then(Value::as_str)).find(|d| !d.trim().is_empty()))
        .map(str::to_string);
    ep.or_else(|| load.get("dataUrl").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_string))
        .or_else(|| (!url.is_empty() && load.get("episodes").is_none()).then(|| url.to_string()))
}

/// Walk one plugin through every step. `provider` is the engine's name for
/// the provider to test (the plugin's first one; with a main page if any).
/// `again` is the one repeat of a probe that failed (`worth_retry`): a plugin
/// marked hung gets another load, with a first load's time.
pub async fn probe(engine: &Arc<Engine>, plugin: &Path, icon_url: &str, again: bool) -> Vec<StepResult> {
    // Only a plugin the probe itself loaded is dropped again: one already in
    // use (home page, search) stays loaded instead of paying a reload.
    let was_loaded = engine.is_loaded(plugin).await;
    if again {
        engine.forget_hung(plugin);
    }
    let out = probe_steps(engine, plugin, icon_url, again).await;
    if was_loaded {
        return out;
    }
    if engine.unload_probe(plugin).await.is_err() {
        tracing::debug!("health probe unload did not complete");
    }
    out
}

/// Backstop for a load that never settles. The engine's own limit starts once
/// the load has its permit; waiting for that is not the plugin's time, so this
/// one is far above it.
const MANIFEST_BACKSTOP: Duration = Duration::from_secs(600);

async fn probe_steps(engine: &Arc<Engine>, plugin: &Path, icon_url: &str, cold: bool) -> Vec<StepResult> {
    let mut out = Vec::new();
    let target = |extra: Value, prov: &str| {
        let mut t = json!({ "provider": prov, "plugin": plugin.to_string_lossy() });
        if let (Some(a), Some(b)) = (t.as_object_mut(), extra.as_object()) {
            a.extend(b.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        t
    };

    // Manifest: the plugin loads and registers at least one usable provider.
    // The engine's own load watchdog handles a hung JVM, including one retry
    // for a load that only waited behind another's hang.
    let (r, ms, to) = timed_with(MANIFEST_BACKSTOP, async {
        if cold { engine.plugin_info_cold(plugin).await } else { engine.plugin_info(plugin).await }
    }).await;
    let providers: Vec<Value> = r
        .as_ref()
        .ok()
        .and_then(|v| v.get("providers").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.get("error").is_none() && p.get("name").and_then(Value::as_str).is_some_and(|n| !n.is_empty()))
        .collect();
    let mut m = result(Step::Manifest, &r, ms, to, |_| providers.is_empty());
    if m.outcome == Outcome::Empty {
        m.error = "kullanılabilir sağlayıcı yok".into();
    }
    let manifest_ok = m.outcome == Outcome::Ok;
    out.push(m);

    if !manifest_ok {
        for s in [Step::Icon, Step::MainPage, Step::Search, Step::Load, Step::LoadLinks] {
            out.push(skipped(s));
        }
        return out;
    }
    let pv = providers.iter().find(|p| p.get("hasMainPage").and_then(Value::as_bool) == Some(true)).unwrap_or(&providers[0]);
    let prov = pv.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let has_main = pv.get("hasMainPage").and_then(Value::as_bool).unwrap_or(false);

    // Icon runs concurrently with MainPage + Search so a slow/broken icon never stalls the probe.
    let icon_fut = async {
        if icon_url.is_empty() {
            return skipped(Step::Icon);
        }
        // A health check asks afresh: a remembered failure must not answer for it.
        images::forget_failure(icon_url);
        let t = Instant::now();
        let r = tokio::time::timeout(ICON_TIMEOUT, images::load(icon_url.to_string(), Vec::new(), Kind::Fit(96))).await;
        let ms = t.elapsed().as_millis() as u64;
        match r {
            Ok(Ok(_)) => StepResult { step: Step::Icon, outcome: Outcome::Ok, ms, error: String::new() },
            Ok(Err(e)) => StepResult { step: Step::Icon, outcome: Outcome::Failed, ms, error: redact(&e).chars().take(160).collect() },
            Err(_) => StepResult { step: Step::Icon, outcome: Outcome::Timeout, ms, error: String::new() },
        }
    };

    let content = probe_content(has_main, |method, params| {
        engine.call(Some(plugin), method, target(params, &prov))
    });
    let (icon, steps) = tokio::join!(icon_fut, content);
    out.push(icon);
    out.extend(steps);
    out
}

fn first_url(items: &[Value]) -> Option<String> {
    items.iter().filter_map(|i| i["url"].as_str()).find(|u| !u.trim().is_empty()).map(str::to_owned)
}

async fn probe_content<F, Fut>(has_main: bool, rpc: F) -> [StepResult; 4]
where
    F: Fn(&'static str, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let end = Instant::now() + CONTENT_BUDGET;
    let call = |method, params| {
        let rpc = &rpc;
        async move {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() { return (Err("zaman aşımı".into()), 0, true); }
            timed_with(left.min(STEP_TIMEOUT), rpc(method, params)).await
        }
    };
    let mut seen = Vec::new();
    let main = if has_main {
        let (r, ms, to) = call("mainPage", json!({"page":1})).await;
        if let Ok(v) = &r { seen = main_items(v); }
        let mut step = result(Step::MainPage, &r, ms, to, |_| seen.is_empty());
        if let (Outcome::Empty, Ok(v)) = (step.outcome, &r) {
            if let Some(e) = section_error(v) {
                step.outcome = Outcome::Failed;
                step.error = redact(&e).chars().take(160).collect();
            }
        }
        step
    } else { skipped(Step::MainPage) };
    if main.outcome == Outcome::Crash {
        return [main, skipped(Step::Search), skipped(Step::Load), skipped(Step::LoadLinks)];
    }

    let query = seen.iter().filter_map(|i| i["name"].as_str()).find_map(query_from).unwrap_or_else(|| "the".into());
    let fallback = if query.eq_ignore_ascii_case("the") { "a" } else { "the" };
    let search = async {
        let mut step = skipped(Step::Search);
        for q in [query.as_str(), fallback] {
            let (r, ms, to) = call("search", json!({"query":q,"page":1})).await;
            let found = r.as_ref().map(items).unwrap_or_default();
            step = result(Step::Search, &r, ms + step.ms, to, |_| found.is_empty());
            if step.outcome != Outcome::Empty { return (step, first_url(&found)); }
        }
        (step, None)
    };
    let detail = |url: String| async move {
        let (r, ms, to) = call("load", json!({"url":url})).await;
        let load = result(Step::Load, &r, ms, to, |v| v["name"].as_str().is_none_or(str::is_empty));
        let data = r.as_ref().ok().filter(|_| load.outcome == Outcome::Ok).and_then(|v| links_data(v, &url));
        let Some(data) = data else { return (load, skipped(Step::LoadLinks)); };
        let remaining = end.saturating_duration_since(Instant::now()).min(STEP_TIMEOUT);
        let (r, ms, to) = call("loadLinks", json!({"data":data,"timeoutMs":remaining.as_millis().saturating_sub(250).max(1)})).await;
        let links = result(Step::LoadLinks, &r, ms, to, |v| v["links"].as_array().is_none_or(Vec::is_empty));
        (load, links)
    };
    // Only one detail chain per plugin. Search-only providers have a real
    // dependency on search. A slow icon never delays starting either branch.
    let (search, (load, links)) = if let Some(url) = first_url(&seen) {
        let ((step, _), pair) = tokio::join!(search, detail(url));
        (step, pair)
    } else {
        let (step, url) = search.await;
        let pair = match url {
            Some(url) => detail(url).await,
            None => (skipped(Step::Load), skipped(Step::LoadLinks)),
        };
        (step, pair)
    };
    [main, search, load, links]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_extensions_need_config() {
        for e in [
            "Jellyfin server URL is not configured. Open the extension settings and add it.",
            "Jellyfin credentials missing. Add a username (or an API key) in the extension settings.",
            "Authentication failed. Check the server URL, credentials or API key in the extension settings.",
            "Jellyfin URL is not configured.",
            "Ultima: no sections yet. Configure Extensions",
        ] {
            assert_eq!(cause(e), Some(Health::NeedsConfig), "{e}");
        }
        let only_errors = json!({ "sections": [{ "name": "Ultima", "error": "Configure Extensions in Ultima settings" }] });
        assert_eq!(section_error(&only_errors).as_deref(), Some("Configure Extensions in Ultima settings"));
        let mixed = json!({ "sections": [{ "name": "A", "error": "x" }, { "name": "B", "items": [] }] });
        assert_eq!(section_error(&mixed), None, "a section that answered is not a failure");
        assert_eq!(section_error(&json!({ "sections": [] })), None);
    }

    fn st(step: Step, outcome: Outcome, ms: u64) -> StepResult {
        StepResult { step, outcome, ms, error: String::new() }
    }

    fn all_ok(ms: u64) -> Vec<StepResult> {
        vec![
            st(Step::Manifest, Outcome::Ok, 300),
            st(Step::Icon, Outcome::Ok, 50),
            st(Step::MainPage, Outcome::Ok, ms),
            st(Step::Search, Outcome::Ok, 900),
            st(Step::Load, Outcome::Ok, 700),
            st(Step::LoadLinks, Outcome::Ok, 1200),
        ]
    }

    #[tokio::test]
    async fn op12_search_and_detail_overlap_without_duplicate_load() {
        let both = tokio::sync::Barrier::new(2);
        let both = &both;
        let rpc = |method, _: Value| async move {
            match method {
                "mainPage" => Ok(json!({"sections":[{"items":[{"name":"Test","url":"card"}]}]})),
                "search" => { both.wait().await; Ok(json!({"items":[{"url":"other"}]})) }
                "load" => { both.wait().await; Ok(json!({"name":"Test","dataUrl":"item"})) }
                "loadLinks" => Ok(json!({"links":[{}]})),
                _ => unreachable!(),
            }
        };
        let steps = tokio::time::timeout(Duration::from_secs(1), probe_content(true, rpc)).await.unwrap();
        assert!(steps.iter().all(|s| s.outcome == Outcome::Ok));
    }

    #[tokio::test]
    async fn op12_search_only_crash_does_not_trigger_load() {
        let steps = probe_content(false, |method, _| async move {
            assert_eq!(method, "search");
            Err("motor kapandı".to_owned())
        }).await;
        assert_eq!(steps.map(|s| s.outcome), [Outcome::Skipped, Outcome::Crash, Outcome::Skipped, Outcome::Skipped]);
    }

    #[tokio::test]
    #[ignore = "requires isolated profile, AppContainer launcher and test plugins"]
    async fn op12_isolated_plugin_timings() {
        let data = PathBuf::from(std::env::var_os("TURKOSTREAM_DATA").unwrap());
        assert!(data.join("op12-isolated").is_file());
        let engine = Engine::new(&data);
        let _hold = engine.hold();
        let mut tasks = tokio::task::JoinSet::new();
        for file in ["ATV.cs3", "TRT1.cs3"] {
            let path = data.join("plugins").join(file);
            assert!(path.is_file());
            let engine = engine.clone();
            tasks.spawn(async move {
                let start = Instant::now();
                let steps = probe(&engine, &path, "", false).await;
                println!("{file} wall_ms={} steps={:?}", start.elapsed().as_millis(),
                    steps.iter().map(|s| (s.step, s.outcome, s.ms)).collect::<Vec<_>>());
                assert_eq!(steps[0].outcome, Outcome::Ok);
                assert!(!steps.iter().any(|s| s.outcome == Outcome::Crash));
                assert!(!engine.is_loaded(&path).await);
            });
        }
        while let Some(done) = tasks.join_next().await { done.unwrap(); }
        engine.shutdown_bounded(Duration::from_secs(3)).await;
    }

    #[test]
    fn healthy_slow_untested() {
        assert_eq!(classify(&[]), Health::Untested);
        assert_eq!(classify(&all_ok(1000)), Health::Healthy);
        assert_eq!(classify(&all_ok(SLOW_MS + 1)), Health::Slow);
        // A slow icon is not a slow plugin; a broken icon is not a broken one.
        let mut v = all_ok(1000);
        v[1] = st(Step::Icon, Outcome::Failed, 30_000);
        assert_eq!(classify(&v), Health::Healthy);
    }

    #[test]
    fn broken_when_nothing_can_be_found_or_the_engine_dies() {
        let mut v = all_ok(1000);
        v[0].outcome = Outcome::Failed;
        assert_eq!(classify(&v), Health::Broken);
        let mut v = all_ok(1000);
        v[0].outcome = Outcome::Empty; // no usable provider
        assert_eq!(classify(&v), Health::Broken);
        let mut v = all_ok(1000);
        v[2].outcome = Outcome::Failed;
        v[2].error = "IllegalStateException".into();
        v[3].outcome = Outcome::Empty;
        assert_eq!(classify(&v), Health::Broken);
        let mut v = all_ok(1000);
        v[5].outcome = Outcome::Crash;
        assert_eq!(classify(&v), Health::Broken);
    }

    fn manifest(outcome: Outcome, error: &str) -> Vec<StepResult> {
        let mut v = vec![StepResult { step: Step::Manifest, outcome, ms: 5, error: error.into() }];
        v.extend([Step::Icon, Step::MainPage, Step::Search, Step::Load, Step::LoadLinks].map(skipped));
        v
    }

    #[test]
    fn a_plugin_that_could_not_load_in_time_is_not_broken() {
        assert_eq!(classify(&manifest(Outcome::Timeout, "")), Health::Transient);
        for e in [
            "eklenti 45 sn içinde yüklenmedi; motor yeniden başlatıldı",
            "eklenti önceki yüklemede motoru kilitledi; bu oturumda devre dışı",
            "motor zaman aşımı",
            "java.net.UnknownHostException: example.com",
            "HTTP 403 Forbidden",
            "HTTP error: 404",
        ] {
            let v = manifest(Outcome::Failed, e);
            assert_eq!(classify(&v), Health::Transient, "{e}");
            assert!(worth_retry(&v), "{e}");
        }
        // Its own fault stays its own fault.
        for e in ["IllegalStateException: boom", "invalid dex 14032", ""] {
            assert_eq!(classify(&manifest(Outcome::Failed, e)), Health::Broken, "{e}");
        }
        assert_eq!(classify(&manifest(Outcome::Crash, "motor kapandı: OutOfMemoryError")), Health::Broken);
        assert_eq!(classify(&manifest(Outcome::Failed, "NoSuchMethodError: x")), Health::Incompatible);
    }

    #[test]
    fn another_plugins_hang_is_not_this_ones_crash() {
        let r = Err("motor kapandı: başka bir eklenti motoru kilitledi".to_owned());
        let step = result(Step::Manifest, &r, 5, false, |_| false);
        assert_eq!(step.outcome, Outcome::Failed);
        assert_eq!(classify(&[step]), Health::Transient);
        assert!(crashed("motor kapandı: OutOfMemoryError") && crashed("motor yanıt vermedi"));
    }

    #[test]
    fn only_doubtful_failures_are_probed_again() {
        assert!(worth_retry(&manifest(Outcome::Timeout, "")));
        assert!(worth_retry(&manifest(Outcome::Crash, "motor kapandı")));
        assert!(worth_retry(&manifest(Outcome::Failed, "IllegalStateException")));
        assert!(!worth_retry(&manifest(Outcome::Failed, "NoClassDefFoundError: x/Y")));
        assert!(!worth_retry(&manifest(Outcome::Empty, "kullanılabilir sağlayıcı yok")));
        assert!(!worth_retry(&all_ok(1000)));
        let mut v = all_ok(1000);
        v[2] = StepResult { step: Step::MainPage, outcome: Outcome::Failed, ms: 5, error: "IllegalStateException".into() };
        v[3].outcome = Outcome::Empty;
        assert!(worth_retry(&v), "unexplained: classified broken");
        v[2].error = "HTTP 503 Service".into();
        assert!(!worth_retry(&v), "a known passing error is recorded as such");
    }

    #[test]
    fn nothing_found_is_split_by_cause() {
        let mut v = all_ok(1000);
        v[2].outcome = Outcome::Empty;
        v[3].outcome = Outcome::Empty;
        assert_eq!(classify(&v), Health::Empty, "an empty home page alone is not broken");
        v[2].outcome = Outcome::Skipped;
        assert_eq!(classify(&v), Health::Empty);
        let mut v = all_ok(1000);
        v[2].outcome = Outcome::Timeout;
        v[3].outcome = Outcome::Empty;
        assert_eq!(classify(&v), Health::Transient);
        v[3] = StepResult { step: Step::Search, outcome: Outcome::Failed, ms: 50, error: "HTTP 503 Service Unavailable".into() };
        assert_eq!(classify(&v), Health::Transient);
        v[3].error = "Lütfen giriş yapın (login required)".into();
        assert_eq!(classify(&v), Health::NeedsConfig);
        v[3].error = "java.lang.NoSuchMethodError: getMainPage".into();
        assert_eq!(classify(&v), Health::Incompatible);
        let mut v = all_ok(1000);
        v[0] = StepResult { step: Step::Manifest, outcome: Outcome::Failed, ms: 5, error: "NoClassDefFoundError: x/Y".into() };
        assert_eq!(classify(&v), Health::Incompatible);
        // Found content: later failures stay partial whatever their cause.
        let mut v = all_ok(1000);
        v[5] = StepResult { step: Step::LoadLinks, outcome: Outcome::Failed, ms: 5, error: "login".into() };
        assert_eq!(classify(&v), Health::Partial);
    }

    #[test]
    fn urls_in_errors_keep_only_the_host() {
        assert_eq!(redact("403 for https://cdn.example.com/v/abc?token=secret&e=1 then"), "403 for <cdn.example.com> then");
        assert_eq!(redact("a http://u:p@h.io/x, b https://k.net"), "a <h.io>, b <k.net>");
        assert_eq!(redact("no url here"), "no url here");
        assert_eq!(redact("stremio://t.io/providers=a,b|torbox=KEY/manifest.json açılmadı"), "<t.io> açılmadı");
        let dir = std::env::temp_dir().join(format!("ks-health-r-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut v = all_ok(10);
        v[2].outcome = Outcome::Empty;
        v[3] = StepResult { step: Step::Search, outcome: Outcome::Failed, ms: 5, error: "boom https://x.org/a?sig=1".into() };
        let mut r = report(v, 1);
        r.health = Health::Broken; // as an older build stored it
        r.last_error = "arama: boom https://x.org/a?sig=1".into();
        let mut s = Store::default();
        s.reports.insert("k".into(), r);
        save_store(&dir, &s).unwrap();
        let back = load_store(&dir);
        let r = &back.reports["k"];
        assert_eq!(r.last_error, "ana sayfa: boş sonuç");
        assert!(r.steps.iter().all(|s| !s.error.contains("sig=")));
        let disk = std::fs::read_to_string(store_path(&dir)).unwrap();
        assert!(!disk.contains("sig=") && !disk.contains("x.org/a"), "rewritten on load");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn partial_when_a_later_step_fails_or_is_empty() {
        let mut v = all_ok(1000);
        v[5].outcome = Outcome::Empty; // no links
        assert_eq!(classify(&v), Health::Partial);
        let mut v = all_ok(1000);
        v[3].outcome = Outcome::Empty; // search empty but main page works
        assert_eq!(classify(&v), Health::Partial);
        let mut v = all_ok(1000);
        v[4].outcome = Outcome::Failed;
        v[5].outcome = Outcome::Skipped; // never reached
        assert_eq!(classify(&v), Health::Partial);
        // No main page (skipped) but search → load → links works: healthy.
        let mut v = all_ok(1000);
        v[2].outcome = Outcome::Skipped;
        assert_eq!(classify(&v), Health::Healthy);
    }

    #[test]
    fn report_keeps_the_first_error_and_slowest_step() {
        let mut v = all_ok(2500);
        v[5] = StepResult { step: Step::LoadLinks, outcome: Outcome::Failed, ms: 400, error: "403".into() };
        let r = report(v, 1_700_000_000);
        assert_eq!(r.health, Health::Partial);
        assert_eq!(r.max_ms, 2500);
        assert_eq!(r.last_error, "bağlantılar: 403");
        assert!(summary(&r).contains("2.5 sn"));
        let mut v = all_ok(100);
        v[3].outcome = Outcome::Timeout;
        assert_eq!(first_error(&v), "arama: zaman aşımı");
        let mut v = all_ok(100);
        v[4] = StepResult { step: Step::Load, outcome: Outcome::Crash, ms: 5, error: "motor kapandı: ".into() };
        assert_eq!(first_error(&v), "içerik: motor çöktü");
        v[4].error = "motor kapandı: OutOfMemoryError".into();
        assert_eq!(first_error(&v), "içerik: motor çöktü: OutOfMemoryError");
    }

    #[test]
    fn store_round_trips() {
        let dir = std::env::temp_dir().join(format!("ks-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Store::default();
        s.reports.insert("repo/Plugin".into(), report(all_ok(1000), 1));
        save_store(&dir, &s).unwrap();
        let back = load_store(&dir);
        assert_eq!(back.reports.get("repo/Plugin").map(|r| r.health), Some(Health::Healthy));
        std::fs::remove_dir_all(&dir).ok();
        assert!(load_store(&dir).reports.is_empty(), "missing file = nothing tested");
    }

    #[test]
    fn query_and_links_data() {
        assert_eq!(query_from("Kızıl Goncalar (2023)").as_deref(), Some("Kızıl"));
        assert_eq!(query_from("2 Ay").as_deref(), None);
        let series = json!({ "episodes": [{ "data": "" }, { "data": "ep2" }] });
        assert_eq!(links_data(&series, "u").as_deref(), Some("ep2"));
        assert_eq!(links_data(&json!({ "dataUrl": "film" }), "u").as_deref(), Some("film"));
        assert_eq!(links_data(&json!({}), "u").as_deref(), Some("u"));
        assert_eq!(links_data(&json!({ "episodes": [] }), "u"), None);
    }
}
