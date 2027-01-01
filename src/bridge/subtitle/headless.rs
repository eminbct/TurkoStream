//! A Turkish subtitle for a file on the disk, without a player: what the
//! source, OpenSubtitles or the user's own providers offer, timed against the
//! file itself, else the file's own subtitle translated: people's words come
//! before a machine's, as in `flow`. Used by offline downloads.

use super::{build_fit, fusion, is_text_sub_codec, services, subfiles, sub_sync, sync_source, Arc, Duration, PathBuf, SubHint};
use services::downloader::Info;
use services::opensubtitles as os;
use services::subtitle_extract::{extract_doc_from_file, extract_doc_from_video, looks_healthy_turkish, SubDoc};
use subfiles::SubItem;

/// Failed batches before a translation is given up.
const MISSES: u32 = 4;

pub(crate) struct Ask<'a> {
    pub video: &'a std::path::Path,
    pub info: &'a Info,
    pub hint: SubHint,
    /// Subtitles the source listed next to the video.
    pub offered: Vec<SubItem>,
    /// Where the subtitle is put.
    pub dir: &'a std::path::Path,
    /// The settings let subtitle lines go to the translation service.
    pub translate: bool,
    pub alive: Arc<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Got {
    /// The file has a Turkish text subtitle of its own.
    InFile,
    Made(PathBuf),
    Nothing,
}

/// The stem every subtitle of a download is written under.
pub(crate) const STEM: &str = "video.tr";

pub(crate) async fn turkish(ask: Ask<'_>) -> Got {
    if ask.info.streams.iter().any(|s| s.kind == "subtitle" && is_text_sub_codec(&s.codec) && !partial(&s.title) && services::fusion::Lang::of(&s.lang, &s.title).turkish()) {
        return Got::InFile;
    }
    let mut timing = Timing::of(&ask).await;
    let mut loose: Option<SubDoc> = None;
    for item in ask.offered.iter().filter(|i| services::fusion::Lang::of(&i.lang, &i.name).named_turkish()).take(3) {
        if !(ask.alive)() { return Got::Nothing; }
        let Ok(path) = subfiles::fetch(item, ask.dir).await else { continue };
        let Some(mut doc) = read(&path) else { continue };
        if timing.fit(&mut doc, &ask).await { return write(&doc, ask.dir); }
        // It came with this very source: right even where nothing proves it.
        loose = loose.or(Some(doc));
    }
    for (mut doc, sure) in Box::pin(found_online(&ask)).await {
        if !(ask.alive)() { return Got::Nothing; }
        if timing.fit(&mut doc, &ask).await { return write(&doc, ask.dir); }
        if sure { loose = loose.or(Some(doc)); }
    }
    if let Some(doc) = loose { return write(&doc, ask.dir); }
    if let Some(mut doc) = timing.own.take().filter(|_| ask.translate) {
        if translate(&mut doc, &ask.alive, |v, n| Box::pin(async move { services::translate::batch(v, n).await })).await {
            return write(&doc, ask.dir);
        }
    }
    Got::Nothing
}

/// Signs, songs or foreign lines only: not the film's dialogue.
fn partial(title: &str) -> bool {
    let t = title.to_lowercase();
    ["forced", "signs", "songs", "zorunlu", "commentary"].iter().any(|w| t.contains(w))
}

fn read(path: &std::path::Path) -> Option<SubDoc> {
    let doc = extract_doc_from_file(&path.to_string_lossy(), "", true).ok()?;
    (doc.cues.len() >= 12 && looks_healthy_turkish(&doc.render())).then_some(doc)
}

fn write(doc: &SubDoc, dir: &std::path::Path) -> Got {
    let out = dir.join(format!("{STEM}.{}", doc.format.ext()));
    if doc.write_atomic(&out).is_ok() { Got::Made(out) } else { Got::Nothing }
}

/// OpenSubtitles' best Turkish answers, and whether each is known to belong to
/// exactly this file.
async fn found_online(ask: &Ask<'_>) -> Vec<(SubDoc, bool)> {
    let mut hint = ask.hint.clone();
    if hint.hash.is_none() {
        let video = ask.video.to_string_lossy().into_owned();
        hint.hash = tokio::task::spawn_blocking(move || os::compute_hash(&video)).await.ok().and_then(Result::ok);
    }
    let fit = build_fit(&hint, "", 0., ask.info.duration.unwrap_or(0.));
    let query = if hint.query.is_empty() { hint.title.clone() } else { hint.query.clone() };
    let list = match Box::pin(os::search(hint.hash.clone(), &query, "tur", &fit)).await {
        Ok(l) => l,
        Err(e) => { tracing::info!(error = %e, "download: subtitle search failed"); return Vec::new(); }
    };
    let Some(pick) = os::pick_auto_tr_with_alternates(&list, &fit) else { return Vec::new() };
    let (mut out, mut seen) = (Vec::new(), os::SeenContent::default());
    for r in std::iter::once(pick.best).chain(pick.alternates) {
        if let Ok(path) = os::download_result(r, ask.dir, &fit).await {
            // The same subtitle under another name has the same timing.
            if !seen.is_new(&path) { continue; }
            if let Some(doc) = read(&path) { out.push((doc, !pick.relaxed && r.matched_by == "moviehash")); }
        }
    }
    out
}

/// What a subtitle is timed against: the file's own subtitle, which costs no
/// analysis and is exact, else its sound.
struct Timing {
    own: Option<SubDoc>,
    source: fusion::sync::Source,
    reads: fusion::sync::Reads,
    heard: Vec<(f64, Vec<f32>)>,
}

impl Timing {
    async fn of(ask: &Ask<'_>) -> Self {
        let video = ask.video.to_string_lossy().into_owned();
        let mut own = None;
        let mut subs: Vec<_> = ask.info.of("subtitle").filter(|s| is_text_sub_codec(&s.codec) && !partial(&s.title)).collect();
        subs.sort_by_key(|s| !s.lang.to_ascii_lowercase().starts_with("en"));
        for s in subs.into_iter().take(3) {
            if !(ask.alive)() { break; }
            let ass = matches!(s.codec.as_str(), "ass" | "ssa");
            let Ok(doc) = extract_doc_from_video(&video, 0, Some(i64::from(s.index)), ass, None, None).await else { continue };
            let spans = sub_sync::dialogue_spans(&doc);
            let long = spans.first().zip(spans.last()).is_some_and(|(a, b)| b.1 - a.0 >= ask.info.duration.unwrap_or(0.) * 0.5);
            if spans.len() >= 40 && long { own = Some(doc); break; }
        }
        // The original sound: a dub's lines start at other moments.
        let turkish = |s: &&services::downloader::Stream| services::fusion::Lang::of(&s.lang, &s.title).turkish();
        let stream = ask.info.of("audio").find(|s| !turkish(s) && !partial(&s.title)).or_else(|| ask.info.of("audio").next()).map(|s| s.index);
        Self { own, source: sync_source(&video, None, stream), reads: fusion::sync::Reads::default(), heard: Vec::new() }
    }

    /// Moves `doc` onto the file's timeline. `false`: nothing proves where it belongs.
    async fn fit(&mut self, doc: &mut SubDoc, ask: &Ask<'_>) -> bool {
        let duration = ask.info.duration.unwrap_or(0.);
        let plan = if let Some(own) = &self.own {
            sub_sync::sync_to_reference(&sub_sync::dialogue_spans(doc), &sub_sync::dialogue_spans(own), duration, &[])
        } else if self.source.stream.is_some() {
            let alive = || (ask.alive)();
            sub_sync::sync_standalone_subtitle_with(doc, &self.source, &self.reads, duration, &[], &alive, &alive, sub_sync::Reach::Full, None, &Vec::new, &mut self.heard).await
        } else {
            return false;
        };
        tracing::info!(own = self.own.is_some(), verified = plan.verified(), summary = %plan.summary(), "download: subtitle timing");
        plan.apply(doc);
        plan.verified()
    }
}

type Lines = Result<Vec<String>, String>;

/// Turns every line Turkish, or reports that it could not.
async fn translate(doc: &mut SubDoc, alive: &Arc<dyn Fn() -> bool + Send + Sync>, send: impl for<'a> Fn(Vec<String>, &'a std::sync::atomic::AtomicU64) -> std::pin::Pin<Box<dyn std::future::Future<Output = Lines> + Send + 'a>> + Send + Sync) -> bool {
    let singles = std::sync::atomic::AtomicU64::new(0);
    let (_keep, cancel) = tokio::sync::watch::channel(false);
    let cues: Vec<usize> = (0..doc.cues.len()).filter(|i| !doc.cues[*i].anchor.translatable.trim().is_empty()).collect();
    let texts: Vec<String> = cues.iter().map(|i| doc.cues[*i].anchor.translatable.clone()).collect();
    let view: Vec<(usize, &str)> = texts.iter().enumerate().map(|(i, t)| (i, t.as_str())).collect();
    let mut misses = 0;
    for group in services::translate::plan_batches(&view) {
        let ids: Vec<usize> = group.into_iter().map(|n| cues[n]).collect();
        while services::translate::translate_doc_with(doc, &ids, "tr", cancel.clone(), |v| send(v, &singles)).await.is_err() {
            misses += 1;
            if misses >= MISSES || !alive() { return false; }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if !alive() { return false; }
    }
    !cues.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::atomic::AtomicU32;

    fn srt(shift: f64, word: &str) -> String {
        use std::fmt::Write as _;
        let clock = |t: f64| { let ms = (t * 1000.).round() as u64; format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000) };
        let mut out = String::new();
        for i in 0..130u32 {
            let t = 5. + f64::from((i * 37) % 11).mul_add(0.17, f64::from(i) * 4.);
            let _ = write!(out, "{}\n{} --> {}\n<i>{word} number {i}</i>\n\n", i + 1, clock(t + shift), clock(t + shift + 1.6 + f64::from((i * 13) % 7) * 0.2));
        }
        out
    }

    #[tokio::test]
    async fn a_shifted_subtitle_lands_on_the_files_own_and_a_translation_keeps_its_time() {
        let ff = services::subtitle_extract::find_ffmpeg_cached().expect("ffmpeg");
        let dir = std::env::temp_dir().join(format!("ts_headless_sub_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("en.srt"), srt(0., "Line")).unwrap();
        std::fs::write(dir.join("tr.srt"), srt(-2.5, "Satır")).unwrap();
        let video = dir.join("video.mkv");
        assert!(std::process::Command::new(&ff).args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=s=64x36:r=2:d=560", "-i"]).arg(dir.join("en.srt"))
            .args(["-map", "0", "-map", "1", "-c:s", "srt", "-metadata:s:s:0", "language=eng"]).arg(&video).status().unwrap().success());
        let info = services::downloader::inspect(&video).await.unwrap();
        let ask = Ask { video: &video, info: &info, hint: SubHint::default(), offered: Vec::new(), dir: &dir, translate: true, alive: Arc::new(|| true) };
        let mut timing = Timing::of(&ask).await;
        let own = timing.own.clone().expect("the file's subtitle");
        let mut doc = read(&dir.join("tr.srt")).unwrap();
        assert!(timing.fit(&mut doc, &ask).await);
        assert!(doc.cues[3].start_ms.abs_diff(own.cues[3].start_ms) < 80, "{} {}", doc.cues[3].start_ms, own.cues[3].start_ms);
        let Got::Made(out) = write(&doc, &dir) else { panic!("not written") };
        assert_eq!(out.file_name().unwrap(), "video.tr.srt");

        // The first answer is an error: asked again, nothing lost.
        let asked = Arc::new(AtomicU32::new(0));
        let (n, mut tr) = (asked.clone(), own.clone());
        assert!(translate(&mut tr, &ask.alive, |v, _| {
            let first = n.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move { if first { Err("busy".into()) } else { Ok(v.iter().map(|l| l.replace("Line number", "Satır no")).collect()) } })
        }).await);
        assert!(asked.load(Ordering::SeqCst) > 2, "sent in batches");
        assert!(tr.render().contains("Satır no 129") && !tr.render().contains("Line"), "{}", &tr.render()[..200]);
        assert_eq!(tr.cues[9].start_ms, own.cues[9].start_ms);
        // A service that never answers ends it, and the original stays out of the file.
        assert!(!translate(&mut own.clone(), &(Arc::new(|| false) as Arc<dyn Fn() -> bool + Send + Sync>), |_, _| Box::pin(async { Err("off".into()) })).await);

        // A Turkish subtitle of the file's own needs nothing.
        let mut has = info.clone();
        has.streams.push(services::downloader::Stream { index: 9, kind: "subtitle".into(), codec: "subrip".into(), lang: "tur".into(), ..Default::default() });
        assert_eq!(Box::pin(turkish(Ask { info: &has, ..ask })).await, Got::InFile);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
