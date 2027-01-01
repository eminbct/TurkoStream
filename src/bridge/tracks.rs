//! Audio/subtitle track selection: the track-row builder, cycling, per-file
//! persistence, and the track/delay/external-subtitle callbacks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::ComponentHandle;

use crate::bridge::panels::refresh_panel;
use crate::error::LogErr;
use crate::mpv::player::MpvPlayer;
use crate::services::tracks::{TrackInfo, TracksService};
use crate::state::{AppState, MpvState};
use crate::util;
use crate::{MainWindow, TrackRow};

/// Runtime corrections only. A rate or shift already baked into a synced
/// file has identity timing here, so it is never applied a second time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SavedTiming {
    pub delay_secs: f64,
    pub fps_ratio: f64,
    pub verified: bool,
}

impl Default for SavedTiming {
    fn default() -> Self {
        Self { delay_secs: 0., fps_ratio: 1., verified: false }
    }
}

pub(super) type TimingKey = (String, String);
// The generated file name is local to this process. Identify it by the
// source that produced it instead of sharing a temp path or a track number.
static TRANSLATION: std::sync::Mutex<Option<(TimingKey, String)>> = std::sync::Mutex::new(None);

pub(super) fn bind_translation(key: TimingKey, source: String) {
    *TRANSLATION.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, source));
}

pub(super) fn translation_source(key: &TimingKey) -> Option<String> {
    TRANSLATION.lock().ok()?.as_ref().filter(|(k, _)| k == key).map(|(_, s)| s.clone())
}

type Timings = std::collections::VecDeque<(TimingKey, SavedTiming)>;
static TIMINGS: std::sync::Mutex<Timings> = std::sync::Mutex::new(Timings::new());

pub(super) fn timing_key(video: &str, t: &TrackInfo) -> TimingKey {
    let fingerprint = if t.external && !t.external_filename.is_empty() {
        super::sources::digest(("file", &t.external_filename))
    } else {
        super::sources::digest(("stream", t.ff_index.unwrap_or(t.id), &t.lang, &t.codec, &t.title))
    };
    (super::sources::digest(video), fingerprint)
}

pub(super) fn saved_timing(key: &TimingKey) -> Option<SavedTiming> {
    TIMINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter()
        .find(|(k, _)| k == key).map(|(_, t)| *t)
}

pub(super) fn remember_timing(key: TimingKey, timing: SavedTiming) {
    if !timing.delay_secs.is_finite() || !timing.fps_ratio.is_finite() || timing.fps_ratio <= 0. { return; }
    let mut map = TIMINGS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    map.retain(|(k, _)| k != &key);
    if map.len() >= 256 { map.pop_front(); }
    map.push_back((key, timing));
}

pub(super) fn current_timing(m: &MpvPlayer, verified: bool) -> SavedTiming {
    SavedTiming {
        delay_secs: m.get::<f64>("sub-delay").unwrap_or_default(),
        fps_ratio: m.get::<f64>("sub-speed").unwrap_or(1.),
        verified,
    }
}

pub(super) fn apply_timing(m: &MpvPlayer, timing: SavedTiming) {
    if m.get::<f64>("sub-speed").is_ok_and(|v| (v - timing.fps_ratio).abs() > 1e-6) {
        m.set::<f64>("sub-speed", timing.fps_ratio).log_err("restore subtitle speed");
    }
    TracksService::set_subtitle_delay(m, timing.delay_secs).log_err("restore subtitle delay");
}

/// Called on the UI thread after a successful manual sync (including zero).
pub(crate) fn remember_active_timing(m: &MpvPlayer, verified: bool) {
    let Ok(path) = m.get_property_string("path") else { return };
    let Some(t) = TracksService::get_all(m).into_iter().find(|t| t.track_type == "sub" && t.selected) else { return };
    let key = timing_key(&path, &t);
    let verified = verified || saved_timing(&key).is_some_and(|v| v.verified);
    let mut timing = current_timing(m, verified);
    timing.verified |= timing.delay_secs.abs() >= 1e-3 || (timing.fps_ratio - 1.).abs() >= 1e-6;
    remember_timing(key, timing);
}

/// Commit a final sync result or a manual adjustment, never a preview.
pub(crate) fn subtitle_timing_changed(m: &MpvPlayer) {
    remember_active_timing(m, true);
    super::party::subtitle_delay_changed();
}

fn restore_track(m: &MpvPlayer, id: i64) {
    let timing = m.get_property_string("path").ok().and_then(|path| {
        let t = TracksService::get_all(m).into_iter().find(|t| t.track_type == "sub" && t.id == id)?;
        saved_timing(&timing_key(&path, &t))
    });
    apply_timing(m, timing.unwrap_or_default());
}

/// Set when the user picks a track by hand for the stream now playing, so the
/// language preference applied as late subtitles arrive never overrides them.
static USER_PICKED_SUB: AtomicBool = AtomicBool::new(false);
static USER_PICKED_AUDIO: AtomicBool = AtomicBool::new(false);

/// The user chose a subtitle track by hand for the stream now playing.
pub(crate) fn user_picked_sub() -> bool {
    USER_PICKED_SUB.load(Ordering::SeqCst)
}

pub(super) fn clear_sub_pick() {
    USER_PICKED_SUB.store(false, Ordering::SeqCst);
}

pub(super) fn mark_sub_pick() {
    USER_PICKED_SUB.store(true, Ordering::SeqCst);
}

/// A new stream starts: preferences may apply again.
pub(crate) fn reset_user_picks() {
    *TRANSLATION.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    USER_PICKED_SUB.store(false, Ordering::SeqCst);
    USER_PICKED_AUDIO.store(false, Ordering::SeqCst);
}

/// Rows for one `kind` (sub/audio), grouped by language — Turkish first, then
/// by name, untagged last; mpv's order is kept inside a group. Tracks of the
/// same language that would read identically get a number, and external ones
/// say so, so two Turkish subtitles can be told apart.
pub(crate) fn track_rows(mpv: &MpvPlayer, kind: &str) -> Vec<TrackRow> {
    let mut rows = build_rows(TracksService::get_all(mpv).into_iter().filter(|t| t.track_type == kind).collect());
    if kind == "audio" {
        for r in &mut rows {
            if let Some(l) = crate::bridge::fusion::verified_label(i64::from(r.id), r.selected) {
                r.label = l.into();
            }
        }
    }
    rows
}

pub(super) fn is_translation_output(path: &str) -> bool {
    let mut parts = path.rsplit(|c| c == '/' || c == '\\');
    let Some(file) = parts.next() else { return false };
    let Some(parent) = parts.next() else { return false };
    let file_ok = matches!(
        file.to_ascii_lowercase().as_str(),
        "current.srt" | "current.ass" | "current.vtt"
    );
    file_ok && parent.to_ascii_lowercase().starts_with("smartskip-translation-")
}

/// `^[0-9a-f]{12,}(\.synced)?\.(srt|vtt|ass|ssa)$` or `^synced_[0-9a-f]{12,}\.(...)`, case ignored.
fn hashed_file_name(title: &str) -> bool {
    let Some((stem, ext)) = title.trim().rsplit_once('.') else { return false };
    if !["srt", "vtt", "ass", "ssa"].iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return false;
    }
    let stem = stem.strip_suffix(".synced").or_else(|| stem.strip_suffix(".SYNCED")).unwrap_or(stem);
    let stem = stem.strip_prefix("synced_").or_else(|| stem.strip_prefix("SYNCED_")).unwrap_or(stem);
    stem.len() >= 12 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_rows(tracks: Vec<crate::services::tracks::TrackInfo>) -> Vec<TrackRow> {
    struct R {
        row: TrackRow,
        rank: (u8, String),
    }
    let mut rows: Vec<R> = tracks
        .into_iter()
        .map(|t| {
            if t.external && is_translation_output(&t.external_filename) {
                return R {
                    row: TrackRow {
                        id: t.id as i32,
                        label: "Türkçe · Çeviri".into(),
                        selected: t.selected,
                        lang: "Türkçe".into(),
                    },
                    rank: (0, String::new()),
                };
            }
            let code = util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title));
            let lang = code.as_deref().map(util::lang_label).unwrap_or_default();
            // A plugin subtitle saved under its url's hash ("3376896c42293d88.srt",
            // `subfiles::name_of`): mpv titles it with that file name, which
            // says nothing to the user.
            let title = if t.external && hashed_file_name(&t.title) { "" } else { t.title.as_str() };
            let mut label = util::track_label(title, &t.lang, &t.codec, t.id);
            if t.track_type == "audio" {
                label = audio_label(label, &t);
            }
            if t.external {
                label.push_str(" · Harici");
            }
            let rank = match code.as_deref() {
                Some("tr") => (0, String::new()),
                Some(_) => (1, lang.clone()),
                None => (2, String::new()),
            };
            R { row: TrackRow { id: t.id as i32, label: label.into(), selected: t.selected, lang: lang.into() }, rank }
        })
        .collect();
    rows.sort_by(|a, b| a.rank.cmp(&b.rank));
    let labels: Vec<String> = rows.iter().map(|r| r.row.label.to_string()).collect();
    for (i, r) in rows.iter_mut().enumerate() {
        let same = labels.iter().filter(|l| **l == labels[i]).count();
        if same > 1 {
            let n = labels[..=i].iter().filter(|l| **l == labels[i]).count();
            r.row.label = format!("{} {n}", labels[i]).into();
        }
    }
    rows.into_iter().map(|r| r.row).collect()
}

/// Channel layout as people read it ("5.1"), or empty when mpv did not say.
fn channel_text(t: &crate::services::tracks::TrackInfo) -> String {
    let c = t.channels.to_lowercase();
    if c.starts_with("stereo") {
        "2.0".into()
    } else if c.starts_with("mono") {
        "1.0".into()
    } else if let Some(layout) = ["7.1", "5.1", "5.0", "2.1", "4.0", "6.1"].iter().find(|l| c.starts_with(**l)) {
        (*layout).into()
    } else if t.channel_count > 0 {
        format!("{} kanal", t.channel_count)
    } else {
        String::new()
    }
}

/// Audio rows say what mpv knows about the stream and nothing else: an untagged
/// one is "Dil bilinmiyor" instead of a guessed language, and the channel
/// layout joins the codec so two dubs of one language can be told apart.
fn audio_label(label: String, t: &crate::services::tracks::TrackInfo) -> String {
    let mut label = label.replacen(&format!("Parça {}", t.id), &format!("Ses {} · Dil bilinmiyor", t.id), 1);
    let ch = channel_text(t);
    if !ch.is_empty() {
        match label.strip_suffix(')') {
            Some(head) => label = format!("{head} {ch})"),
            None => label = format!("{label} ({ch})"),
        }
    }
    label
}

/// Apply the language preferences to what is loaded now: the language the user
/// last picked by hand (when "remember selections" is on), else the preferred
/// language from the settings. Only chooses among tracks that exist; a language
/// with no track changes nothing. Never overrides a pick made on this stream.
pub(crate) fn apply_lang_prefs(mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let Ok(mpv) = mpv_state.get() else { return };
    let Ok((remember, rem_sub, rem_aud, pref_sub, pref_aud)) = app_state.with(|s, _| {
        (s.remember_selections, s.remembered_sub_lang.clone(), s.remembered_audio_lang.clone(), s.preferred_subtitle_lang.clone(), s.preferred_audio_lang.clone())
    }) else {
        return;
    };
    let tracks = TracksService::get_all(mpv);
    for (kind, picked, remembered, preferred) in [("sub", &USER_PICKED_SUB, rem_sub, pref_sub), ("audio", &USER_PICKED_AUDIO, rem_aud, pref_aud)] {
        if picked.load(Ordering::SeqCst) {
            continue;
        }
        let of_kind: Vec<_> = tracks.iter().filter(|t| t.track_type == kind).collect();
        if remember && remembered == "off" && kind == "sub" {
            TracksService::select_subtitle(mpv, -1).log_err("apply subtitle off");
            continue;
        }
        // A remembered foreign subtitle never overrides a Turkish preference
        // (bridge::subtitle::wants_tr); audio keeps its remembered language.
        let tr_sub = kind == "sub" && super::subtitle::prefers_tr(&preferred);
        let mut want = if remember && !remembered.is_empty() && remembered != "off" && !tr_sub { remembered } else { preferred };
        if kind == "sub" && want.is_empty() { want = "tr".into(); }
        let Some(code) = util::lang_code(&want) else { continue };
        // The subtitle coordinator alone owns Turkish selection, including
        // late provider events while a manual delay or selection is active.
        if kind == "sub" && code == "tr" { continue; }
        let is_lang = |t: &&&crate::services::tracks::TrackInfo| util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title)).as_deref() == Some(code.as_str());
        if of_kind.iter().filter(is_lang).any(|t| t.selected && (kind != "sub" || !t.forced_only())) {
            continue;
        }
        // Forced-only tracks (signs/songs) are a poor default for dialogue.
        let pick = of_kind.iter().filter(is_lang).find(|t| kind != "sub" || !t.forced_only());
        if let Some(t) = pick {
            if kind == "sub" { TracksService::select_subtitle(mpv, t.id) } else { TracksService::select_audio(mpv, t.id) }.log_err("apply language preference");
        }
    }
}

/// Select the next sub/audio track in cyclic order (keyboard shortcut).
pub(crate) fn cycle_track(mpv_state: &Arc<MpvState>, kind: &str) {
    let Ok(mpv) = mpv_state.get() else { return };
    let tracks: Vec<_> = TracksService::get_all(mpv).into_iter().filter(|t| t.track_type == kind).collect();
    if tracks.is_empty() {
        return;
    }
    let cur = tracks.iter().position(|t| t.selected);
    let next = cur.map_or(0, |i| (i + 1) % tracks.len());
    let id = tracks[next].id;
    if kind == "sub" {
        USER_PICKED_SUB.store(true, Ordering::SeqCst);
        super::subtitle::user_edit();
        remember_active_timing(mpv, false);
        if TracksService::select_subtitle(mpv, id).is_ok() {
            restore_track(mpv, id);
        }
    } else {
        crate::bridge::fusion::before_aid(mpv, id);
        TracksService::select_audio(mpv, id).log_err("cycle audio track");
    }
}

/// Select a subtitle / audio track and persist the choice (per-file) like the
/// WebView build did.
fn select_track(mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>, kind: &str, id: i64) -> bool {
    let Ok(mpv) = mpv_state.get() else { return false };
    if kind == "sub" {
        let previous = mpv.get::<i64>("sid").ok();
        super::subtitle::user_edit();
        remember_active_timing(mpv, false);
        if TracksService::select_subtitle(mpv, id).is_err()
            || (id >= 0 && (mpv.get::<i64>("sid").ok() != Some(id)
                || !mpv.get::<bool>("sub-visibility").unwrap_or(false))) {
            return false;
        }
        if previous != Some(id) {
            restore_track(mpv, id);
        }
    } else {
        crate::bridge::fusion::before_aid(mpv, id);
        TracksService::select_audio(mpv, id).log_err("select audio track");
        // Fusion's track is gone on reload: neither remembered nor its language.
        if crate::bridge::fusion::is_fusion_track(id) {
            return true;
        }
    }
    if kind == "sub" { USER_PICKED_SUB.store(true, Ordering::SeqCst); } else { USER_PICKED_AUDIO.store(true, Ordering::SeqCst); }
    // The language of the pick is what carries over to the next episode.
    let picked_lang = if id < 0 {
        // Off belongs to this video. Do not suppress automatic Turkish
        // subtitles for every subsequent episode.
        Some(String::new())
    } else {
        TracksService::get_all(mpv).iter().find(|t| t.id == id && t.track_type == kind).and_then(|t| util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title)))
    };
    let _ = app_state.with(|settings, current_file| {
        if !settings.remember_selections { return; }
        if let Some(l) = picked_lang {
            if kind == "sub" { settings.remembered_sub_lang = l; } else if !l.is_empty() { settings.remembered_audio_lang = l; }
        }
        let Some(path) = current_file.as_deref() else { return };
        let saved = if id < 0 { None } else { Some(id) };
        if kind == "sub" { settings.set_sub_track(path, saved); } else { settings.set_audio_track(path, saved); }
        settings.save().log_err("save track selection");
    });
    true
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.on_select_sub({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |id| {
            let id = i64::from(id);
            let selected = select_track(&mpv, &app, "sub", id);
            let Some(ui) = ui_w.upgrade() else { return };
            ui.set_sub_note(if !selected { "Altyazı etkinleştirilemedi. Başka bir iz deneyin." }
                else if id < 0 { "Altyazılar bu video için kapatıldı." } else { "Elle yapılan seçim korunuyor." }.into());
            refresh_panel(&ui, &mpv, &app, ui.get_active_panel().as_str());
        }
    });
    ui.on_select_audio({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |id| {
            select_track(&mpv, &app, "audio", i64::from(id));
            if let Some(ui) = ui_w.upgrade() {
                refresh_panel(&ui, &mpv, &app, ui.get_active_panel().as_str());
                crate::bridge::fusion::sync_ui(&ui);
            }
        }
    });
    ui.on_set_sub_delay({
        let weak = ui.as_weak();
        let mpv = mpv_state.clone();
        move |v| {
            if let Some(ui) = weak.upgrade() { ui.set_sub_note("Elle ayarlanan gecikme korunuyor.".into()); }
            if let Ok(m) = mpv.get() {
                if TracksService::set_subtitle_delay(m, f64::from(v)).is_ok() {
                    subtitle_timing_changed(m);
                }
            }
        }
    });
    ui.on_set_audio_delay({
        let mpv = mpv_state.clone();
        move |v| { if let Ok(m) = mpv.get() { TracksService::set_audio_delay(m, f64::from(v)).log_err("set audio delay"); } }
    });
    ui.on_load_external_sub({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || {
            let (weak, mpv, app) = (ui_w.clone(), mpv.clone(), app.clone());
            crate::bridge::pick_async(
                || crate::bridge::dialog()
                    .add_filter("Subtitles", &["srt", "ass", "ssa", "sub", "vtt", "idx", "sup"])
                    .add_filter("All", &["*"]).pick_file(),
                move |path: std::path::PathBuf| {
                    let Some(ui) = weak.upgrade() else { return };
                    let Ok(m) = mpv.get() else { return };
                    match TracksService::load_subtitle(m, &path.to_string_lossy()) {
                        Ok(()) => {
                            USER_PICKED_SUB.store(true, Ordering::SeqCst);
                            super::subtitle::user_edit();
                            refresh_panel(&ui, &mpv, &app, "sub");
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "load external subtitle");
                            ui.set_toast("Altyazı dosyası yüklenemedi".into());
                        }
                    }
                },
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::build_rows;
    use crate::services::tracks::TrackInfo;

    fn t(id: i64, lang: &str, title: &str, external: bool) -> TrackInfo {
        TrackInfo { id, track_type: "sub".into(), title: title.into(), lang: lang.into(), selected: false, forced: false, external, external_filename: String::new(), codec: "subrip".into(), channels: String::new(), channel_count: 0, ff_index: None }
    }

    #[test]
    fn rows_group_by_language_turkish_first_and_number_twins() {
        let rows = build_rows(vec![
            t(1, "eng", "", false),
            t(2, "Turkish", "", true),
            t(3, "", "Commentary", false),
            t(4, "tur", "", false),
            t(5, "Türkçe", "", true),
        ]);
        let order: Vec<i32> = rows.iter().map(|r| r.id).collect();
        // Turkish (in mpv's order), then English, then the untagged one.
        assert_eq!(order, vec![2, 4, 5, 1, 3]);
        let tr: Vec<String> = rows.iter().take(3).map(|r| r.label.to_string()).collect();
        // Two identical "external" Turkish tracks are told apart; the embedded one stands alone.
        assert_eq!(tr, vec!["Türkçe (SRT) · Harici 1", "Türkçe (SRT)", "Türkçe (SRT) · Harici 2"]);
        assert_eq!(rows[0].lang, "Türkçe");
        assert_eq!(rows[3].lang, "İngilizce");
        assert_eq!(rows[4].lang, "");
    }

    /// Plugin sidecars saved under a url hash: no hash in the menu; two of the
    /// same type still numbered, different types told apart by type.
    #[test]
    fn hashed_sidecar_names_are_not_shown() {
        let mut vtt = t(3, "tr", "72d77e40b35d78a2.vtt", true);
        vtt.codec = "webvtt".into();
        let rows = build_rows(vec![t(1, "tr", "3376896c42293d88.srt", true), t(2, "tr", "a1b2c3d4e5f60718.srt", true), vtt]);
        let labels: Vec<String> = rows.iter().map(|r| r.label.to_string()).collect();
        assert!(labels.iter().all(|l| !l.contains("3376896c") && !l.contains("72d77e40") && !l.contains(".srt")), "{labels:?}");
        assert_eq!(labels[..2], ["Türkçe (SRT) · Harici 1", "Türkçe (SRT) · Harici 2"]);
        assert!(labels[2].starts_with("Türkçe") && labels[2].ends_with("· Harici") && labels[2] != labels[0], "{labels:?}");
        // A real title, or a short / non-hex name, is kept; embedded never touched.
        for keep in ["Forced.srt", "deadbeef.srt", "release-name.srt"] {
            assert!(build_rows(vec![t(1, "tr", keep, true)])[0].label.contains(keep.trim_end_matches(".srt")), "{keep}");
        }
        assert!(super::hashed_file_name("ABCDEF0123456789.ASS") && !super::hashed_file_name("3376896c42293d88.mkv"));
    }

    #[test]
    fn audio_rows_show_channels_and_unknown_language() {
        let mut a = t(2, "", "", false);
        a.track_type = "audio".into();
        a.codec = "aac".into();
        a.channels = "5.1(side)".into();
        let mut b = t(3, "tur", "", false);
        b.track_type = "audio".into();
        b.codec = "ac3".into();
        b.channels = "stereo".into();
        let rows = build_rows(vec![a, b]);
        assert_eq!(rows[0].label.as_str(), "Türkçe (AC3 2.0)");
        assert_eq!(rows[1].label.as_str(), "Ses 2 · Dil bilinmiyor (AAC 5.1)");
    }

    #[test]
    fn translation_output_keeps_friendly_turkish_label_and_rank() {
        let en = t(1, "eng", "", false);
        let mut trans = t(2, "", "current.srt", true);
        trans.external_filename = r"C:\x\tmp\smartskip-translation-12-3\current.srt".into();
        let mut other = t(3, "", "current.srt", true);
        other.external_filename = r"C:\x\tmp\other-dir\current.srt".into();

        let rows = build_rows(vec![en, other, trans]);
        assert_eq!(rows[0].id, 2);
        assert_eq!(rows[0].label.as_str(), "Türkçe · Çeviri");
        assert_eq!(rows[0].lang.as_str(), "Türkçe");

        let other_row = rows.iter().find(|r| r.id == 3).unwrap();
        assert_ne!(other_row.label.as_str(), "Türkçe · Çeviri");
        assert!(other_row.label.contains("current.srt"));
        assert!(other_row.label.ends_with(" · Harici"));
        assert_eq!(other_row.lang.as_str(), "");
    }
}
