//! The visible second subtitle ("İkincil altyazı (üst)"): mpv's
//! `secondary-sid` when the user, or the language kept from their last pick,
//! chose it. The hidden pins of `live` use the same mpv slot, so whoever is
//! recorded in `tracks::user_secondary` regains it after a cache-only read.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::{is_bitmap_sub_codec, is_text_sub_codec, live};
use crate::bridge::tracks::{is_translation_output, track_rows};
use crate::error::LogErr;
use crate::mpv::player::MpvPlayer;
use crate::services::tracks::{set_user_secondary, user_secondary, TrackInfo, TracksService};
use crate::state::{AppState, MpvState};
use crate::util;
use crate::MainWindow;

/// Smaller than the main subtitle, so the two lines read as main and helper.
const SCALE: f64 = 0.75;
/// Percent from the top edge while no control covers it.
const TOP: i32 = 2;

/// Picked (or turned off) by hand on this stream: the language no longer decides.
static BY_HAND: AtomicBool = AtomicBool::new(false);

fn lang_of(t: &TrackInfo) -> Option<String> {
    util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title))
}

/// Tracks that can be the second line: text only (mpv draws bitmap ones at
/// their own place, over the main subtitle), never the main track.
fn selectable(t: &TrackInfo, sid: Option<i64>) -> bool {
    t.track_type == "sub"
        && Some(t.id) != sid
        && is_text_sub_codec(&t.codec)
}

/// The track for the kept language. `None` while there is no main subtitle or
/// when it is already in that language: the same text twice helps nobody.
/// `prefer` lists tracks to keep when they match (the one shown, the one a
/// hidden pin already reads).
fn by_language(tracks: &[TrackInfo], sid: Option<i64>, lang: &str, prefer: [Option<i64>; 2]) -> Option<i64> {
    let code = util::lang_code(lang)?;
    let main = tracks.iter().find(|t| t.track_type == "sub" && Some(t.id) == sid)?;
    if lang_of(main).as_deref() == Some(&code) {
        return None;
    }
    let fits: Vec<&TrackInfo> = tracks
        .iter()
        .filter(|t| selectable(t, sid) && !t.forced_only() && lang_of(t).as_deref() == Some(&code))
        .collect();
    prefer
        .into_iter()
        .flatten()
        .find(|id| fits.iter().any(|t| t.id == *id))
        .or_else(|| fits.iter().min_by_key(|t| t.external && is_translation_output(&t.external_filename)).map(|t| t.id))
}

/// Which second subtitle belongs on screen now.
fn wanted(tracks: &[TrackInfo], sid: Option<i64>, shown: Option<i64>, by_hand: bool, lang: &str, pinned: Option<i64>) -> Option<i64> {
    if by_hand {
        shown.filter(|id| tracks.iter().any(|t| t.id == *id && selectable(t, sid)))
    } else {
        by_language(tracks, sid, lang, [shown, pinned])
    }
}

/// Show `id` in the second slot, taking it over from a hidden pin.
fn show(m: &MpvPlayer, id: i64) -> bool {
    if m.get::<i64>("sid").ok() == Some(id) {
        return false;
    }
    set_user_secondary(Some(id));
    live::yield_pins();
    // Ignore ASS positioning that would put both tracks on the bottom line.
    let _ = m.set::<&str>("secondary-sub-ass-override", "strip");
    let _ = m.set("secondary-sub-scale", SCALE);
    let done = m.set::<&str>("secondary-sub-visibility", "yes").is_ok()
        && (m.get::<i64>("secondary-sid").ok() == Some(id) || m.set::<&str>("secondary-sid", &id.to_string()).is_ok())
        && m.get::<i64>("secondary-sid").ok() == Some(id);
    if !done {
        hide(m);
    }
    done
}

/// Turn the user's second subtitle off. A hidden pin's track is left alone.
fn hide(m: &MpvPlayer) {
    if set_user_secondary(None).is_some() {
        m.set::<&str>("secondary-sid", "no").log_err("secondary subtitle off");
    }
}

/// A new file: mpv keeps `secondary-sid` as a number across loads, and the
/// same number is another track there.
pub(crate) fn reset(m: &MpvPlayer) {
    live::yield_pins();
    BY_HAND.store(false, Ordering::SeqCst);
    set_user_secondary(None);
    m.set::<&str>("secondary-sid", "no").log_err("reset secondary subtitle");
    m.set::<&str>("secondary-sub-visibility", "yes").log_err("reset secondary subtitle visibility");
}

/// Bring the slot in line with the tracks there are now. Changes nothing when
/// it already is, so the track event its own change raises ends here.
pub(crate) fn sync(m: &MpvPlayer, app: &Arc<AppState>) {
    if live::secondary_borrowed() { return; }
    let lang = app.with(|s, _| s.secondary_sub_lang.clone()).unwrap_or_default();
    let (shown, by_hand) = (user_secondary(), BY_HAND.load(Ordering::SeqCst));
    if shown.is_none() && (by_hand || lang.is_empty()) {
        return;
    }
    let want = wanted(&TracksService::get_all(m), m.get::<i64>("sid").ok(), shown, by_hand, &lang, live::pinned_source());
    match want {
        None => hide(m),
        Some(id) if shown == want && m.get::<i64>("secondary-sid").ok() == Some(id) => {}
        Some(id) => {
            let ok = show(m, id);
            tracing::info!(id, ok, by_hand, "subtitle: secondary shown");
        }
    }
}

/// Percent from the top for the second line: under the top bar while it shows.
pub(super) fn place(m: &MpvPlayer, covered: i32) {
    if user_secondary().is_some() {
        m.set("secondary-sub-pos", f64::from(covered.clamp(TOP, 40))).log_err("secondary subtitle position");
    }
}

pub(crate) fn push_rows(ui: &MainWindow, m: &MpvPlayer) {
    let sid = m.get::<i64>("sid").ok();
    let tracks = TracksService::get_all(m);
    let shown = user_secondary();
    let mut rows = track_rows(m, "sub");
    rows.retain(|r| tracks.iter().any(|t| t.id == i64::from(r.id) && selectable(t, sid)));
    for r in &mut rows {
        r.selected = shown == Some(i64::from(r.id));
    }
    ui.set_sub2_label(rows.iter().find(|r| r.selected).map_or_else(|| "Kapalı".into(), |r| {
        if r.lang.is_empty() { r.label.clone() } else { r.lang.clone() }
    }));
    ui.set_sub2_active(rows.iter().any(|r| r.selected));
    ui.set_sub2_bitmap(tracks.iter().any(|t| t.track_type == "sub" && is_bitmap_sub_codec(&t.codec)));
    ui.set_panel_sub2_tracks(ModelRc::new(VecModel::from(rows)));
}

pub(super) fn wire(ui: &MainWindow, ms: &Arc<MpvState>, app: &Arc<AppState>) {
    ui.on_select_secondary_sub({
        let (weak, ms, app) = (ui.as_weak(), ms.clone(), app.clone());
        move |id| {
            let (Some(ui), Ok(m)) = (weak.upgrade(), ms.get()) else { return };
            let id = i64::from(id);
            BY_HAND.store(true, Ordering::SeqCst);
            if id < 0 {
                live::yield_pins();
                hide(m);
                let _ = m.set::<&str>("secondary-sub-visibility", "yes");
            } else if show(m, id) {
                TracksService::refresh_after_pick(m, id);
            } else {
                ui.set_toast("İkincil altyazı açılamadı. Başka bir iz deneyin.".into());
            }
            // The language carries over to the next file; the number never does.
            let lang = if id < 0 {
                Some(String::new())
            } else {
                TracksService::get_all(m).iter().find(|t| t.track_type == "sub" && Some(t.id) == user_secondary()).and_then(lang_of)
            };
            let _ = app.with(|s, _| {
                if let Some(l) = lang.filter(|l| *l != s.secondary_sub_lang && (l.is_empty() || s.remember_selections)) {
                    s.secondary_sub_lang = l;
                    s.save().log_err("save secondary subtitle language");
                }
            });
            super::caption_layout(&ui, m, &app);
            push_rows(&ui, m);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: i64, lang: &str, codec: &str) -> TrackInfo {
        TrackInfo {
            id,
            track_type: "sub".into(),
            title: String::new(),
            lang: lang.into(),
            selected: false,
            forced: false,
            external: false,
            external_filename: String::new(),
            codec: codec.into(),
            channels: String::new(),
            channel_count: 0,
            ff_index: Some(id + 1),
        }
    }

    #[test]
    fn main_and_second_are_never_the_same_track() {
        let tracks = [t(1, "tur", "subrip"), t(2, "eng", "subrip")];
        // By hand: kept while it differs from the main one, dropped once it is
        // the main one or gone from the file.
        assert_eq!(wanted(&tracks, Some(1), Some(2), true, "", None), Some(2));
        assert_eq!(wanted(&tracks, Some(2), Some(2), true, "en", None), None);
        assert_eq!(wanted(&tracks[..1], Some(1), Some(2), true, "en", None), None);
        // Turned off by hand: the language does not bring it back.
        assert_eq!(wanted(&tracks, Some(1), None, true, "en", None), None);
    }

    #[test]
    fn a_new_file_goes_by_language_not_by_the_old_number() {
        // Track 2 was English in the last file; here it is German.
        let tracks = [t(1, "tur", "subrip"), t(2, "ger", "subrip"), t(3, "eng", "hdmv_pgs_subtitle"), t(4, "eng", "ass")];
        assert_eq!(wanted(&tracks, Some(1), None, false, "en", None), Some(4), "text, not PGS");
        assert_eq!(wanted(&tracks, Some(1), None, false, "", None), None);
        assert_eq!(wanted(&tracks, Some(1), None, false, "fr", None), None);
        // Nothing beside a missing main subtitle, nor the same language twice.
        assert_eq!(wanted(&tracks, None, None, false, "en", None), None);
        assert_eq!(wanted(&tracks, Some(3), None, false, "en", None), None);
    }

    #[test]
    fn translation_can_be_picked_as_the_secondary_across_updates() {
        let mut translated = t(8, "tr", "ass");
        translated.external = true;
        translated.external_filename = r"C:\temp\smartskip-translation-2-3\current.ass".into();
        let tracks = [t(1, "eng", "subrip"), translated, t(2, "tur", "subrip")];
        assert_eq!(wanted(&tracks, Some(1), Some(8), true, "tr", None), Some(8));
        assert_eq!(wanted(&tracks, Some(1), None, false, "tr", None), Some(2));
        assert_eq!(wanted(&tracks[..2], Some(1), None, false, "tr", None), Some(8));
        assert_eq!(wanted(&tracks, Some(8), Some(8), true, "", None), None);
    }

    #[test]
    fn the_language_keeps_the_shown_or_pinned_track_and_skips_signs() {
        let mut signs = t(2, "eng", "ass");
        signs.title = "Signs & Songs".into();
        let mut translation = t(5, "eng", "subrip");
        translation.external = true;
        translation.external_filename = r"C:\x\smartskip-translation-1-2\current.srt".into();
        let tracks = [t(1, "tur", "subrip"), signs, translation, t(3, "eng", "subrip"), t(4, "eng", "subrip")];
        assert_eq!(wanted(&tracks, Some(1), None, false, "en", None), Some(3));
        assert_eq!(wanted(&tracks, Some(1), None, false, "en", Some(4)), Some(4));
        assert_eq!(wanted(&tracks, Some(1), Some(3), false, "en", Some(4)), Some(3));
        assert!(selectable(&tracks[2], Some(1)));
        assert_eq!(wanted(&tracks, Some(1), Some(5), true, "", None), Some(5));
        assert!(!selectable(&tracks[2], Some(5)));
    }

    #[test]
    #[ignore = "requires libmpv"]
    fn libmpv_user_second_subtitle_outlives_the_hidden_pins() {
        let m = Arc::new(MpvPlayer::headless_for_test(&[]).unwrap());
        m.command(&["loadfile", "av://lavfi:color=c=black:s=320x180:r=10:d=30"]).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while m.wait_event(0.05).event_id != crate::mpv::types::MPV_EVENT_FILE_LOADED {
            assert!(std::time::Instant::now() < until);
        }
        let dir = std::env::temp_dir().join(format!("ts-dual-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let add = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "1\n00:00:00,000 --> 00:00:29,000\nTest\n").unwrap();
            m.command(&["sub-add", path.to_str().unwrap(), "auto"]).unwrap();
            TracksService::get_all(&m).into_iter().find(|t| t.external_filename.ends_with(name)).unwrap().id
        };
        let (main, source, other) = (add("tr.srt"), add("en.srt"), add("de.srt"));
        let path = m.get_property_string("path").unwrap();
        let slot = || (m.get::<i64>("secondary-sid").ok(), m.get::<bool>("secondary-sub-visibility").unwrap());
        reset(&m);
        TracksService::select_subtitle(&m, main).unwrap();

        // The hidden pin holds the slot; the user picks that very track.
        assert!(live::pin_reference_sub(&m, &path, source, 1).is_some());
        assert_eq!(slot(), (Some(source), false));
        assert!(show(&m, source));
        assert_eq!(slot(), (Some(source), true));
        live::restore_reference_pin();
        live::restore_secondary_pin();
        assert_eq!(slot(), (Some(source), true), "the ended pin left the user's track");

        // Another pick; neither pin takes the slot or hides it.
        assert!(show(&m, other));
        live::pin_secondary_sub(&m, &path, source);
        live::pin_secondary_sub(&m, &path, other);
        assert!(live::pin_reference_sub(&m, &path, source, 2).is_none());
        assert_eq!(slot(), (Some(other), true));

        // The main subtitle takes the second one's track.
        TracksService::select_subtitle(&m, other).unwrap();
        assert_eq!((slot().0, user_secondary()), (None, None));
        assert!(!show(&m, other), "cannot be both");

        // Off gives the slot back to the pins; a new file starts clean.
        assert!(show(&m, source));
        hide(&m);
        assert!(live::pin_reference_sub(&m, &path, source, 3).is_some());
        reset(&m);
        assert_eq!(slot(), (None, true));
        live::yield_pins();
        for prop in ["secondary-sub-scale", "secondary-sub-pos"] {
            m.set(prop, 5.0).unwrap_or_else(|e| panic!("{prop}: {e}"));
        }
        drop(m);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
