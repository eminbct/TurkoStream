use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// A series' hand-picked source: the host's name (`ExtractorLink.source`,
/// lower case) and the height. Only a hint for the next start; a link that is
/// missing or failing falls back to the normal choice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePref {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub height: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProfileSettings {
    pub name: String,
    pub avatar_color: u32,
    pub avatar_path: Option<std::path::PathBuf>,
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self { name: "Misafir".into(), avatar_color: 0x5252b8, avatar_path: None }
    }
}

/// What one profile chose for itself, kept while another one is in use.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProfilePrefs {
    pub avatar_path: Option<std::path::PathBuf>,
    pub preferred_audio_lang: String,
    pub preferred_subtitle_lang: String,
    pub remembered_sub_lang: String,
    pub remembered_audio_lang: String,
    pub secondary_sub_lang: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerSettings {
    /// Name, colour and picture of the profile in use.
    #[serde(default)]
    pub profile: ProfileSettings,
    /// Id of the profile in use (`profiles` in `catalog.db`). Empty = none was
    /// opened yet by a build that has profiles.
    #[serde(default)]
    pub active_profile_id: String,
    /// The choices of the other profiles, by id. Those of the one in use are the
    /// fields of the same names below.
    #[serde(default)]
    pub profile_prefs: std::collections::HashMap<String, ProfilePrefs>,
    /// Current-user DPAPI ciphertext only. Empty disables TMDB.
    #[serde(default)]
    pub tmdb_sealed: Vec<u8>,
    /// The user's own SubSource, SubDL and Wyzie keys (`sub_providers`), sealed the
    /// same way (`secret_store::seal_key`). Empty: that source is not asked.
    #[serde(default)]
    pub subsource_sealed: Vec<u8>,
    #[serde(default)]
    pub subdl_sealed: Vec<u8>,
    #[serde(default)]
    pub wyzie_sealed: Vec<u8>,
    pub volume: f64,
    pub speed: f64,
    pub remember_position: bool,
    pub auto_play: bool,
    #[serde(default = "default_lang")]
    pub language: String,
    #[serde(default)]
    pub recent_files: Vec<RecentFile>,
    #[serde(default)]
    pub subtitle_style: SubtitleStyleSettings,
    #[serde(default)]
    pub preferred_audio_lang: String,
    #[serde(default)]
    pub preferred_subtitle_lang: String,
    /// Last language the user picked by hand ("off" = they turned subtitles off),
    /// carried over to the next episode. Empty = nothing picked yet.
    #[serde(default)]
    pub remembered_sub_lang: String,
    #[serde(default)]
    pub remembered_audio_lang: String,
    /// Language of the second subtitle shown at the top ("en"), kept from the
    /// last pick for the next file. Empty = off.
    #[serde(default)]
    pub secondary_sub_lang: String,
    #[serde(default)]
    pub volume_boost: bool,
    #[serde(default = "default_true")]
    pub apply_embedded_styles: bool,
    #[serde(default = "default_true")]
    pub remember_selections: bool,
    #[serde(default)]
    pub subtitle_encoding: String,
    #[serde(default)]
    pub equalizer_enabled: bool,
    #[serde(default)]
    pub keybindings: std::collections::HashMap<String, String>,
    // --- TurkoStream shell ---
    /// "system" | "light" | "dark".
    #[serde(default = "default_theme_mode")]
    pub theme_mode: String,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default)]
    pub low_effects: bool,
    #[serde(default)]
    pub auto_next: bool,
    /// Hover preview on the seek bar (local files only).
    #[serde(default = "default_true")]
    pub seek_thumbs: bool,
    /// Look for a new version once per launch.
    #[serde(default = "default_true")]
    pub update_check: bool,
    /// Next-episode card near the credits (chapter marks, else the last seconds).
    #[serde(default = "default_true")]
    pub credits_card: bool,
    /// Audio labels the user gave to separate sources (`sources::label_key` → label).
    #[serde(default)]
    pub source_labels: std::collections::HashMap<String, String>,
    /// Audio label last chosen by hand, per series (`provider|series`) and `*` for any.
    #[serde(default)]
    pub source_audio_pref: std::collections::HashMap<String, String>,
    /// Host and height last chosen by hand, per series (`provider|series`).
    /// Never a URL or a token: those expire and are credentials.
    #[serde(default)]
    pub source_pref: std::collections::HashMap<String, SourcePref>,
    /// Digests only. Separate from the user's explicit per-series pin.
    #[serde(default)]
    pub successful_sources: std::collections::HashMap<String, String>,
    /// Load provider main pages on the home screen (starts the plugin engine).
    #[serde(default = "default_true")]
    pub home_recs: bool,
    /// The user picked the interface language themselves; until then the default
    /// (Turkish) applies, including over an "en" that older builds saved unasked.
    #[serde(default)]
    pub language_chosen: bool,
    /// Seconds of stillness before the player hides its bars and cursor; 0 = never.
    #[serde(default = "default_hide_secs")]
    pub controls_hide_secs: u32,
    /// Providers shown on the home screen, by provider name. `None` = never
    /// customised (the first few providers that have a home page).
    #[serde(default)]
    pub home_providers: Option<Vec<String>>,
    /// What the home page shows; empty = titles from TMDB or Cinemeta.
    #[serde(default)]
    pub home_view: String,
    /// Whose links those titles play first; empty = automatic.
    #[serde(default)]
    pub source_order: String,
    /// Where those titles are played from: "" = automatic, "addons",
    /// "plugins", "addon:<id>" or "cs3:<provider>".
    #[serde(default)]
    pub discover_source: String,
    /// The user's own sync server; empty = the official one, once there is one.
    /// The pairing code is sealed in `catalog.db`, never here.
    #[serde(default)]
    pub sync_server: String,
    /// Account keys and private addon addresses travel in the encrypted vault too.
    #[serde(default)]
    pub sync_secrets: bool,
    /// Providers left out of the search, by provider name. Kept as exclusions so
    /// a newly installed provider is searched without another visit here.
    #[serde(default)]
    pub search_off: Vec<String>,
    /// Providers whose answers come first in the search, in the order pinned.
    #[serde(default)]
    pub search_pins: Vec<String>,
    /// Kind of source the search asks: 0 all, 1 Stremio/TorBox, 2 CloudStream.
    /// Apart from `search_off`, so the user's own choice survives a switch.
    #[serde(default)]
    pub search_source: u8,
    /// Display profile id (see `services::video::PROFILES`); "original" = neutral.
    #[serde(default = "default_profile")]
    pub display_profile: String,
    /// The user's own colour values for the "custom" profile:
    /// brightness, contrast, saturation, gamma.
    #[serde(default)]
    pub custom_color: [i32; 4],
    /// Vision picture/audio enhancement; off by default.
    #[serde(default)]
    pub vision: crate::services::vision::VisionSettings,
    /// Motion frame generation; off by default.
    #[serde(default)]
    pub motion: crate::services::motion::MotionSettings,
    /// SmartSkip intro/outro detection and countdowns.
    #[serde(default)]
    pub smartskip: crate::services::smartskip::SmartSkipSettings,
    /// Smart subtitle discovery, sync and translation engine.
    #[serde(default)]
    pub smart_sub: SmartSubSettings,
    /// Last window position, size, and display state (maximized / fullscreen).
    #[serde(default)]
    pub window: Option<WindowPlacement>,
    /// Tell Discord what plays (`services::discord_rpc`); off until turned on.
    #[serde(default)]
    pub discord_rpc: bool,
    /// The user's own Discord application id; public, not a secret.
    #[serde(default)]
    pub discord_app_id: String,
    /// Where downloads go; empty: `TurkoStream` in the user's videos.
    #[serde(default)]
    pub download_dir: String,
    /// Name shown to the others in a lobby; empty: the profile's.
    #[serde(default)]
    pub party_name: String,
    /// The user's own iroh relay; empty: the public ones.
    #[serde(default)]
    pub party_relay: String,
}

/// Saved window geometry (in physical pixels for the normal floating bounds)
/// plus maximized/fullscreen display state. Validated against the nearest
/// monitor work area on restore so disconnected displays never strand the window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub fullscreen: bool,
}

const fn default_true() -> bool { true }
/// Of a file that does not say: an older user keeps following Windows. A new
/// user starts dark (`Default`).
fn default_theme_mode() -> String { "system".into() }
const fn default_hide_secs() -> u32 { 4 }
fn default_lang() -> String { "tr".into() }
fn default_profile() -> String { "original".into() }

/// The UI's own font family.
///
/// Unified with the bundled Inter v4 (SIL OFL 1.1) across both shell and player.
#[cfg(windows)]
pub const UI_FONT: &str = "Inter";
#[cfg(unix)]
pub const UI_FONT: &str = "Cantarell";

/// Families offered in the subtitle font picker.
///
/// Per-platform because the Windows list is Microsoft's own — Tahoma, Calibri,
/// Consolas — and none of it exists on a stock Linux desktop. libass would
/// substitute silently, so subtitles would still render, but the picker would be
/// listing fonts the user does not have and every choice would look the same.
/// The Linux list is what a distribution's base font packages actually install.
#[cfg(windows)]
pub const SUBTITLE_FONTS: &[&str] =
    &["Segoe UI", "Arial", "Tahoma", "Verdana", "Trebuchet MS", "Calibri", "Consolas", "Impact", "Georgia"];
#[cfg(unix)]
pub const SUBTITLE_FONTS: &[&str] =
    &["DejaVu Sans", "Liberation Sans", "Cantarell", "DejaVu Serif", "Liberation Serif", "DejaVu Sans Mono", "Noto Sans Mono"];

/// The subtitle face used until the user picks another. DejaVu Sans is
/// fontconfig's own sans-serif default and ships with essentially every
/// distribution, so it is the one name safe to write into a fresh config.
#[cfg(windows)]
pub const DEFAULT_SUBTITLE_FONT: &str = "Segoe UI";
#[cfg(unix)]
pub const DEFAULT_SUBTITLE_FONT: &str = "DejaVu Sans";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleStyleSettings {
    pub font: String,
    pub size: u32,
    pub color: String,
    pub border_color: String,
    pub border_size: u32,
    pub position: u32,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub shadow: u32,
}

// `SubStyle` (services::tracks, applied to mpv) and `SubtitleStyleSettings`
// (persisted) hold the same fields; convert between them in one place instead
// of mapping each field by hand at every call site.
impl From<&crate::services::tracks::SubStyle> for SubtitleStyleSettings {
    fn from(s: &crate::services::tracks::SubStyle) -> Self {
        Self {
            font: s.font.clone(), size: s.size, color: s.color.clone(),
            border_color: s.border_color.clone(), border_size: s.border_size,
            position: s.position, bold: s.bold, shadow: s.shadow,
        }
    }
}

impl From<&SubtitleStyleSettings> for crate::services::tracks::SubStyle {
    fn from(s: &SubtitleStyleSettings) -> Self {
        Self {
            font: s.font.clone(), size: s.size, color: s.color.clone(),
            border_color: s.border_color.clone(), border_size: s.border_size,
            position: s.position, bold: s.bold, shadow: s.shadow,
        }
    }
}

impl Default for SubtitleStyleSettings {
    fn default() -> Self {
        Self {
            font: DEFAULT_SUBTITLE_FONT.into(),
            // mpv's own default, which is the only documented recommendation
            // there is for this number — it is measured in scaled pixels against
            // a 720px-tall window, so it tracks the window rather than the
            // display. The 55 this carried for both builds was 45% above it with
            // nothing behind the choice, and read as oversized.
            size: 38,
            color: "#ffffff".into(),
            border_color: "#000000".into(),
            border_size: 3,
            position: 100,
            bold: false,
            shadow: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartSubSettings {
    /// Find Turkish subtitles via OpenSubtitles when no Turkish track is embedded.
    #[serde(default = "default_true")]
    pub auto_find_tr: bool,
    #[serde(default)]
    pub find_decided: bool,
    #[serde(default)]
    pub translate_consent: bool,
    #[serde(default)]
    pub translate_decided: bool,
    /// Translate an embedded/plugin text subtitle to Turkish (timing kept 1:1).
    #[serde(default = "default_true")]
    pub auto_translate_embedded: bool,
    /// Align mismatched external subtitles to the audio.
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    /// Prepare the next episode's subtitle near the end of an episode.
    #[serde(default = "default_true")]
    pub preload_subs: bool,
    /// Send the release/file name (never a path or URL) with an OpenSubtitles
    /// hash search. Off by default.
    #[serde(default)]
    pub share_filename: bool,
}

impl Default for SmartSubSettings {
    fn default() -> Self {
        Self {
            auto_find_tr: true,
            find_decided: true,
            translate_consent: true,
            translate_decided: true,
            auto_translate_embedded: true,
            auto_sync: true,
            preload_subs: true,
            share_filename: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentFile {
    pub path: String,
    pub title: String,
    pub position: f64,
    pub timestamp: i64,
    #[serde(default)]
    pub audio_track: Option<i64>,
    #[serde(default)]
    pub sub_track: Option<i64>,
}

impl Default for PlayerSettings {
    fn default() -> Self {
        Self {
            volume: 100.0,
            speed: 1.0,
            remember_position: true,
            auto_play: true,
            language: default_lang(),
            recent_files: Vec::new(),
            subtitle_style: SubtitleStyleSettings::default(),
            preferred_audio_lang: String::new(),
            preferred_subtitle_lang: String::new(),
            remembered_sub_lang: String::new(),
            remembered_audio_lang: String::new(),
            secondary_sub_lang: String::new(),
            volume_boost: false,
            apply_embedded_styles: true,
            remember_selections: true,
            subtitle_encoding: String::new(),
            equalizer_enabled: false,
            keybindings: std::collections::HashMap::new(),
            theme_mode: "dark".into(),
            reduce_motion: false,
            low_effects: false,
            profile: ProfileSettings::default(),
            active_profile_id: String::new(),
            profile_prefs: std::collections::HashMap::new(),
            tmdb_sealed: Vec::new(),
            subsource_sealed: Vec::new(),
            subdl_sealed: Vec::new(),
            wyzie_sealed: Vec::new(),
            auto_next: false,
            seek_thumbs: true,
            update_check: true,
            credits_card: true,
            source_labels: Default::default(),
            source_audio_pref: Default::default(),
            source_pref: Default::default(),
            successful_sources: Default::default(),
            home_recs: true,
            language_chosen: false,
            controls_hide_secs: default_hide_secs(),
            home_providers: None,
            home_view: String::new(),
            source_order: String::new(),
            discover_source: String::new(),
            sync_server: String::new(),
            sync_secrets: false,
            search_off: Vec::new(),
            search_pins: Vec::new(),
            search_source: 0,
            display_profile: default_profile(),
            custom_color: [0; 4],
            vision: Default::default(),
            motion: Default::default(),
            smartskip: Default::default(),
            smart_sub: SmartSubSettings::default(),
            window: None,
            discord_rpc: false,
            discord_app_id: String::new(),
            download_dir: String::new(),
            party_name: String::new(),
            party_relay: String::new(),
        }
    }
}

impl PlayerSettings {
    /// Puts the language choices and the picture of the profile in use aside and
    /// takes out those of `id`. A profile used for the first time starts with the
    /// languages of the one before it, without its picture.
    pub fn use_profile(&mut self, id: &str) {
        let old = std::mem::replace(&mut self.active_profile_id, id.to_owned());
        if old.is_empty() || old == id {
            return;
        }
        let now = ProfilePrefs {
            avatar_path: self.profile.avatar_path.take(),
            preferred_audio_lang: self.preferred_audio_lang.clone(),
            preferred_subtitle_lang: self.preferred_subtitle_lang.clone(),
            remembered_sub_lang: self.remembered_sub_lang.clone(),
            remembered_audio_lang: self.remembered_audio_lang.clone(),
            secondary_sub_lang: self.secondary_sub_lang.clone(),
        };
        self.profile_prefs.insert(old, now);
        let Some(p) = self.profile_prefs.remove(id) else { return };
        self.profile.avatar_path = p.avatar_path;
        self.preferred_audio_lang = p.preferred_audio_lang;
        self.preferred_subtitle_lang = p.preferred_subtitle_lang;
        self.remembered_sub_lang = p.remembered_sub_lang;
        self.remembered_audio_lang = p.remembered_audio_lang;
        self.secondary_sub_lang = p.secondary_sub_lang;
    }

    fn config_path() -> std::path::PathBuf {
        crate::brand::config_dir().join("config.json")
    }

    /// Defaults for someone whose own file exists but could not be used: the
    /// new user's dark theme is not forced on them.
    fn unreadable() -> Self {
        Self { theme_mode: default_theme_mode(), ..Self::default() }
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    fn load_from(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(data) => {
                let mut s = match Self::parse(&data) {
                    Ok(s) => s,
                    Err(e) => {
                        // Defaults now would be saved over the user's file at
                        // the next change: keep what was there.
                        let bad = path.with_extension("json.bad");
                        let _ = std::fs::copy(path, &bad);
                        tracing::warn!(error = %e, backup = %bad.display(), "settings: config.json unreadable, defaults used");
                        Self::unreadable()
                    }
                };
                // Older versions stored provider stream urls (with tokens) here.
                if s.scrub_recent() > 0 {
                    let _ = s.save();
                }
                s
            }
            // Only a missing file is a new user.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, "settings: config.json could not be read, defaults used");
                Self::unreadable()
            }
        }
    }

    /// `config.json` text, also as saved by editors that put a UTF-8 BOM
    /// first (Windows PowerShell 5.1 `Out-File`, older Notepad).
    pub fn parse(data: &str) -> serde_json::Result<Self> {
        let data = data.strip_prefix('\u{feff}').unwrap_or(data);
        let mut settings: Self = serde_json::from_str(data)?;
        let sub = &mut settings.smart_sub;
        // The previous UI saved its false default even before a user chose.
        // Preserve explicit opt-outs and older files without a decision flag.
        if !sub.find_decided && !sub.auto_find_tr && sub.auto_translate_embedded
            && serde_json::from_str::<serde_json::Value>(data)?
                .pointer("/smart_sub/find_decided").and_then(|v| v.as_bool()) == Some(false)
        {
            sub.auto_find_tr = true;
            sub.find_decided = true;
        }
        Ok(settings)
    }

    /// Drops recent entries whose url carries credentials, a token or a
    /// signature; local files and plain urls stay. Returns how many went.
    pub fn scrub_recent(&mut self) -> usize {
        let before = self.recent_files.len();
        self.recent_files.retain(|f| !crate::services::stream_caps::is_sensitive_url(&f.path));
        before - self.recent_files.len()
    }

    pub fn save(&self) -> Result<(), AppError> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| AppError::Config(e.to_string()))?;
        std::fs::write(&path, json)?;
        Ok(())
    }

    pub fn touch_recent(&mut self, path: &str, title: &str, position: f64) {
        // A url with a token or credentials is never written to the config.
        if crate::services::stream_caps::is_sensitive_url(path) {
            return;
        }
        // Preserve track selections when updating other fields.
        let (audio, sub) = self.recent_files.iter()
            .find(|f| f.path == path)
            .map_or((None, None), |f| (f.audio_track, f.sub_track));
        self.recent_files.retain(|f| f.path != path);
        self.recent_files.insert(0, RecentFile {
            path: path.to_string(),
            title: title.to_string(),
            position,
            timestamp: chrono::Utc::now().timestamp(),
            audio_track: audio,
            sub_track: sub,
        });
        self.recent_files.truncate(20);
    }

    pub fn set_audio_track(&mut self, path: &str, id: Option<i64>) {
        if let Some(f) = self.recent_files.iter_mut().find(|f| f.path == path) {
            f.audio_track = id;
        }
    }

    pub fn set_sub_track(&mut self, path: &str, id: Option<i64>) {
        if let Some(f) = self.recent_files.iter_mut().find(|f| f.path == path) {
            f.sub_track = id;
        }
    }

    pub fn get_saved_tracks(&self, path: &str) -> (Option<i64>, Option<i64>) {
        self.recent_files.iter()
            .find(|f| f.path == path)
            .map_or((None, None), |f| (f.audio_track, f.sub_track))
    }

    pub fn get_saved_position(&self, path: &str) -> Option<f64> {
        self.recent_files.iter()
            .find(|f| f.path == path)
            .map(|f| f.position)
            .filter(|&p| p > 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{PlayerSettings, ProfileSettings};

    #[test]
    fn only_a_new_user_starts_in_the_dark_theme() {
        let dir = std::env::temp_dir().join(format!("ts-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        // No file: a new user.
        assert_eq!(PlayerSettings::load_from(&path).theme_mode, "dark");
        // An older file without the field keeps following Windows.
        std::fs::write(&path, r#"{"volume":85.0,"speed":1.0,"remember_position":true,"auto_play":true}"#).unwrap();
        assert_eq!(PlayerSettings::load_from(&path).theme_mode, "system");
        // A broken file is not a new user, and is kept aside.
        std::fs::write(&path, "{ broken").unwrap();
        assert_eq!(PlayerSettings::load_from(&path).theme_mode, "system");
        assert!(path.with_extension("json.bad").is_file());
        // Neither is one that cannot be read (here: a folder in its place).
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(PlayerSettings::load_from(&path).theme_mode, "system");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn op13_search_migration() {
        let legacy = PlayerSettings::parse(r#"{"volume":85.0,"speed":1.0,"remember_position":true,"auto_play":true,"smart_sub":{"auto_find_tr":false,"find_decided":false,"auto_translate_embedded":true}}"#).unwrap();
        assert!(legacy.smart_sub.auto_find_tr);
        let chosen = PlayerSettings::parse(r#"{"volume":85.0,"speed":1.0,"remember_position":true,"auto_play":true,"smart_sub":{"auto_find_tr":false,"find_decided":true}}"#).unwrap();
        assert!(!chosen.smart_sub.auto_find_tr);
    }

    #[test]
    fn legacy_config_with_removed_smart_sub_fields_still_loads() {
        let legacy = r#"{
            "volume": 85.0,
            "speed": 1.25,
            "remember_position": true,
            "auto_play": false,
            "preferred_subtitle_lang": "tur",
            "translate_lang": "tr",
            "translate_consent": true,
            "smart_sub": {
                "auto_find_tr": false,
                "auto_sync": true,
                "preload_subs": false,
                "dual_sub": true,
                "engine_mode": "local-ai",
                "local_model": "qwen3-4b",
                "llm_endpoint": "https://api.example/v1",
                "llm_model": "gpt-4o",
                "llm_api_key": "dpapi:deadbeef",
                "subdl_key": "secret-key"
            }
        }"#;
        let parsed = PlayerSettings::parse(legacy).expect("legacy config must parse");
        assert!(!parsed.auto_play);
        assert_eq!(parsed.preferred_subtitle_lang, "tur");
        assert!(!parsed.smart_sub.auto_find_tr);
        assert!(parsed.smart_sub.auto_sync);
        assert!(!parsed.smart_sub.preload_subs);
    }

    #[test]
    fn config_with_a_bom_still_loads() {
        let mut d = PlayerSettings::default();
        d.motion.mode = "x2".into();
        let text = format!("\u{feff}{}", serde_json::to_string(&d).unwrap());
        assert_eq!(PlayerSettings::parse(&text).expect("BOM accepted").motion.mode, "x2");
        assert!(PlayerSettings::parse("{oops").is_err());
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact stored-then-read value, no arithmetic
    fn touch_recent_dedups_and_moves_to_front() {
        let mut s = PlayerSettings::default();
        s.touch_recent("a", "A", 10.0);
        s.touch_recent("b", "B", 20.0);
        s.touch_recent("a", "A", 30.0); // re-open "a"
        assert_eq!(s.recent_files.len(), 2);
        assert_eq!(s.recent_files[0].path, "a");
        assert_eq!(s.recent_files[0].position, 30.0);
    }

    #[test]
    fn tokens_never_reach_recent_files() {
        let mut s = PlayerSettings::default();
        s.touch_recent("https://h.example/v.m3u8?token=abc", "T", 10.0);
        assert!(s.recent_files.is_empty());
        s.touch_recent("local/a.mkv", "A", 10.0);
        s.touch_recent("https://h.example/plain.mp4", "P", 10.0);
        // An older config that still holds one: removed, the rest stays.
        s.recent_files.insert(1, super::RecentFile { path: "https://u:p@h.example/x.mkv".into(), title: String::new(), position: 1.0, timestamp: 0, audio_track: None, sub_track: None });
        assert_eq!(s.scrub_recent(), 1);
        assert_eq!(s.recent_files.len(), 2);
    }

    #[test]
    fn recent_files_are_capped_at_twenty() {
        let mut s = PlayerSettings::default();
        for i in 0..25 {
            s.touch_recent(&format!("file{i}"), "", f64::from(i));
        }
        assert_eq!(s.recent_files.len(), 20);
        // The most recently touched file is at the front.
        assert_eq!(s.recent_files[0].path, "file24");
    }

    #[test]
    fn touch_recent_preserves_track_selections() {
        let mut s = PlayerSettings::default();
        s.touch_recent("a", "A", 5.0);
        s.set_audio_track("a", Some(2));
        s.set_sub_track("a", Some(3));
        // Re-touching the same file must not lose the saved tracks.
        s.touch_recent("a", "A", 9.0);
        assert_eq!(s.get_saved_tracks("a"), (Some(2), Some(3)));
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact stored-then-read value, no arithmetic
    fn saved_position_is_ignored_below_the_threshold() {
        let mut s = PlayerSettings::default();
        s.touch_recent("a", "", 0.5); // below the 1.0s resume threshold
        assert_eq!(s.get_saved_position("a"), None);
        s.touch_recent("a", "", 42.0);
        assert_eq!(s.get_saved_position("a"), Some(42.0));
        // An unknown file has no saved position.
        assert_eq!(s.get_saved_position("missing"), None);
    }

    #[test]
    fn local_profile_defaults_and_round_trips() {
        let mut old = serde_json::to_value(PlayerSettings::default()).unwrap();
        old.as_object_mut().unwrap().remove("profile");
        let mut settings: PlayerSettings = serde_json::from_value(old).unwrap();
        assert_eq!(settings.profile, ProfileSettings::default());
        settings.profile.name = "Çağrı".into();
        settings.profile.avatar_color = 0x126644;
        settings.profile.avatar_path = Some("avatar.png".into());
        let back: PlayerSettings = serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert_eq!(back.profile, settings.profile);
    }

    #[test]
    fn profiles_keep_their_own_languages_and_picture() {
        let mut s = PlayerSettings { preferred_subtitle_lang: "tr".into(), ..PlayerSettings::default() };
        s.profile.avatar_path = Some("a.png".into());
        // The first profile ever opened takes what is already set.
        s.use_profile("default");
        assert_eq!((s.preferred_subtitle_lang.as_str(), s.profile_prefs.len()), ("tr", 0));
        s.use_profile("p2");
        assert_eq!((s.preferred_subtitle_lang.as_str(), s.profile.avatar_path.as_ref()), ("tr", None));
        s.preferred_subtitle_lang = "en".into();
        s.secondary_sub_lang = "de".into();
        let mut s: PlayerSettings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        s.use_profile("default");
        assert_eq!((s.preferred_subtitle_lang.as_str(), s.secondary_sub_lang.as_str()), ("tr", ""));
        assert_eq!(s.profile.avatar_path, Some("a.png".into()));
        s.use_profile("p2");
        assert_eq!((s.preferred_subtitle_lang.as_str(), s.secondary_sub_lang.as_str()), ("en", "de"));
        assert_eq!(s.active_profile_id, "p2");
    }

    #[test]
    fn older_smartskip_settings_keep_their_values() {
        // A config written before `auto_next` existed: the user's choices
        // stay, the new switch takes its default.
        let old = r#"{"enabled":true,"auto_intro":false,"countdown_secs":10,"watch_first_intro":true,"online":false,"local":true}"#;
        let s: crate::services::smartskip::SmartSkipSettings = serde_json::from_str(old).unwrap();
        assert!(!s.auto_intro && s.countdown_secs == 10 && s.watch_first_intro && !s.online && s.local);
        assert!(s.auto_next);
        // Op 02 final: the outro countdown is new (4 s); the intro one is kept.
        assert_eq!((s.countdown(), s.outro_countdown()), (10, 4));
        let off = r#"{"auto_next":false}"#;
        assert!(!serde_json::from_str::<crate::services::smartskip::SmartSkipSettings>(off).unwrap().auto_next);
        let d = crate::services::smartskip::SmartSkipSettings::default();
        assert!(d.auto_intro && d.auto_next && d.countdown() == 5 && d.outro_countdown() == 4);
    }

    #[test]
    fn smart_sub_defaults_and_legacy_choice() {
        let d = super::SmartSubSettings::default();
        assert!(d.auto_find_tr && d.auto_translate_embedded && d.auto_sync && !d.share_filename && d.translate_consent && d.find_decided);
        let old: super::SmartSubSettings = serde_json::from_str("{}").unwrap();
        assert!(old.auto_find_tr && old.auto_translate_embedded && old.auto_sync);
        let mut old: super::SmartSubSettings = serde_json::from_str(r#"{"auto_find_tr":false}"#).unwrap();
        assert!(!old.auto_find_tr && !old.find_decided);
        old.find_decided = true;
        let back: super::SmartSubSettings = serde_json::from_value(serde_json::to_value(old).unwrap()).unwrap();
        assert!(!back.auto_find_tr && back.find_decided);
    }
}
