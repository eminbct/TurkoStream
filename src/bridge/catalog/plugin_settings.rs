//! Extension settings in the app's own modal (OP07.2).
//!
//! Two sources, one form:
//! - **Engine screens.** The extension draws its settings with the engine's
//!   UI host (`openSettings`); its window tree arrives as `ui` events and is
//!   flattened into `FormRow`s. Actions go back as `uiAction` to that engine
//!   process and session only, so a restarted engine never receives them.
//! - **Native schemas.** Extensions whose screen is Jetpack Compose cannot
//!   draw here (no Compose runtime; the engine answers "showed no settings
//!   screen"). For the two verified ones (Jellyfin, Ultima) the app shows its
//!   own small form and writes the extension's preferences with the agent's
//!   `kasPrefsPut`. Any other such extension gets an explicit error.
//!
//! Secrets (Jellyfin password / API key) never reach the engine's preference
//! files: they are pushed as transient values, kept on disk only DPAPI-sealed
//! in `plugin_settings.json`, and pushed again before the plugin loads in each
//! new engine process (`Engine::set_prefill`).

use super::*;
use std::sync::atomic::AtomicU64;

use crate::FormRow;

/// A `FormRow` before it reaches the UI thread (`ModelRc` is not `Send`).
#[derive(Clone, Debug, Default)]
pub(super) struct PRow {
    pub id: i32,
    pub kind: SharedString,
    pub label: SharedString,
    pub hint: SharedString,
    pub value: SharedString,
    pub checked: bool,
    pub secret: bool,
    pub multiline: bool,
    pub number: bool,
    pub options: Vec<SharedString>,
    pub selected: i32,
    pub enabled: bool,
    pub indent: i32,
    pub num: i32,
    pub max: i32,
}

impl PRow {
    fn ui(self) -> FormRow {
        FormRow {
            id: self.id,
            kind: self.kind,
            label: self.label,
            hint: self.hint,
            value: self.value,
            checked: self.checked,
            secret: self.secret,
            multiline: self.multiline,
            number: self.number,
            options: ModelRc::new(VecModel::from(self.options)),
            selected: self.selected,
            enabled: self.enabled,
            indent: self.indent,
            num: self.num,
            max: self.max,
        }
    }
}

const NO_SCREEN: &str = "showed no settings screen";
const NO_SETTINGS: &str = "has no settings screen";
/// Rows drawn from one engine window at most (the engine already caps the tree).
const MAX_ROWS: usize = 1500;
const JELLYFIN_PREFS: &str = "Jellyfin";
const ULTIMA_PREFS: &str = "rebuild_preference";
const ULTIMA_LIST: &str = "ULTIMA_EXTENSIONS_LIST";
const ULTIMA_CONFIG: &str = "ULTIMA_CONFIG";
const STORE_FILE: &str = "plugin_settings.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NKind {
    Heading,
    Note,
    Text,
    Url,
    Secret,
    Number,
    Switch,
    Check,
    Button,
}

#[derive(Clone, Debug)]
pub(super) struct NField {
    pub key: String,
    pub kind: NKind,
    pub label: String,
    pub hint: String,
    pub value: String,
    pub on: bool,
}

impl NField {
    fn new(key: &str, kind: NKind, label: &str) -> Self {
        Self { key: key.into(), kind, label: label.into(), hint: String::new(), value: String::new(), on: false }
    }
    fn hint(mut self, h: &str) -> Self {
        self.hint = h.into();
        self
    }
    fn value(mut self, v: &str) -> Self {
        self.value = v.into();
        self
    }
    fn on(mut self, on: bool) -> Self {
        self.on = on;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Schema {
    Jellyfin,
    Ultima,
}

/// The verified native schema for an extension, by its manifest name.
pub(super) fn schema_for(name: &str) -> Option<Schema> {
    match name.trim() {
        "Jellyfin" => Some(Schema::Jellyfin),
        "Ultima" => Some(Schema::Ultima),
        _ => None,
    }
}

enum Mode {
    Engine { cid: u64, session: i64, windows: Vec<Value>, dirty: HashMap<i64, String> },
    Native { schema: Schema, fields: Vec<NField>, stored: HashMap<String, String>, ultima: Option<UltimaData> },
}

/// What the Ultima form was built from.
#[derive(Clone, Default)]
pub(super) struct UltimaData {
    /// provider → its sections (name, data, horizontal)
    pub providers: Vec<(String, Vec<(String, String, bool)>)>,
    pub list: Value,
    pub config: Value,
    /// provider → plugin key that registers it
    pub owner: HashMap<String, String>,
}

struct Form {
    gen: u64,
    path: PathBuf,
    key: String,
    name: String,
    mode: Mode,
}

static FORM: Mutex<Option<Form>> = Mutex::new(None);
static GEN: AtomicU64 = AtomicU64::new(0);
/// Plugins whose engine screen failed this session: go straight to the native form.
static NATIVE: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn form() -> std::sync::MutexGuard<'static, Option<Form>> {
    FORM.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------- rows

fn row(id: i32, kind: &str, label: &str) -> PRow {
    PRow { id, kind: kind.into(), label: label.into(), enabled: true, ..Default::default() }
}

fn texts(v: &Value) -> Vec<SharedString> {
    v.as_array().map(|a| a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string).into()).collect()).unwrap_or_default()
}

/// The texts and toggles under a tappable container; `other` when it holds
/// anything else a person could act on (then its parts stay separate rows).
fn parts(n: &Value, top: bool, words: &mut Vec<String>, toggles: &mut Vec<Value>, other: &mut bool) {
    match n.get("kind").and_then(Value::as_str).unwrap_or("other") {
        "text" => words.push(s(n, "text")),
        "image" => {}
        "switch" | "checkbox" => toggles.push(n.clone()),
        "row" | "column" | "box" | "page" | "card" | "other" if top || !n.get("tappable").and_then(Value::as_bool).unwrap_or(false) => {
            for c in n.get("children").and_then(Value::as_array).into_iter().flatten() {
                parts(c, false, words, toggles, other);
            }
        }
        _ => *other = true,
    }
}

/// The action a toggle row sends: `check` on a real toggle, `click` on the
/// container standing for it.
fn toggle_action(id: i64, on: bool) -> (&'static str, Value) {
    fn find(n: &Value, id: i64) -> Option<&Value> {
        if n.get("id").and_then(Value::as_i64) == Some(id) {
            return Some(n);
        }
        n.get("children").and_then(Value::as_array)?.iter().find_map(|c| find(c, id))
    }
    let f = form();
    let kind = match f.as_ref().map(|f| &f.mode) {
        Some(Mode::Engine { windows, .. }) => windows.iter().find_map(|w| w.get("root").and_then(|r| find(r, id))).and_then(|n| n.get("kind")).and_then(Value::as_str).map(str::to_string),
        _ => None,
    };
    match kind.as_deref() {
        None | Some("switch" | "checkbox" | "radio") => ("check", json!(on)),
        _ => ("click", Value::Null),
    }
}

/// The top (last visible) window of an engine screen: its title, root node and rows.
pub(super) fn flatten(windows: &[Value], dirty: &HashMap<i64, String>) -> (String, Option<i64>, Vec<PRow>) {
    let Some(top) = windows.iter().rev().find(|w| !w.get("hidden").and_then(Value::as_bool).unwrap_or(false)) else {
        return (String::new(), None, Vec::new());
    };
    let mut out = Vec::new();
    if let Some(root) = top.get("root") {
        walk(root, 0, dirty, &mut out);
    }
    (s(top, "title"), top.pointer("/root/id").and_then(Value::as_i64), out)
}

fn walk(n: &Value, depth: i32, dirty: &HashMap<i64, String>, out: &mut Vec<PRow>) {
    if out.len() >= MAX_ROWS {
        return;
    }
    let id = n.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let kind = n.get("kind").and_then(Value::as_str).unwrap_or("other");
    let text = s(n, "text");
    let enabled = n.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let b = |k: &str| n.get(k).and_then(Value::as_bool).unwrap_or(false);
    let r = |k: &str, label: &str| {
        let mut x = row(id as i32, k, label);
        x.enabled = enabled;
        x.indent = depth.min(4);
        x
    };
    // A tappable container (an expandable section header, a list entry, a
    // labelled toggle row): one row. Texts only → a link that clicks it; one
    // switch with its texts → that switch, toggled by clicking the container
    // (extensions stage the change in the row's own click listener).
    if b("tappable") && !matches!(kind, "button" | "iconButton" | "text" | "switch" | "checkbox" | "radio") {
        let (mut words, mut toggles, mut other) = (Vec::new(), Vec::new(), false);
        parts(n, true, &mut words, &mut toggles, &mut other);
        words.retain(|t: &String| !t.is_empty() && !matches!(t.as_str(), "▼" | "▲" | "›"));
        if !other && toggles.len() <= 1 {
            match toggles.first() {
                None => out.push(r("link", &words.join("  ·  "))),
                Some(tg) => {
                    let mut x = r(if s(tg, "kind") == "checkbox" { "check" } else { "switch" }, words.first().map_or("", String::as_str));
                    x.hint = words.get(1..).unwrap_or_default().join("  ·  ").into();
                    x.checked = tg.get("checked").and_then(Value::as_bool).unwrap_or(false);
                    out.push(x);
                }
            }
            return;
        }
    }
    let leaf = match kind {
        "text" if !text.is_empty() => Some(r(if b("tappable") { "link" } else if b("heading") { "heading" } else { "text" }, &text)),
        "field" => {
            let mut x = r("field", &s(n, "label"));
            x.hint = s(n, "hint").into();
            x.value = dirty.get(&id).cloned().unwrap_or_else(|| n.get("text").and_then(Value::as_str).unwrap_or("").to_string()).into();
            let input = s(n, "input");
            x.secret = input == "password";
            x.multiline = input == "multiline";
            x.number = input == "number";
            Some(x)
        }
        "switch" | "checkbox" | "radio" => {
            let mut x = r(match kind {
                "switch" => "switch",
                "checkbox" => "check",
                _ => "radio",
            }, &text);
            x.checked = b("checked");
            Some(x)
        }
        "dropdown" => {
            let mut x = r("select", &text);
            x.options = texts(n.get("options").unwrap_or(&Value::Null));
            x.selected = n.get("selected").and_then(Value::as_i64).unwrap_or(-1) as i32;
            Some(x)
        }
        "button" | "iconButton" => {
            let label = [text.clone(), s(n, "label")].into_iter().find(|t| !t.is_empty()).unwrap_or_else(|| "•".into());
            Some(r("button", &label))
        }
        "slider" => {
            let mut x = r("slider", &text);
            x.num = n.get("value").and_then(Value::as_f64).unwrap_or(0.0) as i32;
            x.max = n.get("max").and_then(Value::as_f64).unwrap_or(100.0).max(1.0) as i32;
            Some(x)
        }
        "progress" => {
            let mut x = r("progress", &text);
            x.num = (n.get("value").and_then(Value::as_f64).unwrap_or(0.0) * 100.0) as i32;
            x.max = 100;
            Some(x)
        }
        _ => None,
    };
    let is_leaf = leaf.is_some();
    if let Some(x) = leaf {
        out.push(x);
    }
    // A button's caption is its own text; its children only repeat it.
    if is_leaf && matches!(kind, "button" | "iconButton" | "switch" | "checkbox" | "radio") {
        return;
    }
    if let Some(ch) = n.get("children").and_then(Value::as_array) {
        let d = if matches!(kind, "page" | "column" | "row") { depth } else { depth + 1 };
        for c in ch {
            walk(c, d, dirty, out);
        }
    }
}

pub(super) fn native_rows(fields: &[NField], stored: &HashMap<String, String>) -> Vec<PRow> {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let id = i as i32;
            match f.kind {
                NKind::Heading => row(id, "heading", &f.label),
                NKind::Note => row(id, "text", &f.label),
                NKind::Button => row(id, "button", &f.label),
                NKind::Switch | NKind::Check => {
                    let mut x = row(id, if f.kind == NKind::Switch { "switch" } else { "check" }, &f.label);
                    x.checked = f.on;
                    x.indent = i32::from(f.kind == NKind::Check);
                    x
                }
                NKind::Text | NKind::Url | NKind::Secret | NKind::Number => {
                    let mut x = row(id, "field", &f.label);
                    x.value = f.value.clone().into();
                    x.secret = f.kind == NKind::Secret;
                    x.number = f.kind == NKind::Number;
                    x.hint = if f.kind == NKind::Secret && stored.contains_key(&f.key) { "Kayıtlı — değiştirmek için yazın".into() } else { f.hint.clone().into() };
                    x
                }
            }
        })
        .collect()
}

// ---------------------------------------------------------------- Jellyfin

pub(super) fn jellyfin_fields(url: &str, user: &str) -> Vec<NField> {
    vec![
        NField::new("", NKind::Note, "Jellyfin sunucunuzun adresi ve hesabınız. Parola ve API anahtarı Windows'un kullanıcıya özel şifrelemesiyle saklanır."),
        NField::new("url", NKind::Url, "Sunucu adresi").hint("https://jellyfin.example.com").value(url),
        NField::new("username", NKind::Text, "Kullanıcı adı").value(user),
        NField::new("password", NKind::Secret, "Parola"),
        NField::new("apiKey", NKind::Secret, "API anahtarı (kullanıcı adı yerine)"),
        NField::new("__clear", NKind::Button, "Kayıtlı parola ve anahtarı sil"),
    ]
}

/// The preferences to write and the secrets to keep, or why not.
pub(super) fn jellyfin_save(fields: &[NField], stored: &HashMap<String, String>) -> Result<(Value, HashMap<String, String>), String> {
    let get = |k: &str| fields.iter().find(|f| f.key == k).map(|f| f.value.trim().to_string()).unwrap_or_default();
    let url = get("url").trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err("Sunucu adresi gerekli.".into());
    }
    let parsed = reqwest::Url::parse(&url).map_err(|_| "Sunucu adresi geçerli bir URL değil.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err("Sunucu adresi http:// veya https:// ile başlamalı.".into());
    }
    let user = get("username");
    let mut secrets = HashMap::new();
    for k in ["password", "apiKey"] {
        let v = get(k);
        if !v.is_empty() {
            secrets.insert(k.to_string(), v);
        } else if let Some(old) = stored.get(k) {
            secrets.insert(k.to_string(), old.clone());
        }
    }
    if user.is_empty() && !secrets.contains_key("apiKey") {
        return Err("Kullanıcı adı veya API anahtarı gerekli.".into());
    }
    let mut values = serde_json::Map::new();
    values.insert("url".into(), json!(url));
    values.insert("username".into(), if user.is_empty() { Value::Null } else { json!(user) });
    for k in ["password", "apiKey"] {
        values.insert(k.into(), secrets.get(k).map_or(Value::Null, |v| json!(v)));
    }
    Ok((json!({ "name": JELLYFIN_PREFS, "values": values, "transient": ["password", "apiKey"] }), secrets))
}

/// Secrets alone, as pushed into each new engine process before the plugin loads.
fn secret_prefill(name: &str, secrets: &HashMap<String, String>) -> Option<Value> {
    if secrets.is_empty() {
        return None;
    }
    let keys: Vec<&String> = secrets.keys().collect();
    Some(json!({ "name": name, "values": secrets, "transient": keys }))
}

// ---------------------------------------------------------------- Ultima

fn parse_json_text(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(t)) => serde_json::from_str(t).unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

/// (enabled, priority, customName, horizontal) of a section Ultima already knows.
fn known_section<'a>(list: &'a Value, provider: &str, url: &str) -> Option<&'a Value> {
    list.as_array()?.iter().filter(|p| s(p, "name") == provider).flat_map(|p| p.get("sections").and_then(Value::as_array).into_iter().flatten()).find(|x| s(x, "url") == url)
}

pub(super) fn ultima_fields(d: &UltimaData) -> Vec<NField> {
    let search: HashSet<String> = d.config.get("searchProviders").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let num = |k: &str, def: i64| d.config.get(k).and_then(Value::as_i64).unwrap_or(def).to_string();
    let mut f = vec![NField::new("", NKind::Note, "Ana sayfada birleştirilecek bölümleri ve aramada kullanılacak sağlayıcıları seçin. Seçilen sağlayıcıların eklentileri Ultima'dan önce yüklenir.")];
    if d.providers.is_empty() {
        f.push(NField::new("", NKind::Note, "Yüklü ve etkin başka eklenti yok: önce bir sağlayıcı eklentisi kurun."));
    }
    for (p, sections) in &d.providers {
        f.push(NField::new("", NKind::Heading, p));
        f.push(NField::new(&format!("search\u{1f}{p}"), NKind::Switch, "Aramada kullan").on(search.contains(p)));
        for (name, data, _) in sections {
            let on = known_section(&d.list, p, data).and_then(|x| x.get("enabled")).and_then(Value::as_bool).unwrap_or(false);
            f.push(NField::new(&format!("sec\u{1f}{p}\u{1f}{data}"), NKind::Check, name).on(on));
        }
    }
    f.push(NField::new("", NKind::Heading, "Zaman aşımları"));
    f.push(NField::new("sectionTimeoutSec", NKind::Number, "Bölüm zaman aşımı (sn)").value(&num("sectionTimeoutSec", 15)));
    f.push(NField::new("searchTimeoutSec", NKind::Number, "Arama zaman aşımı (sn)").value(&num("searchTimeoutSec", 15)));
    f.push(NField::new("serveStaleOnError", NKind::Switch, "Hata olursa son başarılı sonucu göster").on(d.config.get("serveStaleOnError").and_then(Value::as_bool).unwrap_or(true)));
    f
}

/// (`kasPrefsPut` params, dependency plugin keys) for the chosen form, or why not.
pub(super) fn ultima_save(fields: &[NField], d: &UltimaData) -> Result<(Value, Vec<String>), String> {
    let on = |k: &str| fields.iter().find(|f| f.key == k).is_some_and(|f| f.on);
    let secs = |k: &str| -> Result<i64, String> {
        let f = fields.iter().find(|f| f.key == k).map(|f| f.value.trim().to_string()).unwrap_or_default();
        match f.parse::<i64>() {
            Ok(n) if (1..=300).contains(&n) => Ok(n),
            _ => Err(format!("{} 1–300 saniye olmalı.", fields.iter().find(|x| x.key == k).map_or(k, |x| x.label.as_str()))),
        }
    };
    let (sec_t, search_t) = (secs("sectionTimeoutSec")?, secs("searchTimeoutSec")?);
    let mut list: Vec<Value> = Vec::new();
    let mut search: Vec<String> = Vec::new();
    let mut deps: Vec<String> = Vec::new();
    let mut prio = 0i64;
    for (p, sections) in &d.providers {
        let mut out = Vec::new();
        let mut any = false;
        for (name, data, horizontal) in sections {
            let enabled = on(&format!("sec\u{1f}{p}\u{1f}{data}"));
            any |= enabled;
            let old = known_section(&d.list, p, data);
            let mut x = json!({ "name": name, "url": data, "pluginName": p, "enabled": enabled, "priority": old.and_then(|o| o.get("priority")).and_then(Value::as_i64).unwrap_or(prio) });
            if let Some(c) = old.and_then(|o| o.get("customName")).filter(|c| !c.is_null()) {
                x["customName"] = c.clone();
            }
            if *horizontal || old.and_then(|o| o.get("horizontal")).and_then(Value::as_bool).unwrap_or(false) {
                x["horizontal"] = json!(true);
            }
            prio += 1;
            out.push(x);
        }
        let in_search = on(&format!("search\u{1f}{p}"));
        if in_search {
            search.push(p.clone());
        }
        if any || in_search {
            if let Some(k) = d.owner.get(p) {
                if !deps.contains(k) {
                    deps.push(k.clone());
                }
            }
        }
        list.push(json!({ "name": p, "sections": out }));
    }
    // Providers not loaded now (a disabled plugin) keep what Ultima knew of them.
    for old in d.list.as_array().into_iter().flatten() {
        if !d.providers.iter().any(|(p, _)| *p == s(old, "name")) {
            list.push(old.clone());
        }
    }
    let mut config = if d.config.is_object() { d.config.clone() } else { json!({}) };
    config["searchProviders"] = json!(search);
    config["sectionTimeoutSec"] = json!(sec_t);
    config["searchTimeoutSec"] = json!(search_t);
    config["serveStaleOnError"] = json!(on("serveStaleOnError"));
    let values = json!({ ULTIMA_LIST: serde_json::to_string(&list).unwrap_or_default(), ULTIMA_CONFIG: serde_json::to_string(&config).unwrap_or_default() });
    Ok((json!({ "name": ULTIMA_PREFS, "values": values }), deps))
}

// ---------------------------------------------------------------- store (DPAPI)

fn store_path() -> PathBuf {
    app_data_dir().join(STORE_FILE)
}

fn store_read() -> serde_json::Map<String, Value> {
    std::fs::read(store_path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn store_write(m: &serde_json::Map<String, Value>) -> Result<(), String> {
    let p = store_path();
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(m).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(t: &str) -> Option<Vec<u8>> {
    (0..t.len()).step_by(2).map(|i| t.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok())).collect()
}

#[cfg(windows)]
pub(crate) mod seal {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    const ENTROPY: &[u8] = b"KasmayanStream extension secret v1";

    fn blob(b: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as *mut u8 }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI returned `cbData` bytes at `pbData`, allocated with LocalAlloc.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
            v
        }
    }

    /// Sealed to the current Windows user (DPAPI).
    pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
        let (input, ent) = (blob(data), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: the blobs point at live slices for the duration of the call.
        unsafe { CryptProtectData(&input, windows::core::PCWSTR::null(), Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
        Some(take(out))
    }

    pub fn open(data: &[u8]) -> Option<Vec<u8>> {
        let (input, ent) = (blob(data), blob(ENTROPY));
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as above.
        unsafe { CryptUnprotectData(&input, None, Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out) }.ok()?;
        Some(take(out))
    }
}

#[cfg(not(windows))]
pub(crate) mod seal {
    // No user-bound key store here: secrets are not written to disk at all
    // (they live for this run only).
    pub fn seal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn open(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

/// (prefs name, secrets) kept for `key`.
fn secrets_of(m: &serde_json::Map<String, Value>, key: &str) -> HashMap<String, String> {
    m.get(key)
        .and_then(|e| e.get("secrets"))
        .and_then(Value::as_object)
        .map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), String::from_utf8(seal::open(&unhex(v.as_str()?)?)?).ok()?))).collect())
        .unwrap_or_default()
}

fn save_entry(key: &str, prefs: &str, secrets: Option<&HashMap<String, String>>, deps: Option<&[String]>) -> Result<(), String> {
    let mut m = store_read();
    let e = m.entry(key.to_string()).or_insert_with(|| json!({}));
    e["prefs"] = json!(prefs);
    if let Some(sec) = secrets {
        let mut o = serde_json::Map::new();
        for (k, v) in sec {
            let sealed = seal::seal(v.as_bytes()).ok_or("Sır güvenli depoya yazılamadı (DPAPI).")?;
            o.insert(k.clone(), json!(hex(&sealed)));
        }
        e["secrets"] = Value::Object(o);
    }
    if let Some(d) = deps {
        e["deps"] = json!(d);
    }
    store_write(&m)
}

/// Gives the engine every plugin's kept secrets and dependencies (start-up,
/// after installs: plugin files may have moved).
pub(super) fn sync(ctx: &Arc<Ctx>) {
    let m = store_read();
    if m.is_empty() {
        return;
    }
    let insts = ctx.installed();
    for (key, e) in &m {
        let Some(inst) = insts.iter().find(|i| i.rec.key == *key) else { continue };
        let prefs = e.get("prefs").and_then(Value::as_str).unwrap_or(JELLYFIN_PREFS);
        ctx.engine.set_prefill(&inst.path, secret_prefill(prefs, &secrets_of(&m, key)));
        let deps: Vec<PathBuf> = e.get("deps").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter_map(|k| insts.iter().find(|i| i.rec.key == k && i.rec.enabled)).map(|i| i.path.clone()).collect();
        ctx.engine.set_deps(&inst.path, deps);
    }
}

// ---------------------------------------------------------------- UI

fn render(w: &Weak<MainWindow>) {
    let snap = {
        let f = form();
        let Some(f) = f.as_ref() else { return };
        match &f.mode {
            Mode::Engine { windows, dirty, .. } => {
                let (title, _, rows) = flatten(windows, dirty);
                let depth = windows.iter().filter(|w| !w.get("hidden").and_then(Value::as_bool).unwrap_or(false)).count();
                (f.name.clone(), title, rows, false, depth > 1)
            }
            Mode::Native { fields, stored, schema, .. } => {
                let sub = match schema {
                    Schema::Jellyfin => "Sunucu ve hesap",
                    Schema::Ultima => "Katalog ve sağlayıcılar",
                };
                (f.name.clone(), sub.to_string(), native_rows(fields, stored), true, false)
            }
        }
    };
    ui_do(w, move |ui| {
        let sh = ui.global::<Shell>();
        let (name, sub, rows, native, deep) = snap;
        sh.set_ps_title(name.into());
        sh.set_ps_sub(sub.into());
        sh.set_ps_rows(ModelRc::new(VecModel::from(rows.into_iter().map(PRow::ui).collect::<Vec<_>>())));
        sh.set_ps_native(native);
        sh.set_ps_deep(deep);
        sh.set_ps_busy(false);
    });
}

fn status(w: &Weak<MainWindow>, msg: impl Into<String>, busy: bool) {
    let m: SharedString = msg.into().into();
    ui_do(w, move |ui| {
        let sh = ui.global::<Shell>();
        sh.set_ps_msg(m);
        sh.set_ps_busy(busy);
    });
}

fn close_modal(w: &Weak<MainWindow>) {
    ui_do(w, |ui| {
        let sh = ui.global::<Shell>();
        sh.set_ps_open(false);
        sh.set_ps_rows(ModelRc::default());
        sh.set_ps_busy(false);
    });
}

fn current(gen: u64) -> bool {
    form().as_ref().is_some_and(|f| f.gen == gen)
}

/// The settings changed: the plugin is loaded afresh, the views follow.
async fn reload(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, path: &Path) {
    if let Err(e) = ctx.engine.unload(path).await {
        tracing::warn!("unload after settings: {e}");
    }
    ctx.invalidate_plugin_meta(path);
    providers_grew(ctx, w, path.to_path_buf());
}

pub(super) fn open(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, idx: i32) {
    let Some(e) = ctx.st().plugins.get(idx.max(0) as usize).cloned() else { return };
    let Some(inst) = e.inst.clone().filter(|i| i.rec.enabled) else { return };
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let old = form().take();
    let (path, key, name) = (inst.path.clone(), e.key.clone(), e.m.name.clone());
    {
        let n: SharedString = name.clone().into();
        ui_do(w, move |ui| {
            let sh = ui.global::<Shell>();
            sh.set_ps_open(true);
            sh.set_ps_title(n);
            sh.set_ps_sub("Açılıyor…".into());
            sh.set_ps_rows(ModelRc::default());
            sh.set_ps_msg(SharedString::new());
            sh.set_ps_native(false);
            sh.set_ps_deep(false);
            sh.set_ps_busy(true);
        });
    }
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        if let Some(Form { mode: Mode::Engine { cid, session, .. }, .. }) = old {
            let _ = ctx.engine.call_on(cid, "closeUi", json!({ "session": session, "force": true })).await;
        }
        let native_known = NATIVE.lock().unwrap().as_ref().is_some_and(|s| s.contains(&path));
        if !native_known {
            match ctx.engine.open_settings(&path).await {
                Ok((cid, session, rx)) => {
                    // Taken under the lock: a newer open replaces this one, never both.
                    let stale = {
                        let mut f = form();
                        let stale = GEN.load(Ordering::SeqCst) != gen;
                        if !stale {
                            *f = Some(Form { gen, path: path.clone(), key, name, mode: Mode::Engine { cid, session, windows: Vec::new(), dirty: HashMap::new() } });
                        }
                        stale
                    };
                    if stale {
                        let _ = ctx.engine.call_on(cid, "closeUi", json!({ "session": session, "force": true })).await;
                        return;
                    }
                    tokio::spawn(listen(ctx, w, gen, cid, session, path, rx));
                    return;
                }
                Err(err) if err.contains(NO_SETTINGS) => {
                    status(&w, "Bu eklentinin ayarı yok.", false);
                    return;
                }
                Err(err) if err.contains(NO_SCREEN) || err.contains("NoSuchMethodError") || err.contains("NoClassDefFoundError") => {
                    tracing::info!(plugin = %name, "engine settings screen unavailable: {err}");
                    NATIVE.lock().unwrap().get_or_insert_with(HashSet::new).insert(path.clone());
                }
                Err(err) => {
                    status(&w, format!("Ayar ekranı açılamadı: {err}"), false);
                    return;
                }
            }
        }
        let Some(schema) = schema_for(&name) else {
            status(&w, "Bu eklentinin ayar ekranı Jetpack Compose ile çiziliyor; uygulamada desteklenmiyor ve doğrulanmış yerel şeması yok.", false);
            return;
        };
        match load_native(&ctx, schema, &path, &key).await {
            Ok((fields, stored, ultima)) => {
                if GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                *form() = Some(Form { gen, path, key, name, mode: Mode::Native { schema, fields, stored, ultima } });
                render(&w);
            }
            Err(e) => status(&w, format!("Ayarlar okunamadı: {e}"), false),
        }
    });
}

async fn load_native(ctx: &Arc<Ctx>, schema: Schema, path: &Path, key: &str) -> Result<(Vec<NField>, HashMap<String, String>, Option<UltimaData>), String> {
    match schema {
        Schema::Jellyfin => {
            let r = ctx.engine.call(Some(path), "kasPrefsGet", json!({ "name": JELLYFIN_PREFS, "keys": ["url", "username"] })).await?;
            let v = r.get("values").cloned().unwrap_or_default();
            Ok((jellyfin_fields(&s(&v, "url"), &s(&v, "username")), secrets_of(&store_read(), key), None))
        }
        Schema::Ultima => {
            // Every enabled plugin loaded (at once; each bounded by the engine's
            // load timeout), so their sections can be listed. One that fails
            // to load is left out: the form shows what is there.
            let mine: HashSet<String> = ctx.engine.plugin_info(path).await?.get("providers").and_then(Value::as_array).into_iter().flatten().map(|p| s(p, "name")).collect();
            let mut loads = tokio::task::JoinSet::new();
            for i in ctx.installed().into_iter().filter(|i| i.rec.enabled && i.path != path) {
                let engine = ctx.engine.clone();
                loads.spawn(async move { (i.rec.key.clone(), i.rec.name.clone(), engine.plugin_info(&i.path).await) });
            }
            let mut owner = HashMap::new();
            while let Some(r) = loads.join_next().await {
                let Ok((key, name, info)) = r else { continue };
                match info {
                    Ok(v) => {
                        for p in v.get("providers").and_then(Value::as_array).into_iter().flatten() {
                            owner.entry(s(p, "name")).or_insert_with(|| key.clone());
                        }
                    }
                    Err(e) => tracing::warn!("Ultima settings: {name} did not load: {e}"),
                }
            }
            let provs = ctx.engine.call(None, "kasProviders", json!({})).await?;
            let mut providers: Vec<(String, Vec<(String, String, bool)>)> = provs
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| !mine.contains(&s(p, "name")) && owner.contains_key(&s(p, "name")))
                .map(|p| {
                    let secs = p.get("sections").and_then(Value::as_array).into_iter().flatten().map(|x| (s(x, "name"), s(x, "data"), x.get("horizontal").and_then(Value::as_bool).unwrap_or(false))).filter(|x| !x.1.is_empty()).collect();
                    (s(p, "name"), secs)
                })
                .collect();
            providers.sort_by_key(|p| p.0.to_lowercase());
            let r = ctx.engine.call(Some(path), "kasPrefsGet", json!({ "name": ULTIMA_PREFS, "keys": [ULTIMA_LIST, ULTIMA_CONFIG] })).await?;
            let v = r.get("values").cloned().unwrap_or_default();
            let d = UltimaData { providers, list: parse_json_text(v.get(ULTIMA_LIST)), config: parse_json_text(v.get(ULTIMA_CONFIG)), owner };
            Ok((ultima_fields(&d), HashMap::new(), Some(d)))
        }
    }
}

/// Follows one engine settings session until it closes.
async fn listen(ctx: Arc<Ctx>, w: Weak<MainWindow>, gen: u64, cid: u64, session: i64, path: PathBuf, mut rx: tokio::sync::broadcast::Receiver<crate::engine::EngineEvent>) {
    let same_plugin = |p: &str| {
        let norm = |x: &str| x.replace('\\', "/").to_lowercase();
        norm(p) == norm(&path.to_string_lossy())
    };
    loop {
        let ev = match rx.recv().await {
            Ok(e) => e,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue, // the next `ui` carries the whole tree
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        if ev.conn != cid {
            continue;
        }
        match ev.kind.as_str() {
            "ui" if ev.session == Some(session) => {
                let windows = ev.body.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
                {
                    let mut f = form();
                    let Some(Form { gen: g, mode: Mode::Engine { windows: ws, .. }, .. }) = f.as_mut() else { continue };
                    if *g != gen {
                        continue;
                    }
                    *ws = windows;
                }
                render(&w);
            }
            "uiClosed" if ev.session == Some(session) => {
                let actions = ev.body.get("actions").and_then(Value::as_i64).unwrap_or(0);
                let reason = s(&ev.body, "reason");
                let error = s(&ev.body, "error");
                if current(gen) {
                    *form() = None;
                    if error.is_empty() {
                        close_modal(&w);
                    } else {
                        ui_do(&w, |ui| ui.global::<Shell>().set_ps_rows(ModelRc::default()));
                        status(&w, format!("Eklentinin ayar ekranı hata verdi: {error}"), false);
                    }
                }
                if actions > 0 || reason == "restart" {
                    reload(&ctx, &w, &path).await;
                }
                return;
            }
            "restartRequested" if ev.plugin.as_deref().is_some_and(same_plugin) => {
                reload(&ctx, &w, &path).await;
            }
            _ => {}
        }
    }
    if current(gen) {
        *form() = None;
        status(&w, "Motor kapandı; ayar ekranı sona erdi.", false);
    }
}

/// (engine process, session, pending texts) of the open engine screen.
fn engine_target(take_dirty: bool) -> Option<(u64, i64, Vec<(i64, String)>)> {
    let mut f = form();
    match f.as_mut().map(|f| &mut f.mode) {
        Some(Mode::Engine { cid, session, dirty, .. }) => Some((*cid, *session, if take_dirty { dirty.drain().collect() } else { Vec::new() })),
        _ => None,
    }
}

async fn act(ctx: &Arc<Ctx>, cid: u64, session: i64, node: i64, action: &str, value: Value) -> Result<(), String> {
    ctx.engine.call_on(cid, "uiAction", json!({ "session": session, "node": node, "action": action, "value": value })).await.map(|_| ())
}

/// Sends the typed-but-uncommitted texts, then `then` (an action or a close).
fn engine_do(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, then: Option<(i64, &'static str, Value)>, close: Option<bool>) {
    let Some((cid, session, dirty)) = engine_target(true) else { return };
    let back = close == Some(false);
    let root = if back { form().as_ref().and_then(|f| if let Mode::Engine { windows, .. } = &f.mode { flatten(windows, &HashMap::new()).1 } else { None }) } else { None };
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        for (node, text) in dirty {
            if let Err(e) = act(&ctx, cid, session, node, "text", json!(text)).await {
                status(&w, format!("Ayar gönderilemedi: {e}"), false);
                return;
            }
        }
        let r = match (then, close, root) {
            (Some((node, action, value)), _, _) => act(&ctx, cid, session, node, action, value).await,
            (None, Some(false), Some(root)) => act(&ctx, cid, session, root, "close", Value::Null).await,
            (None, Some(_), _) => ctx.engine.call_on(cid, "closeUi", json!({ "session": session, "force": false })).await.map(|_| ()),
            _ => Ok(()),
        };
        if let Err(e) = r {
            status(&w, format!("Ayar gönderilemedi: {e}"), false);
        }
    });
}

fn native_edit(w: &Weak<MainWindow>, id: i32, f: impl FnOnce(&mut NField)) {
    let mut g = form();
    if let Some(Form { mode: Mode::Native { fields, .. }, .. }) = g.as_mut() {
        if let Some(x) = fields.get_mut(id.max(0) as usize) {
            f(x);
        }
    }
    drop(g);
    let _ = w;
}

pub(super) fn on_text(id: i32, text: String) {
    let mut g = form();
    match g.as_mut().map(|f| &mut f.mode) {
        Some(Mode::Engine { dirty, .. }) => {
            dirty.insert(i64::from(id), text);
        }
        Some(Mode::Native { fields, .. }) => {
            if let Some(x) = fields.get_mut(id.max(0) as usize) {
                x.value = text;
            }
        }
        None => {}
    }
}

pub(super) fn on_commit(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, id: i32, text: String) {
    on_text(id, text);
    if engine_target(false).is_some() {
        engine_do(ctx, w, Some((i64::from(id), "submit", Value::Null)), None);
    }
}

pub(super) fn on_toggle(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, id: i32, on: bool) {
    if engine_target(false).is_some() {
        let (action, value) = toggle_action(i64::from(id), on);
        engine_do(ctx, w, Some((i64::from(id), action, value)), None);
    } else {
        native_edit(w, id, |f| f.on = on);
    }
}

pub(super) fn on_pick(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, id: i32, index: i32) {
    if engine_target(false).is_some() {
        engine_do(ctx, w, Some((i64::from(id), "select", json!(index))), None);
    }
}

pub(super) fn on_slide(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, id: i32, value: i32) {
    if engine_target(false).is_some() {
        engine_do(ctx, w, Some((i64::from(id), "slide", json!(value))), None);
    }
}

pub(super) fn on_press(ctx: &Arc<Ctx>, w: &Weak<MainWindow>, id: i32) {
    if engine_target(false).is_some() {
        engine_do(ctx, w, Some((i64::from(id), "click", Value::Null)), None);
        return;
    }
    // Native buttons: only "forget the saved secrets".
    let mut g = form();
    if let Some(Form { mode: Mode::Native { fields, stored, .. }, .. }) = g.as_mut() {
        if fields.get(id.max(0) as usize).is_some_and(|f| f.key == "__clear") {
            stored.clear();
            for f in fields.iter_mut().filter(|f| f.kind == NKind::Secret) {
                f.value.clear();
            }
        }
    }
    drop(g);
    render(w);
    status(w, "Kayıtlı sırlar kaydettiğinizde silinecek.", false);
}

pub(super) fn on_back(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    if engine_target(false).is_some() {
        engine_do(ctx, w, None, Some(false));
    } else {
        *form() = None;
        close_modal(w);
    }
}

pub(super) fn on_close(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    if let Some((cid, session, _)) = engine_target(true) {
        // Unsent text is dropped: closing is not saving.
        let ctx = ctx.clone();
        runtime().spawn(async move {
            let _ = ctx.engine.call_on(cid, "closeUi", json!({ "session": session, "force": true })).await;
        });
    }
    *form() = None;
    close_modal(w);
}

pub(super) fn on_save(ctx: &Arc<Ctx>, w: &Weak<MainWindow>) {
    if engine_target(false).is_some() {
        // The extension stores each change itself; saving sends what is still typed and closes.
        engine_do(ctx, w, None, Some(true));
        return;
    }
    let snap = {
        let f = form();
        match f.as_ref() {
            Some(Form { gen, path, key, mode: Mode::Native { schema, fields, stored, ultima }, .. }) => Some((*gen, path.clone(), key.clone(), *schema, fields.clone(), stored.clone(), ultima.clone())),
            _ => None,
        }
    };
    let Some((gen, path, key, schema, fields, stored, ultima)) = snap else { return };
    let plan = match plan_save(schema, &fields, &stored, ultima.as_ref()) {
        Ok(x) => x,
        Err(e) => {
            status(w, e, false);
            return;
        }
    };
    status(w, "Kaydediliyor…", true);
    let (ctx, w) = (ctx.clone(), w.clone());
    runtime().spawn(async move {
        if let Err(e) = apply_save(&ctx, &path, &key, plan).await {
            status(&w, e, false);
            return;
        }
        ctx.invalidate_plugin_meta(&path);
        providers_grew(&ctx, &w, path.clone());
        if current(gen) {
            *form() = None;
            close_modal(&w);
            toast(&w, "Eklenti ayarları kaydedildi.");
        }
    });
}

/// (`kasPrefsPut` params, secrets to keep, dependencies) for a native form.
type SavePlan = (Value, Option<HashMap<String, String>>, Option<Vec<String>>);

fn plan_save(schema: Schema, fields: &[NField], stored: &HashMap<String, String>, ultima: Option<&UltimaData>) -> Result<SavePlan, String> {
    match schema {
        Schema::Jellyfin => jellyfin_save(fields, stored).map(|(p, sec)| (p, Some(sec), None)),
        Schema::Ultima => ultima.ok_or_else(|| "Ultima verisi yok.".to_string()).and_then(|d| ultima_save(fields, d)).map(|(p, deps)| (p, None, Some(deps))),
    }
}

/// Keeps the secrets (sealed) and dependencies, writes the preferences in the
/// engine, gives the engine the new prefill/dependencies and drops the loaded
/// plugin so its next call reads them.
async fn apply_save(ctx: &Arc<Ctx>, path: &Path, key: &str, (params, secrets, deps): SavePlan) -> Result<(), String> {
    save_entry(key, &s(&params, "name"), secrets.as_ref(), deps.as_deref())?;
    sync(ctx);
    // Unloaded first: the new values must not reach an instance that cached the old ones.
    ctx.engine.unload(path).await.map_err(|e| format!("Eklenti yeniden yüklenemedi: {e}"))?;
    ctx.engine.call(None, "kasPrefsPut", params).await.map_err(|e| format!("Ayarlar yazılamadı: {e}"))?;
    Ok(())
}

/// Whether the plugin row shows a settings button: installed, enabled and
/// not known to have no settings.
pub(super) fn has_settings(ctx: &Ctx, path: &Path) -> bool {
    !matches!(ctx.st().infos.get(path), Some(Some(v)) if v.get("hasSettings").and_then(Value::as_bool) == Some(false))
}

#[cfg(test)]
mod live;

#[cfg(test)]
mod tests {
    use super::*;

    fn fields_mut<'a>(f: &'a mut [NField], key: &str) -> &'a mut NField {
        f.iter_mut().find(|x| x.key == key).unwrap()
    }

    #[test]
    fn engine_tree_flattens_top_window() {
        let w = json!([
            { "id": 1, "kind": "dialog", "cancelable": true, "root": { "id": 10, "kind": "page", "children": [ { "id": 11, "kind": "text", "text": "eski" } ] } },
            { "id": 2, "kind": "dialog", "cancelable": true, "title": "Hesap", "root": { "id": 20, "kind": "page", "children": [
                { "id": 21, "kind": "text", "text": "Giriş", "heading": true },
                { "id": 22, "kind": "field", "hint": "Parola", "text": "", "input": "password" },
                { "id": 23, "kind": "column", "children": [ { "id": 24, "kind": "switch", "text": "Açık", "checked": true }, { "id": 25, "kind": "dropdown", "text": "Dil", "options": ["tr", "en"], "selected": 1 } ] },
                { "id": 26, "kind": "button", "text": "Kaydet", "enabled": false, "children": [ { "id": 27, "kind": "text", "text": "Kaydet" } ] },
                { "id": 28, "kind": "image" },
                { "id": 29, "kind": "row", "tappable": true, "children": [ { "id": 30, "kind": "text", "text": "Kaynaklar", "heading": true }, { "id": 31, "kind": "text", "text": "▼" } ] },
                { "id": 37, "kind": "row", "tappable": true, "children": [ { "id": 35, "kind": "column", "children": [ { "id": 33, "kind": "text", "text": "Yalnız indirme" }, { "id": 34, "kind": "text", "text": "Akış için değil" } ] }, { "id": 36, "kind": "switch", "tappable": true, "checked": true } ] }
            ] } },
            { "id": 3, "kind": "dialog", "hidden": true, "root": { "id": 30, "kind": "page" } }
        ]);
        let mut dirty = HashMap::new();
        dirty.insert(22, "gizli".to_string());
        let (title, root, rows) = flatten(w.as_array().unwrap(), &dirty);
        assert_eq!(title, "Hesap");
        assert_eq!(root, Some(20));
        let kinds: Vec<String> = rows.iter().map(|r| r.kind.to_string()).collect();
        assert_eq!(kinds, ["heading", "field", "switch", "select", "button", "link", "switch"]);
        assert!(rows[5].id == 29 && rows[5].label == "Kaynaklar");
        assert!(rows[6].id == 37 && rows[6].label == "Yalnız indirme" && rows[6].hint == "Akış için değil" && rows[6].checked);
        assert!(rows[1].secret && rows[1].value == "gizli");
        assert!(rows[2].checked && rows[3].selected == 1 && rows[3].options.len() == 2);
        assert!(!rows[4].enabled && rows[4].id == 26);
    }

    #[test]
    fn engine_rows_are_capped() {
        let kids: Vec<Value> = (0..5000).map(|i| json!({ "id": i + 2, "kind": "text", "text": "x" })).collect();
        let w = json!([{ "id": 1, "kind": "dialog", "root": { "id": 1, "kind": "page", "children": kids } }]);
        assert_eq!(flatten(w.as_array().unwrap(), &HashMap::new()).2.len(), MAX_ROWS);
    }

    #[test]
    fn jellyfin_validation_and_secrets() {
        let stored = HashMap::new();
        let mut f = jellyfin_fields("", "");
        assert!(jellyfin_save(&f, &stored).unwrap_err().contains("adresi gerekli"));
        fields_mut(&mut f, "url").value = "ftp://x".into();
        assert!(jellyfin_save(&f, &stored).is_err());
        fields_mut(&mut f, "url").value = "https://127.0.0.1:8920/".into();
        assert!(jellyfin_save(&f, &stored).unwrap_err().contains("Kullanıcı adı"));
        fields_mut(&mut f, "username").value = "demo".into();
        fields_mut(&mut f, "password").value = "pw".into();
        let (p, sec) = jellyfin_save(&f, &stored).unwrap();
        assert_eq!(p["values"]["url"], "https://127.0.0.1:8920");
        assert_eq!(p["values"]["password"], "pw");
        assert_eq!(p["transient"], json!(["password", "apiKey"]));
        assert_eq!(sec.get("password").map(String::as_str), Some("pw"));
        // An empty secret field keeps the stored one.
        let mut kept = HashMap::new();
        kept.insert("password".to_string(), "old".to_string());
        fields_mut(&mut f, "password").value.clear();
        assert_eq!(jellyfin_save(&f, &kept).unwrap().0["values"]["password"], "old");
        // API key alone is enough.
        let mut g = jellyfin_fields("http://srv", "");
        fields_mut(&mut g, "apiKey").value = "k".into();
        assert!(jellyfin_save(&g, &HashMap::new()).is_ok());
    }

    #[test]
    fn secret_prefill_is_transient() {
        let mut m = HashMap::new();
        m.insert("password".to_string(), "pw".to_string());
        let p = secret_prefill("Jellyfin", &m).unwrap();
        assert_eq!(p["transient"], json!(["password"]));
        assert!(secret_prefill("Jellyfin", &HashMap::new()).is_none());
    }

    fn ultima() -> UltimaData {
        let mut owner = HashMap::new();
        owner.insert("CineStream".to_string(), "repo/cinestream".to_string());
        owner.insert("RecTV".to_string(), "repo/rectv".to_string());
        UltimaData {
            providers: vec![
                ("CineStream".into(), vec![("Trend".into(), "trend".into(), false), ("Yeni".into(), "new".into(), true)]),
                ("RecTV".into(), vec![("Filmler".into(), "films".into(), false)]),
            ],
            list: json!([{ "name": "CineStream", "sections": [{ "name": "Trend", "url": "trend", "pluginName": "CineStream", "enabled": true, "priority": 7, "customName": "Gündem" }] }, { "name": "Eski", "sections": [] }]),
            config: json!({ "cacheMinutes": 30, "searchProviders": ["RecTV"], "searchTimeoutSec": 20 }),
            owner,
        }
    }

    #[test]
    fn ultima_form_reads_and_writes_catalog() {
        let d = ultima();
        let mut f = ultima_fields(&d);
        assert!(f.iter().find(|x| x.key == "sec\u{1f}CineStream\u{1f}trend").unwrap().on);
        assert!(!f.iter().find(|x| x.key == "sec\u{1f}CineStream\u{1f}new").unwrap().on);
        assert!(f.iter().find(|x| x.key == "search\u{1f}RecTV").unwrap().on);
        assert_eq!(f.iter().find(|x| x.key == "searchTimeoutSec").unwrap().value, "20");
        fields_mut(&mut f, "sec\u{1f}CineStream\u{1f}new").on = true;
        fields_mut(&mut f, "search\u{1f}RecTV").on = false;
        let (p, deps) = ultima_save(&f, &d).unwrap();
        assert_eq!(p["name"], ULTIMA_PREFS);
        let list: Value = serde_json::from_str(p["values"][ULTIMA_LIST].as_str().unwrap()).unwrap();
        let cs = &list[0]["sections"];
        assert_eq!(cs[0]["priority"], 7);
        assert_eq!(cs[0]["customName"], "Gündem");
        assert_eq!(cs[1]["enabled"], true);
        assert_eq!(cs[1]["horizontal"], true);
        assert_eq!(cs[1]["pluginName"], "CineStream");
        assert_eq!(list[1]["sections"][0]["enabled"], false);
        assert_eq!(list[2]["name"], "Eski", "an unloaded provider keeps its entry");
        let cfg: Value = serde_json::from_str(p["values"][ULTIMA_CONFIG].as_str().unwrap()).unwrap();
        assert_eq!(cfg["cacheMinutes"], 30, "other settings are kept");
        assert_eq!(cfg["searchProviders"], json!([]));
        assert_eq!(deps, ["repo/cinestream"]);
        fields_mut(&mut f, "sectionTimeoutSec").value = "0".into();
        assert!(ultima_save(&f, &d).is_err());
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(unhex(&hex(&[0, 15, 255])).unwrap(), [0, 15, 255]);
        assert!(unhex("zz").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trip() {
        let s = seal::seal(b"hunter2").unwrap();
        assert!(!s.windows(7).any(|w| w == b"hunter2"));
        assert_eq!(seal::open(&s).unwrap(), b"hunter2");
    }
}
