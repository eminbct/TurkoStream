//! A dub for a file on the disk, found and measured without a player: the same
//! discovery, analysis and picture matcher the playing video uses. Used by
//! offline downloads, which put the dub into the finished file.

use super::{checked, examine, far_frames, host_of, sync, visual, Arc, Candidate, Duration, HttpCtx, Instant, Origin, Source, Verdict, PER_CAND, S, VIS_AGREE};
use crate::bridge::catalog::{find_dubs, DubLink, DubQuery};

/// Candidates looked at for one file, and the time for all of them.
const MAX: usize = 10;
const TOTAL: Duration = Duration::from_secs(360);
/// Nothing new from the other providers for this long: the search is over.
const QUIET: Duration = Duration::from_secs(75);
/// Seconds of the file compared at each place, and how far around the expected
/// one its counterpart is looked for when no offset is known yet.
const SPAN: f64 = 16.;
const WIDE: f64 = 24.;

/// A dub that was proven to lie on the file's timeline:
/// `t_dub = (t_video + offset) * tempo`.
#[derive(Clone, Debug)]
pub(crate) struct DubFound {
    pub ctx: HttpCtx,
    pub stream: u32,
    pub channels: u32,
    pub offset: f64,
    pub tempo: Option<f64>,
}

pub(crate) struct Ask<'a> {
    pub video: &'a std::path::Path,
    pub duration: f64,
    /// ffmpeg index and language of the file's own sound to compare with.
    pub sound: Option<(u32, String)>,
    pub query: DubQuery,
    /// Links of the same episode already at hand, looked at first.
    pub known: Vec<DubLink>,
    /// `false` ends the search.
    pub alive: Arc<dyn Fn() -> bool + Send + Sync>,
    /// `false` while a video being watched needs the network.
    pub may: Arc<dyn Fn() -> bool + Send + Sync>,
}

struct Abort(tokio::task::AbortHandle);
impl Drop for Abort {
    fn drop(&mut self) { self.0.abort(); }
}

pub(crate) async fn headless_dub(ask: Ask<'_>) -> Option<DubFound> {
    let main = Source { ctx: HttpCtx { url: ask.video.to_string_lossy().into_owned(), ..HttpCtx::default() }, stream: ask.sound.as_ref().map(|s| s.0) };
    let main_lang = ask.sound.as_ref().map(|s| s.1.as_str()).filter(|l| !l.is_empty());
    let reads = Arc::new(sync::Reads::default());
    let may = ask.may.clone();
    reads.defer_while(Arc::new(move || !may()));
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let _search = Abort(tokio::spawn(find_dubs(ask.query, tx, None)).abort_handle());
    let (end, mut known) = (Instant::now() + TOTAL, ask.known.into_iter());
    let mut seen = std::collections::HashSet::new();
    // A dub of another speed plays with its sound encoded again: one of the
    // video's own speed is preferred while the search still brings some.
    let mut other_speed: Option<DubFound> = None;
    let mut tried = 0;
    while tried < MAX && Instant::now() < end {
        while !(ask.may)() && (ask.alive)() { tokio::time::sleep(Duration::from_secs(1)).await; }
        if !(ask.alive)() { return None; }
        let next = match known.next() {
            Some(d) => Some(d),
            None => tokio::time::timeout(QUIET.min(end.saturating_duration_since(Instant::now())), rx.recv()).await.ok().flatten(),
        };
        let Some(d) = next else { break };
        if !seen.insert((d.ctx.url.clone(), d.track)) { continue; }
        let lang = d.lang();
        let (ctx, isolation) = checked(&main.ctx, d.ctx);
        if isolation.is_err() || reads.forbidden(&ctx) { continue; }
        tried += 1;
        let cand = Candidate { origin: Origin::OtherProvider, isolation, lang, title: d.title, ctx, audio_only: d.track, seek_ok: None, failed: false };
        let o = Box::pin(examine(&main, main_lang, &cand, ask.duration, &reads, Instant::now() + PER_CAND, &|_| {}, None, &|_| false)).await;
        tracing::info!(host = %host_of(&cand.ctx), provider = %d.provider, verdict = ?o.verdict, identified = o.identified, auto = o.auto, "download: dub candidate");
        // Only sound that is known to be the Turkish dub goes into the file.
        let Some(pick) = o.pick.as_ref().filter(|_| o.identified) else { continue };
        let found = |offset, tempo| DubFound { ctx: cand.ctx.clone(), stream: pick.index, channels: pick.channels, offset, tempo };
        if let (Verdict::Verified { offset, .. }, true, None) = (&o.verdict, o.auto, o.tempo) {
            return Some(found(*offset, None));
        }
        if o.audio_only || matches!(o.verdict, Verdict::SameAudio) { continue; }
        // The sound alone did not settle it: two far apart scenes must.
        let (near, tempo) = match o.verdict {
            Verdict::Tempo { rate, offset } => (offset, Some(rate)),
            Verdict::Verified { offset, .. } | Verdict::Weak { offset, .. } | Verdict::Visual { offset, .. } => (Some(offset), None),
            _ => (None, None),
        };
        if tempo.is_some() && other_speed.is_some() { continue; }
        let (m, c, alive, duration) = (main.ctx.clone(), cand.ctx.clone(), ask.alive.clone(), ask.duration);
        let proof = tokio::task::spawn_blocking(move || picture(&m, &c, duration, near, tempo, &|| alive())).await.ok().flatten();
        tracing::info!(host = %host_of(&cand.ctx), ?proof, "download: dub picture proof");
        match proof {
            Some((offset, None)) => return Some(found(offset, None)),
            Some((offset, rate)) => other_speed = other_speed.or_else(|| Some(found(offset, rate))),
            None => {}
        }
    }
    other_speed
}

/// Where a scene at `at` of the video lies in a file that runs at `rate`, with
/// `reach` seconds around it.
fn place(at: f64, reach: f64, rate: Option<f64>) -> (f64, f64) {
    let r = rate.unwrap_or(1.);
    (((at - reach) * r).max(0.), (at + SPAN + reach) * r)
}

/// The offset (and speed) at which the pictures of both files agree at two places
/// far apart. `None`: not proven.
fn picture(main: &HttpCtx, cand: &HttpCtx, duration: f64, near: Option<f64>, tempo: Option<f64>, alive: &dyn Fn() -> bool) -> Option<(f64, Option<f64>)> {
    let end = Instant::now() + Duration::from_secs(90);
    let mut found: Vec<(f64, f64, Option<f64>)> = Vec::new();
    let mut speed = tempo;
    for share in [0.25, 0.70, 0.45, 0.85] {
        let pos = duration * share;
        if !alive() || Instant::now() >= end { return None; }
        // The first place decides where the next ones are looked for.
        let guess = found.first().map(|f| f.1).or(near);
        let rate = found.first().map_or(speed, |f| f.2);
        let (mid, reach) = (guess.unwrap_or(0.), if guess.is_some() { 4. } else { WIDE });
        let scene = |rate: Option<f64>| {
            let (from, to) = place(pos + mid, reach, rate);
            far_frames(cand, from, to, None, duration, &[], alive, end)
        };
        let Some(main_fr) = far_frames(main, pos, pos + SPAN, None, duration, &[], alive, end) else { continue };
        let Some(mut cand_fr) = scene(rate) else { continue };
        // The pictures' own rates name the speed; it must not contradict the sound's.
        let measured = visual::film_ratio(&main_fr, &cand_fr);
        let rate = match (rate, measured) {
            (Some(a), Some(b)) if (a - b).abs() < 1e-4 => Some(b),
            (None, Some(b)) => {
                // Read as if both ran alike: an hour in, the scene is minutes off.
                speed = measured;
                let Some(again) = scene(measured) else { continue };
                cand_fr = again;
                Some(b)
            }
            (None, None) => None,
            _ => return None,
        };
        if let Some(r) = rate { visual::on_main_clock(&mut cand_fr, r); }
        let (visual::Outcome::Lock { offset, .. }, _) = visual::analyse(&main_fr, &cand_fr, &visual::Params::default()) else { continue };
        if let Some(&(at, first, r)) = found.first() {
            if (first - offset).abs() > VIS_AGREE || r != rate { return None; }
            if (pos - at).abs() >= 0.15 * duration { return Some((f64::midpoint(first, offset), rate)); }
        }
        found.push((pos, offset, rate));
    }
    None
}

/// The dub the player has locked for `url`, with the map it plays with: a
/// download of that video takes it over instead of searching again.
pub(crate) fn locked(url: &str) -> Option<DubFound> {
    S.with(|s| {
        let s = s.borrow();
        if s.main.as_ref().is_none_or(|m| m.url != url) { return None; }
        let a = s.applied.as_ref().filter(|a| a.on && !a.manual)?;
        let r = s.rows.get(a.row).filter(|r| r.verdict.as_ref().is_some_and(|v| v.verified() || matches!(v, Verdict::Visual { .. } | Verdict::Tempo { .. })))?;
        let pick = r.pick.as_ref()?;
        Some(DubFound { ctx: r.cand.ctx.clone(), stream: pick.index, channels: pick.channels, offset: a.offset, tempo: r.tempo })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scene_of_another_speed_is_looked_for_where_it_lies() {
        // 2590 s into the video, a 25 fps copy shows the scene 106 s earlier.
        let pal = 24000. / 1001. / 25.;
        let (at, end) = (2590. * pal, (2590. + SPAN) * pal);
        let (from, to) = place(2590., WIDE, Some(pal));
        assert!(from < at && to > end, "{from}..{to} misses {at}..{end}");
        let (from, _) = place(2590., WIDE, None);
        assert!(from > end);
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
    fn two_scenes_prove_an_offset_and_a_speed() {
        let ff = crate::services::subtitle_extract::find_ffmpeg_cached().expect("ffmpeg");
        let d = std::env::temp_dir().join(format!("ts_headless_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let run = |args: &[&str]| assert!(std::process::Command::new(&ff).args(["-v", "error", "-y"]).args(args).status().unwrap().success());
        let p = |n: &str| d.join(n).to_string_lossy().into_owned();
        // Clouds that change without ever repeating: random grids half a second
        // apart, blended in between.
        let mut seed = 7u32;
        let mut grid = || -> Vec<f32> { (0..40).map(|_| { seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (seed >> 24) as f32 }).collect() };
        let (mut raw, mut a) = (Vec::new(), grid());
        for _ in 0..320 {
            let b = grid();
            for k in 0..12u8 { raw.extend(a.iter().zip(&b).map(|(x, y)| (x + (y - x) * f32::from(k) / 12.) as u8)); }
            a = b;
        }
        std::fs::write(d.join("raw"), raw).unwrap();
        run(&["-f", "rawvideo", "-pix_fmt", "gray", "-s", "8x5", "-r", "24", "-i", &p("raw"), "-vf", "scale=320:180,format=yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-g", "24", &p("main.mkv")]);
        run(&["-ss", "2.5", "-i", &p("main.mkv"), "-c:v", "libx264", "-preset", "ultrafast", "-g", "24", &p("late.mkv")]);
        run(&["-r", "25", "-i", &p("main.mkv"), "-c:v", "libx264", "-preset", "ultrafast", "-g", "24", &p("pal.mkv")]);
        let ctx = |n: &str| HttpCtx { url: p(n), ..HttpCtx::default() };
        let (o, r) = picture(&ctx("main.mkv"), &ctx("late.mkv"), 160., None, None, &|| true).expect("offset");
        assert!((o + 2.5).abs() < 0.05 && r.is_none(), "{o} {r:?}");
        let (o, r) = picture(&ctx("main.mkv"), &ctx("pal.mkv"), 160., None, None, &|| true).expect("speed");
        assert!(o.abs() < 0.06 && r.is_some_and(|r| (r - 24. / 25.).abs() < 1e-6), "{o} {r:?}");
        assert_eq!(picture(&ctx("main.mkv"), &ctx("late.mkv"), 160., None, None, &|| false), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}
