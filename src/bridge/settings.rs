//! Settings surface: persisted preferences, display-name lookups, the rebindable
//! shortcut table, and restore-to-defaults.

use std::collections::HashMap;
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::bridge::persist;
use crate::bridge::subtitle::{apply_sub_style, push_sub_style};
use crate::error::LogErr;
use crate::keybindings;
use crate::services;
use crate::services::audio_fx::AudioFxService;
use crate::services::secret_store;
use crate::services::sub_providers::{self, Provider};
use crate::services::video::VideoService;
use crate::state::{AppState, MpvState};
use crate::{MainWindow, Shell, ShortcutRow};

/// A UI language's name in its own language (matches the Settings list).
fn ui_lang_name(code: &str) -> &'static str {
    match code {
        "tr" => "Türkçe", "pt" => "Português", "es" => "Español", "fr" => "Français", "de" => "Deutsch",
        "it" => "Italiano", "ja" => "日本語", "ko" => "한국어", "zh" => "中文",
        "ru" => "Русский", "ar" => "العربية", "hi" => "हिन्दी", _ => "English",
    }
}

/// Preferred-track language display name ("" → Auto).
fn track_lang_name(code: &str) -> &'static str {
    match code {
        "tur" => "Türkçe", "eng" => "English", "por" => "Português", "spa" => "Español", "fre" => "Français",
        "ger" => "Deutsch", "ita" => "Italiano", "jpn" => "日本語", "kor" => "한국어",
        "chi" => "中文", "rus" => "Русский", "ara" => "العربية", "hin" => "हिन्दी", _ => "Auto",
    }
}

/// Subtitle-encoding display name ("" → Auto).
fn enc_name(code: &str) -> &'static str {
    match code {
        "utf-8" => "UTF-8",
        "cp1254" => "Türkçe (Windows-1254)",
        "iso-8859-9" => "Türkçe (ISO-8859-9)",
        "cp1252" => "Western (Windows-1252)",
        "iso-8859-1" => "Western (ISO-8859-1)",
        "cp1251" => "Cyrillic (Windows-1251)",
        "iso-8859-2" => "Central European (ISO-8859-2)",
        "gbk" => "Chinese Simplified (GBK)",
        "big5" => "Chinese Traditional (Big5)",
        "shift-jis" => "Japanese (Shift-JIS)",
        "euc-kr" => "Korean (EUC-KR)",
        _ => "Auto",
    }
}

/// Build the shortcut rows. Labels are NOT resolved here — the action id and
/// category key are passed to the UI, which renders the (translatable) labels
/// via `@tr` so they re-localise live when the language changes.
fn build_shortcuts(custom: &HashMap<String, String>) -> ModelRc<ShortcutRow> {
    let mut last_cat = "";
    let rows: Vec<ShortcutRow> = keybindings::ACTIONS.iter().map(|a| {
        let first = a.category != last_cat;
        last_cat = a.category;
        ShortcutRow {
            action: a.id.into(),
            key: keybindings::display_key(custom, a.id).into(),
            category: a.category.into(),
            first_in_category: first,
        }
    }).collect();
    ModelRc::new(VecModel::from(rows))
}

/// Push persisted settings into the Settings surface.
/// The languages mpv picks tracks by, from the next file on.
pub(crate) fn apply_languages(app: &AppState, mpv: &MpvState) {
    let Ok((audio, sub)) = app.with(|s, _| (s.preferred_audio_lang.clone(), s.preferred_subtitle_lang.clone())) else { return };
    let Ok(m) = mpv.get() else { return };
    m.set::<&str>("alang", &crate::util::mpv_lang_list(&audio)).log_err("set alang");
    m.set::<&str>("slang", &crate::util::mpv_lang_list(&sub)).log_err("set slang");
}

pub(crate) fn push_settings(ui: &MainWindow, app_state: &Arc<AppState>) {
    let Ok(s) = app_state.with(|s, _| s.clone()) else { return };
    ui.set_ui_language(s.language.clone().into());
    ui.set_ui_language_name(ui_lang_name(&s.language).into());
    ui.set_def_volume(s.volume as f32);
    ui.set_def_speed(s.speed as f32);
    ui.set_pref_audio_lang(s.preferred_audio_lang.clone().into());
    ui.set_pref_audio_name(track_lang_name(&s.preferred_audio_lang).into());
    ui.set_pref_sub_lang(s.preferred_subtitle_lang.clone().into());
    ui.set_pref_sub_name(track_lang_name(&s.preferred_subtitle_lang).into());
    ui.set_remember_position(s.remember_position);
    ui.set_auto_play(s.auto_play);
    ui.set_remember_selections(s.remember_selections);
    ui.set_volume_boost(s.volume_boost);
    ui.set_eq_enabled(s.equalizer_enabled);
    ui.set_sub_encoding(s.subtitle_encoding.clone().into());
    ui.set_hide_secs(s.controls_hide_secs as i32);
    ui.set_sub_encoding_name(enc_name(&s.subtitle_encoding).into());
    ui.set_apply_embedded_styles(s.apply_embedded_styles);
    push_sub_style(ui, app_state);
    ui.set_shortcuts(build_shortcuts(&s.keybindings));
}

/// The optional subtitle sources: their keys go to `sub_providers`, the page
/// only learns whether there is one.
fn load_sub_keys(ui: &MainWindow, app: &AppState) {
    let Ok(sealed) = app.with(|s, _| [s.subsource_sealed.clone(), s.subdl_sealed.clone(), s.wyzie_sealed.clone()]) else { return };
    let [source, dl, wyzie] = sealed.map(|k| secret_store::open_key(&k));
    sub_providers::set_key(Provider::SubSource, &source);
    sub_providers::set_key(Provider::SubDl, &dl);
    sub_providers::set_key(Provider::Wyzie, &wyzie);
    let sh = ui.global::<Shell>();
    sh.set_sub_source_key(!source.is_empty());
    sh.set_sub_dl_key(!dl.is_empty());
    sh.set_sub_wyzie_key(!wyzie.is_empty());
}

/// An empty `key` removes the saved one.
fn save_sub_key(ui: &MainWindow, app: &Arc<AppState>, provider: &str, key: &str) {
    let Some(p) = Provider::ALL.into_iter().find(|p| p.name() == provider) else { return };
    let sh = ui.global::<Shell>();
    let Some(sealed) = secret_store::seal_key(key) else {
        sh.set_sub_key_status("Anahtar kaydedilmedi. Biçimini veya Windows güvenli deposunu kontrol edin.".into());
        return;
    };
    let removed = sealed.is_empty();
    let stored = app.with(|s, _| match p {
        Provider::SubSource => s.subsource_sealed = sealed,
        Provider::SubDl => s.subdl_sealed = sealed,
        Provider::Wyzie => s.wyzie_sealed = sealed,
    });
    if stored.is_err() { return; }
    persist::save_debounced(app);
    load_sub_keys(ui, app);
    sh.set_sub_key_status(format!("{}: {}", p.name(), if removed { "anahtar silindi, istek gönderilmez." } else { "anahtar Windows DPAPI ile kaydedildi." }).into());
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.on_set_ui_language({
        let app = app_state.clone();
        move |code| {
            let _ = app.with(|s, _| { s.language = code.to_string(); s.language_chosen = true; s.save().log_err("save settings"); });
            slint::select_bundled_translation(code.as_str()).log_err("apply UI language");
        }
    });
    // Both sliders emit on every pointer move, so the write is debounced.
    ui.on_set_def_volume({
        let app = app_state.clone();
        move |v| { let _ = app.with(|s, _| s.volume = super::playback::bounded_volume(f64::from(v), s.volume_boost)); persist::save_debounced(&app); }
    });
    ui.on_set_def_speed({
        let app = app_state.clone();
        move |v| { let _ = app.with(|s, _| s.speed = f64::from(v)); persist::save_debounced(&app); }
    });
    ui.on_set_pref_audio({
        let (mpv, app) = (mpv_state.clone(), app_state.clone());
        move |code| {
            let _ = app.with(|s, _| { s.preferred_audio_lang = code.to_string(); s.save().log_err("save settings"); });
            if let Ok(m) = mpv.get() { m.set::<&str>("alang", &crate::util::mpv_lang_list(code.as_str())).log_err("set alang"); }
        }
    });
    ui.on_set_pref_sub({
        let weak=ui.as_weak();
        let (mpv, app) = (mpv_state.clone(), app_state.clone());
        move |code| {
            let _ = app.with(|s, _| { s.preferred_subtitle_lang = code.to_string(); s.save().log_err("save settings"); });
            if let Ok(m) = mpv.get() { m.set::<&str>("slang", &crate::util::mpv_lang_list(code.as_str())).log_err("set slang"); }
            if let Some(ui)=weak.upgrade().filter(|u|u.get_has_file()) {
                super::tracks::apply_lang_prefs(&mpv,&app);
                super::subtitle::coordinate_for_file(&ui,&mpv,&app);
            }
        }
    });
    ui.on_set_hide_secs({
        let app = app_state.clone();
        move |n| { let _ = app.with(|s, _| { s.controls_hide_secs = n.clamp(0, 30) as u32; s.save().log_err("save settings"); }); }
    });
    ui.on_toggle_remember_position({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { let v = ui.get_remember_position(); let _ = app.with(|s, _| { s.remember_position = v; s.save().log_err("save settings"); }); } }
    });
    ui.on_toggle_auto_play({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { let v = ui.get_auto_play(); let _ = app.with(|s, _| { s.auto_play = v; s.save().log_err("save settings"); }); } }
    });
    ui.on_toggle_remember_selections({
        let ms=mpv_state.clone();
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { let v = ui.get_remember_selections(); let _ = app.with(|s, _| { s.remember_selections = v; s.save().log_err("save settings"); });
            if ui.get_has_file() {
                super::tracks::apply_lang_prefs(&ms,&app);
                super::subtitle::coordinate_for_file(&ui,&ms,&app);
            }
        } }
    });
    ui.on_rebind_key({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move |key, ctrl, shift, alt| {
            let Some(ui) = ui_w.upgrade() else { return };
            let action = ui.get_rebinding_action().to_string();
            if action.is_empty() { return; }
            let combo = keybindings::build_combo(key.as_str(), ctrl, shift, alt);
            let _ = app.with(|s, _| { keybindings::set_key(&mut s.keybindings, &action, &combo); s.save().log_err("save settings"); });
            if let Ok(custom) = app.with(|s, _| s.keybindings.clone()) { ui.set_shortcuts(build_shortcuts(&custom)); }
        }
    });
    ui.on_reset_shortcuts({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move || {
            let _ = app.with(|s, _| { s.keybindings.clear(); s.save().log_err("save settings"); });
            if let Some(ui) = ui_w.upgrade() { ui.set_shortcuts(build_shortcuts(&HashMap::new())); }
        }
    });
    ui.on_restore_defaults({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let _ = app.with(|s, _| { *s = services::settings::PlayerSettings::default(); s.save().log_err("save settings"); });
            slint::select_bundled_translation("tr").log_err("apply UI language");
            if let Some(ui) = ui_w.upgrade() {
                push_settings(&ui, &app);
                load_sub_keys(&ui, &app);
                ui.global::<Shell>().set_sub_key_status("".into());
                super::playback::set_volume_boost(&ui, &mpv, &app, false);
                ui.set_brightness(0); ui.set_contrast(0); ui.set_saturation(0); ui.set_gamma(0); ui.set_display_profile("original".into()); ui.set_vid_zoom(0.0);
                ui.set_eq_bands(ModelRc::new(VecModel::from(vec![0, 0, 0, 0, 0])));
                if let Ok(m) = mpv.get() {
                    VideoService::set_brightness(m, 0).log_err("reset brightness");
                    VideoService::set_contrast(m, 0).log_err("reset contrast");
                    VideoService::set_saturation(m, 0).log_err("reset saturation");
                    VideoService::set_gamma(m, 0).log_err("reset gamma");
                    VideoService::reset_zoom_pan(m).log_err("reset zoom/pan");
                    AudioFxService::reset_equalizer(m).log_err("reset equalizer");
                    apply_sub_style(m, &app);
                }
            }
        }
    });

    // About tab: build version + signed self-update. update-status codes:
    //   0 idle · 1 checking · 2 latest · 3 available · 4 failed
    //   5 installing · 6 installed (restart pending)
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.on_check_updates(on_ui(ui, |ui| check_updates(ui, true)));
    ui.on_install_update(on_ui(ui, install_update));
    ui.on_relaunch_app(on_ui(ui, relaunch_app));
    let sh = ui.global::<Shell>();
    sh.on_update_do({
        let ui_w = ui.as_weak();
        move |what| {
            let Some(ui) = ui_w.upgrade() else { return };
            match what.as_str() {
                "check" => check_updates(&ui, true),
                "install" => install_update(&ui),
                "restart" => relaunch_app(&ui),
                "later" => ui.global::<Shell>().set_update_card(false),
                _ => crate::update::open_release_page(),
            }
        }
    });
    crate::bridge::runtime().spawn_blocking(crate::update::clean_staged);
    // One quiet check per launch, once the first pages have had the network to
    // themselves. No polling after that.
    if app_state.with(|s, _| s.update_check).unwrap_or(true) {
        let ui_w = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_secs(6), move || {
            if let Some(ui) = ui_w.upgrade() { check_updates(&ui, false); }
        });
    }
    ui.on_open_release_page(crate::update::open_release_page);
    sh.on_tmdb_key_page(crate::update::open_tmdb_key_page);
    load_sub_keys(ui, app_state);
    sh.on_sub_key_save({
        let (ui_w, app) = (ui.as_weak(), app_state.clone());
        move |provider, key| { if let Some(ui) = ui_w.upgrade() { save_sub_key(&ui, &app, &provider, &key); } }
    });
}

fn on_ui(ui: &MainWindow, f: fn(&MainWindow)) -> impl Fn() + 'static {
    let ui_w = ui.as_weak();
    move || if let Some(ui) = ui_w.upgrade() { f(&ui) }
}

/// Ask the feed. A check nobody asked for reports only good news.
fn check_updates(ui: &MainWindow, asked: bool) {
    // Never over a check, a download or an update that is already there.
    if matches!(ui.get_update_status(), 1 | 5 | 6) || (!asked && ui.get_update_status() != 0) { return; }
    if asked { ui.set_update_status(1); } // checking
    let w = ui.as_weak();
    crate::bridge::runtime().spawn(async move {
        let res = crate::update::check().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            // The user went ahead meanwhile; theirs is the one to report.
            if !asked && ui.get_update_status() != 0 { return; }
            match res {
                // Stash the verified UpdateInfo so "Install" can apply it.
                Ok(Some(info)) => {
                    ui.set_update_detail(info.version.trim_start_matches('v').into());
                    PENDING_UPDATE.with(|p| *p.borrow_mut() = Some(info));
                    ui.set_update_status(3);
                    ui.global::<Shell>().set_update_card(true);
                }
                Ok(None) if asked => ui.set_update_status(2),
                Ok(None) => {}
                Err(e) if asked => { ui.set_update_detail(e.into()); ui.set_update_status(4); }
                Err(e) => tracing::info!(error = %e, "update check"),
            }
        });
    });
}

/// Download and verify, then restart into the new version — or, while something
/// is playing, leave the restart to the user.
fn install_update(ui: &MainWindow) {
    if matches!(ui.get_update_status(), 1 | 5 | 6) { return; }
    let Some(info) = PENDING_UPDATE.with(|p| p.borrow().clone()) else { return };
    ui.global::<Shell>().set_update_progress(0);
    ui.global::<Shell>().set_update_card(true);
    ui.set_update_status(5); // installing
    let w = ui.as_weak();
    crate::bridge::runtime().spawn(async move {
        let bar = w.clone();
        let res = crate::update::download_and_apply(&info, move |pct| {
            let _ = bar.upgrade_in_event_loop(move |ui| ui.global::<Shell>().set_update_progress(i32::from(pct)));
        }).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = w.upgrade() else { return };
            match res {
                Ok(()) => {
                    ui.set_update_status(6); // installed — restart to apply
                    if !ui.get_has_file() { relaunch_app(&ui); }
                }
                Err(e) => { ui.set_update_detail(e.into()); ui.set_update_status(4); }
            }
        });
    });
}

fn relaunch_app(ui: &MainWindow) {
    if ui.get_closing() { return; }
    crate::update::relaunch();
    // Same exit as the close button: the replacement is already starting,
    // and the old window hanging about while this one dies looks like two
    // copies of the app.
    crate::bridge::window::close_app(ui);
}

thread_local! {
    // The verified update found by the last check, consumed by "Install". A
    // thread_local (touched only on the UI thread) keeps the worker closures
    // Send without wrapping it in an Arc/Mutex.
    static PENDING_UPDATE: std::cell::RefCell<Option<crate::update::UpdateInfo>> =
        const { std::cell::RefCell::new(None) };
}
