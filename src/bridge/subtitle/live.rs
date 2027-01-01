use super::*;
use crate::bridge::tracks as timing;
use crate::services::tracks::user_secondary;
use services::{
    opensubtitles as os,
    smartskip::stream,
    subtitle_extract::{self as extract, SubDoc},
};

#[derive(Clone)]
pub(super) struct Owner {
    w: slint::Weak<MainWindow>,
    ms: Arc<MpvState>,
    app: Arc<AppState>,
    pub m: Arc<MpvPlayer>,
    path: String,
    edit: u64,
    epoch: u64,
    generation: Option<u64>,
    delay: f64,
    translation_source: Option<(i64, timing::TimingKey)>,
    baked: bool,
}

impl Owner {
    pub fn new(
        ui: &MainWindow,
        ms: &Arc<MpvState>,
        app: &Arc<AppState>,
        m: Arc<MpvPlayer>,
        edit: u64,
    ) -> Self {
        Self {
            w: ui.as_weak(),
            ms: ms.clone(),
            app: app.clone(),
            path: m.get_property_string("path").unwrap_or_default(),
            delay: m.get::<f64>("sub-delay").unwrap_or_default(),
            translation_source: None,
            baked: false,
            m,
            edit,
            epoch: crate::mpv::events::analysis_epoch(),
            generation: None,
        }
    }
    /// While `on`, the work is about the whole file and outlives seeks. After
    /// it the owner belongs to where playback is by then.
    pub fn whole_file(&mut self, on: bool) {
        if on {
            SYNCING.store(self.edit, Ordering::SeqCst);
        } else {
            self.epoch = crate::mpv::events::analysis_epoch();
            let _ = SYNCING.compare_exchange(self.edit, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }
    fn alive(&self) -> bool {
        self.edit == SYNC_GEN.load(Ordering::SeqCst)
            && (self.epoch == crate::mpv::events::analysis_epoch() || SYNCING.load(Ordering::SeqCst) == self.edit)
            && self.generation.is_none_or(coord_current)
            && self
                .m
                .get_property_string("path")
                .is_ok_and(|v| v == self.path)
    }
    pub fn post(&self, f: impl FnOnce(&MainWindow, &Self) + Send + 'static) {
        let owner = self.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if owner.alive() && (owner.generation.is_none() || AUTO_SESSION.get().is_some()) {
                if let Some(ui) = owner.w.upgrade() {
                    f(&ui, &owner);
                }
            }
        });
    }

    // Only the short mutations run on the UI thread. Never sleep or wait for
    // track-list on that thread. Do not remove the old sid until verified.
    pub async fn activate(self, target: Target, title: String, lang: String) -> bool {
        let native = if let Target::Native(id) = &target {
            Some(*id)
        } else {
            None
        };
        let file = match &target {
            Target::Native(_) => String::new(),
            Target::Translation(p) | Target::Online(p) | Target::Replace(_, p) => {
                p.to_string_lossy().into_owned()
            }
        };
        let reload = matches!(target, Target::Translation(_));
        let replaces = match target {
            Target::Replace(old, _) => Some(old),
            _ => None,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let key = normalized(&file);
        let k = key.clone();
        self.post(move |_, owner| {
            let m = &owner.m;
            let tracks = TracksService::get_all(m);
            let old = tracks.iter().find(|t| t.track_type == "sub" && t.selected);
            if let Some(p) = &replaces {
                if !auto_replace_allowed(
                    old.map(|t| t.external_filename.as_str()),
                    p,
                    owner.delay,
                    m.get::<f64>("sub-delay").unwrap_or_default(),
                    false,
                ) {
                    return;
                }
            }
            let previous = old.map(|t| t.id);
            let existing =
                native.or_else(|| tracks.iter().find(|t| matches_file(t, &k)).map(|t| t.id));
            if existing.is_none() && owner.generation.is_some() {
                AUTO_PATHS.with_borrow_mut(|paths| {
                    if !paths.contains(&k) {
                        paths.push(k);
                    }
                });
            }
            let _ = tx.send((existing, previous, replaces.is_some()));
        });
        let Ok((existing, old, replace)) = rx.await else {
            return false;
        };
        // Opening or reloading an external file may block. Add unselected,
        // then commit sid on the UI thread only after the exact track appears.
        if existing.is_none() || reload {
            let o = self.clone();
            let opened = tokio::task::spawn_blocking(move || {
                if !o.alive() {
                    return false;
                }
                if let Some(id) = existing {
                    o.m.command(&["sub-reload", &id.to_string()]).is_ok()
                } else {
                    o.m.command(&["sub-add", &file, "auto", &title, &lang])
                        .is_ok()
                }
            })
            .await
            .unwrap_or(false);
            if !opened {
                return false;
            }
        }
        // Reloading a growing translation selected on top must not turn it
        // back into the main track or evict the user's original-language sid.
        if reload && existing.is_some() && existing == user_secondary() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.post(move |ui, owner| {
                dual::sync(&owner.m, &owner.app);
                caption_layout(ui, &owner.m, &owner.app);
                let _ = tx.send(existing == user_secondary()
                    && owner.m.get::<i64>("secondary-sid").ok() == existing);
            });
            return rx.await.unwrap_or(false);
        }
        let mut requested = None;
        for ms in [0, 30, 60, 120, 240, 400] {
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            if !self.alive() {
                return false;
            }
            let mut tracks = TracksService::get_all(&self.m);
            let Some(id) =
                native.or_else(|| tracks.iter().find(|t| matches_file(t, &key)).map(|t| t.id))
            else {
                continue;
            };
            if requested != Some(id) {
                let output = tracks.iter().find(|t| reload && t.track_type == "sub" && t.id == id)
                    .map(|t| timing::timing_key(&self.path, t));
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.post(move |_, owner| {
                    if replace && owner.m.get::<i64>("sid").ok() != old {
                        return;
                    }
                    if native.is_some()
                        && !TracksService::get_all(&owner.m)
                            .iter()
                            .any(|t| t.id == id && is_full_tr(t) && !generated(t))
                    {
                        return;
                    }
                    // Read the source delay at commit, not when the job was
                    // started. A reload keeps any newer edit on the translation.
                    let inherit = owner.translation_source.as_ref().zip(output)
                        .filter(|((_, key), out)| old != Some(id)
                            || timing::translation_source(out).as_ref() != Some(&key.1))
                        .map(|((source, key), out)| {
                            let saved = timing::saved_timing(key).unwrap_or_default();
                            let current = (old == Some(*source)).then(|| timing::current_timing(&owner.m, saved.verified));
                            let value = translation_timing(saved, current, owner.baked);
                            if !owner.baked { timing::remember_timing(key.clone(), value); }
                            (out, key.1.clone(), value)
                        });
                    let ok = TracksService::select_subtitle(&owner.m, id).is_ok();
                    if let Some((out, source, value)) = inherit.filter(|_| ok) {
                        timing::apply_timing(&owner.m, value);
                        timing::remember_timing(out.clone(), value);
                        timing::bind_translation(out, source);
                    }
                    let _ = tx.send(ok);
                });
                if !rx.await.unwrap_or(false) {
                    return false;
                }
                requested = Some(id);
                tracks = TracksService::get_all(&self.m);
            }
            let sid = self.m.get::<i64>("sid").ok();
            if visible(
                &tracks,
                native,
                &key,
                sid,
                self.m.get::<bool>("sub-visibility").unwrap_or(false),
            ) {
                self.post(move |ui, owner| {
                    if let Some(id) = old.filter(|id| replace && Some(*id) != sid) {
                        if owner.m.get::<i64>("sid").ok() == sid
                            && TracksService::get_all(&owner.m)
                                .iter()
                                .any(|t| t.track_type == "sub" && t.id == id && generated(t))
                        {
                            let _ = owner.m.command(&["sub-remove", &id.to_string()]);
                        }
                    }
                    caption_layout(ui, &owner.m, &owner.app);
                    if ui.get_active_panel() == "sub" {
                        refresh_panel(ui, &owner.ms, &owner.app, "sub");
                    }
                });
                return true;
            }
        }
        if let Some(id) = old.filter(|_| requested.is_some()) {
            self.post(move |_, owner| {
                let _ = TracksService::select_subtitle(&owner.m, id);
            });
        }
        false
    }
}

fn translation_timing(saved: timing::SavedTiming, current: Option<timing::SavedTiming>, baked: bool) -> timing::SavedTiming {
    if baked {
        return timing::SavedTiming { verified: true, ..Default::default() };
    }
    let mut value = current.unwrap_or(saved);
    value.verified |= saved.verified || value.delay_secs.abs() >= 1e-3 || (value.fps_ratio - 1.).abs() >= 1e-6;
    value
}

fn matches_file(t: &TrackInfo, key: &str) -> bool {
    !key.is_empty()
        && t.track_type == "sub"
        && t.external
        && normalized(&t.external_filename) == key
}

pub(super) fn visible(
    tracks: &[TrackInfo],
    native: Option<i64>,
    key: &str,
    sid: Option<i64>,
    shown: bool,
) -> bool {
    shown
        && tracks.iter().any(|t| {
            t.track_type == "sub"
                && t.selected
                && Some(t.id) == sid
                && native.map_or_else(|| matches_file(t, key), |id| t.id == id)
        })
}

// Original-language overlap survives an audio switch. An external dub
// belongs to another demuxer, so the main cache dump can lose its audio.
static RETRY_COUNT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static PREVIOUS_TEXT: Mutex<Option<(String, SubDoc)>> = Mutex::new(None);
static ACCUM: Mutex<Option<(String, SubDoc)>> = Mutex::new(None);
// A verified rate/cut correction lives in the aligned copy, not in sub-delay.
static ALIGNED_SOURCES: Mutex<Vec<(timing::TimingKey, PathBuf)>> = Mutex::new(Vec::new());

/// The playing video, its subtitle files whose timing could not be proven,
/// and the note given for each (`Io::judged`).
static JUDGED: Mutex<(String, Vec<(String, &'static str)>)> = Mutex::new((String::new(), Vec::new()));
static SECONDARY_PIN: Mutex<Option<SecondaryPin>> = Mutex::new(None);
static SECONDARY_WATCHER: Mutex<Option<tokio::task::AbortHandle>> = Mutex::new(None);

struct SecondaryPin {
    mpv: Arc<MpvPlayer>,
    path: String,
    source_id: i64,
    prev_secondary_sid: String,
    prev_secondary_vis: String,
}

// Keep the user's selection recorded during a cache-only read. An explicit
// second-track change calls yield_pins and wins over any pending restore.
static BORROWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn secondary_borrowed() -> bool {
    BORROWED.load(Ordering::SeqCst)
}

fn can_borrow(path: &str, id: i64, user: Option<i64>, selected: Option<i64>, cache_only: bool) -> bool {
    path.contains("://") && cache_only && user.is_some() && user == selected && user != Some(id)
}

fn borrow_slot(m: &MpvPlayer, path: &str, id: i64) -> bool {
    can_borrow(path, id, user_secondary(), m.get::<i64>("secondary-sid").ok(),
        playback::seek_cap() == services::stream_caps::Seek::CacheOnly || http_window_failed(path))
        && m.get_property_string("path").ok().as_deref() == Some(path)
}

fn restore_pin_record(pin: SecondaryPin) {
    let was_user = pin.prev_secondary_sid.parse::<i64>().ok();
    if was_user.is_some() { BORROWED.store(false, Ordering::SeqCst); }
    if user_secondary() != was_user {
        return;
    }
    if pin.mpv.get_property_string("path").ok().as_deref() == Some(pin.path.as_str())
        && pin.mpv.get::<i64>("secondary-sid").ok() == Some(pin.source_id)
    {
        let _ = pin.mpv.set::<&str>("secondary-sid", &pin.prev_secondary_sid);
        let _ = pin
            .mpv
            .set::<&str>("secondary-sub-visibility", &pin.prev_secondary_vis);
    }
}

/// The user took the second subtitle slot (`dual`): forget the pins without
/// touching mpv, so their end cannot undo the user's choice.
pub(super) fn yield_pins() {
    BORROWED.store(false, Ordering::SeqCst);
    SECONDARY_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    REFERENCE_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(w) = SECONDARY_WATCHER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
        w.abort();
    }
}

/// The track a hidden pin keeps demuxed now.
pub(super) fn pinned_source() -> Option<i64> {
    SECONDARY_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map(|p| p.source_id)
        .or_else(|| REFERENCE_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().map(|p| p.pin.source_id))
}

pub(super) fn restore_secondary_pin() {
    let pin = SECONDARY_PIN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(pin) = pin {
        restore_pin_record(pin);
    }
    if let Ok(mut w) = SECONDARY_WATCHER.lock() {
        if let Some(prev) = w.take() {
            prev.abort();
        }
    }
}

/// Embedded text track kept as a hidden `secondary-sid` for a sync reference
/// (see `pin_reference_sub`), the playback position its cached packets start
/// from, and the coordinator generation that owns it.
struct ReferencePin {
    pin: SecondaryPin,
    since: f64,
    generation: u64,
}

static REFERENCE_PIN: Mutex<Option<ReferencePin>> = Mutex::new(None);

/// The embedded track a sync may need to have pinned: file, track, coordinator
/// generation. Selecting a track makes mpv read everything it has buffered
/// again, so it is pinned only when nothing cheaper gave a reference.
static REFERENCE_WANTED: Mutex<Option<(String, i64, u64)>> = Mutex::new(None);

pub(super) fn want_reference(path: &str, id: i64, generation: u64) {
    *REFERENCE_WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((path.to_owned(), id, generation));
}

/// Pins the wanted track of `path` now.
pub(super) fn pin_wanted_reference(m: &Arc<MpvPlayer>, path: &str) {
    let wanted = REFERENCE_WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some((_, id, generation)) = wanted.filter(|w| w.0 == path) {
        if let Some(since) = pin_reference_sub(m, path, id, generation) {
            tracing::debug!(id, since, "subtitle: sync reference cached");
        }
    }
}

fn forget_wanted_reference(generation: Option<u64>) {
    let mut w = REFERENCE_WANTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if generation.is_none_or(|g| w.as_ref().is_some_and(|w| w.2 == g)) {
        w.take();
    }
}

pub(super) fn restore_reference_pin() {
    forget_wanted_reference(None);
    let pin = REFERENCE_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(p) = pin {
        restore_pin_record(p.pin);
    }
}

/// Restores the reference pin only while `generation` still owns it.
fn restore_reference_pin_of(generation: u64) {
    forget_wanted_reference(Some(generation));
    let pin = {
        let mut guard = REFERENCE_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.as_ref().is_some_and(|p| p.generation == generation) {
            guard.take()
        } else {
            None
        }
    };
    if let Some(p) = pin {
        restore_pin_record(p.pin);
    }
}

/// What a new reference pin may do with the secondary subtitle it finds.
#[derive(Debug, PartialEq)]
enum ReferencePinAction {
    /// Ours already, still selected: keep it.
    Keep,
    /// Free: select it as a hidden secondary.
    Pin,
    /// `id` is the primary (cannot be both), or another secondary is in use
    /// (the user's, or a translation pin): leave it alone.
    Skip,
}

fn reference_pin_action(
    sid: Option<i64>,
    secondary: &str,
    id: i64,
    ours: bool,
    translation_pinned: bool,
) -> ReferencePinAction {
    if sid == Some(id) || translation_pinned {
        return ReferencePinAction::Skip;
    }
    match secondary.trim() {
        s if s == id.to_string() && ours => ReferencePinAction::Keep,
        "" | "no" => ReferencePinAction::Pin,
        _ => ReferencePinAction::Skip,
    }
}

/// Keep embedded text track `id` demuxed as a hidden `secondary-sid` while a
/// downloaded Turkish track becomes the primary `sid`: a deselected stream's
/// packets leave mpv's cache, and the sync after it times the download
/// against this track's cached cues. Cache-only reads can borrow a visible slot.
/// Returns the playback position its cached packets start from.
pub(super) fn pin_reference_sub(m: &Arc<MpvPlayer>, path: &str, id: i64, generation: u64) -> Option<f64> {
    let secondary = m.get_property_string("secondary-sid").unwrap_or_default();
    if user_secondary() == Some(id) && secondary.parse().ok() == Some(id) {
        return Some(m.get::<f64>("time-pos").unwrap_or_default().max(0.));
    }
    let borrow = borrow_slot(m, path, id);
    if user_secondary().is_some() && !borrow && !secondary_borrowed() { return None; }
    let translation_pinned = SECONDARY_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some();
    let mut guard = REFERENCE_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let ours = guard.as_ref().is_some_and(|p| p.pin.path == path && p.pin.source_id == id);
    match reference_pin_action(m.get::<i64>("sid").ok(), if borrow { "no" } else { &secondary }, id, ours, translation_pinned) {
        ReferencePinAction::Skip => return None,
        ReferencePinAction::Keep => {
            let p = guard.as_mut()?;
            p.generation = generation;
            return Some(p.since);
        }
        ReferencePinAction::Pin => {}
    }
    // A stale record of another file or track: its secondary is no longer
    // selected (the action said free), nothing to restore.
    guard.take();
    let prev_secondary_vis = m
        .get_property_string("secondary-sub-visibility")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "yes".into());
    let since = m.get::<f64>("time-pos").unwrap_or(0.0).max(0.0);
    if borrow { BORROWED.store(true, Ordering::SeqCst); }
    if m.set::<&str>("secondary-sub-visibility", "no").is_err() {
        if borrow { BORROWED.store(false, Ordering::SeqCst); }
        return None;
    }
    if m.set::<&str>("secondary-sid", &id.to_string()).is_err() {
        if borrow { BORROWED.store(false, Ordering::SeqCst); }
        let _ = m.set::<&str>("secondary-sub-visibility", &prev_secondary_vis);
        return None;
    }
    tracing::info!(id, since, "subtitle: reference track pinned as hidden secondary");
    *guard = Some(ReferencePin {
        pin: SecondaryPin {
            mpv: m.clone(),
            path: path.to_owned(),
            source_id: id,
            prev_secondary_sid: if borrow { secondary } else { "no".into() },
            prev_secondary_vis,
        },
        since,
        generation,
    });
    Some(since)
}

/// Playback position from which the reference pin's packets of `id` are in
/// mpv's cache. `None` if `id` is not the pinned reference of `path`.
pub(super) fn reference_pin_since(path: &str, id: i64) -> Option<f64> {
    REFERENCE_PIN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|p| p.pin.path == path && p.pin.source_id == id)
        .map(|p| p.since)
}

/// Pin `source_id` as a hidden `secondary-sid` while an embedded translation
/// session is active so mpv keeps demuxing and caching its packets for
/// subsequent CacheOnly windows. Saves and restores the previous values.
pub(super) fn pin_secondary_sub(m: &Arc<MpvPlayer>, path: &str, source_id: i64) {
    // The slot is the user's while they see a second subtitle. If it is this
    // very track, `demuxed_now` already reads it from there.
    if user_secondary() == Some(source_id) || m.get::<i64>("sid").ok() == Some(source_id) {
        return;
    }
    if user_secondary().is_some() && !secondary_borrowed() && !borrow_slot(m, path, source_id) {
        return;
    }
    // The translation owns the secondary from here; the previous value it
    // saves is the user's, not a reference pin's.
    restore_reference_pin();
    let old = {
        let mut guard = SECONDARY_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.as_ref() {
            if existing.path == path && existing.source_id == source_id {
                if m.get::<i64>("secondary-sid").ok() == Some(source_id) {
                    let _ = m.set::<&str>("secondary-sub-visibility", "no");
                    return;
                }
                // mpv may clear the secondary when an external file is added.
                // Reacquire a free slot below, never steal a user track.
            }
        }
        guard.take()
    };
    if let Some(old) = old {
        restore_pin_record(old);
    }
    let prev_secondary_sid = m
        .get_property_string("secondary-sid")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "no".into());
    let prev_secondary_vis = m
        .get_property_string("secondary-sub-visibility")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "yes".into());
    let borrow = borrow_slot(m, path, source_id);
    if !borrow && (user_secondary().is_some() || prev_secondary_sid.parse::<i64>().is_ok()) { return; }
    if borrow { BORROWED.store(true, Ordering::SeqCst); }
    if m.set::<&str>("secondary-sub-visibility", "no").is_err() {
        if borrow { BORROWED.store(false, Ordering::SeqCst); }
        return;
    }
    if m.set::<&str>("secondary-sid", &source_id.to_string()).is_err() {
        if borrow { BORROWED.store(false, Ordering::SeqCst); }
        let _ = m.set::<&str>("secondary-sub-visibility", &prev_secondary_vis);
        return;
    }
    *SECONDARY_PIN.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(SecondaryPin {
        mpv: m.clone(),
        path: path.to_owned(),
        source_id,
        prev_secondary_sid,
        prev_secondary_vis,
    });
    let mut rx = coord_cancel_rx_shared();
    let expected_path = path.to_owned();
    let handle = runtime().spawn(async move {
        while rx.changed().await.is_ok() {
            let (tx, done) = tokio::sync::oneshot::channel();
            let _ = slint::invoke_from_event_loop(move || {
                let keep = AUTO_SESSION
                    .get()
                    .is_some_and(|s| !s.settled && s.source == Some(source_id));
                let _ = tx.send(keep);
            });
            let keep = done.await.unwrap_or(false)
                && SECONDARY_PIN
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|p| {
                        p.path == expected_path
                            && p.mpv.get_property_string("path").ok().as_deref()
                                == Some(expected_path.as_str())
                    });
            if !keep {
                restore_secondary_pin();
                break;
            }
            rx = coord_cancel_rx_shared();
        }
    });
    if let Ok(mut w) = SECONDARY_WATCHER.lock() {
        if let Some(prev) = w.replace(handle.abort_handle()) {
            prev.abort();
        }
    }
}

/// Window bytes (average rate × length) above which an HTTP read is not tried.
const HEAVY_WINDOW_BYTES: f64 = 96. * 1024. * 1024.;
/// One HTTP window read; past it the cache path takes over.
const HTTP_WINDOW_LIMIT: Duration = Duration::from_secs(14);
/// Time a newly pinned subtitle stream gets to reach the cache.
const PIN_SETTLE: Duration = Duration::from_millis(2500);

/// Link whose HTTP subtitle window read failed: later windows go to the cache.
static EXTRACT_FAILED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Comparable form of a cue text: letters and digits, lowercase, single spaces.
fn cue_key(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c.to_lowercase().next().unwrap_or(c) } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shift (seconds) that puts `doc` on mpv's own clock for the source track:
/// mpv shows `text` from `at`. `None` when the text is too short or repeated
/// near-equally, or the shift is negligible or implausible.
pub(super) fn calibration_offset(doc: &SubDoc, text: &str, at: f64) -> Option<f64> {
    calibration_match(doc, text, at).filter(|off| off.abs() >= 0.08)
}

/// [`calibration_offset`] before the negligible ones are dropped: `Some(~0)`
/// says the clock was checked and is right.
pub(super) fn calibration_match(doc: &SubDoc, text: &str, at: f64) -> Option<f64> {
    let key = cue_key(text);
    if key.chars().filter(|c| c.is_alphanumeric()).count() < 6 || !at.is_finite() {
        return None;
    }
    let mut hits: Vec<f64> = doc
        .cues
        .iter()
        .filter(|c| {
            // A partial phrase may be dialogue from an entirely different
            // scene. Never shift a whole window on a substring match.
            cue_key(&c.anchor.plain) == key
        })
        .map(|c| at - c.start_ms as f64 / 1000.)
        .collect();
    hits.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
    let off = *hits.first()?;
    if hits.iter().any(|o| (o - off).abs() > 0.05 && o.abs() <= 45.) {
        return None;
    }
    (off.abs() <= 45.).then_some(off)
}

/// The cue mpv shows now for embedded track `id`, with its start on mpv's own
/// clock. `None` between cues, or while a delay shifts what mpv reports.
pub(super) fn shown_cue(m: &MpvPlayer, id: i64) -> Option<(String, f64)> {
    let prefix = if m.get::<i64>("sid").ok() == Some(id) {
        "sub"
    } else if m.get::<i64>("secondary-sid").ok() == Some(id) {
        "secondary-sub"
    } else {
        return None;
    };
    if m.get::<f64>(&format!("{prefix}-delay")).is_ok_and(|d| d.abs() >= 1e-3) {
        return None;
    }
    let text = m.get_property_string(&format!("{prefix}-text")).ok().filter(|t| !t.trim().is_empty())?;
    let at = m.get::<f64>(&format!("{prefix}-start")).ok().filter(|v| v.is_finite())?;
    Some((text, at))
}

/// Whether an HTTP subtitle window of this link already failed.
pub(super) fn http_window_failed(path: &str) -> bool {
    EXTRACT_FAILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_deref() == Some(path)
}

pub(super) fn note_http_window_failed(path: &str) {
    *EXTRACT_FAILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path.to_owned());
}

fn overlap_offset(prev: &SubDoc, next: &SubDoc) -> Option<f64> {
    let unique = |doc: &SubDoc| {
        let mut cues = std::collections::HashMap::new();
        for c in &doc.cues {
            let key = cue_key(&c.anchor.plain);
            if key.len() >= 6 {
                cues.entry(key).and_modify(|v| *v = None).or_insert(Some(c.start_ms));
            }
        }
        cues
    };
    let next = unique(next);
    let mut offsets: Vec<_> = unique(prev).into_iter().filter_map(|(key, at)| {
        let delta = at? as f64 - next.get(&key).copied().flatten()? as f64;
        (delta.abs() <= 30000.).then_some(delta)
    }).collect();
    offsets.sort_by(f64::total_cmp);
    let center = *offsets.get(offsets.len()/2)?;
    let agree = offsets.iter().filter(|v| (**v-center).abs() <= 45.).count();
    (agree >= 2 && agree*2 > offsets.len()).then_some(center/1000.)
}

#[test]
fn op13_overlap_requires_unique_agreeing_cues() {
    let d = SubDoc::parse_str("1\n00:00:30,000 --> 00:00:31,000\nFirst line\n\n2\n00:00:32,000 --> 00:00:33,000\nSecond line\n", Some("srt")).unwrap();
    let mut later = d.clone();
    later.apply_affine(1., 1.4);
    assert_eq!(overlap_offset(&d, &later),Some(-1.4));
    later.cues[0].start_ms += 700;
    assert_eq!(overlap_offset(&d, &later),None);
}

pub(super) fn reset_accumulated() {
    services::translate::report_progress(0, 0);
    ALIGNED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    RETRY_COUNT.store(0, Ordering::Relaxed);
    *PREVIOUS_TEXT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *ACCUM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    restore_secondary_pin();
    restore_reference_pin();
}

pub(super) struct Live {
    manual: bool,
    deferred: bool,
    need_cache_ahead: bool,
    owner: Owner,
    hint: SubHint,
    duration: f64,
    refs: TextReferences,
    cache: Option<PathBuf>,
    content_cache: Option<PathBuf>,
    source_lang: String,
    source_key: Option<String>,
    whole: bool,
    first_batch: bool,
    dir: Option<Arc<stream::TempDir>>,
    singles: Arc<AtomicU64>,
    cancel: tokio::sync::watch::Receiver<bool>,
    /// External source path → its aligned copy (read in its place).
    aligned: Option<(String, PathBuf)>,
    /// Embedded source track id pinned as hidden `secondary-sid` during translation.
    embedded_source: Option<i64>,
    /// True once `resume_at` scheduled a finite next window.
    scheduled_next: std::sync::atomic::AtomicBool,
    finished: std::sync::atomic::AtomicBool,
    /// The source was pinned for a cache read in this run.
    fresh_pin: bool,
    /// Embedded text track kept cached as a sync reference (`pin_reference_sub`).
    reference_track: Option<i64>,
    /// The search for people's Turkish beside the translation (`flow::Race`).
    human: Option<flow::HumanSearch>,
}

impl Drop for Live {
    fn drop(&mut self) {
        if self.whole { self.owner.whole_file(false); }
        if (!self.scheduled_next.load(Ordering::Relaxed) || secondary_borrowed())
            && self.embedded_source.is_some()
            && self.owner.generation.is_some_and(coord_current)
        {
            restore_secondary_pin();
        }
        if let Some(generation) = self.owner.generation.filter(|_| self.reference_track.is_some()) {
            restore_reference_pin_of(generation);
        }
    }
}

impl Live {
    /// A failed read, translation or download must not strand a partial
    /// translation forever. Retry on playback time only, never on idle.
    pub(super) fn recover_partial(&self) {
        if self.finished.load(Ordering::Relaxed) || !self.current() { return; }
        let Some(key) = self.source_key.as_ref() else { return };
        if !ACCUM.lock().ok().is_some_and(|a| a.as_ref().is_some_and(|(k, d)| k == key && !d.cues.is_empty())) {
            return;
        }
        let Ok(n) = RETRY_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |n| (n < 2).then(|| n+1)) else { return };
        let at = self.position() + self.owner.delay + if n == 0 { 3. } else { 12. };
        self.scheduled_next.store(true, Ordering::Relaxed);
        self.owner.post(move |_, _| {
            if let Some(mut s) = AUTO_SESSION.get().filter(|s| !s.settled) {
                s.resume = at;
                AUTO_SESSION.set(Some(s));
            }
        });
    }

    fn want_reference(&self) {
        let (Some(id), Some(generation)) = (self.reference_track, self.owner.generation) else { return };
        want_reference(&self.owner.path, id, generation);
    }
}

impl Live {
    pub fn new(
        ui: &MainWindow,
        ms: &Arc<MpvState>,
        app: &Arc<AppState>,
        m: Arc<MpvPlayer>,
        path: String,
        hint: SubHint,
        edit: u64,
        epoch: u64,
        generation: u64,
        policy: Policy,
        duration: f64,
    ) -> Self {
        let mut owner = Owner::new(ui, ms, app, m, edit);
        owner.path = path;
        owner.epoch = epoch;
        owner.generation = Some(generation);
        let dir = WORK_DIR.with_borrow_mut(|d| {
            if (policy.translate || policy.manual || policy.translate_only) && d.is_none() {
                *d = stream::TempDir::new("translation").ok().map(Arc::new);
            }
            d.clone()
        });
        Self {
            owner,
            manual: policy.manual,
            deferred: false,
            need_cache_ahead: false,
            hint,
            duration,
            refs: Default::default(),
            cache: None,
            content_cache: None,
            source_lang: String::new(),
            source_key: None,
            whole: false,
            first_batch: true,
            dir,
            singles: SINGLE_BUDGET.with_borrow(Clone::clone),
            cancel: coord_cancel_rx(),
            aligned: None,
            embedded_source: None,
            scheduled_next: std::sync::atomic::AtomicBool::new(false),
            finished: std::sync::atomic::AtomicBool::new(false),
            fresh_pin: false,
            reference_track: None,
            human: None,
        }
    }
    pub async fn refresh_tracks(&mut self) -> Option<Vec<TrackInfo>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.owner.post(move |_, o| {
            let tracks = sources(&o.m);
            if let Some(mut s) = AUTO_SESSION.get() {
                s.native = native_tr_now(&o.m, &tracks).map(|t| t.id);
                s.source = pick_translate_source(&tracks).map(|t| t.id);
                AUTO_SESSION.set(Some(s));
                let _ = tx.send(tracks);
            }
        });
        rx.await.ok()
    }

    /// The text of a search for the playing file.
    fn search_query(&self, fit: &Fit) -> String {
        if self.hint.query.is_empty() && fit.share_filename && !self.owner.path.contains("://") {
            os::shareable_name(&fit.release)
        } else {
            self.hint.query.clone()
        }
    }

    pub fn position(&self) -> f64 {
        (self.owner.m.get::<f64>("time-pos").unwrap_or_default() - self.owner.m.get::<f64>("sub-delay").unwrap_or(self.owner.delay)).max(0.)
    }

    fn track_accum_key(&self, t: &TrackInfo) -> String {
        crate::bridge::sources::digest(timing::timing_key(&self.owner.path, t))
    }

    async fn buffered(
        &mut self,
        t: &TrackInfo,
        start: f64,
        end: f64,
        fmt: &str,
        tracks: &[TrackInfo],
    ) -> Option<SubDoc> {
        let o = self.owner.clone();
        if !demuxed_now(&o.m, t) {
            return None;
        }
        let sub_ordinal = embedded_sub_ordinal(
            tracks,
            t,
            &[o.m.get::<i64>("sid").ok(), o.m.get::<i64>("secondary-sid").ok()],
        )?;
        let id = t.id;
        let (dir, path) = tokio::task::spawn_blocking(move || {
            let dir = stream::TempDir::new("sub-window").ok()?;
            let alive = || {
                o.alive()
                    && (o.m.get::<i64>("sid").ok() == Some(id) || secondary_held(&o.m, id))
            };
            let path = stream::dump_slice(&o.m, &dir.0, start, end, &alive).ok()?;
            Some((dir, path))
        })
        .await
        .ok()??;
        // A dump is a remux of the selected streams only (mpv's recorder
        // skips unselected ones; `dumps::piece` keys on vid/aid/sid/
        // secondary-sid for that reason). External tracks live in separate
        // demuxers. So `0:s:N` counts only the selected embedded subtitles,
        // in source (ff-index) order: 0 unless another embedded track is
        // selected beside this one.
        let mut doc =
            extract::dump_text(&path, fmt, start, end - start, sub_ordinal, self.cancel.clone())
                .await?;
        drop(dir);
        doc.apply_affine(1., start);
        Some(doc)
    }
    /// Put a read window on the clock mpv itself uses for track `t` (any
    /// time-base difference of a cache dump or an HTTP read cancels out):
    /// compares the cue mpv shows now with the same cue in `doc`.
    async fn calibrate(&self, t: &TrackInfo, doc: &mut SubDoc) {
        if doc.cues.is_empty() || self.owner.delay.abs() >= 1e-3 {
            return;
        }
        let m = &self.owner.m;
        let prefix = if m.get::<i64>("sid").ok() == Some(t.id) {
            "sub"
        } else if m.get::<i64>("secondary-sid").ok() == Some(t.id) {
            "secondary-sub"
        } else {
            return;
        };
        let (text_p, start_p) = (format!("{prefix}-text"), format!("{prefix}-start"));
        let delay_p = format!("{prefix}-delay");
        for _ in 0..8 {
            if !self.current() || m.get::<f64>(&delay_p).is_ok_and(|d| d.abs() >= 1e-3) {
                return;
            }
            let text = m.get_property_string(&text_p).unwrap_or_default();
            let at = m.get::<f64>(&start_p).ok().filter(|v| v.is_finite());
            if let (false, Some(at)) = (text.trim().is_empty(), at) {
                if let Some(off) = calibration_offset(doc, &text, at) {
                    tracing::info!(offset_ms = (off * 1000.) as i64, "subtitle window: aligned to mpv's cue clock");
                    doc.apply_affine(1., off);
                }
                return;
            }
            if self.whole { break; }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    async fn try_buffered(
        &mut self,
        t: &TrackInfo,
        near: f64,
        end: f64,
        fmt: &str,
        tracks: &[TrackInfo],
    ) -> BufferedTry {
        let cs = self
            .owner
            .m
            .get_property_string("demuxer-cache-state")
            .ok()
            .as_deref()
            .and_then(stream::parse_cache_state);
        let Some(cs) = cs else {
            return BufferedTry::InsufficientCache;
        };
        let Some((slice_start, slice_end)) = buffered_window_bounds(near, end, &cs) else {
            return BufferedTry::InsufficientCache;
        };
        let result = self.buffered(t, slice_start, slice_end, fmt, tracks).await;
        if result.is_none() && self.current() && secondary_borrowed() { restore_secondary_pin(); }
        match result {
            Some(doc) => BufferedTry::Hit(doc, slice_end),
            None => BufferedTry::Unavailable,
        }
    }
}

enum BufferedTry {
    Hit(SubDoc, f64),
    InsufficientCache,
    Unavailable,
}

fn buffered_resume(near: f64, end: f64, delay: f64, duration: f64) -> f64 {
    if duration > 0. && end >= duration { return f64::INFINITY; }
    // A short cache must advance too. Do not re-dump the same slice every tick.
    let margin = ((end - near) * 0.65).min(27.);
    (end - margin).max(near + 1.) + delay
}

/// Compute a cache-dump slice `[slice_start, slice_end]` around `near` (capped
/// at `min(near + 60 s, end)`): uses whatever is buffered once at least 6 s
/// ahead of `near` is available (or until EOF when `eof_cached`), clamping the
/// window end to the cached range end instead of requiring a fixed 60 s ahead.
pub(super) fn buffered_window_bounds(
    near: f64,
    end: f64,
    cs: &stream::CacheState,
) -> Option<(f64, f64)> {
    const MIN_AHEAD_S: f64 = 6.0;
    const TARGET_AHEAD_S: f64 = 60.0;
    if !near.is_finite() || near < 0.0 || !end.is_finite() && !end.is_infinite() {
        return None;
    }
    let want_start = (near - 2.0).max(0.0);
    let want_end = (near + TARGET_AHEAD_S).min(end);
    for &(s, e) in &cs.ranges {
        if s <= near + 0.05 && e > near + 0.5 {
            let slice_start = want_start.max(s);
            let slice_end = want_end.min(e);
            let enough = slice_end >= near + MIN_AHEAD_S
                || (cs.eof_cached && slice_end > near + 1.0);
            if enough && slice_end > slice_start + 0.5 {
                return Some((slice_start, slice_end));
            }
        }
    }
    None
}

/// 0-based subtitle stream index (`0:s:N`) of embedded track `t` in a cache
/// dump: its position, by `ff_index`, among the embedded subtitle tracks
/// selected now (`selected_ids`: sid, secondary-sid). `None` if `t` is not
/// one of them.
pub(super) fn embedded_sub_ordinal(tracks: &[TrackInfo], t: &TrackInfo, selected_ids: &[Option<i64>]) -> Option<usize> {
    let target_ff = t.ff_index?;
    if t.external || target_ff < 0 || !selected_ids.contains(&Some(t.id)) {
        return None;
    }
    let mut ffs: Vec<i64> = tracks
        .iter()
        .filter(|tr| tr.track_type == "sub" && !tr.external && selected_ids.contains(&Some(tr.id)))
        .filter_map(|tr| tr.ff_index.filter(|&i| i >= 0))
        .collect();
    ffs.sort_unstable();
    ffs.dedup();
    ffs.iter().position(|&i| i == target_ff)
}

fn url_origin(url: &str) -> Option<(String, String, Option<u16>)> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    Some((
        u.scheme().to_ascii_lowercase(),
        host,
        u.port_or_known_default(),
    ))
}

/// Scope stream HTTP headers for a subtitle/HLS fetch:
/// - Same origin (scheme + host + port) as `stream_http.url`: pass `User-Agent`,
///   `Referer`, and `Cookie`.
/// - Other origin (or invalid URL): pass only `User-Agent` (never leak
///   `Cookie` or `Referer` cross-origin).
pub(super) fn sub_request_headers(
    sub_url: &str,
    stream_http: Option<&HttpCtx>,
) -> Vec<(String, String)> {
    let Some(ctx) = stream_http else {
        return Vec::new();
    };
    let same_origin = url_origin(sub_url)
        .zip(url_origin(&ctx.url))
        .is_some_and(|(a, b)| a == b);
    let mut out = Vec::new();
    for (k, v) in &ctx.headers {
        if k.eq_ignore_ascii_case("user-agent")
            || (same_origin
                && (k.eq_ignore_ascii_case("referer") || k.eq_ignore_ascii_case("cookie")))
        {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

/// True only when `t` is the sole primary selected subtitle in mpv's demuxer
/// cache (matching `sid` and `ff-index`, with no `secondary-sid`).
#[cfg(test)]
pub(super) fn track_in_demuxer_cache(
    t: &TrackInfo,
    sid: Option<i64>,
    current_ff_index: Option<i64>,
    secondary_sid: Option<i64>,
) -> bool {
    track_in_demuxer_cache_with_secondary(t, sid, current_ff_index, secondary_sid, true)
}

/// True when `t` is being demuxed into mpv's cache:
/// - Primary: `t` is the sole selected subtitle (`sid == t.id`, matching `ff-index`,
///   and no `secondary-sid`), OR
/// - Hidden secondary: `t` is an embedded track pinned as `secondary-sid` with
///   `secondary-sub-visibility == false` (while `sid` is another track, e.g. the
///   external translation track).
/// A visible `secondary-sid` with another primary returns `false`.
pub(super) fn track_in_demuxer_cache_with_secondary(
    t: &TrackInfo,
    sid: Option<i64>,
    current_ff_index: Option<i64>,
    secondary_sid: Option<i64>,
    secondary_visible: bool,
) -> bool {
    let primary = t.selected
        && sid == Some(t.id)
        && current_ff_index.is_some()
        && current_ff_index == t.ff_index
        && !secondary_sid.is_some_and(|i| i > 0);
    let hidden_secondary = !t.external
        && t.ff_index.is_some_and(|i| i >= 0)
        && secondary_sid == Some(t.id)
        && !secondary_visible
        && sid != Some(t.id);
    primary || hidden_secondary
}

/// The user's visible second subtitle is demuxed like a hidden pin, and a dump
/// counts it (`embedded_sub_ordinal`), so it rules out neither track.
fn demuxed(t: &TrackInfo, sid: Option<i64>, ff: Option<i64>, secondary: Option<i64>, visible: bool, user: Option<i64>) -> bool {
    if secondary.is_some() && secondary == user {
        track_in_demuxer_cache_with_secondary(t, sid, ff, None, true)
            || track_in_demuxer_cache_with_secondary(t, sid, ff, secondary, false)
    } else {
        track_in_demuxer_cache_with_secondary(t, sid, ff, secondary, visible)
    }
}

/// `t` is being demuxed into mpv's cache now, as the main or second subtitle.
pub(super) fn demuxed_now(m: &MpvPlayer, t: &TrackInfo) -> bool {
    demuxed(
        t,
        m.get::<i64>("sid").ok(),
        m.get::<i64>("current-tracks/sub/ff-index").ok(),
        m.get::<i64>("secondary-sid").ok(),
        m.get::<bool>("secondary-sub-visibility").unwrap_or(true),
        user_secondary(),
    )
}

/// `id` still is the second subtitle, hidden by a pin or shown by the user.
pub(super) fn secondary_held(m: &MpvPlayer, id: i64) -> bool {
    m.get::<i64>("secondary-sid").ok() == Some(id)
        && (user_secondary() == Some(id) || !m.get::<bool>("secondary-sub-visibility").unwrap_or(true))
}

/// Whether an embedded subtitle window may be dumped from mpv's demuxer cache:
/// only remote embedded tracks currently cached as the sole primary subtitle
/// stream, while Audio Fusion analysis is idle, and only at start == 0 or on
/// CacheOnly sources (seekable remote streams use `extract::window` at start > 0
/// for exact absolute PTS).
pub(super) fn dump_window_allowed(
    remote: bool,
    external: bool,
    in_demuxer_cache: bool,
    fusion_active: bool,
    start: f64,
    seek_cap: Option<crate::services::stream_caps::Seek>,
) -> bool {
    remote
        && !external
        && in_demuxer_cache
        && !fusion_active
        && (start <= 0.0 || seek_cap == Some(crate::services::stream_caps::Seek::CacheOnly))
}

/// Whether an embedded subtitle window may fall back to mpv's demuxer cache
/// dump after an HTTP `extract::window` failure or on `Transport::Bounded`
/// streams (applies to `Seek::Full` streams as well as `Seek::CacheOnly`).
pub(super) fn dump_window_fallback_allowed(
    remote: bool,
    external: bool,
    in_demuxer_cache: bool,
    fusion_active: bool,
) -> bool {
    remote && !external && in_demuxer_cache && !fusion_active
}

fn parsed(p: &std::path::Path) -> Option<SubDoc> {
    if p.metadata().ok()?.len() > 16 * 1024 * 1024 {
        return None;
    }
    extract::extract_doc_from_file(&p.to_string_lossy(), "", true)
        .ok()
        .filter(|d| {
            d.cues
                .iter()
                .any(|c| c.end_ms > c.start_ms && !c.anchor.plain.trim().is_empty())
        })
}

impl Io for Live {
    fn current(&self) -> bool {
        self.owner.alive()
    }
    fn note(&self, n: &'static str) {
        tracing::info!(note = n, "subtitle: coordinator");
        self.owner.post(move |ui, _| ui.set_sub_note(n.into()));
    }
    async fn show(&mut self, target: Target) -> bool {
        let translated = matches!(target, Target::Translation(_));
        let label = if matches!(target, Target::Replace(..)) {
            "Türkçe · Eşitlenmiş"
        } else if translated {
            "Türkçe · Çeviri"
        } else {
            "Türkçe · OpenSubtitles"
        };
        if translated { self.finished.store(false, Ordering::Relaxed); }
        let ok = self
            .owner
            .clone()
            .activate(target, label.into(), "tr".into())
            .await;
        if ok {
            if translated {
                if let Some(src_id) = self.embedded_source.filter(|_| user_secondary().is_none()) {
                    pin_secondary_sub(&self.owner.m, &self.owner.path, src_id);
                }
            } else {
                self.finished.store(true, Ordering::Relaxed);
                restore_secondary_pin();
                self.want_reference();
            }
            self.owner.post(move |_, _| {
                if let Some(mut s) = AUTO_SESSION.get() {
                    s.settled = !translated;
                    AUTO_SESSION.set(Some(s));
                }
            });
        }
        ok
    }
    fn near(&self) -> Option<f64> { Some(self.position()) }
    fn whole_file(&self) -> bool { self.whole }
    fn progress(&self, done: usize, total: usize) {
        if self.current() { services::translate::report_progress(done, total); }
    }
    fn verified_source(&mut self, t: &TrackInfo) -> bool {
        self.owner.baked = false;
        let key = timing::timing_key(&self.owner.path, t);
        if timing::saved_timing(&key).is_some_and(|v| v.verified) { return true; }
        let copy = ALIGNED_SOURCES.lock().ok().and_then(|known|
            known.iter().find(|(k, _)| k == &key).map(|(_, p)| p.clone()));
        if let Some(copy) = copy.filter(|p| p.is_file()) {
            self.owner.baked = true;
            self.aligned = Some((t.external_filename.clone(), copy));
            return true;
        }
        if self.owner.m.get::<i64>("sid").ok() != Some(t.id) { return false; }
        let value = timing::current_timing(&self.owner.m, true);
        let aligned = t.external && is_under_dir(&t.external_filename, &subfiles::cache_dir())
            && std::path::Path::new(&t.external_filename)
            .file_name().is_some_and(|v| v.to_string_lossy().starts_with("synced_"));
        if aligned || value.delay_secs.abs() >= 1e-3 || (value.fps_ratio - 1.).abs() >= 1e-6 {
            timing::remember_timing(key, value);
            return true;
        }
        false
    }
    fn source_verified(&mut self, t: &TrackInfo, aligned: Option<&std::path::Path>) {
        let key = timing::timing_key(&self.owner.path, t);
        self.owner.baked = aligned.is_some();
        if let Some(copy) = aligned {
            let mut known = ALIGNED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            known.retain(|(k, _)| k != &key);
            known.push((key, copy.to_owned()));
        } else {
            timing::remember_timing(key, timing::SavedTiming { verified: true, ..Default::default() });
        }
    }
    fn read_deferred(&self) -> bool { self.deferred }
    async fn wait_for_read(&mut self) -> Option<f64> {
        if !self.need_cache_ahead {
            fusion::sync::wait_for_analysis().await;
        }
        if !self.current() { return None; }
        if self.need_cache_ahead {
            self.need_cache_ahead = false;
            if std::mem::take(&mut self.fresh_pin) {
                // A newly selected stream is read again from the play
                // position (seekable) or from the cache end (cache only).
                tokio::time::sleep(PIN_SETTLE).await;
            }
            let end_cap = if self.duration > 0. { self.duration } else { f64::INFINITY };
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while self.current() && std::time::Instant::now() < deadline {
                let pos = self.position();
                let ready = self
                    .owner
                    .m
                    .get_property_string("demuxer-cache-state")
                    .ok()
                    .as_deref()
                    .and_then(stream::parse_cache_state)
                    .is_some_and(|cs| buffered_window_bounds(pos, end_cap, &cs).is_some());
                if ready {
                    return Some(pos);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            return self.current().then(|| self.position());
        }
        if !playback::may_read(&self.owner.m, Helper::Thumb) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.owner.post(move |_, _| {
                READ_WAIT.set(Some((0., tx)));
            });
            rx.await.ok()?;
        }
        self.current().then(|| self.position())
    }
    /// `align_doc` waits for its own turn, beside a running Fusion search: on
    /// a slow line that search lasts longer than this retry would wait.
    async fn wait_for_sync(&mut self) -> Option<f64> {
        tokio::time::sleep(Duration::from_secs(3)).await;
        self.current().then(|| self.position())
    }
    async fn window(&mut self, t: &TrackInfo) -> Option<flow::Window> {
        if self.whole {
            self.owner.whole_file(false);
            self.whole = false;
        }
        self.deferred = false;
        self.need_cache_ahead = false;
        self.cache = None;
        self.content_cache = None;
        self.source_lang = util::lang_code(&t.lang).or_else(|| util::lang_code(&t.title)).unwrap_or_default();
        self.source_key = Some(self.track_accum_key(t));
        self.owner.translation_source = Some((t.id, timing::timing_key(&self.owner.path, t)));
        self.first_batch = true;
        self.embedded_source = (!t.external).then_some(t.id);
        let all_tracks = TracksService::get_all(&self.owner.m);
        if !all_tracks.iter().any(|now| {
            now.track_type == "sub"
                && now.id == t.id
                && now.ff_index == t.ff_index
                && now.lang == t.lang
                && now.codec == t.codec
                && now.external_filename == t.external_filename
        }) {
            return None;
        }
        let near = self.position();
        let start = (near / 90.).floor() * 90.;
        let end = (start + 125.).min(if self.duration > 0. {
            self.duration
        } else {
            f64::INFINITY
        });
        let from = (start - 8.).max(0.);
        let mut until = if end == self.duration {
            f64::INFINITY
        } else {
            start + 90. + self.owner.delay
        };
        let m = self.owner.m.clone();
        let path = if t.external {
            match &self.aligned {
                Some((o, a)) if *o == t.external_filename => a.to_string_lossy().into_owned(),
                _ => t.external_filename.clone(),
            }
        } else {
            self.owner.path.clone()
        };
        let fmt = match t.codec.to_lowercase().as_str() {
            "ass" | "ssa" => "ass",
            "webvtt" | "vtt" => "vtt",
            _ => "srt",
        };
        let remote = path.contains("://");
        self.whole = !remote || t.external;
        let window_until = until;
        if self.whole {
            if !self.current() { return None; }
            until = f64::INFINITY;
            self.owner.whole_file(true);
        }
        let ctx = sync_source(&path, self.hint.stream_http.as_ref(), None).ctx;
        let gate = || playback::may_read(&m, Helper::Thumb) && !fusion::sync::analysis_active();
        let mut buffered = None;
        let seek_cap = if remote && !t.external {
            Some(playback::refresh_cap(&m))
        } else {
            None
        };
        let version = if remote && !t.external {
            if !ctx.is_http() {
                return None;
            }
            let allowed = gate();
            self.deferred = !allowed;
            if seek_cap != Some(services::stream_caps::Seek::CacheOnly) && allowed {
                let reads = fusion::sync::Reads::playing();
                // The HEAD identity only keys the translation cache; without it
                // the window is still read, just not cached.
                let head_v = reads
                    .version(&ctx, std::time::Instant::now() + Duration::from_secs(3))
                    .await
                    .filter(|v| v.0 > 0)
                    .filter(|v| m.get::<i64>("file-size").map_or(true, |n| n <= 0 || n as u64 == v.0));
                match (head_v, reqwest::Url::parse(&path)) {
                    (Some(v), Ok(u)) => crate::bridge::sources::digest((
                        u.host_str(),
                        u.path(),
                        v,
                        episode_key(&self.hint),
                        self.duration.to_bits(),
                    )),
                    _ => String::new(),
                }
            } else {
                String::new()
            }
        } else if remote {
            String::new()
        } else {
            let meta = std::fs::metadata(&path).ok()?;
            crate::bridge::sources::digest((
                &path,
                meta.len(),
                meta.modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?,
            ))
        };
        if !version.is_empty() {
            let key = crate::bridge::sources::digest((
                if self.whole { "whole-v6" } else { "window-v6" },
                t.ff_index,
                &t.lang,
                &t.title,
                &t.codec,
                if self.whole { 0. } else { start },
                if self.whole { 0. } else { end },
            ));
            let p = translated_cache_path(&version, &key, fmt);
            if let Some(doc) = parsed(&p) {
                return Some(flow::Window {
                    doc,
                    cached: true,
                    until,
                });
            }
            self.cache = Some(p);
        }
        if !*self.cancel.borrow() && self.current() {
            runtime().spawn(services::translate::prefetch_token());
        }
        let cached_now = || demuxed_now(&m, t);
        let mut in_demuxer_cache = cached_now();
        let a = (near - 2.).max(0.);
        let bounded = remote && !t.external && services::stream_caps::file_options(&path).is_some();
        // ffmpeg reads every interleaved byte of the window over HTTP: on a
        // remux that is hundreds of MB while playback needs the same link.
        // Such windows, and links whose HTTP read already failed, come from
        // mpv's own cache instead.
        let heavy = remote && !t.external && {
            let size = m.get::<i64>("file-size").unwrap_or(0) as f64;
            self.duration > 0. && size > 0. && size / self.duration * (end - from) > HEAVY_WINDOW_BYTES
        };
        let http_failed = remote && !t.external
            && EXTRACT_FAILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_deref() == Some(path.as_str());
        let cache_read = remote && !t.external
            && (seek_cap == Some(services::stream_caps::Seek::CacheOnly) || bounded || heavy || http_failed
                || !gate() || self.embedded_source == Some(t.id));
        if cache_read && !in_demuxer_cache && self.current() && !m.get::<bool>("paused-for-cache").unwrap_or(false) {
            // Not demuxed: pin it as a hidden secondary track so mpv caches
            // its packets, then read once the cache holds some of them.
            pin_secondary_sub(&m, &self.owner.path, t.id);
            in_demuxer_cache = cached_now();
            if in_demuxer_cache {
                tracing::info!(heavy, http_failed, bounded, "subtitle window: source pinned for cache read");
                self.embedded_source = Some(t.id);
                self.fresh_pin = true;
                self.deferred = true;
                self.need_cache_ahead = true;
                return None;
            }
        }
        let can_dump = dump_window_fallback_allowed(
            remote,
            t.external,
            in_demuxer_cache,
            fusion::sync::analysis_active(),
        );
        let proactive_dump = dump_window_allowed(
            remote,
            t.external,
            in_demuxer_cache,
            fusion::sync::analysis_active(),
            a,
            seek_cap,
        ) || (cache_read && can_dump);
        // The selected subtitle is already in mpv. A short serialized dump
        // needs no network reader, even while Fusion probes a different file.
        let local_only = cache_read && in_demuxer_cache && !can_dump && self.current()
            && !m.get::<bool>("paused-for-cache").unwrap_or(false);
        let mut proactive_insufficient_cache = false;
        if proactive_dump || local_only {
            let limit = if local_only { end.min(near + 14.) } else { end };
            match self.try_buffered(t, near, limit, fmt, &all_tracks).await {
                BufferedTry::Hit(doc, slice_end) => {
                    // Short cache slices never count as a full 90-second window.
                    self.cache = None;
                    until = buffered_resume(near, slice_end, self.owner.delay, self.duration);
                    buffered = Some(doc);
                }
                BufferedTry::InsufficientCache => {
                    proactive_insufficient_cache = true;
                }
                BufferedTry::Unavailable => {}
            }
        }
        let doc = if let Some(d) = buffered {
            d
        } else if t.external {
            if remote {
                if !ctx.is_http() { return None; }
                if !gate() {
                    self.deferred = true;
                    return None;
                }
                let hdrs = sub_request_headers(&path, self.hint.stream_http.as_ref());
                let bytes = subfiles::get_bytes(&path, &hdrs, &path).await.ok()?;
                if bytes.starts_with(b"#EXTM3U") {
                    let playlist = std::str::from_utf8(&bytes).ok()?;
                    if !playlist.lines().any(|v| v.trim() == "#EXT-X-ENDLIST") {
                        return None;
                    }
                    let mut segments = extract::parse_hls_sub_playlist(playlist, &path)?;
                    if self.duration <= 0.
                        || (segments.last()?.end_ms as f64 / 1000. - self.duration).abs() > 2.
                    {
                        return None;
                    }
                    // A bounded VOD playlist can be materialized completely.
                    // Large playlists still use the window budget until the
                    // full text has been downloaded by the provider.
                    if segments.len() > HLS_REF_MAX_SEGMENTS {
                        self.whole = false;
                        self.owner.whole_file(false);
                        until = window_until;
                        segments.retain(|seg| {
                            seg.end_ms >= (from * 1000.) as u64 && seg.start_ms < (end * 1000.) as u64
                        });
                        if segments.len() > 32 { return None; }
                    }
                    if let Some(first) = segments.first_mut() {
                        first.reset = true;
                    }
                    let mut texts = Vec::new();
                    let mut total = 0;
                    for chunk in segments.chunks(4) {
                        if !gate() || !self.current() { return None; }
                        let reads = chunk.iter().map(|seg| {
                            let headers = sub_request_headers(&seg.url, self.hint.stream_http.as_ref());
                            async move { subfiles::get_bytes(&seg.url, &headers, &seg.url).await.ok() }
                        }).collect();
                        for bytes in services::smartskip::online::join_all(reads).await {
                            let bytes = bytes?;
                            total += bytes.len();
                            if total > HLS_REF_MAX_BYTES { return None; }
                            texts.push(extract::decode_subtitle_bytes(&bytes, "", false));
                        }
                    }
                    extract::join_hls_vtt_segments(&segments, &texts)?
                } else {
                    SubDoc::parse_bytes(&bytes, None, "", false).ok()?
                }
            } else {
                if std::fs::metadata(&path).ok()?.len() > 16 * 1024 * 1024 {
                    return None;
                }
                extract::extract_doc_from_file(&path, "", false).ok()?
            }
        } else if !remote {
            extract::extract_doc_from_video(&path, t.id, t.ff_index, fmt == "ass", None,
                Some(self.cancel.clone())).await.ok()?
        } else {
            if remote {
                if cache_read {
                    if proactive_insufficient_cache || can_dump {
                        self.deferred = true;
                        self.need_cache_ahead = true;
                    }
                    return None;
                }
                if !gate() {
                    self.deferred = true;
                    return None;
                }
            }
            let read = extract::window(
                &path,
                t.ff_index?,
                &t.codec,
                fmt,
                from,
                end - from,
                remote.then_some(&ctx),
                self.cancel.clone(),
            );
            let extracted = tokio::select! {
                doc=tokio::time::timeout(HTTP_WINDOW_LIMIT, read) => doc.ok().flatten(),
                _=async { loop { tokio::time::sleep(Duration::from_millis(250)).await; if !gate() { break; } } }, if remote => {
                    self.deferred = true;
                    return None;
                },
            };
            if extracted.is_none() && remote && !*self.cancel.borrow() {
                *EXTRACT_FAILED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path.clone());
                tracing::info!("subtitle window: HTTP read failed, next reads use mpv's cache");
                if !can_dump && !fusion::sync::analysis_active() && self.current() {
                    pin_secondary_sub(&m, &self.owner.path, t.id);
                    if cached_now() {
                        self.embedded_source = Some(t.id);
                        self.fresh_pin = true;
                        self.deferred = true;
                        self.need_cache_ahead = true;
                        return None;
                    }
                }
            }
            if let Some(doc) = extracted {
                doc
            } else if remote && can_dump && !*self.cancel.borrow() {
                // HTTP extract::window failed on a Seek::Full stream: fall back to mpv's cache dump.
                match self.try_buffered(t, near, end, fmt, &all_tracks).await {
                    BufferedTry::Hit(doc, slice_end) => {
                        self.cache = None;
                        until = buffered_resume(near, slice_end, self.owner.delay, self.duration);
                        doc
                    }
                    BufferedTry::InsufficientCache => {
                        self.deferred = true;
                        self.need_cache_ahead = true;
                        return None;
                    }
                    BufferedTry::Unavailable => return None,
                }
            } else {
                return None;
            }
        };
        let mut doc = if self.whole { doc } else {
            doc.subset(|c| c.end_ms >= (from * 1000.) as u64 && c.start_ms < (end * 1000.) as u64)
        };
        if !t.external {
            if remote && !doc.cues.is_empty() && self.current() {
                let key = self.track_accum_key(t);
                let shift = PREVIOUS_TEXT.lock().ok().and_then(|prev| {
                    let (old, text) = prev.as_ref()?;
                    (old == &key).then(|| overlap_offset(text, &doc)).flatten()
                });
                if let Some(delta) = shift {
                    doc.apply_affine(1., delta);
                } else {
                    self.calibrate(t, &mut doc).await;
                }
                if self.current() {
                    *PREVIOUS_TEXT.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, doc.clone()));
                }
            } else if !self.whole || !self.verified_source(t) {
                self.calibrate(t, &mut doc).await;
            }
        }
        if self.current() && secondary_borrowed() { restore_secondary_pin(); }
        let file = partial::window_path(&subfiles::cache_dir().join("auto_tr_trans").join("v6"), &doc, &self.source_lang);
        if let Some(hit) = parsed(&file).filter(|hit| hit.cues.len() == doc.cues.len()
            && hit.cues.iter().zip(&doc.cues).all(|(a,b)| (a.start_ms,a.end_ms) == (b.start_ms,b.end_ms))) {
            return Some(flow::Window { doc: hit, cached: true, until });
        }
        self.content_cache = Some(file);
        Some(flow::Window {
            doc,
            cached: false,
            until,
        })
    }
    async fn translate(&mut self, doc: &mut SubDoc, group: &[usize], lang: &str) -> bool {
        let singles = self.singles.clone();
        let lang = if self.source_lang.is_empty() { lang.to_owned() } else { self.source_lang.clone() };
        if std::mem::take(&mut self.first_batch) || !self.whole {
            return services::translate::translate_doc_with(doc, group, &lang, self.cancel.clone(), |v| {
                services::translate::batch_from(v, &singles, &lang)
            }).await.is_ok();
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let work = services::translate::translate_remaining(doc, group, &lang, self.cancel.clone(), &singles, tx);
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                result = &mut work => return result.is_ok(),
                Some(snapshot) = rx.recv() => {
                    let Some(path) = self.publish(&snapshot, false) else { return false };
                    if !self.show(Target::Translation(path)).await { return false; }
                }
            }
        }
    }
    fn publish(&mut self, doc: &SubDoc, complete: bool) -> Option<PathBuf> {
        if !self.current() { return None; }
        if complete {
            for p in self.cache.iter().chain(&self.content_cache) {
                let _ = doc.write_atomic(p);
            }
        }
        if !self.current() {
            return None;
        }
        // Merge into a copy; the session store changes only after this writer
        // is still current and its file is in place, so a stale run cannot
        // leave its lines behind.
        let merged = match (&self.source_key, ACCUM.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()) {
            (Some(key), Some((k, acc))) if !self.whole && k == key => {
                let mut acc = acc.clone();
                acc.merge_window(doc);
                acc
            }
            _ => doc.clone(),
        };
        let path = self
            .dir
            .as_ref()?
            .0
            .join(format!("current.{}", merged.format.ext()));
        // The running track is stable but a stale writer owns only its staging file.
        let staged = path.with_extension(format!("{}.stage", self.owner.edit));
        merged.write_atomic(&staged).ok()?;
        if !self.current() || std::fs::rename(&staged, &path).is_err() {
            let _ = std::fs::remove_file(&staged);
            return None;
        }
        if let Some(key) = &self.source_key {
            *ACCUM.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key.clone(), merged));
        }
        Some(path)
    }
    fn resume_at(&self, time: f64) {
        self.finished.store(true, Ordering::Relaxed);
        RETRY_COUNT.store(0, Ordering::Relaxed);
        if time.is_finite() {
            self.scheduled_next.store(true, Ordering::Relaxed);
        } else {
            self.scheduled_next.store(false, Ordering::Relaxed);
            restore_secondary_pin();
        }
        let whole = self.whole;
        let mut owner = self.owner.clone();
        if whole { owner.epoch = crate::mpv::events::analysis_epoch(); }
        owner.post(move |_, _| {
            if let Some(mut s) = AUTO_SESSION.get() {
                if whole && !time.is_finite() { s.settled = true; }
                s.resume = time;
                AUTO_SESSION.set(Some(s));
            }
        });
    }
    fn preloaded(&self) -> Option<PathBuf> {
        take_preloaded(&episode_key(&self.hint)).map(|v| v.0)
    }
    async fn search(&mut self, fit: &Fit) -> Result<Vec<SubResult>, &'static str> {
        let hash = file_hash(self.owner.path.clone(), &self.hint).await;
        if !self.current() {
            return Err("Arama iptal edildi.");
        }
        let query = self.search_query(fit);
        os::search(hash, &query, "tur", fit)
            .await
            .map_err(|e| match e.as_str() {
                os::MISSING_ID => os::MISSING_ID,
                os::MISSING_EP => os::MISSING_EP,
                _ => "OpenSubtitles isteği başarısız.",
            })
    }
    async fn download(&mut self, r: &SubResult, fit: &Fit) -> Result<PathBuf, &'static str> {
        let path = os::download_result(r, &subfiles::cache_dir().join("auto_tr"), fit)
            .await
            .map_err(|e| {
                if e == os::ARCHIVE_ERROR {
                    os::ARCHIVE_ERROR
                } else {
                    "Türkçe altyazı indirilemedi."
                }
            })?;
        Ok(demo_shift(path, fit.duration))
    }
    fn valid(&self, p: &std::path::Path) -> bool {
        parsed(p).is_some()
    }
    async fn sync(&mut self, path: &std::path::Path) -> Option<AutoSync> {
        let o = &self.owner;
        if self.duration < 90. || o.delay.abs() >= 1e-3 {
            return None;
        }
        if crate::brand::env("TURKOSTREAM_DEMO_SUB_SHIFT_MS", &["KASMAYANSTREAM_DEMO_SUB_SHIFT_MS"]).is_some()
            && crate::brand::env("TURKOSTREAM_DEMO_SUB_MANUAL", &["KASMAYANSTREAM_DEMO_SUB_MANUAL"]).is_some()
        {
            tokio::time::sleep(Duration::from_secs(4)).await;
            o.post(|ui, owner| sync_active_subtitle(ui, &owner.ms, &owner.app));
            return None;
        }
        self.owner.whole_file(true);
        let o = &self.owner;
        let result = match run_auto_sync_file(
            path,
            o.m.clone(),
            &o.path,
            self.hint.stream_http.as_ref(),
            self.duration,
            o.edit,
            &mut self.refs,
        )
        .await
        {
            Ok(res) => Some(res),
            Err(e) if e == "iptal edildi" => None,
            Err(e) => Some(AutoSync::Unverified(sync_failure_note(&e))),
        };
        self.owner.whole_file(false);
        let note = match &result {
            Some(AutoSync::Unverified(note)) if [SYNC_NOTE_LOW_CONF, SYNC_NOTE_NO_REF].contains(note) => Some(*note),
            _ => None,
        };
        if result.is_some() {
            let mut judged = JUDGED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if judged.0 != self.owner.path {
                *judged = (self.owner.path.clone(), Vec::new());
            }
            let key = normalized(&path.to_string_lossy());
            judged.1.retain(|(k, _)| *k != key);
            judged.1.extend(note.map(|n| (key, n)));
        }
        result
    }
    async fn sync_known(&mut self, path: &std::path::Path) -> Option<AutoSync> {
        self.refs.verified.as_ref()?;
        self.refs.verified_only = true;
        let result = Io::sync(self, path).await;
        self.refs.verified_only = false;
        result
    }
    fn judged(&self, path: &std::path::Path) -> Option<&'static str> {
        let judged = JUDGED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = normalized(&path.to_string_lossy());
        judged.1.iter().find(|(k, _)| judged.0 == self.owner.path && *k == key).map(|(_, n)| *n)
    }
    fn start_human(&mut self, fit: &Fit) -> bool {
        let (m, path, hint) = (self.owner.m.clone(), self.owner.path.clone(), self.hint.clone());
        self.human = Some(flow::HumanSearch::start(
            async move { background_hash(m, path, hint).await },
            self.search_query(fit),
            subfiles::cache_dir().join("auto_tr"),
            fit.clone(),
        ));
        true
    }
    async fn human_ready(&mut self, wait: Duration) -> flow::Human {
        let Some(search) = self.human.as_mut() else { return flow::Human::Done };
        match search.ready(wait).await {
            flow::Human::Ready(path) => flow::Human::Ready(demo_shift(path, self.duration)),
            other => other,
        }
    }
    /// Dropping the check is the same as a cancelled run; only the whole-file
    /// mark has no guard of its own.
    async fn sync_human(&mut self, path: &std::path::Path, limit: Option<Duration>) -> Option<AutoSync> {
        let Some(limit) = limit else { return Box::pin(Io::sync(self, path)).await };
        if let Ok(result) = tokio::time::timeout(limit, Box::pin(Io::sync(self, path))).await {
            return result;
        }
        self.owner.whole_file(false);
        None
    }
    fn aligned_source(&mut self, original: &str, aligned: PathBuf) {
        self.aligned = Some((original.to_owned(), aligned));
    }
    async fn materialize_external(&mut self, t: &TrackInfo) -> Option<PathBuf> {
        if !t.external || !t.external_filename.contains("://") || !self.current() {
            return None;
        }
        let ctx = sync_source(&t.external_filename, self.hint.stream_http.as_ref(), None).ctx;
        if !ctx.is_http() {
            return None;
        }
        let hdrs = sub_request_headers(&t.external_filename, self.hint.stream_http.as_ref());
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            subfiles::get_bytes(&t.external_filename, &hdrs, &t.external_filename),
        )
        .await
        .ok()?
        .ok()?;
        if !self.current() || bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 || bytes.starts_with(b"#EXTM3U") {
            return None;
        }
        let fmt = match t.codec.to_lowercase().as_str() {
            "ass" | "ssa" => "ass",
            "webvtt" | "vtt" => "vtt",
            _ => "srt",
        };
        let dest = self.dir.as_ref()?.0.join(format!("ext_src.{fmt}"));
        std::fs::write(&dest, &bytes).ok()?;
        Some(dest)
    }
    async fn online_source(&mut self, fit: &Fit) -> Option<TrackInfo> {
        if !self.current() {
            return None;
        }
        self.note("Çevrilecek altyazı çevrimiçi aranıyor…");
        let hash = file_hash(self.owner.path.clone(), &self.hint).await;
        let query = self.search_query(fit);
        let (mut chosen, mut fallback) = (None, None);
        // English first; then any other language there is, one file each.
        'search: for filter in ["eng", ""] {
            let results = os::search(hash.clone(), &query, filter, fit).await.ok()?;
            let mut picks: Vec<&SubResult> = Vec::new();
            for r in results.iter().filter(|r| os::translation_source(r, fit)) {
                if picks.len() < 3 && (!filter.is_empty() || r.lang != "eng" && picks.iter().all(|p| p.lang != r.lang)) {
                    picks.push(r);
                }
            }
            for r in picks {
                if !self.current() {
                    return None;
                }
                let Ok(p) = os::download_result(r, &subfiles::cache_dir().join("auto_src"), fit).await else {
                    continue;
                };
                if !self.valid(&p) {
                    continue;
                }
                self.note("Çeviri kaynağı sesle eşitleniyor…");
                match Io::sync(self, &p).await {
                    Some(AutoSync::Synced(out)) => {
                        chosen = Some((out, r.lang.clone()));
                        break 'search;
                    }
                    Some(AutoSync::InSync) => {
                        chosen = Some((p, r.lang.clone()));
                        break 'search;
                    }
                    _ => {
                        if self.manual { fallback.get_or_insert((p, r.lang.clone())); }
                    }
                }
            }
        }
        let (file, lang) = chosen.or(fallback)?;
        let file = file.to_string_lossy().into_owned();
        let lang = util::lang_code(&lang).unwrap_or(lang);
        let title = format!("{}{}", util::lang_label(&lang), flow::ONLINE_TITLE);
        if !self.current() {
            return None;
        }
        let key = normalized(&file);
        if let Some(existing) = TracksService::get_all(&self.owner.m).into_iter().find(|t| matches_file(t, &key)) {
            return Some(existing);
        }
        let o = self.owner.clone();
        let added = tokio::task::spawn_blocking(move || {
            o.alive() && o.m.command(&["sub-add", &file, "auto", &title, &lang]).is_ok()
        })
        .await
        .unwrap_or(false);
        if !added {
            return None;
        }
        for _ in 0..30 {
            if let Some(t) = TracksService::get_all(&self.owner.m).into_iter().find(|t| matches_file(t, &key)) {
                return Some(t);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }
    fn is_remote_source(&self, track: &TrackInfo) -> bool {
        if track.external {
            track.external_filename.contains("://")
        } else {
            self.owner.path.contains("://")
        }
    }
    fn continuing(&self, t: &TrackInfo) -> bool {
        let key = self.track_accum_key(t);
        ACCUM
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|(k, doc)| k == &key && !doc.cues.is_empty())
    }
    fn prepare_reference(&mut self, tracks: &[TrackInfo]) {
        // Local files are read whole; only a stream needs its cache.
        if !self.owner.path.contains("://") {
            return;
        }
        self.reference_track = super::pick_reference_subs(tracks)
            .into_iter()
            .find(|t| t.ff_index.is_some_and(|i| i >= 0))
            .map(|t| t.id);
        self.want_reference();
    }
    async fn latest_tracks(&mut self) -> Vec<TrackInfo> {
        self.refresh_tracks().await.unwrap_or_default()
    }
    fn span_ok(&self, path: &std::path::Path, duration_s: f64) -> bool {
        super::subtitle_span_ok(path, duration_s)
    }
}

fn demo_shift(path: PathBuf, dur: f64) -> PathBuf {
    let Some(ms) = crate::brand::env("TURKOSTREAM_DEMO_SUB_SHIFT_MS", &["KASMAYANSTREAM_DEMO_SUB_SHIFT_MS"])
        .and_then(|v| v.into_string().ok()?.parse::<f64>().ok())
    else {
        return path;
    };
    let Some(mut doc) = parsed(&path) else {
        return path;
    };
    doc.apply_affine(1., ms / 1000.);
    let out = path.with_extension(format!("shifted.{}", doc.format.ext()));
    if doc.write_atomic(&out).is_err() {
        return path;
    }
    if let Some(dir) = crate::brand::env("TURKOSTREAM_DEMO_SUB_DUMP", &["KASMAYANSTREAM_DEMO_SUB_DUMP"]) {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::copy(
            &out,
            std::path::Path::new(&dir).join(format!("sub.{}", doc.format.ext())),
        );
        let _ = std::fs::write(
            std::path::Path::new(&dir).join("meta.txt"),
            format!("shift_ms={ms}\nduration={dur}\n"),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_inherits_the_latest_verified_timing_once() {
        let saved = timing::SavedTiming { delay_secs: 1.25, fps_ratio: 25. / 24., verified: true };
        let now = timing::SavedTiming { delay_secs: -0.75, ..saved };
        assert_eq!(translation_timing(saved, None, false), saved);
        assert_eq!(translation_timing(saved, Some(now), false), now);
        assert_eq!(translation_timing(saved, Some(now), true),
            timing::SavedTiming { verified: true, ..Default::default() });
    }

    #[test]
    fn timing_is_scoped_to_video_and_track_and_not_the_delay() {
        let track = sub_track(10, Some(3), true, false);
        let key = timing::timing_key("timing-test-video", &track);
        let value = timing::SavedTiming { delay_secs: 0.8, fps_ratio: 1., verified: true };
        timing::remember_timing(key.clone(), value);
        assert_eq!(timing::saved_timing(&key), Some(value));
        assert_eq!(timing::saved_timing(&timing::timing_key("another-test-video", &track)), None);
        let other = sub_track(11, Some(4), false, false);
        assert_eq!(timing::saved_timing(&timing::timing_key("timing-test-video", &other)), None);
        let new = timing::SavedTiming { delay_secs: -0.5, ..value };
        timing::remember_timing(key.clone(), new);
        assert_eq!(timing::timing_key("timing-test-video", &track), key);
        assert_eq!(timing::saved_timing(&key), Some(new));
    }

    #[test]
    fn cache_windows_are_reusable_across_sessions() {
        let dir = std::env::temp_dir().join(format!("ts-win-mt-{}", std::process::id()));
        let mut doc = SubDoc::parse_str("1\n00:00:01,000 --> 00:00:03,000\nHello\n", None).unwrap();
        let path = partial::window_path(&dir, &doc, "eng");
        assert_eq!(path, partial::window_path(&dir, &doc, "en"));
        assert_ne!(path, partial::window_path(&dir, &doc, "de"));
        doc.cues[0].text = "Merhaba".into();
        assert_ne!(path, partial::window_path(&dir, &doc, "en"));
        doc.write_atomic(&path).unwrap();
        assert_eq!(parsed(&path).unwrap().cues[0].text, "Merhaba");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_and_short_cache_resumes_advance_without_polling_at_eof() {
        assert_eq!(buffered_resume(10., 70., 2., 120.), 45.);
        let soon = buffered_resume(10., 18., 0., 120.);
        assert!(soon > 11. && soon < 14.);
        assert!(buffered_resume(10., 18., 0., 18.).is_infinite());
    }

    fn sub_track(id: i64, ff_index: Option<i64>, selected: bool, external: bool) -> TrackInfo {
        serde_json::from_value(serde_json::json!({
            "type": "sub",
            "id": id,
            "lang": "eng",
            "codec": "subrip",
            "selected": selected,
            "external": external,
            "ff-index": ff_index
        }))
        .unwrap()
    }

    #[test]
    fn sub_request_headers_scopes_cookie_and_referer_to_same_origin() {
        let stream = HttpCtx::from_pairs(
            "https://cdn.example.com/video/master.m3u8",
            [
                ("User-Agent".into(), "StreamUA/2.0".into()),
                ("Referer".into(), "https://watch.example.com/".into()),
                ("Cookie".into(), "sid=secret".into()),
                ("Authorization".into(), "Bearer tok".into()),
            ],
            None,
        );

        // Same origin (implicit :443 and explicit :443): UA + Referer + Cookie, never Authorization.
        for same in [
            "https://cdn.example.com/subs/en.vtt",
            "https://CDN.EXAMPLE.COM:443/subs/seg0.vtt",
        ] {
            let h = sub_request_headers(same, Some(&stream));
            assert!(h.iter().any(|(k, v)| k == "user-agent" && v == "StreamUA/2.0"));
            assert!(h.iter().any(|(k, v)| k == "referer" && v == "https://watch.example.com/"));
            assert!(h.iter().any(|(k, v)| k == "cookie" && v == "sid=secret"));
            assert!(!h.iter().any(|(k, _)| k == "authorization"));
        }

        // Other host, scheme downgrade (http vs https), or different port: UA only.
        for cross in [
            "https://other.example.com/subs/en.vtt",
            "http://cdn.example.com/subs/en.vtt",
            "https://cdn.example.com:8443/subs/en.vtt",
        ] {
            let h = sub_request_headers(cross, Some(&stream));
            assert_eq!(h, vec![("user-agent".to_string(), "StreamUA/2.0".to_string())], "for {cross}");
        }

        // Missing stream_http: empty.
        assert!(sub_request_headers("https://cdn.example.com/subs/en.vtt", None).is_empty());
    }

    #[test]
    fn track_in_demuxer_cache_truth_table() {
        let primary = sub_track(4, Some(14), true, false);
        // Primary selected with no secondary-sid -> true.
        assert!(track_in_demuxer_cache_with_secondary(&primary, Some(4), Some(14), None, true));
        // Primary with another active secondary-sid -> false.
        assert!(!track_in_demuxer_cache_with_secondary(&primary, Some(4), Some(14), Some(2), false));

        // Hidden secondary-sid (while translation track sid=9 is primary) -> true.
        let secondary = sub_track(4, Some(14), true, false);
        assert!(track_in_demuxer_cache_with_secondary(&secondary, Some(9), Some(0), Some(4), false));
        // Even if track_info.selected was false, hidden secondary-sid with valid ff_index -> true.
        let secondary_unsel = sub_track(4, Some(14), false, false);
        assert!(track_in_demuxer_cache_with_secondary(&secondary_unsel, Some(9), None, Some(4), false));

        // Visible secondary-sid with another primary -> false.
        assert!(!track_in_demuxer_cache_with_secondary(&secondary, Some(9), Some(0), Some(4), true));

        // External track as hidden secondary -> false (not in main demuxer cache).
        let ext = sub_track(4, Some(14), false, true);
        assert!(!track_in_demuxer_cache_with_secondary(&ext, Some(9), None, Some(4), false));
    }

    #[test]
    fn only_cache_only_streams_may_temporarily_borrow_a_different_track() {
        assert!(can_borrow("https://example.test", 4, Some(5), Some(5), true));
        assert!(!can_borrow("https://example.test", 5, Some(5), Some(5), true));
        assert!(!can_borrow("https://example.test", 4, Some(5), Some(5), false));
        assert!(!can_borrow("file.mkv", 4, Some(5), Some(5), true));
        assert!(!can_borrow("https://example.test", 4, Some(5), Some(6), true));
    }

    #[test]
    fn the_users_visible_secondary_is_a_readable_source() {
        let main = sub_track(4, Some(14), true, false);
        let source = sub_track(5, Some(15), false, false);
        // Shown by the user: both the main and the second track are cached.
        assert!(demuxed(&main, Some(4), Some(14), Some(5), true, Some(5)));
        assert!(demuxed(&source, Some(4), Some(14), Some(5), true, Some(5)));
        // Another track is not, and an unowned visible secondary still is not.
        assert!(!demuxed(&sub_track(6, Some(16), false, false), Some(4), Some(14), Some(5), true, Some(5)));
        assert!(!demuxed(&source, Some(4), Some(14), Some(5), true, None));
    }

    #[test]
    fn embedded_sub_ordinal_maps_by_ff_index_order() {
        let t1 = sub_track(1, Some(3), false, false);
        let t2 = sub_track(2, Some(4), true, false);
        let ext = sub_track(3, Some(0), true, true);
        let t0 = sub_track(5, Some(2), false, false);
        let tracks = vec![t2.clone(), ext.clone(), t1.clone(), t0.clone()];
        // Only selected streams are in the dump: a lone selected track is 0:s:0,
        // whatever its place among all embedded tracks.
        assert_eq!(embedded_sub_ordinal(&tracks, &t2, &[Some(2), None]), Some(0));
        // Hidden secondary beside an external translation (sid 3): still 0.
        assert_eq!(embedded_sub_ordinal(&tracks, &t2, &[Some(3), Some(2)]), Some(0));
        // Two embedded selected: ordered by ff-index (t1 ff 3 before t2 ff 4).
        assert_eq!(embedded_sub_ordinal(&tracks, &t1, &[Some(2), Some(1)]), Some(0));
        assert_eq!(embedded_sub_ordinal(&tracks, &t2, &[Some(2), Some(1)]), Some(1));
        // Not selected, or external: no stream in the dump.
        assert_eq!(embedded_sub_ordinal(&tracks, &t1, &[Some(2), None]), None);
        assert_eq!(embedded_sub_ordinal(&tracks, &ext, &[Some(3), None]), None);
    }

    #[test]
    fn calibration_matches_mpv_cue_clock() {
        let srt = "1\n00:01:40,000 --> 00:01:42,000\nWhere are you going?\n\n2\n00:01:45,000 --> 00:01:46,000\nYes.\n\n3\n00:01:50,000 --> 00:01:52,000\n<i>We never\nleft the city.</i>\n\n";
        let doc = SubDoc::parse_bytes(srt.as_bytes(), Some("srt"), "", false).unwrap();
        // mpv shows cue 1 at 101.4 s: the window is 1.4 s early.
        let off = calibration_offset(&doc, "Where are you going?", 101.4).unwrap();
        assert!((off - 1.4).abs() < 1e-6);
        // Line breaks and tags do not matter.
        let off = calibration_offset(&doc, "We never\nleft the city.", 109.0).unwrap();
        assert!((off + 1.0).abs() < 1e-6);
        // Too short to be distinctive, already aligned, or not present.
        assert_eq!(calibration_offset(&doc, "Yes.", 140.0), None);
        assert_eq!(calibration_offset(&doc, "Where are you going?", 100.02), None);
        assert_eq!(calibration_offset(&doc, "Something else entirely", 100.0), None);
        assert_eq!(calibration_offset(&doc, "Where are you going tomorrow?", 103.0), None);
        let mut repeated = doc.clone();
        repeated.cues[2].anchor = repeated.cues[0].anchor.clone();
        assert_eq!(calibration_offset(&repeated, "Where are you going?", 101.4), None);
        // Implausible jump.
        assert_eq!(calibration_offset(&doc, "Where are you going?", 300.0), None);
    }

    #[test]
    fn buffered_window_bounds_clamps_to_cache_end_and_requires_6s_ahead() {
        let mut cs = stream::CacheState {
            ranges: vec![(0.0, 20.0)],
            eof_cached: false,
            idle: false,
            byte_rate: 1_000_000.0,
        };
        // 10 s ahead (near=10, cache_end=20): clamps window end to 20 instead of requiring 32 s.
        assert_eq!(buffered_window_bounds(10.0, 125.0, &cs), Some((8.0, 20.0)));
        // Exactly 6 s ahead (near=14, cache_end=20): accepted.
        assert_eq!(buffered_window_bounds(14.0, 125.0, &cs), Some((12.0, 20.0)));
        // Less than 6 s ahead (near=15, cache_end=20): None -> caller defers.
        assert_eq!(buffered_window_bounds(15.0, 125.0, &cs), None);
        // With eof_cached=true and > 1 s remaining: accepted.
        cs.eof_cached = true;
        assert_eq!(buffered_window_bounds(15.0, 20.0, &cs), Some((13.0, 20.0)));
        // When cache covers well past 60 s ahead: capped at near + 60 s.
        cs.ranges = vec![(0.0, 100.0)];
        assert_eq!(buffered_window_bounds(10.0, 125.0, &cs), Some((8.0, 70.0)));
    }

    #[test]
    fn reference_pin_never_takes_a_secondary_in_use() {
        use ReferencePinAction::*;
        // Free secondary, the reference is not the primary: pin it hidden.
        assert_eq!(reference_pin_action(Some(9), "no", 3, false, false), Pin);
        assert_eq!(reference_pin_action(None, "", 3, false, false), Pin);
        // Primary right now: cannot be both; pinned after the switch.
        assert_eq!(reference_pin_action(Some(3), "no", 3, false, false), Skip);
        // The user's own secondary (or a translation pin) stays theirs.
        assert_eq!(reference_pin_action(Some(9), "5", 3, false, false), Skip);
        assert_eq!(reference_pin_action(Some(9), "3", 3, false, false), Skip);
        assert_eq!(reference_pin_action(Some(9), "no", 3, false, true), Skip);
        // Ours and still selected: kept, its cache start unchanged.
        assert_eq!(reference_pin_action(Some(9), "3", 3, true, false), Keep);
    }

    #[test]
    fn dump_window_fallback_allowed_covers_seek_full() {
        assert!(dump_window_fallback_allowed(true, false, true, false));
        assert!(!dump_window_fallback_allowed(true, false, true, true));
        assert!(!dump_window_fallback_allowed(true, true, true, false));
        assert!(!dump_window_fallback_allowed(false, false, true, false));
        assert!(!dump_window_fallback_allowed(true, false, false, false));
    }
}

#[tokio::test]
#[ignore = "libmpv + FFmpeg"]
async fn op13_embedded_cache_clock() {
    let dir = stream::TempDir::new("sub-clock").unwrap();
    let source = dir.0.join("en.srt");
    let file = dir.0.join("clock.mkv");
    let lines: String = (1..59).step_by(2).map(|i|
        format!("{i}\n00:00:{i:02},000 --> 00:00:{:02},000\nClock {i}\n\n",i+1)).collect();
    std::fs::write(&source,lines).unwrap();
    let ff = extract::find_ffmpeg_cached().unwrap();
    let status = extract::cmd(&ff).args(["-nostdin","-v","error","-f","lavfi","-i",
        "testsrc2=size=320x180:rate=25:duration=60","-f","lavfi","-i","anullsrc=r=48000:cl=stereo:d=60",
        "-i",source.to_str().unwrap(),"-c:a","aac",
        "-c:v","libx264","-preset","ultrafast","-g","75","-c:s","srt",file.to_str().unwrap()])
        .status().await.unwrap();
    assert!(status.success());
    let m = MpvPlayer::headless_for_test(&[("cache","yes"),("demuxer-max-bytes","64MiB"),
        ("demuxer-max-back-bytes","64MiB"),("aid","1"),("demuxer-readahead-secs","60"),("secondary-sid","1"),("secondary-sub-visibility","no")]).unwrap();
    m.command(&["loadfile",file.to_str().unwrap()]).unwrap();
    let t0 = std::time::Instant::now();
    loop {
        m.wait_event(0.1);
        if m.get_property_string("demuxer-cache-state").ok().as_deref().and_then(stream::parse_cache_state)
            .is_some_and(|cs|cs.covers(0.,56.)) { break; }
        assert!(t0.elapsed()<Duration::from_secs(8),"cache timeout");
    }
    assert_eq!(m.get::<i64>("secondary-sid").ok(),Some(1));
    let mut hits = 0;
    for start in [0., 12.4, 34.5] {
        let tmp = stream::TempDir::new("sub-piece").unwrap();
        let path = stream::dump_slice(&m,&tmp.0,start,start+18.,&||true).unwrap();
        let (_tx,rx) = tokio::sync::watch::channel(false);
        let doc = extract::dump_text(&path,"srt",start,18.,0,rx).await;
        println!("start={start} count={:?}",doc.as_ref().map(|d|d.cues.len()));
        if let Some(d) = doc {
            if d.cues.iter().any(|c| c.text.contains(&format!("Clock {}",start as u64+5)) && (c.start_ms as f64 + start*1000. - (start as u64+5) as f64*1000.).abs()<45.) {
                hits+=1;
            }
        }
    }
    assert_eq!(hits,3);
    // A hidden embedded reference must also be usable as the visible
    // primary track after the viewer switches away from translation.
    m.set::<&str>("sub-visibility", "no").unwrap();
    TracksService::select_subtitle(&m, 1).unwrap();
    assert_eq!(m.get::<i64>("sid").ok(), Some(1));
    assert_ne!(m.get::<i64>("secondary-sid").ok(), Some(1));
    assert!(m.get::<bool>("sub-visibility").unwrap());
    assert!(TracksService::get_all(&m).iter().any(|t| t.track_type == "sub" && t.id == 1 && t.selected));
}
