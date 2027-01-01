use super::*;
use std::collections::VecDeque;
use std::path::Path;

fn track(id: i64, lang: &str, codec: &str, title: &str) -> TrackInfo {
    serde_json::from_value(serde_json::json!({"type":"sub","id":id,"lang":lang,"codec":codec,"title":title,"ff-index":id+10})).unwrap()
}
fn en() -> TrackInfo {
    track(4, "eng", "subrip", "")
}
fn fit() -> Fit {
    build_fit(
        &SubHint {
            series: true,
            season: 2,
            episode: 4,
            imdb_id: "tt1234567".into(),
            ..Default::default()
        },
        "",
        24.,
        1800.,
    )
}
fn settings() -> PlayerSettings {
    let mut s = PlayerSettings::default();
    s.smart_sub.translate_consent = true;
    s
}
#[derive(Default)]
struct Fake {
    busy: Cell<bool>,
    whole: bool,
    delay_secs: f64,
    verified: bool,
    progress: RefCell<Vec<(usize, usize)>>,
    pin_after_wait: bool,
    stale: bool,
    cancel: &'static str,
    fail_mt: bool,
    fail_window: bool,
    remote_source: bool,
    continuing: bool,
    search_err: Option<&'static str>,
    cached: bool,
    preload: Option<&'static str>,
    calls: Vec<String>,
    candidates: Vec<&'static str>,
    note: Cell<&'static str>,
    notes: RefCell<Vec<&'static str>>,
    groups: Vec<Vec<usize>>,
    shown: Vec<String>,
    updates: Vec<(usize, bool)>,
    resume: Cell<f64>,
    weak: bool,
    aligned: Option<(String, PathBuf)>,
    fail_embedded: bool,
    online: Option<TrackInfo>,
    /// `calls.len()` when the sync reference was prepared.
    reference_at: Option<usize>,
    /// Paths whose timing `sync` cannot prove.
    unsynced: Vec<&'static str>,
    /// Paths a proven subtitle of another language settles.
    known: Vec<&'static str>,
    judged: Vec<&'static str>,
    /// What the background search answers, one a time; empty: there is none.
    human: VecDeque<Human>,
    /// No limited check of its files ends in time.
    slow_check: bool,
    /// Lines of a window; 0: twelve.
    lines: usize,
    /// The viewer seeks from 50 s back to 10 s during the first check.
    seek_back: bool,
}
impl Fake {
    async fn drive(&mut self, s: &PlayerSettings, tracks: &[TrackInfo]) {
        run(self, Policy::read(s, false, false), tracks, &fit(), 0.).await;
    }
}
#[allow(clippy::unused_async_trait_impl, clippy::format_collect)]
impl Io for Fake {
    fn current(&self) -> bool {
        !self.stale
    }
    fn near(&self) -> Option<f64> {
        self.seek_back.then(|| if self.calls.iter().any(|c| c.starts_with("check")) { 10. } else { 50. })
    }
    fn note(&self, n: &'static str) {
        if !self.stale {
            self.note.set(n);
            self.notes.borrow_mut().push(n);
        }
    }
    async fn show(&mut self, target: Target) -> bool {
        assert!(self.current());
        let name = match target {
            Target::Native(id) => format!("native{id}"),
            Target::Translation(p) | Target::Online(p) => p.to_string_lossy().into_owned(),
            Target::Replace(old, new) => {
                assert_eq!(old.to_str(), self.shown.last().map(String::as_str));
                new.to_string_lossy().into_owned()
            }
        };
        self.calls.push(format!("show {name}"));
        if name == "hidden" {
            return false;
        }
        self.shown.push(name);
        true
    }
    async fn window(&mut self, t: &TrackInfo) -> Option<Window> {
        if self.busy.get() || self.fail_window || (self.fail_embedded && !t.external) { return None; }
        self.calls.push(format!("window {}", t.ff_index?));
        let s = (0..if self.lines == 0 { 12 } else { self.lines })
            .map(|i| {
                format!(
                    "{}\n00:00:{i:02},000 --> 00:00:{:02},000\n<i>Example {i}</i>\n\n",
                    i + 1,
                    i + 1
                )
            })
            .collect::<String>();
        Some(Window {
            doc: SubDoc::parse_str(&s, None).unwrap(),
            cached: self.cached,
            until: if self.whole { f64::INFINITY } else { 90. },
        })
    }
    fn whole_file(&self) -> bool { self.whole }
    fn verified_source(&mut self, _: &TrackInfo) -> bool { self.verified }
    fn progress(&self, done: usize, total: usize) { self.progress.borrow_mut().push((done, total)); }
    fn read_deferred(&self) -> bool { self.busy.get() }
    async fn wait_for_read(&mut self) -> Option<f64> {
        self.busy.set(std::mem::take(&mut self.pin_after_wait));
        (self.cancel != "wait").then_some(8.5)
    }
    async fn translate(&mut self, doc: &mut SubDoc, group: &[usize], lang: &str) -> bool {
        self.calls.push("mt".into());
        self.groups.push(group.to_owned());
        if self.cancel == "delay" { self.delay_secs += 0.25; }
        if self.cancel == "seek" {
            self.stale = true;
        }
        if self.fail_mt {
            return false;
        }
        assert!(!lang.is_empty());
        services::translate::translate_group(doc, group, lang, |lines| async move {
            Ok(lines
                .iter()
                .map(|v| v.replace("Example", "Örnek"))
                .collect())
        })
        .await
        .unwrap();
        true
    }
    fn publish(&mut self, d: &SubDoc, complete: bool) -> Option<PathBuf> {
        assert!(self.current());
        if !self.cached {
            assert!(d.render().contains("<i>Örnek"));
            assert!(!d.render().contains("Example"));
        }
        self.updates.push((d.cues.len(), complete));
        Some("translation".into())
    }
    fn resume_at(&self, t: f64) {
        self.resume.set(t);
    }
    fn preloaded(&self) -> Option<PathBuf> {
        self.preload.map(PathBuf::from)
    }
    async fn search(&mut self, f: &Fit) -> Result<Vec<SubResult>, &'static str> {
        assert_eq!(
            (f.imdb_id.as_str(), f.season, f.episode),
            ("tt1234567", 2, 4)
        );
        self.calls.push("search".into());
        if self.cancel == "off" {
            self.stale = true;
        }
        if let Some(e) = self.search_err {
            return Err(e);
        }
        Ok(self
            .candidates
            .iter()
            .map(|&name| SubResult {
                name: name.into(),
                lang: "tur".into(),
                season: "2".into(),
                episode: if name == "wrong" { "5" } else { "4" }.into(),
                matched_by: "moviehash".into(),
                ..Default::default()
            })
            .collect())
    }
    async fn download(&mut self, r: &SubResult, _: &Fit) -> Result<PathBuf, &'static str> {
        self.calls.push(format!("get {}", r.name));
        if self.cancel == "file" {
            self.stale = true;
        }
        if r.name == "zip" {
            return Err(os::ARCHIVE_ERROR);
        }
        Ok(r.name.clone().into())
    }
    fn valid(&self, p: &Path) -> bool {
        p != Path::new("broken")
    }
    async fn sync(&mut self, p: &Path) -> Option<AutoSync> {
        self.calls.push("sync".into());
        if p == Path::new("side.srt") {
            assert!(self.shown.is_empty());
            return Some(AutoSync::Synced("side.synced.srt".into()));
        }
        if self.shown.is_empty() && self.preload.is_none() {
            assert!(self.calls.iter().any(|c| c.starts_with("get ")), "verify the download before selection");
        }
        if self.cancel == "delay" {
            self.stale = true;
            return Some(AutoSync::Synced("late".into()));
        }
        Some(if (self.weak && p == Path::new("first")) || self.unsynced.iter().any(|u| Path::new(u) == p) {
            AutoSync::Unverified(UNVERIFIED)
        } else {
            AutoSync::InSync
        })
    }
    async fn sync_known(&mut self, p: &Path) -> Option<AutoSync> {
        self.known.iter().any(|k| Path::new(k) == p).then(|| AutoSync::Synced(p.with_extension("fixed.srt")))
    }
    fn judged(&self, p: &Path) -> Option<&'static str> {
        self.judged.iter().any(|j| Path::new(j) == p).then_some(UNVERIFIED)
    }
    fn aligned_source(&mut self, original: &str, aligned: PathBuf) {
        self.calls.push(format!("aligned {original}"));
        self.aligned = Some((original.into(), aligned));
    }
    fn is_remote_source(&self, track: &TrackInfo) -> bool {
        self.remote_source || (track.external && track.external_filename.contains("://"))
    }
    fn continuing(&self, _t: &TrackInfo) -> bool {
        self.continuing
    }
    async fn online_source(&mut self, _fit: &Fit) -> Option<TrackInfo> {
        self.calls.push("online".into());
        self.online.clone()
    }
    fn start_human(&mut self, f: &Fit) -> bool {
        assert_eq!((f.season, f.episode), (2, 4));
        !self.human.is_empty()
    }
    async fn human_ready(&mut self, _wait: Duration) -> Human {
        self.human.pop_front().unwrap_or(Human::Done)
    }
    async fn sync_human(&mut self, p: &Path, limit: Option<Duration>) -> Option<AutoSync> {
        self.calls.push(format!("check {}{}", p.display(), if limit.is_some() { " soon" } else { "" }));
        if limit.is_some() && self.slow_check {
            return None;
        }
        Some(if self.unsynced.iter().any(|u| Path::new(u) == p) { AutoSync::Unverified(UNVERIFIED) } else { AutoSync::Synced(p.with_extension("synced.srt")) })
    }
    fn prepare_reference(&mut self, _tracks: &[TrackInfo]) {
        self.reference_at.get_or_insert(self.calls.len());
    }
}

#[tokio::test]
async fn sync_reference_is_cached_before_the_download_replaces_the_primary() {
    let mut f = Fake { candidates: vec!["first"], ..Default::default() };
    f.drive(&settings(), &[]).await;
    let show = f.calls.iter().position(|c| c == "show first").expect("shown");
    let search = f.calls.iter().position(|c| c == "search").expect("searched");
    assert!(f.reference_at.is_some_and(|at| at <= search && at < show), "{:?} {:?}", f.reference_at, f.calls);
    assert!(f.calls[search..show].iter().any(|c| c == "sync"));
    // Sync off: nothing to cache.
    let mut s = settings();
    s.smart_sub.auto_sync = false;
    let mut off = Fake { candidates: vec!["first"], ..Default::default() };
    off.drive(&s, &[]).await;
    assert_eq!(off.reference_at, None);
}

fn files<const N: usize>(list: [Human; N]) -> VecDeque<Human> {
    list.into()
}

#[tokio::test]
async fn human_turkish_in_time_wins_over_a_translation() {
    // The file has English text of its own; people's Turkish comes first.
    let mut f = Fake { human: files([Human::Ready("people.srt".into())]), ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.calls, ["check people.srt soon", "show people.synced.srt"]);
    assert_eq!(f.reference_at, Some(0), "cached before the check");
    assert_eq!(f.resume.get(), f64::INFINITY, "no window follows");

    // The first file is out of time, the second is not.
    let mut f = Fake { human: files([Human::Ready("other.srt".into()), Human::Ready("people.srt".into())]), unsynced: vec!["other.srt"], ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.shown, ["people.synced.srt"]);

    // Nothing races without the search, the timing check or a wish to translate.
    for off in ["find", "sync", "translate now"] {
        let mut s = settings();
        s.smart_sub.auto_find_tr = off != "find";
        s.smart_sub.auto_sync = off != "sync";
        let policy = if off == "translate now" { Policy::translate_only(&s) } else { Policy::read(&s, false, false) };
        let mut f = Fake { human: files([Human::Ready("people.srt".into())]), ..Default::default() };
        run(&mut f, policy, &[en()], &fit(), 0.).await;
        assert_eq!(f.shown, ["translation", "translation"], "{off}");
        assert_eq!(f.human.len(), 1, "{off}");
    }
}

#[tokio::test]
async fn late_human_turkish_replaces_the_translation_once() {
    // Not there in time: translated at once, replaced when it comes.
    let mut f = Fake { human: files([Human::Pending, Human::Ready("people.srt".into()), Human::Ready("second.srt".into())]), ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.calls, ["window 14", "mt", "show translation", "mt", "show translation", "check people.srt", "show people.synced.srt"]);
    assert_eq!(f.resume.get(), f64::INFINITY);

    // It came in time but its check is long: the translation does not wait.
    let mut f = Fake { human: files([Human::Ready("people.srt".into())]), slow_check: true, ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.calls[..2], ["check people.srt soon", "window 14"]);
    assert_eq!(f.calls[f.calls.len() - 2..], ["check people.srt", "show people.synced.srt"]);

    // A long window: one look while it is being translated.
    let mut f = Fake { human: files([Human::Pending, Human::Ready("people.srt".into())]), lines: 50, ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.groups.len(), 2, "the rest is not translated");
    assert_eq!(f.calls[f.calls.len() - 2..], ["check people.srt soon", "show people.synced.srt"]);

    // The next window of a translation on screen is not held back.
    let mut f = Fake { human: files([Human::Ready("people.srt".into())]), continuing: true, ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.calls[0], "window 14");
    assert_eq!(f.shown.last().map(String::as_str), Some("people.synced.srt"));
}

#[tokio::test]
async fn translation_goes_on_when_no_human_file_fits() {
    let whole = ["window 14", "mt", "show translation", "mt", "show translation"];
    // Out of time, unreadable, judged before, or none at all.
    for (human, checked) in [
        (files([Human::Pending, Human::Ready("other.srt".into())]), true),
        (files([Human::Pending, Human::Ready("broken".into())]), false),
        (files([Human::Pending, Human::Ready("old.srt".into())]), false),
        (files([Human::Pending]), false),
        (files([Human::Pending, Human::Pending]), false),
    ] {
        let mut f = Fake { human, unsynced: vec!["other.srt"], judged: vec!["old.srt"], ..Default::default() };
        f.drive(&settings(), &[en()]).await;
        assert_eq!(f.calls[..5], whole);
        assert_eq!(f.calls[5..].iter().map(String::as_str).collect::<Vec<_>>(), if checked { vec!["check other.srt"] } else { vec![] });
        assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
        assert_eq!(f.resume.get(), 90., "the next window is scheduled");
    }

    // The service fails: the file already refused is not measured again.
    let mut f = Fake { human: files([Human::Ready("other.srt".into())]), unsynced: vec!["other.srt"], fail_mt: true, candidates: vec!["other.srt", "good"], ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.calls, ["check other.srt soon", "window 14", "mt", "search", "get other.srt", "get good", "sync", "show good"]);
}

/// The last file is refused while the window is translated: a seek back during
/// that check is still followed.
#[tokio::test]
async fn a_seek_back_during_the_last_check_is_translated_from_there() {
    let mut f = Fake { human: files([Human::Pending, Human::Ready("other.srt".into())]), unsynced: vec!["other.srt"], lines: 50, seek_back: true, ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert!(f.calls.contains(&"check other.srt soon".to_owned()), "{:?}", f.calls);
    assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
    assert_eq!(f.resume.get(), 10.);
}

fn online_en() -> TrackInfo {
    serde_json::from_value(serde_json::json!({"type":"sub","id":30,"lang":"en","codec":"subrip",
        "ff-index":30,"external":true,"external-filename":"C:/cache/auto_src/en.srt"})).unwrap()
}

#[tokio::test]
async fn translate_now_falls_back_to_an_online_source() {
    let s = settings();
    // Unreadable remote embedded text: the online English subtitle is translated.
    let mut f = Fake { fail_embedded: true, remote_source: true, online: Some(online_en()), ..Default::default() };
    run(&mut f, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert_eq!(f.calls[0], "online");
    assert_eq!(f.calls[1], "window 30");
    assert_eq!(f.shown, ["translation", "translation"]);

    // No text track at all (PGS only): online too.
    let mut f = Fake { online: Some(online_en()), ..Default::default() };
    run(&mut f, Policy::translate_only(&s), &[track(1, "eng", "hdmv_pgs_subtitle", "")], &fit(), 0.).await;
    assert_eq!(f.calls[..2], ["online", "window 30"]);
    assert_eq!(f.shown, ["translation", "translation"]);

    // Nothing online: the original reason stays.
    let mut f = Fake { fail_embedded: true, remote_source: true, ..Default::default() };
    run(&mut f, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert_eq!(f.note.get(), "Gömülü altyazı bu sunucudan okunamadı.");

    // A translation-service failure is not retried online.
    let mut f = Fake { fail_mt: true, online: Some(online_en()), ..Default::default() };
    run(&mut f, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert!(!f.calls.iter().any(|c| c == "online"));
}

#[tokio::test]
async fn external_translation_source_is_aligned_before_it_is_translated() {
    let mut s = settings();
    s.smart_sub.auto_find_tr = false;
    s.smart_sub.find_decided = false;
    let mut side = en();
    side.external = true;
    side.external_filename = "side.srt".into();
    let mut f = Fake::default();
    f.drive(&s, &[side.clone()]).await;
    assert_eq!(&f.calls[..3], ["sync", "aligned side.srt", "window 14"]);
    assert_eq!(f.aligned, Some(("side.srt".into(), "side.synced.srt".into())));
    assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
    // Embedded sources share the video's timing: no alignment.
    let mut e = Fake::default();
    e.drive(&s, &[en()]).await;
    assert!(!e.calls.iter().any(|v| v == "sync"));
    // Sync off: the source is translated as it is.
    s.smart_sub.auto_sync = false;
    let mut off = Fake::default();
    off.drive(&s, &[side]).await;
    assert!(!off.calls.iter().any(|v| v == "sync"));
}

#[tokio::test]
async fn srt_after_startup_budget_recovers_without_online_search() {
    let mut s = settings();
    s.smart_sub.auto_find_tr = false;
    s.smart_sub.find_decided = false;
    let mut f = Fake { busy: Cell::new(true), ..Default::default() };
    f.drive(&s, &[track(2, "deu", "srt", ""), en()]).await;
    assert_eq!(f.shown, ["translation", "translation"]);
    assert_eq!(f.calls[0], "window 14");
    assert_eq!(f.groups[0][0], 8);
    assert!(!f.calls.iter().any(|v| v == "search" || v == "sync"));
    let mut cancelled = Fake { busy: Cell::new(true), cancel: "wait", ..Default::default() };
    cancelled.drive(&s, &[en()]).await;
    assert!(cancelled.calls.is_empty());
}

fn ext_tr(id: i64, codec: &str, file: &str) -> TrackInfo {
    let mut t = track(id, "tr", codec, "");
    t.external = true;
    t.external_filename = file.into();
    t
}

/// The live case: a plugin's two Turkish sidecars, the `.srt` out of sync
/// and the `.vtt` in sync. The `.srt` is tried first (its order), then the
/// `.vtt`, which stays selected; the embedded reference is cached first.
#[tokio::test]
async fn unverified_external_tr_tries_the_next_external() {
    let s = settings();
    let tracks = [en(), ext_tr(20, "subrip", "3376896c42293d88.srt"), ext_tr(21, "webvtt", "72d77e40b35d78a2.vtt")];
    let mut f = Fake { unsynced: vec!["3376896c42293d88.srt"], ..Default::default() };
    f.drive(&s, &tracks).await;
    assert_eq!(f.calls, ["show native20", "sync", "show native21", "sync"]);
    assert_eq!(f.shown.last().map(String::as_str), Some("native21"));
    assert_eq!(f.note.get(), "Türkçe iz seçildi. Eşitleme doğrulandı.");
    assert_eq!(f.reference_at, Some(0));

    // Neither proven: the first is back on while the embedded text is translated.
    let mut f = Fake { unsynced: vec!["3376896c42293d88.srt", "72d77e40b35d78a2.vtt"], candidates: vec!["first"], ..Default::default() };
    f.drive(&s, &tracks).await;
    assert_eq!(f.calls[..6], ["show native20", "sync", "show native21", "sync", "show native20", "window 14"]);
    assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
    assert!(!f.calls.iter().any(|c| c == "search"));

    // The next window of that translation: neither shown nor measured again.
    let mut f = Fake { judged: vec!["3376896c42293d88.srt", "72d77e40b35d78a2.vtt"], ..Default::default() };
    f.drive(&s, &tracks).await;
    assert_eq!(f.calls[0], "window 14");

    // Nothing else works either: the first stays on with its own note.
    let mut f = Fake { unsynced: vec!["3376896c42293d88.srt", "72d77e40b35d78a2.vtt", "first"], candidates: vec!["first"], fail_window: true, ..Default::default() };
    f.drive(&s, &tracks).await;
    assert_eq!(f.shown.last().map(String::as_str), Some("native20"));
    assert_eq!(f.calls.last().map(String::as_str), Some("online"));
    assert_eq!(f.note.get(), UNVERIFIED);

    // The first in sync: the second is never touched.
    let mut f = Fake::default();
    f.drive(&s, &tracks).await;
    assert_eq!(f.calls, ["show native20", "sync"]);

    // An embedded Turkish track wins as before: no sync, no reference.
    let mut f = Fake::default();
    f.drive(&s, &[en(), track(5, "tr", "subrip", ""), ext_tr(20, "subrip", "a.srt")]).await;
    assert_eq!(f.calls, ["show native5"]);
    assert_eq!(f.reference_at, None);
}

/// Unproven Turkish files are placed by a proven subtitle of another
/// language before that one is machine translated.
#[tokio::test]
async fn proven_other_language_rescues_turkish_before_translating() {
    let s = settings();
    let mut f = Fake { unsynced: vec!["first"], known: vec!["first"], candidates: vec!["first"], online: Some(online_en()), ..Default::default() };
    f.drive(&s, &[]).await;
    assert_eq!(f.calls, ["search", "get first", "sync", "online", "show first.fixed.srt"]);

    // A plugin's own English file does the same for the plugin's Turkish one.
    let mut side = online_en();
    side.external_filename = "en.srt".into();
    let mut f = Fake { unsynced: vec!["tr.srt"], known: vec!["tr.srt"], ..Default::default() };
    f.drive(&s, &[side.clone(), ext_tr(20, "subrip", "tr.srt")]).await;
    assert_eq!(f.calls, ["show native20", "sync", "sync", "show tr.fixed.srt"]);

    // It settles nothing: the proven English is translated.
    let mut f = Fake { unsynced: vec!["tr.srt"], ..Default::default() };
    f.drive(&s, &[side, ext_tr(20, "subrip", "tr.srt")]).await;
    assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
}

/// An external source out of time is not translated while something proven
/// may exist; with nothing else at all it is.
#[tokio::test]
async fn unproven_source_is_translated_last() {
    let s = settings();
    let mut side = online_en();
    side.external_filename = "en.srt".into();
    let mut f = Fake { unsynced: vec!["en.srt"], candidates: vec!["good"], ..Default::default() };
    // The fake wants a download before the first sync; the source is one.
    f.calls.push("get ".into());
    f.drive(&s, &[side.clone()]).await;
    assert_eq!(f.shown, ["good"]);
    let mut f = Fake { unsynced: vec!["en.srt"], ..Default::default() };
    f.calls.push("get ".into());
    f.drive(&s, &[side.clone()]).await;
    assert_eq!(f.calls[1..5], ["sync", "search", "online", "window 30"]);
    assert_eq!(f.shown.last().map(String::as_str), Some("translation"));
    // Embedded text that cannot be read: the external file is next.
    let mut f = Fake { fail_embedded: true, ..Default::default() };
    f.calls.push("get ".into());
    f.drive(&s, &[en(), side]).await;
    assert_eq!(f.calls[1..3], ["sync", "window 30"]);
}

#[tokio::test]
async fn native_pgs_and_late_provider_win_without_discovery() {
    let s = settings();
    let mut f = Fake::default();
    f.drive(&s, &[en(), track(5, "tr", "pgs", "")]).await;
    assert_eq!(f.calls, ["show native5"]);
    let mut late = track(7, "tur", "ass", "");
    late.external = true;
    late.external_filename = "provider.ass".into();
    let state = Session {
        source: Some(4),
        native: None,
        manual: false,
        translate_only: false,
        settled: false,
        resume: 90.,
        epoch: 1,
    };
    assert!(state.reconsider(&[en(), late.clone()], |_| false));
    let mut f = Fake::default();
    f.drive(&s, &[en(), late]).await;
    assert_eq!(f.calls, ["show native7", "sync"]);
}

#[tokio::test]
async fn first_dialogue_then_reload_seek_cache_and_fusion() {
    let s = settings();
    let mut f = Fake::default();
    let mut tracks = vec![
        track(1, "tur", "ass", "Forced"),
        track(2, "eng", "ass", "Songs"),
        track(3, "eng", "ass", "SDH"),
        en(),
        track(5, "fr", "ass", ""),
    ];
    run(&mut f, Policy::read(&s, false, false), &tracks, &fit(), 8.1).await;
    assert_eq!(
        f.calls,
        [
            "window 14",
            "mt",
            "show translation",
            "mt",
            "show translation"
        ]
    );
    assert_eq!(f.updates, [(6, false), (12, true)]);
    assert_eq!(f.groups[0][0], 8);
    assert_eq!(f.resume.get(), 90.);
    let session = Session {
        source: Some(4),
        native: None,
        manual: false,
        translate_only: false,
        settled: false,
        resume: 90.,
        epoch: 1,
    };
    let mut tr = track(8, "tur", "ass", "");
    tr.external = true;
    tr.selected = true;
    tr.external_filename = "C:/tmp/current.ass".into();
    AUTO_PATHS.with_borrow_mut(|v| v.push(normalized(r"c:\tmp\current.ass")));
    tracks.push(tr);
    let mut dub = track(10, "tur", "ass", "");
    dub.external = true;
    dub.external_filename = "fusion".into();
    tracks.push(dub.clone());
    dub.track_type = "audio".into();
    tracks.push(dub);
    let clean = independent(&tracks);
    assert!(!session.reconsider(&clean, |_| false));
    AUTO_PATHS.with_borrow_mut(Vec::clear);
    let mut cached = Fake {
        cached: true,
        ..Default::default()
    };
    cached.drive(&s, &clean).await;
    assert_eq!(cached.calls, ["window 14", "show translation"]);
}

#[tokio::test]
async fn default_smart_sub_policy_and_opt_out_gates() {
    // Default SmartSub settings enable both translation and OpenSubtitles fallback with zero friction.
    let mut s = PlayerSettings::default();
    let p = Policy::read(&s, false, false);
    assert!(p.blocked.is_none());
    assert!(p.translate);
    assert!(p.find);

    // Legacy saved settings with undecided/false consent flags must not lock the flow.
    s.smart_sub.find_decided = false;
    s.smart_sub.translate_consent = false;
    s.smart_sub.translate_decided = false;
    let p = Policy::read(&s, false, false);
    assert!(p.blocked.is_none());
    assert!(p.translate);
    assert!(p.find);

    // Explicitly disabling auto_translate_embedded turns off translation while keeping OpenSubtitles.
    s.smart_sub.auto_translate_embedded = false;
    let p = Policy::read(&s, false, false);
    assert!(!p.translate);
    assert!(p.find);

    // remembered_sub_lang = "off" disables both translate and find.
    s.smart_sub.auto_translate_embedded = true;
    s.remember_selections = true;
    s.remembered_sub_lang = "off".into();
    let p = Policy::read(&s, false, false);
    assert!(p.blocked.is_some());
    assert!(!p.translate);
    assert!(!p.find);

    // Default settings: when translation fails, flow falls back to OpenSubtitles and aligns.
    let mut f = Fake {
        fail_mt: true,
        candidates: vec!["good"],
        ..Default::default()
    };
    f.drive(&PlayerSettings::default(), &[en()]).await;
    assert_eq!(f.calls, ["window 14", "mt", "search", "get good", "sync", "show good"]);
    assert_eq!(f.shown, ["good"]);
}

#[tokio::test]
async fn gates_late_enable_and_explicit_search_are_independent() {
    let mut s = PlayerSettings::default();
    let mut f = Fake::default();
    s.smart_sub.auto_translate_embedded = false;
    s.smart_sub.auto_find_tr = false;
    f.drive(&s, &[en()]).await;
    assert!(f.calls.is_empty());
    s.remembered_sub_lang = "off".into();
    f.drive(&s, &[track(4, "tur", "ass", "")]).await;
    assert!(f.calls.is_empty());
    s.remembered_sub_lang = "fra".into();
    assert!(Policy::read(&s, false, false).blocked.is_none());
    s.remembered_sub_lang.clear();
    run(&mut f, Policy::read(&s, true, false), &[en()], &fit(), 0.).await;
    assert!(f.calls.is_empty());
    s.smart_sub.auto_find_tr = true;
    s.smart_sub.auto_sync = false;
    f.candidates = vec!["good"];
    f.drive(&s, &[en()]).await;
    assert_eq!(f.calls, ["search", "get good", "show good"]);
    s.smart_sub.auto_find_tr = false;
    s.smart_sub.auto_translate_embedded = true;
    f.calls.clear();
    run(&mut f, Policy::read(&s, true, true), &[en()], &fit(), 0.).await;
    assert_eq!(f.calls, ["search", "get good", "show good", "sync"]);
    f.calls.clear();
    f.drive(&s, &[en()]).await;
    assert_eq!(f.calls[1], "mt");
    assert!(!f.calls.iter().any(|v| v == "search"));
}

#[tokio::test]
async fn failed_translation_bitmap_parse_download_and_activation() {
    for (codec, first) in [("subrip", "broken"), ("pgs", "zip")] {
        let mut f = Fake {
            fail_mt: true,
            candidates: vec!["wrong", first, "hidden", "good"],
            ..Default::default()
        };
        f.drive(&settings(), &[track(4, "eng", codec, "")]).await;
        assert_eq!(f.groups.len(), usize::from(codec == "subrip"));
        assert!(!f.calls.iter().any(|v| v == "get wrong"));
        assert!(f.calls.ends_with(&[
            "show hidden".into(),
            "get good".into(),
            "sync".into(),
            "show good".into()
        ]));
        assert_eq!(f.shown, ["good"]);
    }
    let mut s = settings();
    s.smart_sub.auto_find_tr = false;
    let mut f = Fake {
        fail_mt: true,
        ..Default::default()
    };
    f.drive(&s, &[en()]).await;
    assert_eq!(f.calls, ["window 14", "mt"]);
}

#[tokio::test]
async fn unverified_preload_is_replaced_before_display() {
    let mut f = Fake {
        preload: Some("first"),
        weak: true,
        candidates: vec!["good"],
        ..Default::default()
    };
    f.drive(&settings(), &[]).await;
    assert_eq!(f.calls, ["sync", "search", "get good", "sync", "show good"]);
    assert_eq!(f.shown, ["good"]);
}

#[tokio::test]
async fn only_verified_alternate_replaces_an_active_subtitle() {
    let mut f = Fake {
        weak: true,
        candidates: vec!["first", "good"],
        ..Default::default()
    };
    f.drive(&settings(), &[]).await;
    assert_eq!(f.shown, ["good"]);
    let mut f = Fake {
        weak: true,
        candidates: vec!["first"],
        ..Default::default()
    };
    f.drive(&settings(), &[]).await;
    assert!(f.shown.is_empty());
    assert_eq!(f.note.get(), UNVERIFIED);
}

#[tokio::test]
async fn seek_file_off_delay_invalidate_in_flight_results() {
    for cancel in ["seek", "file", "off", "delay"] {
        let mut f = Fake {
            cancel,
            candidates: vec!["first"],
            ..Default::default()
        };
        let tracks = if cancel == "seek" { vec![en()] } else { vec![] };
        f.drive(&settings(), &tracks).await;
        assert!(f.stale);
        assert!(f.shown.is_empty());
        assert!(f.updates.is_empty());
    }
    let mut f = Fake::default();
    let mut missing = fit();
    missing.season = 0;
    run(
        &mut f,
        Policy::read(&settings(), false, false),
        &[],
        &missing,
        0.,
    )
    .await;
    assert!(f.calls.is_empty());
    assert_eq!(f.note.get(), os::MISSING_EP);
}

#[test]
fn delayed_visibility_needs_path_sid_and_visibility() {
    let mut t = track(2, "tr", "pgs", "");
    t.external = true;
    t.external_filename = r"\\?\C:\Sub\TR.sup".into();
    let key = normalized("file:///c:/sub/tr.sup");
    assert!(!live::visible(&[], None, &key, Some(2), true));
    assert!(!live::visible(&[t.clone()], None, &key, Some(2), true));
    t.selected = true;
    assert!(!live::visible(&[t.clone()], None, &key, Some(1), true));
    assert!(!live::visible(&[t.clone()], None, &key, Some(2), false));
    assert!(live::visible(&[t], None, &key, Some(2), true));
}

#[tokio::test]
async fn malformed_partial_or_reordered_translation_is_not_committed() {
    // Completely empty or all-malformed replies still fail without committing.
    for (n, reply) in [vec![], vec!["[1] ", "[2] "], vec!["[1] <b>x</b>", "[2] {y}"]]
        .into_iter()
        .enumerate()
    {
        let mut d = SubDoc::parse_str(
            "1\n00:00:01,000 --> 00:00:02,000\nAline: First\nSecond\n",
            None,
        )
        .unwrap();
        let original = d.render();
        assert!(services::translate::translate_group(
            &mut d,
            &[0],
            &format!("bad{n}"),
            |_| std::future::ready(Ok(reply.iter().map(|s| (*s).to_owned()).collect()))
        )
        .await
        .is_err());
        assert_eq!(d.render(), original);
    }
    // Partial/single-line fault keeps valid translations and leaves only the missing/broken line original.
    for (n, reply, expect_first, expect_second) in [
        (0, vec!["[1] A"], "A", "Second"),
        (1, vec!["[1] A", "[2] "], "A", "Second"),
        (2, vec!["[2] B", "[1] A"], "A", "B"),
    ] {
        let mut d = SubDoc::parse_str(
            "1\n00:00:01,000 --> 00:00:02,000\nAline: First\nSecond\n",
            None,
        )
        .unwrap();
        services::translate::translate_group(
            &mut d,
            &[0],
            &format!("partial{n}"),
            |_| std::future::ready(Ok(reply.iter().map(|s| (*s).to_owned()).collect())),
        )
        .await
        .unwrap();
        let out = d.render();
        assert!(out.contains(&format!("Aline: {expect_first}")), "{out}");
        assert!(out.contains(expect_second), "{out}");
    }
}

#[test]
fn sparse_ass_atomic_publish_preserves_actor_breaks_and_cleans_parts() {
    let d=SubDoc::parse_str("[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,A,0,0,0,,Old\nDialogue: 0,0:00:05.00,0:00:06.00,Default,B,0,0,0,,{\\i1}One\\NTwo\n",Some("ass")).unwrap();
    let d = d.subset(|c| c.start_ms == 5000);
    let root = std::env::temp_dir().join(format!(
        "op1011-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let f = root.join("current.ass");
    d.write_atomic(&f).unwrap();
    d.write_atomic(&f).unwrap();
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(
        text.contains("Default,B,") && text.contains("{\\i1}One\\NTwo") && !text.contains("Old")
    );
    std::fs::remove_file(f).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn embedded_dump_window_requires_selected_cached_track() {
    use crate::services::stream_caps::Seek;
    let mut sub = en();
    // Unselected embedded subtitle is NOT in mpv's demuxer cache: never dump.
    sub.selected = false;
    let in_cache = live::track_in_demuxer_cache(&sub, Some(4), Some(14), None);
    assert!(!in_cache);
    assert!(!live::dump_window_allowed(true, false, in_cache, false, 0.0, Some(Seek::Full)));

    // Primary selected embedded subtitle with matching sid & ff-index: allowed.
    sub.selected = true;
    let in_cache = live::track_in_demuxer_cache(&sub, Some(4), Some(14), None);
    assert!(in_cache);
    assert!(live::dump_window_allowed(true, false, in_cache, false, 0.0, Some(Seek::Full)));

    // Secondary sid active or ff-index mismatch: not sole cached subtitle.
    assert!(!live::track_in_demuxer_cache(&sub, Some(4), Some(14), Some(2)));
    assert!(!live::track_in_demuxer_cache(&sub, Some(4), Some(99), None));
    assert!(!live::track_in_demuxer_cache(&sub, Some(5), Some(14), None));

    // Fusion active, external track, or local file: never use dump window.
    assert!(!live::dump_window_allowed(true, false, true, true, 0.0, Some(Seek::Full)));
    assert!(!live::dump_window_allowed(true, true, true, false, 0.0, Some(Seek::Full)));
    assert!(!live::dump_window_allowed(false, false, true, false, 0.0, Some(Seek::Full)));
}

#[test]
fn dump_window_allowed_skips_seekable_remote_past_zero() {
    use crate::services::stream_caps::Seek;
    assert!(!live::dump_window_allowed(true, false, true, false, 30.0, Some(Seek::Full)));
    assert!(live::dump_window_allowed(true, false, true, false, 0.0, Some(Seek::Full)));
    assert!(live::dump_window_allowed(true, false, true, false, 30.0, Some(Seek::CacheOnly)));
    assert!(!live::dump_window_allowed(true, false, true, false, 30.0, None));
}

#[tokio::test]
async fn translate_wait_limit_gives_fusion_room_even_with_find_enabled() {
    assert!(translate_wait_limit(true) >= Duration::from_secs(20));
    assert_eq!(translate_wait_limit(false), Duration::from_secs(120));

    // With OpenSubtitles fallback enabled (`find == true`), a deferred read
    // recovers via `wait_for_read` instead of immediately falling back to search.
    let s = settings();
    let mut f = Fake {
        busy: Cell::new(true),
        candidates: vec!["good"],
        ..Default::default()
    };
    f.drive(&s, &[en()]).await;
    assert_eq!(f.shown, ["translation", "translation"]);
    assert!(!f.calls.iter().any(|v| v == "search"));
}

#[tokio::test]
async fn manual_find_falls_back_to_embedded_translation_when_opensubtitles_empty() {
    let mut s = settings();
    s.smart_sub.auto_translate_embedded = false;
    // Empty OpenSubtitles search result falls back to embedded EN text track translation.
    let mut f = Fake::default();
    run(&mut f, Policy::read(&s, true, true), &[en()], &fit(), 0.).await;
    assert_eq!(
        f.calls,
        [
            "search",
            "window 14",
            "mt",
            "show translation",
            "mt",
            "show translation",
        ]
    );
    assert_eq!(f.shown, ["translation", "translation"]);

    // Unusable / undownloadable OpenSubtitles candidates also fall back to translation.
    let mut f2 = Fake {
        candidates: vec!["wrong", "zip"],
        ..Default::default()
    };
    run(&mut f2, Policy::read(&s, true, true), &[en()], &fit(), 0.).await;
    assert!(f2.calls.first().map(String::as_str) == Some("search"));
    assert_eq!(f2.shown, ["translation", "translation"]);

    // A search error falls back too; the automatic flow keeps the error note.
    let mut f3 = Fake { search_err: Some("ağ hatası"), ..Default::default() };
    run(&mut f3, Policy::read(&s, true, true), &[en()], &fit(), 0.).await;
    assert_eq!(f3.shown, ["translation", "translation"]);
    let mut f4 = Fake { search_err: Some("ağ hatası"), ..Default::default() };
    run(&mut f4, Policy::read(&s, false, false), &[en()], &fit(), 0.).await;
    assert!(f4.shown.is_empty());
    assert_eq!(f4.note.get(), "ağ hatası");
}

#[tokio::test]
async fn translate_only_skips_opensubtitles_and_ignores_auto_translate_setting() {
    let mut s = settings();
    s.smart_sub.auto_translate_embedded = false;
    s.smart_sub.auto_find_tr = true;

    // Embedded EN track is translated directly even when auto_translate_embedded is false.
    let mut f = Fake {
        candidates: vec!["good"],
        ..Default::default()
    };
    run(&mut f, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert!(!f.calls.iter().any(|v| v == "search"));
    assert_eq!(f.calls[0], "window 14");
    assert_eq!(f.shown, ["translation", "translation"]);

    // Currently selected non-TR text track takes precedence over EN fallback.
    let mut selected_de = track(2, "deu", "subrip", "");
    selected_de.selected = true;
    let mut f_sel = Fake::default();
    run(
        &mut f_sel,
        Policy::translate_only(&s),
        &[selected_de, en()],
        &fit(),
        0.,
    )
    .await;
    assert!(!f_sel.calls.iter().any(|v| v == "search"));
    assert_eq!(f_sel.calls[0], "window 12");
    assert_eq!(f_sel.shown, ["translation", "translation"]);

    // Remote embedded track unreadable on explicit translate-now sets clear server note.
    let mut f_err = Fake {
        fail_window: true,
        remote_source: true,
        ..Default::default()
    };
    run(&mut f_err, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert_eq!(f_err.note.get(), "Gömülü altyazı bu sunucudan okunamadı.");
}

#[tokio::test]
async fn translate_only_without_translatable_text_track_sets_clear_note() {
    let mut s = settings();
    s.smart_sub.auto_translate_embedded = false;

    for (tracks, note) in [
        (vec![], NO_TEXT_SOURCE),
        (vec![track(1, "eng", "hdmv_pgs_subtitle", "")], "Yalnızca görsel (PGS) altyazı var; metin çevirisi yapılamaz."),
        (vec![track(2, "tur", "subrip", "")], NO_TEXT_SOURCE),
    ] {
        let mut f = Fake {
            candidates: vec!["good"],
            ..Default::default()
        };
        run(&mut f, Policy::translate_only(&s), &tracks, &fit(), 0.).await;
        assert_eq!(f.calls, ["online"], "only the online lookup, no OpenSubtitles TR search");
        assert_eq!(f.note.get(), note);
    }
}

#[tokio::test]
async fn next_window_failure_falls_back_to_opensubtitles_without_retrying_translate() {
    let mut s = settings();
    s.smart_sub.auto_find_tr = true;
    s.smart_sub.auto_sync = false;

    // (1) continuing=true + window None + translate_only + find=true -> note NEXT_WINDOW_FAILED,
    // search called, Online shown, translation never retried.
    let mut f = Fake {
        continuing: true,
        fail_window: true,
        candidates: vec!["good"],
        ..Default::default()
    };
    run(&mut f, Policy::translate_only(&s), &[en()], &fit(), 90.).await;
    assert!(f.notes.borrow().contains(&NEXT_WINDOW_FAILED));
    assert_eq!(f.calls, ["search", "get good", "show good"]);
    assert_eq!(f.shown, ["good"]);

    // Even when OpenSubtitles finds nothing, translate_only must not retry translation.
    let mut f_empty = Fake {
        continuing: true,
        fail_window: true,
        ..Default::default()
    };
    run(&mut f_empty, Policy::translate_only(&s), &[en()], &fit(), 90.).await;
    assert!(f_empty.notes.borrow().contains(&NEXT_WINDOW_FAILED));
    assert_eq!(f_empty.calls, ["search"]);

    // (2) find=false -> only NEXT_WINDOW_FAILED note, no search.
    s.smart_sub.auto_find_tr = false;
    let mut f_no_find = Fake {
        continuing: true,
        fail_window: true,
        candidates: vec!["good"],
        ..Default::default()
    };
    run(&mut f_no_find, Policy::translate_only(&s), &[en()], &fit(), 90.).await;
    assert_eq!(f_no_find.note.get(), NEXT_WINDOW_FAILED);
    assert!(f_no_find.calls.is_empty());

    // (3) continuing=false keeps existing error messages unchanged.
    s.smart_sub.auto_find_tr = true;
    let mut f_local = Fake {
        fail_window: true,
        ..Default::default()
    };
    run(&mut f_local, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert_eq!(f_local.note.get(), "Altyazı metni bu konumda okunamadı.");
    assert_eq!(f_local.calls, ["online"]);

    let mut f_remote = Fake {
        fail_window: true,
        remote_source: true,
        ..Default::default()
    };
    run(&mut f_remote, Policy::translate_only(&s), &[en()], &fit(), 0.).await;
    assert_eq!(f_remote.note.get(), "Gömülü altyazı bu sunucudan okunamadı.");
    assert_eq!(f_remote.calls, ["online"]);
}

#[tokio::test]
async fn op13_busy_then_pin_then_read() {
    let mut f = Fake { busy: Cell::new(true), pin_after_wait: true, ..Default::default() };
    f.drive(&settings(), &[en()]).await;
    assert_eq!(f.resume.get(), 90.);
    assert!(!f.calls.iter().any(|v| v == "search"));
}

#[tokio::test]
async fn op13_no_turkish_result_uses_aligned_english() {
    let mut f = Fake { online: Some(online_en()), ..Default::default() };
    f.drive(&settings(), &[]).await;
    assert!(f.calls.starts_with(&["search".into(),"online".into(),"window 30".into()]));
    assert_eq!(f.resume.get(),90.);
}

#[tokio::test]
async fn delay_edits_keep_verified_translation_running_to_the_end_of_the_file() {
    let mut source = en();
    source.external = true;
    source.external_filename = "verified.srt".into();
    let mut f = Fake { whole: true, lines: 50, verified: true, cancel: "delay", ..Default::default() };
    run(&mut f, Policy::translate_only(&settings()), &[source], &fit(), 22.5).await;
    assert_eq!(f.groups[0], [22, 23, 24, 25, 26, 27]);
    assert_eq!(f.groups[1].len(), 44);
    assert_eq!(f.updates, [(6, false), (50, true)]);
    assert_eq!(*f.progress.borrow(), [(0, 50), (6, 50), (50, 50)]);
    assert_eq!(f.delay_secs, 0.5);
    assert!(f.resume.get().is_infinite());
    assert!(!f.calls.iter().any(|c| c == "sync"));
}
