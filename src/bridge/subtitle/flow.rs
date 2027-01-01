use super::*;
use services::{
    opensubtitles as os, settings::PlayerSettings, subtitle_extract::SubDoc, tracks::TrackInfo,
};

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub blocked: Option<&'static str>,
    pub translate: bool,
    pub find: bool,
    pub sync: bool,
    pub manual: bool,
    pub translate_only: bool,
}
impl Policy {
    pub fn read(s: &PlayerSettings, picked: bool, manual: bool) -> Self {
        let smart = &s.smart_sub;
        let blocked = if manual {
            None
        } else if picked {
            Some("Elle yapılan seçim korunuyor.")
        } else if wants_tr(s) {
            None
        } else if s.remember_selections && s.remembered_sub_lang == "off" {
            Some("Altyazılar kapalı olarak hatırlanıyor.")
        } else {
            Some("Başka bir altyazı dili tercih edilmiş.")
        };
        let allowed = blocked.is_none();
        Self {
            blocked,
            manual,
            translate_only: false,
            translate: allowed && !manual && smart.auto_translate_embedded,
            find: manual || (allowed && smart.auto_find_tr),
            sync: manual || smart.auto_sync,
        }
    }

    pub fn translate_only(s: &PlayerSettings) -> Self {
        Self {
            blocked: None,
            translate: true,
            find: s.smart_sub.auto_find_tr,
            sync: s.smart_sub.auto_sync,
            manual: true,
            translate_only: true,
        }
    }
}

pub(super) struct Window {
    pub doc: SubDoc,
    pub cached: bool,
    pub until: f64,
}

pub(super) enum Target {
    Native(i64),
    Translation(PathBuf),
    Online(PathBuf),
    Replace(PathBuf, PathBuf),
}

/// What the background search for a human Turkish subtitle has now.
pub(super) enum Human {
    /// A downloaded file; its timing is not checked yet.
    Ready(PathBuf),
    /// Still searching.
    Pending,
    /// Nothing more will come.
    Done,
}

pub(super) trait Io {
    fn current(&self) -> bool;
    fn note(&self, note: &'static str);
    async fn show(&mut self, target: Target) -> bool;
    async fn window(&mut self, track: &TrackInfo) -> Option<Window>;
    /// The playing position now (it may have moved during a long check).
    fn near(&self) -> Option<f64> { None }
    fn whole_file(&self) -> bool { false }
    fn progress(&self, _done: usize, _total: usize) {}
    fn verified_source(&mut self, _track: &TrackInfo) -> bool { false }
    fn source_verified(&mut self, _track: &TrackInfo, _aligned: Option<&std::path::Path>) {}
    fn read_deferred(&self) -> bool;
    async fn wait_for_read(&mut self) -> Option<f64>;
    /// Before a sync that could not read is tried again.
    async fn wait_for_sync(&mut self) -> Option<f64> {
        self.wait_for_read().await
    }
    async fn translate(&mut self, doc: &mut SubDoc, group: &[usize], lang: &str) -> bool;
    fn publish(&mut self, doc: &SubDoc, complete: bool) -> Option<PathBuf>;
    fn resume_at(&self, time: f64);
    fn preloaded(&self) -> Option<PathBuf>;
    async fn search(&mut self, fit: &Fit) -> Result<Vec<SubResult>, &'static str>;
    async fn download(&mut self, r: &SubResult, fit: &Fit) -> Result<PathBuf, &'static str>;
    fn valid(&self, file: &std::path::Path) -> bool;
    async fn sync(&mut self, path: &std::path::Path) -> Option<AutoSync>;
    /// `sync` against a subtitle already proven in time, nothing else: no
    /// read, so it is cheap to ask for every candidate that failed on audio.
    async fn sync_known(&mut self, _path: &std::path::Path) -> Option<AutoSync> {
        None
    }
    /// The answer an earlier run on this video gave for `path`.
    fn judged(&self, _path: &std::path::Path) -> Option<&'static str> {
        None
    }
    /// Read the external track at `original` from its aligned copy instead.
    fn aligned_source(&mut self, original: &str, aligned: PathBuf);
    /// Download a remote external text subtitle URL to a local file for sync/translation.
    async fn materialize_external(&mut self, _track: &TrackInfo) -> Option<PathBuf> {
        None
    }
    /// Whether reading `track` requires fetching from a remote server.
    fn is_remote_source(&self, track: &TrackInfo) -> bool {
        track.external && track.external_filename.contains("://")
    }
    /// Whether this source already has published translated cues in the current session.
    fn continuing(&self, _t: &TrackInfo) -> bool {
        false
    }
    /// A non-Turkish subtitle found online, aligned and added as a track, to
    /// translate when the file has no readable text track of its own.
    async fn online_source(&mut self, _fit: &Fit) -> Option<TrackInfo> {
        None
    }
    /// Starts looking for human Turkish subtitles behind the translation.
    /// `false`: this adapter has no such search, and nothing races.
    fn start_human(&mut self, _fit: &Fit) -> bool {
        false
    }
    /// The next file of that search, waited for at most `wait`.
    async fn human_ready(&mut self, _wait: Duration) -> Human {
        Human::Done
    }
    /// `sync` for a file of that search. With a `limit`, `None` means it did
    /// not end in time and is asked again later; an adapter that cannot stop
    /// its check cleanly leaves every limited one for later, as here.
    async fn sync_human(&mut self, path: &std::path::Path, limit: Option<Duration>) -> Option<AutoSync> {
        if limit.is_some() { None } else { self.sync(path).await }
    }
    /// Before a downloaded track replaces the primary subtitle: keep the
    /// file's best embedded text track cached as the sync reference.
    fn prepare_reference(&mut self, _tracks: &[TrackInfo]) {}
    /// Current live track list (used when another external Turkish track
    /// finishes downloading while the first one is being checked).
    async fn latest_tracks(&mut self) -> Vec<TrackInfo> {
        Vec::new()
    }
    /// Whether a local external subtitle's duration span plausibly matches the
    /// video (`>= 65%` and `<= 125%` for feature-length videos).
    fn span_ok(&self, _path: &std::path::Path, _duration_s: f64) -> bool {
        true
    }
}

/// End of the title of a track `online_source` added, after its language.
pub(super) const ONLINE_TITLE: &str = " · OpenSubtitles";
pub(super) const NO_TEXT_SOURCE: &str = "Çevrilebilir gömülü metin altyazı bulunamadı.";
const REMOTE_READ_FAILED: &str = "Gömülü altyazı bu sunucudan okunamadı.";
const LOCAL_READ_FAILED: &str = "Altyazı metni bu konumda okunamadı.";
const SOURCE_UNVERIFIED: &str = "Çeviri kaynağının eşitlemesi doğrulanamadı.";
const NO_BUFFER: &str = "Çeviri için yeterli oynatma tamponu oluşmadı.";

/// An explicit translation that could not read the file's own text goes on
/// with a subtitle found online.
fn online_retry(reason: &str, source: Option<&TrackInfo>) -> bool {
    source.is_none_or(|t| !t.external)
        && [NO_TEXT_SOURCE, REMOTE_READ_FAILED, LOCAL_READ_FAILED, NO_BUFFER].contains(&reason)
}

pub(super) const NEXT_WINDOW_FAILED: &str = "Sonraki altyazı aralığı okunamadı.";
const WINDOW_READ_TIMEOUT: Duration = Duration::from_secs(25);

/// How long embedded-subtitle translation waits for buffer / Fusion when
/// OpenSubtitles fallback is enabled vs disabled.
pub(super) const TRANSLATE_WAIT_WITH_FIND: Duration = Duration::from_secs(20);
pub(super) const TRANSLATE_WAIT_NO_FIND: Duration = Duration::from_secs(120);

pub(super) fn translate_wait_limit(find: bool) -> Duration {
    if find {
        TRANSLATE_WAIT_WITH_FIND
    } else {
        TRANSLATE_WAIT_NO_FIND
    }
}

/// How long people's words may hold back the first machine translated line.
const HUMAN_WINDOW: Duration = Duration::from_millis(800);
/// One look at a file that came while lines are still being translated.
const HUMAN_GLANCE: Duration = Duration::from_secs(3);
/// Translated lines on screen and ahead before that look.
const HUMAN_GLANCE_AFTER: usize = 24;
/// How long a finished translation still waits for the search to end.
const HUMAN_LATE: Duration = Duration::from_secs(60);

/// People's Turkish against the machine's. Only a file proven in time wins,
/// and it is shown once; until then the translation goes on undisturbed. The
/// default is a race that never started.
#[derive(Default)]
struct Race {
    tracks: Vec<TrackInfo>,
    /// The search may still give a file.
    open: bool,
    /// Downloaded, its check did not end yet.
    waiting: Option<PathBuf>,
    seen: os::SeenContent,
    /// Their timing was not proven.
    rejected: Vec<PathBuf>,
    /// The sync reference is being cached.
    referenced: bool,
    glanced: bool,
}

impl Race {
    fn start(io: &mut impl Io, tracks: &[TrackInfo], fit: &Fit) -> Self {
        if no_episode(fit) || !io.start_human(fit) {
            return Self::default();
        }
        let mut race = Self { tracks: tracks.to_vec(), open: true, waiting: io.preloaded(), ..Self::default() };
        if let Some(path) = &race.waiting {
            race.seen.is_new(path);
        }
        race
    }

    const fn over(&self) -> bool {
        !self.open && self.waiting.is_none()
    }

    /// The next file worth a check, waited for until `deadline`.
    async fn next(&mut self, io: &mut impl Io, deadline: tokio::time::Instant) -> Option<PathBuf> {
        loop {
            let again = self.waiting.is_some();
            let path = match self.waiting.take() {
                Some(path) => path,
                None if !self.open => return None,
                None => match io.human_ready(deadline.saturating_duration_since(tokio::time::Instant::now())).await {
                    Human::Ready(path) => path,
                    Human::Pending => return None,
                    Human::Done => {
                        self.open = false;
                        return None;
                    }
                },
            };
            if self.rejected.contains(&path) || !io.valid(&path) {
                continue;
            }
            // Asked again after an unfinished check, it is no copy of itself.
            if !again && !self.seen.is_new(&path) {
                continue;
            }
            if io.judged(&path).is_some() {
                self.rejected.push(path);
                continue;
            }
            return Some(path);
        }
    }

    /// Checks the files that come within `wait`. True: one of them is shown
    /// and the translation is over. `limited`: each check ends with `wait` too.
    async fn check(&mut self, io: &mut impl Io, wait: Duration, limited: bool) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        while !self.over() && io.current() {
            let Some(path) = self.next(io, deadline).await else { return false };
            if !io.current() {
                return false;
            }
            if !std::mem::replace(&mut self.referenced, true) {
                io.prepare_reference(&self.tracks);
            }
            let limit = limited.then(|| deadline.saturating_duration_since(tokio::time::Instant::now()));
            let ready = match io.sync_human(&path, limit).await {
                Some(AutoSync::Synced(out)) => out,
                Some(AutoSync::InSync) => path.clone(),
                Some(AutoSync::Unverified(note)) if !transient(note) => {
                    self.rejected.push(path);
                    continue;
                }
                // Not read to the end: nothing is known about it yet.
                Some(AutoSync::Unverified(_)) | None => {
                    self.waiting = Some(path);
                    return false;
                }
            };
            if io.current() && io.show(Target::Online(ready)).await {
                io.note("Eşitlenmiş Türkçe iz seçildi.");
                // No next window to translate.
                io.resume_at(f64::INFINITY);
                return true;
            }
        }
        false
    }

    /// After a window is translated and the next one is scheduled. `near`:
    /// where the window began.
    async fn late(&mut self, io: &mut impl Io, near: f64, until: f64) {
        if !self.over() && self.check(io, HUMAN_LATE, false).await {
            return;
        }
        // A seek during a check keeps the session. Behind the window there is
        // no translation, so the next one starts there.
        if let Some(now) = io.near().filter(|now| until.is_finite() && now + 1. < near) {
            if io.current() {
                io.resume_at(now);
            }
        }
    }
}

/// The background search behind [`Io::start_human`], for an adapter to hold.
/// Dropping it ends the search.
pub(super) struct HumanSearch {
    files: tokio::sync::mpsc::Receiver<PathBuf>,
    task: tokio::task::AbortHandle,
}

impl HumanSearch {
    /// `hash`: of the playing file, computed in the background. Needs a tokio runtime.
    pub fn start(
        hash: impl std::future::Future<Output = Option<(String, u64)>> + Send + 'static,
        query: String,
        dir: PathBuf,
        fit: Fit,
    ) -> Self {
        let (tx, files) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(async move {
            let found = match Box::pin(os::search(hash.await, &query, "tur", &fit)).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::info!(error = %e, "subtitle: background search failed");
                    return;
                }
            };
            let Some(pick) = os::pick_auto_tr_with_alternates(&found, &fit) else { return };
            for r in std::iter::once(pick.best).chain(pick.alternates) {
                if let Ok(path) = os::download_result(r, &dir, &fit).await {
                    if tx.send(path).await.is_err() {
                        return;
                    }
                }
            }
        });
        Self { files, task: task.abort_handle() }
    }

    /// For [`Io::human_ready`].
    pub async fn ready(&mut self, wait: Duration) -> Human {
        match tokio::time::timeout(wait, self.files.recv()).await {
            Ok(Some(path)) => Human::Ready(path),
            Ok(None) => Human::Done,
            Err(_) => Human::Pending,
        }
    }
}

impl Drop for HumanSearch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// An episode is wanted but it is not known which, or the file holds two.
fn no_episode(fit: &Fit) -> bool {
    fit.series && (fit.episode == 0 || fit.season == 0 || os::double_ep_covers(&fit.release, fit.episode))
}

async fn translate(
    io: &mut impl Io,
    t: &TrackInfo,
    mut near: f64,
    find: bool,
    explicit_translate: bool,
    race: &mut Race,
) -> Result<(), &'static str> {
    near = io.near().unwrap_or(near);
    io.note("Türkçe çeviri hazırlanıyor…");
    // A closed playback budget is temporary. Wait outside the extraction
    // timeout, then re-read the current position and validate the same track.
    let mut window = tokio::time::timeout(WINDOW_READ_TIMEOUT, io.window(t)).await;
    // Playback pressure and filling a newly pinned secondary track are
    // separate deferrals. Share a single wait budget across both.
    let deadline = tokio::time::Instant::now() + translate_wait_limit(find);
    for _ in 0..2 {
        if !matches!(window, Ok(None)) || !io.current() || !io.read_deferred() { break; }
        io.note("Çeviri için oynatma tamponu ve ses analizi bekleniyor…");
        near = tokio::time::timeout_at(deadline, io.wait_for_read()).await.ok().flatten()
            .filter(|_| io.current()).ok_or(NO_BUFFER)?;
        io.note("Türkçe çeviri hazırlanıyor…");
        window = tokio::time::timeout(WINDOW_READ_TIMEOUT, io.window(t)).await;
    }
    let Ok(Some(Window {
        mut doc,
        cached,
        until,
    })) = window
    else {
        return Err(if io.continuing(t) {
            NEXT_WINDOW_FAILED
        } else if explicit_translate && io.is_remote_source(t) {
            REMOTE_READ_FAILED
        } else {
            LOCAL_READ_FAILED
        });
    };
    if !io.current() {
        return Err("Çeviri iptal edildi.");
    }
    let mut ids: Vec<_> = doc
        .cues
        .iter()
        .enumerate()
        .filter(|(_, c)| c.anchor.should_translate)
        .map(|(i, _)| i)
        .collect();
    if ids.is_empty() {
        // A whole track with nothing to translate is an answer; an empty
        // window (silent or action stretch) only waits for the next one.
        if !until.is_finite() {
            return Err("Bu aralıkta çevrilebilir metin yok.");
        }
        io.resume_at(until);
        race.late(io, near, until).await;
        return Ok(());
    }
    let whole = io.whole_file();
    let now = (io.near().unwrap_or(near) * 1000.) as u64;
    ids.sort_by_key(|&i| {
        let c = &doc.cues[i];
        (c.end_ms < now, c.start_ms.saturating_sub(now), c.start_ms.abs_diff(now))
    });
    let mut done = vec![cached; doc.cues.len()];
    let mut n = if cached { ids.len() } else { 0 };
    io.progress(n, ids.len());
    loop {
        if !io.current() {
            return Err("Çeviri iptal edildi.");
        }
        if n < ids.len() {
            // First paint is a single small request. The remaining file is
            // planned as one unit so duplicates across batches share work.
            let end = if n == 0 { ids.len().min(6) }
                else if whole { ids.len() } else { ids.len().min(n + 18) };
            if !tokio::time::timeout(
                Duration::from_secs(if whole && n > 0 { 120 } else { 12 }),
                io.translate(&mut doc, &ids[n..end], &t.lang),
            )
            .await
            .unwrap_or(false)
            {
                return Err("Çeviri hizmetinden geçerli yanıt alınamadı.");
            }
            for &i in &ids[n..end] {
                done[i] = true;
            }
            n = end;
            io.progress(n, ids.len());
        }
        if !io.current() {
            return Err("Çeviri iptal edildi.");
        }
        let complete = n == ids.len();
        let mut i = 0;
        let partial;
        let ready = if complete {
            &doc
        } else {
            partial = doc.subset(|c| {
                let keep = done[i] || !c.anchor.should_translate;
                i += 1;
                keep
            });
            &partial
        };
        let Some(path) = io.publish(ready, complete && !cached) else {
            return Err("Çeviri dosyası yazılamadı.");
        };
        if !io.current() || !io.show(Target::Translation(path)).await {
            return Err("Çeviri izi etkinleştirilemedi.");
        }
        io.note("Türkçe çeviri izi seçildi.");
        if complete {
            io.resume_at(until);
            race.late(io, near, until).await;
            return Ok(());
        }
        if n >= HUMAN_GLANCE_AFTER && !race.glanced && !race.over() {
            race.glanced = true;
            if race.check(io, HUMAN_GLANCE, true).await {
                return Ok(());
            }
        }
    }
}

const UNVERIFIED: &str = SYNC_NOTE_LOW_CONF;

/// The audio could not be read now, which says nothing about the subtitle.
fn transient(note: &str) -> bool {
    [SYNC_NOTE_BUFFER, SYNC_NOTE_READ_FAILED, SYNC_NOTE_TIMEOUT].contains(&note)
}

/// How long a sync that could not read waits before its second try.
const SYNC_RETRY_WAIT: Duration = Duration::from_secs(30);

/// What [`align`] left selected.
#[derive(Debug, PartialEq)]
enum Aligned {
    /// In sync, or its synced copy is shown.
    Verified,
    /// Shown, its timing not proven (the note already given).
    Unverified(&'static str),
    /// The session moved on.
    Stopped,
}

async fn align(io: &mut impl Io, path: PathBuf, fit: &Fit, alternatives: &[SubResult]) -> Aligned {
    if !io.current() {
        return Aligned::Stopped;
    }
    io.note("Türkçe iz seçildi. Eşitleme denetleniyor…");
    let mut chosen = path.clone();
    let mut result = io.sync(&path).await;
    if matches!(result, Some(AutoSync::Unverified(note)) if transient(note)) && io.current() {
        io.note("Bağlantı yavaş: altyazı izledikçe eşitlenecek…");
        if tokio::time::timeout(SYNC_RETRY_WAIT, io.wait_for_sync()).await.ok().flatten().is_some() && io.current() {
            result = io.sync(&path).await;
        }
    }
    if matches!(result, Some(AutoSync::Unverified(_))) {
        for alt in alternatives.iter().take(2) {
            if !io.current() {
                return Aligned::Stopped;
            }
            let Ok(next) = io.download(alt, fit).await else {
                continue;
            };
            if !io.current() || !io.valid(&next) || next == path {
                continue;
            }
            let evidence = io.sync(&next).await;
            if matches!(evidence, Some(AutoSync::Synced(..) | AutoSync::InSync)) {
                result = evidence;
                chosen = next;
                break;
            }
        }
    }
    if !io.current() {
        return Aligned::Stopped;
    }
    let next = match result {
        Some(AutoSync::Synced(out)) => out,
        Some(AutoSync::InSync) if chosen != path => chosen,
        Some(AutoSync::InSync) => {
            io.note("Türkçe iz seçildi. Eşitleme doğrulandı.");
            return Aligned::Verified;
        }
        Some(AutoSync::Unverified(note)) => {
            io.note(note);
            return Aligned::Unverified(note);
        }
        None => {
            io.note(UNVERIFIED);
            return Aligned::Unverified(UNVERIFIED);
        }
    };
    if io.show(Target::Replace(path, next)).await {
        io.note("Eşitlenmiş Türkçe iz seçildi.");
        Aligned::Verified
    } else {
        io.note("Eşitlenmiş iz seçilemedi.");
        Aligned::Unverified("Eşitlenmiş iz seçilemedi.")
    }
}

/// A Turkish subtitle file whose timing check can begin.
pub(super) fn ready_tr(t: &TrackInfo) -> bool {
    is_full_tr(t) && alignable(t)
}

/// An external text subtitle on this machine: its timing can be checked.
fn alignable(t: &TrackInfo) -> bool {
    t.external && is_text_sub_codec(&t.codec) && !t.external_filename.contains("://")
}

/// Aligns a translation source that has its own timing. `Ok(false)`: it is
/// usable, but its timing was not proven.
async fn prepare_source(io: &mut impl Io, sync: bool, t: &TrackInfo) -> Result<bool, &'static str> {
    // An external source has its own timing (a sidecar or another
    // release): align it first, so the translation inherits the
    // corrected timing instead of the offset.
    if io.verified_source(t) { return Ok(true); }
    if sync && t.external && is_text_sub_codec(&t.codec) {
        let remote = t.external_filename.contains("://");
        let local = if remote {
            io.materialize_external(t).await
        } else {
            Some(PathBuf::from(&t.external_filename))
        };
        let Some(local_path) = local else { return Ok(false) };
        {
            if !io.current() {
                return Err("Çeviri iptal edildi.");
            }
            io.note("Çeviri kaynağı sesle eşitleniyor…");
            let result = io.sync(&local_path).await;
            let verified = matches!(result, Some(AutoSync::Synced(_) | AutoSync::InSync));
            if verified && io.current() {
                let aligned = match &result {
                    Some(AutoSync::Synced(out)) => Some(out.as_path()),
                    _ => None,
                };
                io.source_verified(t, aligned);
            }
            if let Some(AutoSync::Synced(out)) = result {
                io.aligned_source(&t.external_filename, out);
            } else if remote {
                io.aligned_source(&t.external_filename, local_path);
            }
            if !io.current() {
                return Err("Çeviri iptal edildi.");
            }
            return Ok(verified);
        }
    }
    Ok(true)
}

/// With another language of the film proven in time, a Turkish subtitle the
/// audio could not place is compared with it line by line: people's words
/// before a machine's.
async fn rescue(io: &mut impl Io, failed: &[PathBuf]) -> bool {
    for path in failed {
        let ready = match io.sync_known(path).await {
            Some(AutoSync::Synced(out)) => out,
            Some(AutoSync::InSync) => path.clone(),
            _ => continue,
        };
        if io.current() && io.show(Target::Online(ready)).await {
            io.note("Eşitlenmiş Türkçe iz seçildi.");
            return true;
        }
    }
    false
}

async fn translate_source(
    io: &mut impl Io,
    sync: bool,
    t: &TrackInfo,
    near: f64,
    find: bool,
    explicit_translate: bool,
) -> Result<(), &'static str> {
    prepare_source(io, sync, t).await?;
    translate(io, t, near, find, explicit_translate, &mut Race::default()).await
}

/// The production decision and commit loop. Only player, disk and network
/// operations are supplied by the adapter. Alternatives never cross sessions.
pub(super) async fn run(
    io: &mut impl Io,
    policy: Policy,
    tracks: &[TrackInfo],
    fit: &Fit,
    near: f64,
) {
    let mut kept = None;
    if let Err(note) = attempt(io, policy, tracks, fit, near, &mut kept).await {
        // Nothing better was found: the unproven Turkish track is still on.
        io.note(kept.unwrap_or(note));
    }
}

/// Turkish tracks at hand, then a translation of a source in time (people's
/// Turkish found online meanwhile takes its place, see [`Race`]), then
/// Turkish found online, then a translation of another language found online.
/// Only subtitles proven in time replace what is shown. `kept`: the note of
/// an unproven Turkish track left selected.
async fn attempt(
    io: &mut impl Io,
    policy: Policy,
    tracks: &[TrackInfo],
    fit: &Fit,
    near: f64,
    kept: &mut Option<&'static str>,
) -> Result<(), &'static str> {
    if let Some(note) = policy.blocked {
        return Err(note);
    }
    if !io.current() {
        return Ok(());
    }
    let mut failure = if !policy.translate {
        "Çeviri ve çevrimiçi arama kapalı."
    } else {
        "Uygun metin izi yok. Çevrimiçi arama kapalı."
    };
    if policy.translate_only {
        let picked = pick_selected_or_translate_source(tracks);
        let mut result = match picked {
            Some(t) => translate_source(io, policy.sync, t, near, false, true).await,
            None => Err(NO_TEXT_SOURCE),
        };
        if let Err(reason) = result {
            if online_retry(reason, picked) && io.current() {
                if let Some(t) = io.online_source(fit).await {
                    // Already aligned to the audio by `online_source`.
                    result = translate_source(io, false, &t, near, false, true).await;
                } else if picked.is_none() {
                    result = Err(no_source_note(tracks));
                }
            }
        }
        match result {
            Ok(()) => return Ok(()),
            Err(reason) if reason == NEXT_WINDOW_FAILED && policy.find => {
                io.note(reason);
                failure = reason;
            }
            Err(reason) => return Err(reason),
        }
    }
    let mut source_unreadable = pick_translate_source(tracks).is_none();
    // Turkish files whose timing the audio did not prove, and a source to
    // translate in the same state.
    let mut failed: Vec<PathBuf> = Vec::new();
    let mut unproven_source: Option<TrackInfo> = None;
    if !policy.manual {
        let mut pool: Vec<TrackInfo> = tracks.to_vec();
        let mut tried: Vec<i64> = Vec::new();
        let mut prepared = false;
        // An external track whose timing was not proven: the next external
        // Turkish text track (another release, `.srt` → `.vtt`, including one
        // that finished downloading while the first was checked) is tried;
        // with none proven, the first stays selected.
        let mut first_unverified: Option<(TrackInfo, &'static str)> = None;
        let mut last_shown = None;
        let mut refreshed = false;
        while tried.len() < 4 {
            if !io.current() {
                return Ok(());
            }
            let next = pool
                .iter()
                .filter(|t| is_full_tr(t) && !tried.contains(&t.id))
                .filter(|t| first_unverified.is_none() || (policy.sync && alignable(t)))
                .min_by_key(|t| {
                    let bad_span = alignable(t)
                        && !t.external_filename.contains("://")
                        && !io.span_ok(std::path::Path::new(&t.external_filename), fit.duration);
                    (bad_span, native_rank(t))
                })
                .cloned();
            let Some(t) = next else {
                if first_unverified.is_some() && policy.sync && !refreshed {
                    refreshed = true;
                    let fresh = io.latest_tracks().await;
                    if !fresh.is_empty() {
                        pool = fresh;
                        continue;
                    }
                }
                break;
            };
            tried.push(t.id);
            if policy.sync && alignable(&t) {
                // Judged when this run's predecessor asked (each translated
                // window is a run): not shown and measured again.
                if let Some(note) = io.judged(std::path::Path::new(&t.external_filename)) {
                    failed.push(t.external_filename.clone().into());
                    kept.get_or_insert(note);
                    continue;
                }
            }
            if policy.sync && alignable(&t) && !prepared {
                // The embedded reference stays cached while an external
                // track replaces the primary subtitle (as on the online path).
                io.prepare_reference(&pool);
                prepared = true;
            }
            if io.show(Target::Native(t.id)).await {
                last_shown = Some(t.id);
                io.note("Türkçe iz seçildi.");
                if !(policy.sync && alignable(&t)) {
                    *kept = None;
                    return Ok(());
                }
                match align(io, t.external_filename.clone().into(), fit, &[]).await {
                    Aligned::Verified | Aligned::Stopped => return Ok(()),
                    Aligned::Unverified(note) => {
                        failed.push(t.external_filename.clone().into());
                        if first_unverified.is_none() {
                            first_unverified = Some((t, note));
                        }
                        let fresh = io.latest_tracks().await;
                        if !fresh.is_empty() {
                            pool = fresh;
                        }
                    }
                }
                continue;
            }
            if first_unverified.is_none() {
                failure = "Türkçe iz etkinleştirilemedi.";
            }
        }
        if let Some((t, note)) = first_unverified {
            if io.current() && last_shown != Some(t.id) && io.show(Target::Native(t.id)).await {
                io.note(note);
            }
            *kept = Some(note);
            if transient(note) {
                return Err(note);
            }
        }
        if policy.translate {
            let embedded = pick_translate_source(tracks);
            let external = embedded.filter(|t| !t.external)
                .and_then(|_| tracks.iter().filter(|t| t.external && is_translatable_track(t)).min_by_key(|t| source_rank(t)));
            // Without the check of its timing no file could win.
            let mut race = if embedded.is_some() && policy.find && policy.sync && io.current() {
                Race::start(io, tracks, fit)
            } else {
                Race::default()
            };
            // The lines of an earlier window are on screen: the next ones wait for nothing.
            if !race.over() && !embedded.is_some_and(|t| io.continuing(t)) && race.check(io, HUMAN_WINDOW, true).await {
                return Ok(());
            }
            failed.extend(race.rejected.iter().cloned());
            for t in embedded.into_iter().chain(external) {
                if !io.current() {
                    return Ok(());
                }
                if !prepare_source(io, policy.sync, t).await? {
                    source_unreadable = true;
                    failure = SOURCE_UNVERIFIED;
                    unproven_source.get_or_insert_with(|| t.clone());
                    continue;
                }
                if t.external && rescue(io, &failed).await {
                    return Ok(());
                }
                match translate(io, t, near, policy.find, false, &mut race).await {
                    Ok(()) => return Ok(()),
                    Err(reason) => {
                        source_unreadable = [LOCAL_READ_FAILED, REMOTE_READ_FAILED, NO_BUFFER, NEXT_WINDOW_FAILED].contains(&reason);
                        if reason == NEXT_WINDOW_FAILED {
                            io.note(NEXT_WINDOW_FAILED);
                        }
                        failure = reason;
                        // A translation service that fails is not asked again.
                        if !source_unreadable {
                            break;
                        }
                    }
                }
            }
            // Already measured: the search below does not repeat them.
            for path in race.rejected {
                if !failed.contains(&path) { failed.push(path); }
            }
        }
    }
    if !io.current() {
        return Ok(());
    }
    if policy.find {
        match online(io, policy, tracks, fit, near, source_unreadable, failure, &mut failed).await {
            Ok(()) => return Ok(()),
            Err(reason) => failure = reason,
        }
    }
    // Last: its timing is not proven, but there is no Turkish text at all.
    if let Some(t) = unproven_source.filter(|_| kept.is_none() && io.current()) {
        return translate(io, &t, near, false, false, &mut Race::default()).await;
    }
    Err(failure)
}

#[allow(clippy::too_many_arguments)]
async fn online(
    io: &mut impl Io,
    policy: Policy,
    tracks: &[TrackInfo],
    fit: &Fit,
    near: f64,
    source_unreadable: bool,
    mut failure: &'static str,
    failed: &mut Vec<PathBuf>,
) -> Result<(), &'static str> {
    if no_episode(fit) {
        return Err(os::MISSING_EP);
    }
    io.note("OpenSubtitles üzerinden Türkçe altyazı aranıyor…");
    if policy.sync {
        // Pinned now, its cache fills while the search and download run.
        io.prepare_reference(tracks);
    }
    let verify_first = policy.sync && !policy.manual;
    // The same subtitle under another name has the same timing.
    let mut seen = os::SeenContent::default();
    for p in failed.iter() {
        seen.is_new(p);
    }
    if let Some(p) = io.preloaded() {
        seen.is_new(&p);
        if verify_first && io.valid(&p) && io.current() {
            io.note("Önceden indirilen Türkçe iz eşitleniyor…");
            let ready = match io.sync(&p).await {
                Some(AutoSync::Synced(out)) => Some(out),
                Some(AutoSync::InSync) => Some(p.clone()),
                _ => None,
            };
            if let Some(path) = ready {
                if io.current() && io.show(Target::Online(path)).await {
                    io.note("Türkçe iz seçildi. Eşitleme doğrulandı.");
                    return Ok(());
                }
            } else {
                failed.push(p);
            }
            // An unverified preload must not prevent trying another release.
        } else if !verify_first && io.valid(&p) && io.current() && io.show(Target::Online(p.clone())).await {
            io.note("Türkçe iz seçildi.");
            if policy.sync {
                align(io, p, fit, &[]).await;
            }
            return Ok(());
        }
    }
    if !io.current() {
        return Ok(());
    }
    let results = match io.search(fit).await {
        Err(e) if !policy.manual => return Err(e),
        // Manual: a search error still falls back to embedded translation.
        Err(e) => {
            failure = e;
            Vec::new()
        }
        Ok(v) if v.is_empty() => {
            failure = "OpenSubtitles sonuç bulamadı.";
            v
        }
        Ok(v) => v,
    };
    if !results.is_empty() {
        let candidates = os::pick_auto_tr_with_alternates(&results, fit);
        let relaxed = candidates.as_ref().is_some_and(|p| p.relaxed);
        let results: Vec<_> = candidates
            .into_iter()
            .flat_map(|p| std::iter::once(p.best).chain(p.alternates))
            .cloned()
            .collect();
        failure = if fit.series {
            "Bu bölüme uygun Türkçe altyazı bulunamadı."
        } else {
            "Uygun Türkçe altyazı bulunamadı."
        };
        for (i, r) in results.iter().enumerate() {
            if !io.current() {
                return Ok(());
            }
            let p = match io.download(r, fit).await {
                Ok(p) => p,
                Err(e) => {
                    failure = e;
                    continue;
                }
            };
            if !io.current() {
                return Ok(());
            }
            if !io.valid(&p) {
                failure = "Altyazı dosyası okunamadı.";
                continue;
            }
            if failed.contains(&p) || !seen.is_new(&p) {
                failure = UNVERIFIED;
                continue;
            }
            // Never flash a different release's cues during automatic sync.
            // Keep the existing subtitle until a candidate is verified.
            if relaxed || verify_first {
                if !policy.sync {
                    failure = UNVERIFIED;
                    break;
                }
                io.note("Türkçe iz eşitleme denetleniyor…");
                match io.sync(&p).await {
                    Some(AutoSync::Synced(out)) => {
                        if io.current() && io.show(Target::Online(out)).await {
                            io.note("Eşitlenmiş Türkçe iz seçildi.");
                            return Ok(());
                        }
                        failure = "Eşitlenmiş iz seçilemedi.";
                        continue;
                    }
                    Some(AutoSync::InSync) => {
                        if io.current() && io.show(Target::Online(p)).await {
                            io.note("Türkçe iz seçildi. Eşitleme doğrulandı.");
                            return Ok(());
                        }
                        failure = "Türkçe iz etkinleştirilemedi.";
                        continue;
                    }
                    Some(AutoSync::Unverified(note)) => {
                        failure = note;
                        failed.push(p);
                        continue;
                    }
                    None => {
                        failure = UNVERIFIED;
                        break;
                    }
                }
            }
            if !io.show(Target::Online(p.clone())).await {
                failure = "Türkçe iz etkinleştirilemedi.";
                continue;
            }
            io.note("OpenSubtitles Türkçe izi seçildi.");
            if policy.sync {
                align(io, p, fit, &results[i + 1..]).await;
            }
            return Ok(());
        }
    }
    // A release can have subtitles in other languages only. Never translate an
    // unverified online timeline automatically, or retry a failed MT service.
    if !policy.manual && policy.translate && policy.sync && io.current()
        && source_unreadable && !tracks.iter().any(|t| t.external && !is_full_tr(t) && t.title.ends_with(ONLINE_TITLE))
    {
        if let Some(t) = io.online_source(fit).await {
            if rescue(io, failed).await {
                return Ok(());
            }
            match translate_source(io, false, &t, near, true, false).await {
                Ok(()) => return Ok(()),
                Err(reason) => failure = reason,
            }
        }
    }
    if policy.manual && !policy.translate_only && io.current() {
        if let Some(t) = pick_translate_source(tracks) {
            match translate_source(io, policy.sync, t, near, false, false).await {
                Ok(()) => return Ok(()),
                Err(reason) => failure = reason,
            }
        }
    }
    Err(failure)
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;

#[cfg(test)]
mod empty_window_tests {
    use super::*;
    use std::path::Path;

    struct EmptyWindowIo {
        until: f64,
        translated: bool,
        published: bool,
        shown: bool,
        searched: bool,
        resume: Cell<Option<f64>>,
        notes: RefCell<Vec<&'static str>>,
    }

    impl EmptyWindowIo {
        fn new(until: f64) -> Self {
            Self {
                until,
                translated: false,
                published: false,
                shown: false,
                searched: false,
                resume: Cell::new(None),
                notes: RefCell::new(Vec::new()),
            }
        }
    }

    impl Io for EmptyWindowIo {
        fn current(&self) -> bool { true }
        fn note(&self, note: &'static str) { self.notes.borrow_mut().push(note); }
        async fn show(&mut self, _target: Target) -> bool {
            self.shown = true;
            true
        }
        async fn window(&mut self, _track: &TrackInfo) -> Option<Window> {
            let doc = SubDoc::parse_bytes(b"", Some("srt"), "", false).unwrap();
            Some(Window { doc, cached: false, until: self.until })
        }
        fn read_deferred(&self) -> bool { false }
        async fn wait_for_read(&mut self) -> Option<f64> { None }
        async fn translate(&mut self, _doc: &mut SubDoc, _group: &[usize], _lang: &str) -> bool {
            self.translated = true;
            true
        }
        fn publish(&mut self, _doc: &SubDoc, _complete: bool) -> Option<PathBuf> {
            self.published = true;
            Some(PathBuf::from("unused.srt"))
        }
        fn resume_at(&self, time: f64) { self.resume.set(Some(time)); }
        fn preloaded(&self) -> Option<PathBuf> { None }
        async fn search(&mut self, _fit: &Fit) -> Result<Vec<SubResult>, &'static str> {
            self.searched = true;
            Ok(Vec::new())
        }
        async fn download(&mut self, _r: &SubResult, _fit: &Fit) -> Result<PathBuf, &'static str> {
            Err("unused")
        }
        fn valid(&self, _file: &Path) -> bool { true }
        async fn sync(&mut self, _path: &Path) -> Option<AutoSync> { None }
        fn aligned_source(&mut self, _original: &str, _aligned: PathBuf) {}
    }

    #[tokio::test]
    async fn empty_125s_window_advances_without_error_or_fallback() {
        let track: TrackInfo = serde_json::from_value(serde_json::json!({
            "type": "sub", "id": 4, "lang": "eng", "codec": "subrip", "title": "", "ff-index": 2
        }))
        .unwrap();
        let fit = build_fit(&SubHint::default(), "", 24.0, 1800.0);
        let mut s = PlayerSettings::default();
        s.smart_sub.translate_consent = true;
        s.smart_sub.auto_find_tr = true;

        for policy in [Policy::read(&s, false, false), Policy::translate_only(&s)] {
            let mut io = EmptyWindowIo::new(215.0);
            run(&mut io, policy, std::slice::from_ref(&track), &fit, 125.0).await;
            assert!(!io.translated, "empty window must not call translate");
            assert!(!io.published, "empty window must not publish");
            assert!(!io.shown, "empty window must not show a new track");
            assert!(!io.searched, "empty window must not fall back to OpenSubtitles");
            assert_eq!(io.resume.get(), Some(215.0), "empty window must advance resume_at");
            assert!(
                !io.notes.borrow().iter().any(|n| *n == NEXT_WINDOW_FAILED || n.contains("yok") || n.contains("okunamadı")),
                "empty window must not emit an error note: {:?}",
                io.notes.borrow()
            );
        }
    }

    #[tokio::test]
    async fn late_arriving_vtt_is_tried_after_srt_fails_sync() {
        struct LateVttIo {
            late: Vec<TrackInfo>,
            shown: Vec<i64>,
            notes: RefCell<Vec<&'static str>>,
        }
        impl Io for LateVttIo {
            fn current(&self) -> bool { true }
            fn note(&self, note: &'static str) { self.notes.borrow_mut().push(note); }
            async fn show(&mut self, target: Target) -> bool {
                if let Target::Native(id) = target {
                    self.shown.push(id);
                }
                true
            }
            async fn window(&mut self, _track: &TrackInfo) -> Option<Window> { None }
            fn read_deferred(&self) -> bool { false }
            async fn wait_for_read(&mut self) -> Option<f64> { None }
            async fn translate(&mut self, _doc: &mut SubDoc, _group: &[usize], _lang: &str) -> bool { false }
            fn publish(&mut self, _doc: &SubDoc, _complete: bool) -> Option<PathBuf> { None }
            fn resume_at(&self, _time: f64) {}
            fn preloaded(&self) -> Option<PathBuf> { None }
            async fn search(&mut self, _fit: &Fit) -> Result<Vec<SubResult>, &'static str> { Ok(Vec::new()) }
            async fn download(&mut self, _r: &SubResult, _fit: &Fit) -> Result<PathBuf, &'static str> { Err("unused") }
            fn valid(&self, _file: &Path) -> bool { true }
            async fn sync(&mut self, path: &Path) -> Option<AutoSync> {
                if path.to_string_lossy().ends_with(".vtt") {
                    Some(AutoSync::InSync)
                } else {
                    Some(AutoSync::Unverified(UNVERIFIED))
                }
            }
            fn aligned_source(&mut self, _original: &str, _aligned: PathBuf) {}
            async fn latest_tracks(&mut self) -> Vec<TrackInfo> {
                self.late.clone()
            }
        }
        let srt: TrackInfo = serde_json::from_value(serde_json::json!({
            "type": "sub", "id": 5, "lang": "tr", "codec": "subrip", "title": "",
            "external": true, "external-filename": "C:/cache/3376896c42293d88.srt"
        }))
        .unwrap();
        let vtt: TrackInfo = serde_json::from_value(serde_json::json!({
            "type": "sub", "id": 6, "lang": "tr", "codec": "webvtt", "title": "",
            "external": true, "external-filename": "C:/cache/72d77e40b35d78a2.vtt"
        }))
        .unwrap();
        let fit = build_fit(&SubHint::default(), "", 24.0, 1800.0);
        let s = PlayerSettings::default();
        let policy = Policy::read(&s, false, false);
        let mut io = LateVttIo {
            late: vec![srt.clone(), vtt],
            shown: Vec::new(),
            notes: RefCell::new(Vec::new()),
        };
        // Initial snapshot only had `.srt`; `.vtt` arrived asynchronously during align.
        run(&mut io, policy, std::slice::from_ref(&srt), &fit, 10.0).await;
        assert_eq!(io.shown, vec![5, 6], "must fall through to late-arriving synced .vtt");
        assert!(io.notes.borrow().last().is_some_and(|n| n.contains("doğrulandı")));
    }

    #[tokio::test]
    async fn duration_matching_vtt_beats_already_selected_short_srt() {
        struct SpanIo {
            shown: Vec<i64>,
            notes: RefCell<Vec<&'static str>>,
        }
        impl Io for SpanIo {
            fn current(&self) -> bool { true }
            fn note(&self, note: &'static str) { self.notes.borrow_mut().push(note); }
            async fn show(&mut self, target: Target) -> bool {
                if let Target::Native(id) = target {
                    self.shown.push(id);
                }
                true
            }
            async fn window(&mut self, _track: &TrackInfo) -> Option<Window> { None }
            fn read_deferred(&self) -> bool { false }
            async fn wait_for_read(&mut self) -> Option<f64> { None }
            async fn translate(&mut self, _doc: &mut SubDoc, _group: &[usize], _lang: &str) -> bool { false }
            fn publish(&mut self, _doc: &SubDoc, _complete: bool) -> Option<PathBuf> { None }
            fn resume_at(&self, _time: f64) {}
            fn preloaded(&self) -> Option<PathBuf> { None }
            async fn search(&mut self, _fit: &Fit) -> Result<Vec<SubResult>, &'static str> { Ok(Vec::new()) }
            async fn download(&mut self, _r: &SubResult, _fit: &Fit) -> Result<PathBuf, &'static str> { Err("unused") }
            fn valid(&self, _file: &Path) -> bool { true }
            async fn sync(&mut self, _path: &Path) -> Option<AutoSync> {
                Some(AutoSync::Unverified(UNVERIFIED))
            }
            fn aligned_source(&mut self, _original: &str, _aligned: PathBuf) {}
            fn span_ok(&self, path: &Path, _duration_s: f64) -> bool {
                path.to_string_lossy().ends_with(".vtt")
            }
        }
        let srt: TrackInfo = serde_json::from_value(serde_json::json!({
            "type": "sub", "id": 5, "lang": "tr", "codec": "subrip", "title": "",
            "selected": true, "external": true, "external-filename": "C:/cache/3376896c42293d88.srt"
        }))
        .unwrap();
        let vtt: TrackInfo = serde_json::from_value(serde_json::json!({
            "type": "sub", "id": 6, "lang": "tr", "codec": "webvtt", "title": "",
            "selected": false, "external": true, "external-filename": "C:/cache/72d77e40b35d78a2.vtt"
        }))
        .unwrap();
        let fit = build_fit(&SubHint::default(), "", 24.0, 8700.0);
        let s = PlayerSettings::default();
        let policy = Policy::read(&s, false, false);
        let mut io = SpanIo {
            shown: Vec::new(),
            notes: RefCell::new(Vec::new()),
        };
        run(&mut io, policy, &[srt, vtt], &fit, 10.0).await;
        // Even when sync cannot verify either track, the 145-min `.vtt` is tried
        // first and restored as `first_unverified` instead of the 46-min `.srt`.
        assert_eq!(io.shown.first(), Some(&6), "matching-span .vtt must be tried first");
        assert_eq!(io.shown.last(), Some(&6), "matching-span .vtt must stay selected on fallback");
    }
}
