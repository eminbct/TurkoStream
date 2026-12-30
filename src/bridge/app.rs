//! App lifecycle: spawn mpv on a background thread, marshal its events onto the
//! UI thread, and load files (CLI / drop / dialog / URL).

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use slint::ComponentHandle;

use crate::bridge::playback::{load_chapters, push_ab};
use crate::bridge::subtitle::{
    apply_sub_style, reset_for_new_file, reset_search_for_current_file,
};
use crate::error::{LogErr, MpvError};
use crate::mpv::events::{start_event_loop, EventSink, PlayerEvent};
use crate::mpv::ffi::INSTALL_STEPS;
use crate::mpv::player::MpvPlayer;
use crate::mpv::types::{MPV_FORMAT_DOUBLE, MPV_FORMAT_FLAG, MPV_FORMAT_STRING};
use crate::services::playback::PlaybackService;
use crate::services::playlist::PlaylistService;
use crate::state::{set_pending_resume, AppState, MpvState};
use crate::MainWindow;

/// Create mpv on a background thread (its `warm_up` blocks ~1-2s on cold start,
/// which must NOT freeze the UI) and start the event loop. Video output is the
/// OpenGL underlay (`video_render`), whose render context is created lazily in
/// the rendering notifier. Once mpv is up, requests a redraw (so the notifier
/// fires and builds the render context); the CLI file is then opened from
/// `video_render::install`'s `on_ready`. On Windows there is no render context to
/// wait for: `on_ready` runs here, once mpv exists and its events are flowing.
pub(crate) fn spawn_mpv(
    weak: slint::Weak<MainWindow>,
    mpv_state: Arc<MpvState>,
    app_state: Arc<AppState>,
    video_window: Option<i64>,
    on_ready: impl FnOnce() + Send + 'static,
) {
    std::thread::spawn(move || {
        let mpv = match crate::bridge::motion::new_player(video_window, &app_state) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(error = %e, "mpv init failed");
                // Stderr is where this used to end, and nobody launching from a
                // desktop menu ever sees stderr: they get a window that opens,
                // accepts a file and plays nothing. Put it where they are.
                //
                // A missing library is the one case with an answer worth
                // printing; the rest are internal enough that the error text
                // itself is the most honest thing to show.
                let detail = match &e {
                    MpvError::LibraryLoad(_) => format!("libmpv could not be loaded.\n\n{INSTALL_STEPS}"),
                    other => other.to_string(),
                };
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_mpv_error(detail.into()));
                return;
            }
        };

        let _ = mpv.observe_property("time-pos", 1, MPV_FORMAT_DOUBLE);
        let _ = mpv.observe_property("duration", 2, MPV_FORMAT_DOUBLE);
        let _ = mpv.observe_property("pause", 3, MPV_FORMAT_FLAG);
        // Title bar shows the file name, not the embedded metadata title —
        // many files have no title or set a short/unrelated one.
        let _ = mpv.observe_property("filename", 5, MPV_FORMAT_STRING);
        let _ = mpv.observe_property("eof-reached", 6, MPV_FORMAT_FLAG);
        let _ = mpv.observe_property("paused-for-cache", 7, MPV_FORMAT_FLAG);
        // Track selection and track-list readiness are independent.
        let _ = mpv.observe_property("sid", 8, MPV_FORMAT_STRING);
        // Invalidation only. Read the list lazily when SmartSkip needs it.
        mpv.observe_property("track-list", 9, crate::mpv::types::MPV_FORMAT_NONE).log_err("observe track list");
        // Vision re-plans when the picture's size, its window or the audio
        // format change (mpv reports only real value changes).
        for (i, name) in crate::mpv::events::VISION_WATCHED.iter().enumerate() {
            mpv.observe_property(name, 20 + i as u64, MPV_FORMAT_STRING).log_err("vision: observe");
        }
        for (i, name) in crate::mpv::events::MOTION_WATCHED.iter().enumerate() {
            mpv.observe_property(name, 30 + i as u64, MPV_FORMAT_STRING).log_err("motion: observe");
        }

        if let Ok((alang, slang, vol_boost, embedded_styles, sub_codepage, volume, speed)) = app_state.with(|s, _| {
            (s.preferred_audio_lang.clone(), s.preferred_subtitle_lang.clone(), s.volume_boost, s.apply_embedded_styles, s.subtitle_encoding.clone(), s.volume, s.speed)
        }) {
            if !alang.is_empty() { mpv.set::<&str>("alang", &crate::util::mpv_lang_list(&alang)).log_err("set alang"); }
            if !slang.is_empty() { mpv.set::<&str>("slang", &crate::util::mpv_lang_list(&slang)).log_err("set slang"); }
            mpv.set::<&str>("volume-max", if vol_boost { "200" } else { "100" }).log_err("set volume-max");
            mpv.set::<&str>("sub-ass-override", if embedded_styles { "no" } else { "force" }).log_err("set sub-ass-override");
            if !sub_codepage.is_empty() { mpv.set::<&str>("sub-codepage", &sub_codepage).log_err("set sub-codepage"); }
            // Apply the persisted default volume/speed to mpv so playback starts
            // at the saved level (the UI was already seeded with these values).
            PlaybackService::set_volume(&mpv, volume).log_err("set initial volume");
            PlaybackService::set_speed(&mpv, speed).log_err("set initial speed");
        }

        // Observe volume only AFTER applying the saved level, so the observer's
        // initial value is that level — not mpv's 100 default, which would
        // otherwise echo to the UI and briefly show 100 on open.
        let _ = mpv.observe_property("volume", 4, MPV_FORMAT_DOUBLE);

        if mpv_state.init(mpv).is_err() {
            return;
        }
        let Ok(mpv_arc) = mpv_state.get().map(Arc::clone) else { return };
        let sink = make_sink(weak.clone(), mpv_state.clone(), app_state.clone());
        start_event_loop(mpv_arc, app_state.clone(), sink);
        on_ready();

        // Kick one redraw so the rendering notifier fires now that mpv exists
        // and builds the render context (which is what makes mpv's vo usable —
        // see `video_render::install`'s `on_ready`).
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });

        // Claim the media file types — last, and only with a working player in
        // hand.
        //
        // The condition is the point. Registration rewrites the machine's
        // associations to whichever executable is running, and doing that at
        // startup meant any copy claimed every video on the system before
        // knowing whether it could open one. A bare
        // `TurkoStream.exe`, downloaded and run from a
        // folder with no libmpv beside it, that copy left every film pointing at
        // a program that cannot play films — worse than the error window it
        // shows for itself, because the damage outlives the process. Reaching
        // this line means mpv loaded, so this build plays video, so it may say
        // so.
        //
        // Last, because it is not free: the icon set is 19 files rewritten on
        // every launch, each one walked by the virus scanner. Nothing above
        // waits on it, so the cost lands where no one is watching — after the
        // player is up, the events are flowing and the first frame is already
        // requested.
        // Not from an agent session: a scratch build there must not take the
        // user's file types (HKCU) or write icons into the real profile.
        #[cfg(all(windows, not(debug_assertions)))]
        if std::env::var_os("CLAUDECODE").is_none() && !crate::brand::isolated_profile() {
            crate::file_assoc::ensure_registered();
        }
    });
}

/// Set the playing state.
///
/// Two readers on Unix, and they must not disagree: the play/pause icon, and
/// the render loop in `crate::video_render`, which paints at the display rate
/// while playback runs and stops when it does not. Where mpv owns its window
/// there is no such loop and only the icon cares.
/// `sync_interpolation` for an event, unless Motion will run it at the end of
/// its own apply (it is on or set to be): see `PlaybackRestart`.
fn sync_interpolation_unless_motion(mpv_state: &Arc<MpvState>) {
    if !crate::bridge::motion::wants_inputs() {
        crate::mpv::io::exec(mpv_state, crate::bridge::video::sync_interpolation);
    }
}

fn set_playing(ui: &MainWindow, playing: bool) {
    ui.set_playing(playing);
    crate::bridge::vision::on_playing(playing);
    crate::bridge::motion::on_playing(playing);
    crate::bridge::catalog::on_playing(playing);
    crate::bridge::now_playing::changed(ui);
    crate::bridge::party::changed();
    #[cfg(unix)]
    crate::video_render::set_playing(playing);
}

/// UI-thread gate for the async `FileLoaded` core-read probe: holds events
/// arriving while the probe thread waits on mpv's core lock so their original
/// relative ordering (after `FileLoaded`'s mpv-dependent setup) is preserved.
struct FileLoadedGate<T> {
    generation: u64,
    pending: Option<(u64, i64, Vec<T>)>,
}

impl<T> Default for FileLoadedGate<T> {
    fn default() -> Self {
        Self { generation: 0, pending: None }
    }
}

impl<T> FileLoadedGate<T> {
    fn begin(&mut self, entry: i64) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some((self.generation, entry, Vec::new()));
        self.generation
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    fn try_enqueue(&mut self, item: T) -> Result<(), T> {
        if let Some((_, _, ref mut queue)) = self.pending {
            queue.push(item);
            Ok(())
        } else {
            Err(item)
        }
    }

    fn take_pending(&mut self) -> Vec<T> {
        self.pending.take().map(|(_, _, q)| q).unwrap_or_default()
    }

    fn take_if_gen(&mut self, generation: u64) -> Vec<T> {
        if self.pending.as_ref().is_some_and(|(g, _, _)| *g == generation) {
            self.pending.take().map(|(_, _, q)| q).unwrap_or_default()
        } else {
            Vec::new()
        }
    }
}

thread_local! {
    static FILE_LOADED_GATE: RefCell<FileLoadedGate<(PlayerEvent, Option<i64>)>> =
        RefCell::new(FileLoadedGate::default());
}

/// Build the event sink that marshals mpv events onto the Slint UI thread.
fn make_sink(weak: slint::Weak<MainWindow>, mpv_state: Arc<MpvState>, app_state: Arc<AppState>) -> EventSink {
    Arc::new(move |ev: PlayerEvent| {
        // A file's own event (its position, title, a filter's failure) is
        // stamped with the entry playing when mpv sent it: an open made in
        // between turns it stale before it reaches any side effect.
        let stamp = crate::mpv::events::file_scoped(&ev).then(crate::mpv::events::current_entry);
        let (weak, mpv_state, app_state) = (weak.clone(), mpv_state.clone(), app_state.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            // The UI thread is also mpv's render thread: an event handler that
            // blocks on mpv stalls the picture and input alike. Measured, not
            // assumed: anything past 40 ms is logged with its event kind.
            let t_ev = std::time::Instant::now();
            let kind = event_kind(&ev);
            let _slow = SlowEventLog(t_ev, kind);
            if matches!(ev, PlayerEvent::FileLoaded { .. }) {
                if let Some(entry) = ev.entry().or(stamp).filter(|e| crate::mpv::events::stale(*e)) {
                    tracing::debug!(entry, "event of a replaced entry dropped");
                    return;
                }
                // Take the pending queue before replaying so re-entrancy cannot
                // push back into the same queue; stale filter drops old-file events.
                let queued = FILE_LOADED_GATE.with(|g| g.borrow_mut().take_pending());
                for (qev, qstamp) in queued {
                    handle_event(&ui, qev, qstamp, &mpv_state, &app_state);
                }
                handle_event(&ui, ev, stamp, &mpv_state, &app_state);
            } else {
                let queued = FILE_LOADED_GATE.with(|g| g.borrow_mut().try_enqueue((ev, stamp)));
                if let Err((ev, stamp)) = queued {
                    handle_event(&ui, ev, stamp, &mpv_state, &app_state);
                }
            }
        });
    })
}

fn event_kind(ev: &PlayerEvent) -> &'static str {
    match ev {
        PlayerEvent::TimePos(_) => "time-pos",
        PlayerEvent::Duration(_) => "duration",
        PlayerEvent::Pause(_) => "pause",
        PlayerEvent::Volume(_) => "volume",
        PlayerEvent::SubtitleSelected(_) => "subtitle-selected",
        PlayerEvent::TracksChanged => "tracks-changed",
        PlayerEvent::MediaTitle(_) => "media-title",
        PlayerEvent::FileLoaded { .. } => "file-loaded",
        PlayerEvent::PlaybackRestart { .. } => "playback-restart",
        PlayerEvent::Eof { .. } => "eof",
        PlayerEvent::EndFile { .. } => "end-file",
        PlayerEvent::VisionInputsChanged => "vision-inputs",
        PlayerEvent::VisionShaderError(_) => "vision-shader-error",
        PlayerEvent::MotionFailed(_) => "motion-failed",
        PlayerEvent::PausedForCache(_) => "paused-for-cache",
        PlayerEvent::MotionInputsChanged => "motion-inputs",
        PlayerEvent::DisplayChanged => "display",
    }
}

/// Logs, on drop, a UI-thread mpv event handler that ran longer than 40 ms.
struct SlowEventLog(std::time::Instant, &'static str);

impl Drop for SlowEventLog {
    fn drop(&mut self) {
        let ms = self.0.elapsed().as_secs_f64() * 1000.0;
        if ms > 40.0 {
            tracing::info!(ms, kind = self.1, "perf: ui event slow");
        }
    }
}

/// Handle a single mpv event on the Slint UI thread (stale check + dispatch).
fn handle_event(
    ui: &MainWindow,
    ev: PlayerEvent,
    stamp: Option<i64>,
    mpv_state: &Arc<MpvState>,
    app_state: &Arc<AppState>,
) {
    // Queued before an open that has since replaced its file: no side
    // effect at all (Fusion, resume, failover, has-file, play state).
    if let Some(entry) = ev.entry().or(stamp).filter(|e| crate::mpv::events::stale(*e)) {
        tracing::debug!(entry, "event of a replaced entry dropped");
        return;
    }
    match ev {
        PlayerEvent::TimePos(t) => {
            let sh = ui.global::<crate::Shell>();
            if crate::mpv::motion_trace::enabled() {
                let visible = ui.get_controls_visible() || !ui.get_active_panel().is_empty() || sh.get_sk_show() || sh.get_autonext_show() || sh.get_p_loading();
                crate::mpv::motion_trace::ui_state(visible, sh.get_fu_active());
            }
            crate::mpv::events::set_fast_timepos(
                ui.get_controls_visible() || sh.get_sk_show() || sh.get_autonext_show() || sh.get_p_loading(),
            );
            ui.set_current_time(t as f32);
            let entry = crate::mpv::events::current_entry();
            let accepted = crate::bridge::playback::note_time(entry, t, f64::from(ui.get_duration()));
            if accepted {
                if ui.get_playing() && sh.get_p_catalog() {
                    crate::bridge::catalog::source_progress(app_state, entry, t);
                }
                crate::bridge::smartskip::on_time(ui, mpv_state, t);
                crate::bridge::subtitle::on_time(ui, mpv_state, app_state, t);
            }
            crate::bridge::playback::on_time(ui, mpv_state, t);
            crate::bridge::party::on_time();
        }
        PlayerEvent::Duration(d) => {
            crate::bridge::playback::note_duration(crate::mpv::events::current_entry(), d);
            crate::bridge::smartskip::on_duration(d);
            ui.set_duration(d as f32);
            crate::bridge::now_playing::changed(ui);
        }
        PlayerEvent::Pause(p) => {
            let (was, now) = (ui.get_playing(), ui.get_has_file() && !p);
            set_playing(ui, now);
            // Only a real pause/resume of a loaded file flashes: load, end of
            // file and errors set the state themselves beforehand, so mpv's
            // echo of them finds `was == now`.
            if ui.get_has_file() && was != now {
                ui.set_flash_play(now);
                ui.set_flash_seq(ui.get_flash_seq().wrapping_add(1));
            }
        }
        PlayerEvent::Volume(v) => ui.set_volume(v as f32),
        PlayerEvent::SubtitleSelected(selected) => {
            let active = if selected {
                match mpv_state.get() {
                    Ok(m) => {
                        if !m.get::<bool>("sub-visibility").unwrap_or(false) {
                            m.set::<&str>("sub-visibility", "yes")
                                .log_err("ensure subtitle visibility");
                        }
                        m.get::<bool>("sub-visibility").unwrap_or(true)
                    }
                    Err(_) => true,
                }
            } else {
                false
            };
            ui.set_sub_active(active);
            crate::bridge::smartskip::tracks_changed();
        }
        PlayerEvent::TracksChanged => {
            crate::bridge::smartskip::tracks_changed();
            crate::bridge::subtitle::tracks_changed(ui, mpv_state, app_state);
        }
        PlayerEvent::MediaTitle(t) => {
            // A stream is named by the catalog, not by its url's tail.
            let t = crate::bridge::subtitle::stream_title().unwrap_or(t);
            ui.set_media_title(t.into());
            // The title changing is the film changing, which is what the
            // OpenSubtitles page has to follow — otherwise the previous
            // film's results stay on screen under the new film's name.
            // Doing it here rather than on FILE_LOADED is deliberate:
            // the new title may not have arrived by then, and this is
            // the moment it has.
            reset_search_for_current_file(ui);
        }
        PlayerEvent::FileLoaded { entry } => {
            // Run only the mpv-free UI part synchronously so the UI thread does
            // not block on mpv's core lock while vo_gpu_next/d3d11va initializes.
            ui.set_has_file(true);
            // Episodes of one show often share a url tail, so mpv's
            // file name may not change: the stream's own title does.
            if let Some(t) = crate::bridge::subtitle::stream_title() {
                ui.set_media_title(t.into());
                reset_search_for_current_file(ui);
            }
            crate::bridge::credits::reset();
            crate::bridge::now_playing::unready(ui);
            crate::bridge::thumb::on_file_loaded(ui);

            let generation = FILE_LOADED_GATE.with(|g| g.borrow_mut().begin(entry));
            let mpv_probe = mpv_state.clone();
            let weak_cont = ui.as_weak();
            let mpv_cont = mpv_state.clone();
            let app_cont = app_state.clone();
            let spawned = std::thread::Builder::new()
                .name("fileloaded-probe".into())
                .spawn(move || {
                    // After FILE_LOADED mpv's core initializes the decoder
                    // and VO; with `vo=libmpv` that work waits on the render
                    // thread, which is the UI thread. A blocking mpv call on
                    // the UI thread meanwhile stalls both until vo_libmpv's
                    // timeout. Wait here, off the UI thread (which keeps
                    // rendering), until the VO is configured or the file has
                    // no video. Bounded; each read blocks only while the core
                    // is busy, so this is not a free-running poll.
                    // A core that keeps answering is waiting for the network,
                    // not starting the output: the file's own setup (audio
                    // track, subtitles, Motion) then goes on beside that wait
                    // instead of after it.
                    let t_wait = std::time::Instant::now();
                    let mut ready = false;
                    if let Ok(m) = mpv_probe.get() {
                        while t_wait.elapsed() < CORE_WAIT {
                            if crate::mpv::events::stale(entry)
                                || m.get::<bool>("vo-configured").unwrap_or(false)
                                || m.get_property_string("current-tracks/video/id").is_err()
                            {
                                ready = true;
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                    tracing::info!(
                        ms = t_wait.elapsed().as_micros() as f64 / 1000.0,
                        entry,
                        ready,
                        "perf: fileloaded core wait"
                    );
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak_cont.upgrade() else { return };
                        finish_file_loaded(&ui, generation, entry, &mpv_cont, &app_cont);
                    });
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "fileloaded-probe thread spawn failed; running inline");
                finish_file_loaded(ui, generation, entry, mpv_state, app_state);
            }
        }
        PlayerEvent::PlaybackRestart { entry } => {
            crate::mpv::io::exec(mpv_state, move |m| {
                if !crate::mpv::events::stale(entry) {
                    crate::bridge::playback::on_restart(m, entry);
                }
            });
            crate::bridge::catalog::on_playback_restart(ui, mpv_state, Some(entry));
            // Motion's apply is two hops (read on `mpv-io`, plan on UI, write on
            // `mpv-io`): a `sync_interpolation` queued here ran between them and
            // judged the old target rate, flipping interpolation twice. While
            // Motion is wanted its apply chain is the only caller.
            crate::bridge::motion::on_playback_restart();
            sync_interpolation_unless_motion(mpv_state);
            crate::bridge::vision::on_playback_restart();
            crate::bridge::now_playing::on_restart(ui, mpv_state, entry);
        }
        PlayerEvent::VisionInputsChanged => {
            crate::bridge::vision::on_inputs_changed();
            sync_interpolation_unless_motion(mpv_state);
        }
        PlayerEvent::VisionShaderError(text) => crate::bridge::vision::on_shader_error(&text),
        PlayerEvent::MotionFailed(text) => crate::bridge::motion::on_filter_error(&text),
        PlayerEvent::PausedForCache(paused) => {
            crate::bridge::motion::on_paused_for_cache(paused);
            crate::bridge::vision::on_paused_for_cache(paused);
            crate::bridge::smartskip::on_paused_for_cache(paused);
            crate::bridge::catalog::on_cache_stall(ui, mpv_state, app_state, paused);
            if !paused { crate::bridge::now_playing::changed(ui); }
            crate::bridge::party::changed();
        }
        PlayerEvent::DisplayChanged => crate::bridge::video::settle_display(mpv_state),
        PlayerEvent::MotionInputsChanged => {
            crate::bridge::motion::on_metadata_changed();
            sync_interpolation_unless_motion(mpv_state);
        }
        PlayerEvent::Eof { entry } => {
            crate::bridge::fusion::on_end(ui, mpv_state, false);
            let fault = crate::mpv::events::last_fault(entry).map(|(f, _)| f);
            tracing::info!(entry, ?fault, "player: eof-reached");
            set_playing(ui, false);
            crate::bridge::catalog::on_eof(ui, mpv_state, app_state, entry);
        }
        PlayerEvent::EndFile { failed, entry } => {
            crate::bridge::fusion::on_end(ui, mpv_state, true);
            crate::bridge::smartskip::on_end_file(ui);
            crate::bridge::subtitle::on_end_file(ui);
            crate::bridge::motion::on_end_file();
            crate::bridge::vision::on_end_file();
            crate::bridge::now_playing::unready(ui);
            set_playing(ui, false);
            crate::bridge::catalog::on_end_file(ui, mpv_state, app_state, failed, entry);
        }
    }
}

/// How long a loaded file's setup waits for the video output to start.
const CORE_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// Continuation of `PlayerEvent::FileLoaded` once `fileloaded-probe` confirms
/// the mpv core lock is free. Replays events queued while waiting.
fn finish_file_loaded(
    ui: &MainWindow,
    generation: u64,
    entry: i64,
    mpv_state: &Arc<MpvState>,
    app_state: &Arc<AppState>,
) {
    let superseded = FILE_LOADED_GATE.with(|g| !g.borrow().is_current(generation));
    if superseded || crate::mpv::events::stale(entry) {
        let queued = FILE_LOADED_GATE.with(|g| g.borrow_mut().take_if_gen(generation));
        for (ev, stamp) in queued {
            handle_event(ui, ev, stamp, mpv_state, app_state);
        }
        return;
    }

    let t_loaded = std::time::Instant::now();
    let mut laps: Vec<(&str, u128)> = Vec::new();
    let mut lap = |n: &'static str| laps.push((n, t_loaded.elapsed().as_micros()));
    if let Ok(m) = mpv_state.get() {
        crate::bridge::playback::on_file_loaded(ui, m);
    }
    lap("playback");
    crate::bridge::smartskip::on_file_loaded(ui, mpv_state);
    lap("smartskip");
    crate::bridge::fusion::on_file_loaded(ui, mpv_state);
    lap("fusion");
    crate::bridge::catalog::on_file_loaded(mpv_state, app_state, ui, entry);
    lap("catalog");
    reset_for_new_file();
    if let Ok(m) = mpv_state.get() { crate::bridge::subtitle::dual::reset(m); }
    lap("sub_reset");
    // A lobby starts together, once everyone has a picture.
    let auto_play = app_state.with(|s, _| s.auto_play).unwrap_or(true) && !crate::bridge::party::hold(ui);
    crate::bridge::video::sync_profile(ui, mpv_state);
    lap("video");
    // Motion first: it clears the previous file's `active`
    // flag that Vision's Smart start tier reads.
    crate::bridge::motion::on_file_loaded();
    lap("motion");
    crate::bridge::vision::reset_for_file();
    if let Ok(mpv) = mpv_state.get() {
        load_chapters(ui, mpv);
        lap("chapters");
        apply_sub_style(mpv, app_state);
        lap("sub_style");
        crate::bridge::tracks::apply_lang_prefs(mpv_state, app_state);
        crate::bridge::subtitle::dual::sync(mpv, app_state);
        lap("lang");
        // Honour the "Auto Play" preference. Set it explicitly
        // either way: mpv keeps the previous file's `pause` state
        // across `loadfile`, so without an explicit play a new
        // file opened while paused would stay paused.
        if auto_play {
            PlaybackService::play(mpv).log_err("auto-play");
        } else {
            PlaybackService::pause(mpv).log_err("pause on load");
        }
    }
    tracing::info!(ms = t_loaded.elapsed().as_micros() as f64 / 1000.0, laps = ?laps, "perf: file-loaded handler before play");
    // Sync the play/pause icon now: the mpv "pause" event can arrive
    // before has-file is set, which would otherwise leave the icon
    // stuck on "play" until the next manual pause/resume.
    set_playing(ui, auto_play);
    push_ab(ui);
    // Turkish subtitle discovery / sync / translation: event-driven,
    // off-thread, superseded by the next file (bridge::subtitle).
    crate::bridge::subtitle::coordinate_for_file(ui, mpv_state, app_state);

    let queued = FILE_LOADED_GATE.with(|g| g.borrow_mut().take_if_gen(generation));
    for (ev, stamp) in queued {
        handle_event(ui, ev, stamp, mpv_state, app_state);
    }
    // Motion has already cleared the previous file's `active` flag Smart reads.
    // Vision runs async via `mpv-io` and logs `perf: file-loaded vision` on completion.
    crate::bridge::vision::apply_for_file_loaded();
}

/// Open a file or URL: save the current file's position, queue a resume for the
/// new one, then load it (with sibling playlist for local files).
pub(crate) fn open_file(path: &str, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    if let Err(e) = open_media(path, None, mpv_state, app_state) {
        // Its resume must not go to whatever opens next.
        crate::state::take_pending_resume();
        tracing::warn!(error = %e, "open file");
    }
}

/// A resolved stream from the plugin engine: URL plus the HTTP headers and
/// subtitle files the plugin asked for, handed to mpv as-is.
pub(crate) struct StreamSpec {
    pub url: String,
    pub title: String,
    /// `Name: value` lines.
    pub headers: Vec<String>,
    pub referer: Option<String>,
    pub subtitles: Vec<String>,
    /// What the subtitle search should know about it (query, episode, release).
    pub sub: crate::bridge::subtitle::SubHint,
    /// The provider's separate audio tracks, each with only its own headers
    /// (Operation 05; empty from engines without the compat hook).
    pub audio: Vec<crate::services::fusion::HttpCtx>,
}

/// Whether a stream's HTTP context can go out exactly as given: every header
/// a `Name: value` line, no line break or NUL anywhere (mpv would split it or
/// send another request than the one checked).
pub(crate) fn http_ctx_ok(headers: &[String], referer: Option<&str>) -> Result<(), String> {
    let clean = |v: &str| !v.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0));
    for h in headers {
        let name = h.split_once(':').map(|(k, _)| k.trim()).filter(|k| !k.is_empty());
        if name.is_none() || !clean(h) {
            return Err(format!("başlık uygulanamadı: {}", name.unwrap_or("?")));
        }
    }
    if referer.is_some_and(|r| !clean(r)) {
        return Err("referrer uygulanamadı".into());
    }
    Ok(())
}

/// mpv keeps options across `loadfile`, so stream-specific ones are always reset
/// first (a plugin's headers must never leak into the next, unrelated file).
/// `Err`: the stream's HTTP context could not be set in full; the caller must
/// not load the file (it would go out with a partial or empty context).
fn apply_stream_opts(mpv: &MpvPlayer, spec: Option<&StreamSpec>) -> Result<(), String> {
    if let Some(s) = spec {
        http_ctx_ok(&s.headers, s.referer.as_deref())?;
    }
    crate::services::fusion::loopback::boost::opening(spec.map(|s| crate::services::fusion::HttpCtx::from_lines(&s.url, &s.headers, s.referer.as_deref())));
    // Audio Fusion belongs to one file: its delay and context go first.
    crate::bridge::fusion::on_stream_opts(mpv, spec);
    let fail = |what: &str, e: crate::error::MpvError| format!("{what}: {}", crate::bridge::health::redact(&e.to_string()));
    mpv.command(&["change-list", "http-header-fields", "clr", ""]).map_err(|e| fail("clear headers", e))?;
    mpv.command(&["change-list", "sub-files", "clr", ""]).log_err("clear sub-files");
    // The stream before this one may have widened either buffer.
    let _ = mpv.set::<&str>("demuxer-max-bytes", &crate::bridge::playback::FORWARD_BUFFER.to_string());
    let _ = mpv.set::<&str>("demuxer-max-back-bytes", crate::bridge::playback::BACK_BUFFER_DEFAULT);
    mpv.set::<&str>("referrer", spec.and_then(|s| s.referer.as_deref()).unwrap_or("")).map_err(|e| fail("referrer", e))?;
    // Keep the plugin's own User-Agent when supplied; otherwise reset to the
    // default browser User-Agent so a previous stream's header never leaks.
    let custom_ua = spec.and_then(|s| {
        s.headers.iter().rev().find_map(|h| {
            let (k, v) = h.split_once(':')?;
            k.trim().eq_ignore_ascii_case("user-agent").then(|| v.trim())
        })
    });
    let ua = custom_ua.filter(|v| !v.is_empty()).unwrap_or(crate::mpv::player::DEFAULT_USER_AGENT);
    mpv.set::<&str>("user-agent", ua).map_err(|e| fail("user-agent", e))?;
    crate::bridge::thumb::set_stream(spec.map_or(&[][..], |s| &s.headers[..]), spec.and_then(|s| s.referer.as_deref()));
    // A stream's own title, not mpv's guess from the url's last segment (which
    // can carry a token and is what the subtitle search was seeded from).
    let _ = mpv.set::<&str>("force-media-title", spec.map_or("", |s| s.title.as_str()));
    // The stream's own HTTP context, for embedded-subtitle extraction and
    // audio sync reads (never mpv's global headers).
    crate::bridge::subtitle::set_search_hint(spec.map(|s| crate::bridge::subtitle::SubHint {
        title: s.title.clone(),
        stream_http: Some(crate::services::fusion::HttpCtx::from_lines(&s.url, &s.headers, s.referer.as_deref())),
        ..s.sub.clone()
    }));
    if let Some(s) = spec {
        for h in &s.headers {
            // Applied via mpv's `user-agent` option above to avoid duplicate
            // or conflicting User-Agent headers.
            if h.split_once(':').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("user-agent")) {
                continue;
            }
            mpv.command(&["change-list", "http-header-fields", "append", h]).map_err(|e| fail("append header", e))?;
        }
        for u in &s.subtitles {
            mpv.command(&["change-list", "sub-files", "append", u]).log_err("append sub");
        }
    }
    Ok(())
}

/// The lowest playlist entry id after an open that replaced the playlist
/// (a local file brings its folder's siblings).
fn first_entry_id(mpv: &MpvPlayer) -> Option<i64> {
    let n = mpv.get::<i64>("playlist-count").ok()?;
    (0..n).filter_map(|i| mpv.get::<i64>(&format!("playlist/{i}/id")).ok()).min()
}

/// Opens a catalog stream; the playlist entry mpv made for it, if known.
/// `Err`: nothing was loaded (its HTTP context could not be set in full, or
/// mpv refused the command); the player was stopped, never left playing the
/// previous file under a half-changed context.
pub(crate) fn open_stream(spec: &StreamSpec, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) -> Result<Option<i64>, String> {
    open_media(&spec.url, Some(spec), mpv_state, app_state)
}

/// The entry mpv is set to play now. Right after `loadfile … replace` that
/// is the new file's: mpv makes it current inside the command.
fn current_entry_id(mpv: &MpvPlayer) -> Option<i64> {
    let pos = mpv.get::<i64>("playlist-current-pos").ok().filter(|p| *p >= 0)?;
    mpv.get::<i64>(&format!("playlist/{pos}/id")).ok()
}

fn open_media(path: &str, stream: Option<&StreamSpec>, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) -> Result<Option<i64>, String> {
    let is_url = path.starts_with("http://") || path.starts_with("https://");
    if !is_url && !Path::new(path).exists() {
        return Err("dosya yok".into());
    }
    let mpv = mpv_state.get().map_err(|e| e.to_string())?;
    reset_for_new_file();
    crate::bridge::catalog::cancel_subs();
    crate::bridge::tracks::reset_user_picks();
    crate::bridge::subtitle::dual::reset(mpv);
    // libmpv keeps sub-delay across loads. A previous release's manual
    // correction would also disable automatic alignment on the next file.
    crate::services::tracks::TracksService::set_subtitle_delay(mpv, 0.).log_err("reset file subtitle delay");

    let _ = app_state.with(|settings, current_file| {
        if let Some(prev) = current_file.clone() {
            let pos = mpv.get::<f64>("time-pos").unwrap_or(0.0);
            let title = mpv.get_property_string("media-title").unwrap_or_default();
            settings.touch_recent(&prev, &title, pos);
        }
    });

    // A catalog stream resumes from the catalog's own history (already queued).
    let resume = if stream.is_some() { None } else { app_state.with(|s, _| if s.remember_position { s.get_saved_position(path) } else { None }).ok().flatten() };
    if let Some(pos) = resume {
        set_pending_resume(pos);
    }

    // The open's generation exists before any command: from here no event
    // of the file being replaced reaches anything (`events::stale`), however
    // late it was queued.
    let held: Vec<i64> = (0..mpv.get::<i64>("playlist-count").unwrap_or(0)).filter_map(|i| mpv.get::<i64>(&format!("playlist/{i}/id")).ok()).collect();
    crate::mpv::events::begin_open(held);
    let loaded = apply_stream_opts(mpv, stream).and_then(|()| {
        mpv.set::<&str>("sid", "auto").log_err("reset subtitle selection");
        if is_url {
            // Provider urls may carry raw spaces; mpv's HTTP layer rejects them.
            let url = crate::services::stream_caps::normalize_url(path);
            // Per-file only (mpv restores it when the file ends): a link that
            // refused open-ended requests but serves bounded ranges. Every
            // other link opens exactly as before.
            match crate::services::stream_caps::file_options(path) {
                Some(o) => mpv.command(&["loadfile", &url, "replace", "-1", &o]),
                None => mpv.command(&["loadfile", &url, "replace"]),
            }
            .map_err(|e| format!("loadfile: {e}"))
        } else if stream.is_some() {
            // A downloaded episode: the catalog knows the next one, not the folder.
            mpv.command(&["loadfile", path, "replace"]).map_err(|e| format!("loadfile: {e}"))
        } else {
            PlaylistService::open_with_siblings(mpv, path).map_err(|e| format!("open file: {e}"))
        }
    });
    if let Err(e) = loaded {
        // The previous file's events are already stale: it must not go on
        // under a context that was half replaced.
        mpv.command(&["stop"]).log_err("stop after refused open");
        tracing::warn!(error = %crate::bridge::health::redact(&e), "open refused before load");
        return Err(e);
    }
    // Events of the file this replaced must not take its resume or stand
    // for its open (`catalog::OPEN_ENTRY`), nor reach anything at all
    // (`events::stale`). Before `current_file` changes below: an END_FILE of
    // the old file must not save its position under the new name.
    let entry = current_entry_id(mpv);
    if let Some(first) = first_entry_id(mpv) {
        crate::mpv::events::supersede_below(first);
    }
    crate::state::bind_pending_resume(entry);

    let title = stream.map_or_else(|| Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(), |s| s.title.clone());
    let _ = app_state.with(|settings, current_file| {
        // A provider's stream url (often carrying a token) is kept out of the
        // config: the catalog records what was watched in its own history.
        if stream.is_some() {
            *current_file = None;
            return;
        }
        *current_file = Some(path.to_string());
        settings.touch_recent(path, &title, 0.0);
        settings.save().log_err("save recent file");
    });
    Ok(entry)
}

/// Open the system file dialog OFF the UI thread. A blocking dialog on the
/// event-loop thread stalls the render loop — the video image freezes (audio
/// keeps going) and folder navigation fights mpv for the CPU. Running it on a
/// blocking task keeps playback smooth; the chosen file is loaded back on the
/// UI thread.
pub(crate) fn open_via_dialog(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    let (weak, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
    crate::bridge::pick_async(
        || crate::bridge::dialog()
            .add_filter("Video", &["mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "mpg", "mpeg", "m4v", "3gp", "ts", "vob"])
            .add_filter("Audio", &["mp3", "flac", "wav", "ogg", "m4a", "aac", "opus", "wma"])
            .add_filter("All", &["*"])
            .pick_file(),
        move |p: std::path::PathBuf| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_has_file(true);
            open_file(&p.to_string_lossy(), &mpv, &app);
        },
    );
}

pub(crate) fn wire(ui: &MainWindow, mpv_state: &Arc<MpvState>, app_state: &Arc<AppState>) {
    ui.on_open_file({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move || { if let Some(ui) = ui_w.upgrade() { open_via_dialog(&ui, &mpv, &app); } }
    });
    ui.on_open_url({
        let ui_w = ui.as_weak();
        move || { if let Some(ui) = ui_w.upgrade() { ui.set_url_show(true); } }
    });
    ui.on_submit_url({
        let (ui_w, mpv, app) = (ui.as_weak(), mpv_state.clone(), app_state.clone());
        move |url| {
            let u = url.trim().to_string();
            if let Some(ui) = ui_w.upgrade() { ui.set_url_show(false); }
            if !u.is_empty() {
                if let Some(ui) = ui_w.upgrade() { ui.set_has_file(true); }
                open_file(&u, &mpv, &app);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::FileLoadedGate;

    #[test]
    fn gate_queues_fifo_and_releases_on_matching_gen() {
        let mut gate = FileLoadedGate::default();
        assert_eq!(gate.try_enqueue("direct"), Err("direct"));

        let g1 = gate.begin(10);
        assert!(gate.is_current(g1));
        assert_eq!(gate.try_enqueue("restart"), Ok(()));
        assert_eq!(gate.try_enqueue("time"), Ok(()));

        assert_eq!(gate.take_if_gen(g1), vec!["restart", "time"]);
        assert_eq!(gate.try_enqueue("after"), Err("after"));
    }

    #[test]
    fn gate_superseded_gen_is_noop_and_preserves_new_queue() {
        let mut gate = FileLoadedGate::default();
        let g1 = gate.begin(10);
        assert_eq!(gate.try_enqueue("old_ev"), Ok(()));

        // New FileLoaded drains old queue first, then bumps generation.
        assert_eq!(gate.take_pending(), vec!["old_ev"]);
        let g2 = gate.begin(11);
        assert_ne!(g1, g2);
        assert!(!gate.is_current(g1));
        assert!(gate.is_current(g2));
        assert_eq!(gate.try_enqueue("new_ev"), Ok(()));

        // Late continuation from g1 must not touch g2's queue.
        assert!(gate.take_if_gen(g1).is_empty());
        assert_eq!(gate.take_if_gen(g2), vec!["new_ev"]);
    }
}
