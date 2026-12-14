//! Boundary evidence from the audio around a candidate intro/recap end.
//!
//! After intro-skipper (GPL-3.0, `TimeAdjustmentHelper.AdjustIntroTimesAsync`):
//! an intro end is looked for in `[end - 5, end + 2]`, and the first silence
//! (≤ −50 dB for ≥ 0.33 s, ffmpeg `silencedetect`) starting in that window is
//! where the intro really ends. Here the same test also settles a conflict:
//! when the sources agree on the start but give different ends, the end that
//! has a silence at it is the one the audio supports. A black picture
//! starting in the same window counts the same way (a cut to black ends most
//! title sequences); a black picture alone is never credits proof — it is
//! only used to choose between ends the databases already gave.
//!
//! Only windows mpv already holds (streams) or the file itself (local) are
//! read; a window that was not analysed is no evidence either way.

use super::segment::{Confidence, Kind, Segment, Source};

/// intro-skipper's defaults: `AdjustWindowInward` 5 s, `AdjustWindowOutward` 2 s.
pub const INWARD: f64 = 5.0;
pub const OUTWARD: f64 = 2.0;

/// Silences, black pictures, and acoustic novelty transitions found in an
/// analysed stretch `[a, b]` (stream seconds).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
    pub a: f64,
    pub b: f64,
    pub quiet: Vec<(f64, f64)>,
    pub dark: Vec<(f64, f64)>,
    /// Acoustic novelty / adaptive-energy transition timestamps (solves
    /// continuous-music intro boundaries where no −50 dB silence occurs).
    pub novelty: Vec<f64>,
    /// Hard picture cuts (`vsig::cuts`), decoded only when the window has
    /// neither a silence nor a black picture.
    pub cuts: Vec<f64>,
}

/// A picture cut this close to a candidate end is where it ends (picture
/// signatures are `vsig::STEP` coarse, shot cuts are frame exact).
pub const CUT_NEAR: f64 = 1.0;

/// Where the media says an intro ending near `end` ends: `None` = not
/// analysed, `Some(None)` = analysed and nothing there, `Some(Some(t))` = a
/// silence (first choice, as intro-skipper), else a black picture, else the
/// picture cut nearest to `end` within `CUT_NEAR`, else an acoustic novelty
/// transition peak starting at `t`.
#[must_use]
pub fn boundary_near(end: f64, wins: &[Window]) -> Option<Option<f64>> {
    let (lo, hi) = (end - INWARD, end + OUTWARD);
    let w = wins.iter().find(|w| w.a <= lo + 0.05 && w.b >= hi - 0.05)?;
    let first = |v: &[(f64, f64)]| v.iter().map(|q| q.0).find(|&s| s >= lo && s <= hi);
    let cut = w.cuts.iter().copied().filter(|c| (c - end).abs() <= CUT_NEAR).min_by(|x, y| (x - end).abs().total_cmp(&(y - end).abs()));
    let nov = w.novelty.iter().copied().find(|&s| s >= lo && s <= hi);
    Some(first(&w.quiet).or_else(|| first(&w.dark)).or(cut).or(nov))
}

/// Whether a window still needs its picture cuts: no silence and no black
/// picture anywhere in it (those win over a cut).
#[must_use]
pub fn needs_cuts(a: f64, b: f64, quiet: &[(f64, f64)], dark: &[(f64, f64)]) -> bool {
    !quiet.iter().chain(dark).any(|q| q.0 >= a && q.0 <= b)
}

/// Intro/recap kinds whose candidate ends are worth a look.
fn refinable(s: &Segment) -> bool {
    matches!(s.kind, Kind::Intro | Kind::Recap) && s.explicit_end && s.confidence >= Confidence::Medium && !matches!(s.source, Source::User | Source::Chapter)
}

/// The windows to analyse for these candidates: `[end - 5, end + 2]` around
/// every distinct end, overlapping ones joined.
#[must_use]
pub fn wanted(cands: &[Segment]) -> Vec<(f64, f64)> {
    join(cands.iter().filter(|s| refinable(s)).map(|s| ((s.end - INWARD).max(0.0), s.end + OUTWARD)).collect())
}

/// Windows sorted, overlapping (or within 1 s) ones joined.
#[must_use]
pub fn join(mut v: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 + 1.0 => l.1 = l.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Candidates with the audio evidence applied, and what it decided.
///
/// Per kind, ends within 3 s are one group.
/// - One group with a silence: its ends move to the silence (refinement).
/// - Several groups, every one analysed, exactly one with a silence: that
///   group's ends move to it; the others are refuted (Low, so they no longer
///   cap the confidence). When another source independently agrees on the
///   start, the survivor becomes High: start agreed, end heard.
/// - Anything else changes nothing.
#[must_use]
pub fn apply(cands: &[Segment], wins: &[Window]) -> (Vec<Segment>, Vec<String>) {
    let mut out = cands.to_vec();
    let mut notes = Vec::new();
    if wins.is_empty() {
        return (out, notes);
    }
    for kind in [Kind::Intro, Kind::Recap] {
        let idx: Vec<usize> = (0..out.len()).filter(|&i| out[i].kind == kind && refinable(&out[i])).collect();
        if idx.is_empty() {
            continue;
        }
        // Groups of candidate indices by end.
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut sorted = idx.clone();
        sorted.sort_by(|&a, &b| out[a].end.total_cmp(&out[b].end));
        for i in sorted {
            match groups.last_mut() {
                Some(g) if (out[i].end - out[g[0]].end).abs() <= 3.0 => g.push(i),
                _ => groups.push(vec![i]),
            }
        }
        let ev: Vec<Option<Option<f64>>> = groups.iter().map(|g| boundary_near(out[g[0]].end, wins)).collect();
        let heard: Vec<usize> = (0..groups.len()).filter(|&k| matches!(ev[k], Some(Some(_)))).collect();
        let all_analysed = ev.iter().all(Option::is_some);
        let snap = |out: &mut Vec<Segment>, g: &[usize], t: f64| {
            for &i in g {
                out[i].end = t;
            }
        };
        match (groups.len(), heard.as_slice()) {
            (1, [k]) => {
                let Some(Some(t)) = ev[*k] else { continue };
                notes.push(format!("{} sonu ses/görüntü sınırına oturtuldu: {}", kind.label(), super::segment::clock(t)));
                snap(&mut out, &groups[*k], t);
            }
            (n, [k]) if n > 1 && all_analysed => {
                let Some(Some(t)) = ev[*k] else { continue };
                let g = groups[*k].clone();
                let src: Vec<Source> = g.iter().map(|&i| out[i].source).collect();
                let start = out[g[0]].start;
                let agreed = idx.iter().any(|&i| !src.contains(&out[i].source) && (out[i].start - start).abs() <= 3.0);
                let refuted: Vec<String> = groups.iter().enumerate().filter(|(j, _)| j != k).flat_map(|(_, gg)| gg.iter().map(|&i| format!("{} {}", out[i].source.label(), super::segment::clock(out[i].end)))).collect();
                for (j, gg) in groups.iter().enumerate() {
                    if j != *k {
                        for &i in gg {
                            out[i].confidence = Confidence::Low;
                        }
                    }
                }
                snap(&mut out, &g, t);
                if agreed {
                    for &i in &g {
                        out[i].confidence = Confidence::High;
                    }
                }
                notes.push(format!(
                    "{} sonu çelişkisi ses/görüntüde çözüldü: {} ({}), elenen: {}{}",
                    kind.label(),
                    super::segment::clock(t),
                    src.iter().map(|s| s.label()).collect::<Vec<_>>().join(", "),
                    refuted.join(", "),
                    if agreed { "; başlangıç bağımsız kaynakla doğrulandı" } else { "" }
                ));
            }
            (n, _) if n > 1 && all_analysed => notes.push(format!("{} sonu çelişkisi: ses/görüntü ayırt etmedi, elle düğme", kind.label())),
            _ => {}
        }
    }
    (out, notes)
}

// ─────────────── online segments against this file ───────────────

/// How far another cut may move an online segment (SkipDB's "shifted").
pub const SHIFT: f64 = 15.0;
/// How close a heard/seen boundary must be to where the shifted segment
/// puts it.
const TOL: f64 = 1.0;
/// Margin of a verification window beyond `SHIFT`.
const MARGIN: f64 = 1.5;
/// A credits picture this close to the shifted outro start backs it.
const VISUAL_NEAR: f64 = 10.0;

fn online(s: &Segment) -> bool {
    matches!(s.source, Source::SkipDb | Source::IntroDb | Source::TheIntroDb | Source::AniSkip) && matches!(s.kind, Kind::Intro | Kind::Recap | Kind::Outro)
}

/// The boundaries of an online segment this file can confirm: an intro's
/// start (not one at 0 s, nothing marks that) and explicit end; an outro's
/// start, and its end when it does not simply run to the end of the file.
fn bounds(s: &Segment) -> Vec<f64> {
    let mut v = Vec::new();
    match s.kind {
        Kind::Intro | Kind::Recap => {
            if s.start > 1.0 {
                v.push(s.start);
            }
            if s.explicit_end {
                v.push(s.end);
            }
        }
        Kind::Outro => {
            v.push(s.start);
            if s.explicit_end && (s.duration <= 0.0 || s.end < s.duration - 3.0) {
                v.push(s.end);
            }
        }
        _ => {}
    }
    v
}

fn span(b: f64, d: f64, margin: f64) -> (f64, f64) {
    let hi = b + SHIFT + margin;
    ((b - SHIFT - margin).max(0.0), if d > 0.0 { hi.min(d) } else { hi })
}

/// The windows to analyse so every online segment can be checked against
/// this file: `±(SHIFT + 1.5)` around each boundary, overlapping ones joined.
#[must_use]
pub fn verify_windows(cands: &[Segment]) -> Vec<(f64, f64)> {
    join(cands.iter().filter(|s| online(s)).flat_map(|s| bounds(s).into_iter().map(|b| span(b, s.duration, MARGIN))).collect())
}

/// Every boundary the media shows in `[lo, hi]`: both edges of silences and
/// black pictures, and acoustic novelty peaks. `None` = not analysed.
fn events(lo: f64, hi: f64, wins: &[Window]) -> Option<Vec<f64>> {
    let w = wins.iter().find(|w| w.a <= lo + 0.05 && w.b >= hi - 0.05)?;
    let mut v: Vec<f64> = w.quiet.iter().chain(&w.dark).flat_map(|q| [q.0, q.1]).chain(w.novelty.iter().copied()).filter(|&t| t >= lo && t <= hi).collect();
    v.sort_by(f64::total_cmp);
    Some(v)
}

/// The shift that puts every boundary of `bs` on an event of its window:
/// the one whose boundaries sit closest to their events (both edges of one
/// black picture both fit within `TOL`), then the smallest; `None` when
/// there is none within `SHIFT`.
fn shift_for(bs: &[f64], evs: &[Vec<f64>]) -> Option<f64> {
    let miss = |b: f64, ev: &[f64]| ev.iter().map(|x| (x - b).abs()).fold(f64::INFINITY, f64::min);
    evs[0]
        .iter()
        .map(|e| e - bs[0])
        .filter(|d| d.abs() <= SHIFT + TOL)
        .filter_map(|d| {
            let errs: Vec<f64> = bs.iter().zip(evs).map(|(b, ev)| miss(b + d, ev)).collect();
            errs.iter().all(|&e| e <= TOL).then(|| (errs.iter().sum::<f64>(), d))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.abs().total_cmp(&b.1.abs())))
        .map(|(_, d)| d)
}

/// Online segments checked against this file, and what was decided.
///
/// Every boundary must sit on a silence, a black picture or an acoustic
/// transition after one common shift of at most `SHIFT` (another cut, an
/// added logo, a trimmed recap):
/// - found: the segment moves by that shift and counts as checked against
///   this cut. An intro/recap whose start and end were both confirmed
///   becomes High; credits need also the credits picture of this file near
///   their start. An outro whose end reaches the end of the file then has
///   rest evidence (nothing after it) through the checked, explicit end.
/// - every window analysed and no shift fits: the file contradicts the
///   database; the segment drops to Low (never automatic, at most a button).
/// - not every window analysed, or a single confirmable boundary: no change.
#[must_use]
pub fn align(cands: &[Segment], wins: &[Window]) -> (Vec<Segment>, Vec<String>) {
    let mut out = cands.to_vec();
    let mut notes = Vec::new();
    if wins.is_empty() {
        return (out, notes);
    }
    for i in 0..out.len() {
        if !online(&out[i]) {
            continue;
        }
        let bs = bounds(&out[i]);
        let needed = if out[i].kind == Kind::Outro { 1 } else { 2 };
        if bs.len() < needed {
            continue;
        }
        let d = out[i].duration;
        let Some(evs) = bs.iter().map(|&b| { let (lo, hi) = span(b, d, TOL); events(lo, hi, wins) }).collect::<Option<Vec<_>>>() else { continue };
        let s = &mut out[i];
        let what = format!("{} {} {}", s.source.label(), s.kind.label(), super::segment::clock(s.start));
        let Some(shift) = shift_for(&bs, &evs) else {
            s.confidence = Confidence::Low;
            notes.push(format!("{what}: dosyanın ses/görüntü sınırlarıyla uyuşmadı (±{SHIFT:.0} sn), otomatik değil"));
            continue;
        };
        let pic = cands.iter().find(|v| v.kind == Kind::Outro && v.source == Source::Visual && (v.start - (s.start + shift)).abs() <= VISUAL_NEAR);
        let visual = s.kind != Kind::Outro || pic.is_some();
        // The picture saw the credits run to the last frames.
        let pic_to_end = pic.is_some_and(|v| v.explicit_end && v.end >= d - 3.0);
        if !visual {
            notes.push(format!("{what}: sınır uyuyor ({shift:+.1} sn) ama görsel jenerik henüz yok"));
            continue;
        }
        s.start = (s.start + shift).max(0.0);
        let to_end = s.kind == Kind::Outro && s.end >= d - 3.0 && d > 0.0;
        if s.explicit_end && !to_end {
            s.end += shift;
        }
        if to_end {
            // Credits the database runs to the file's end: that end is a
            // fact about this file only when the database gave it or the
            // credits picture reached the last frames.
            s.end = d;
            s.explicit_end |= pic_to_end;
        }
        s.duration_checked = true;
        s.confidence = Confidence::High;
        notes.push(format!("{what}: dosyada doğrulandı, kayma {shift:+.1} sn → {}–{}", super::segment::clock(s.start), super::segment::clock(s.end)));
    }
    (out, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(source: Source, start: f64, end: f64) -> Segment {
        Segment {
            kind: Kind::Intro,
            start,
            end,
            source,
            confidence: Confidence::Medium,
            content: "c".into(),
            version: "v".into(),
            duration: 3695.0,
            audio: String::new(),
            duration_checked: source == Source::SkipDb,
            explicit_end: true,
        }
    }

    #[test]
    fn picture_cut_snaps_a_coarse_end_only_when_near_and_unheard() {
        let mut w = Window { a: 140.0, b: 160.0, cuts: vec![141.0, 150.4, 153.0], novelty: vec![147.0], ..Window::default() };
        // Nearest cut within 1 s wins over the novelty peak.
        assert_eq!(boundary_near(150.0, std::slice::from_ref(&w)), Some(Some(150.4)));
        // No cut within 1 s: novelty as before.
        assert_eq!(boundary_near(151.8, std::slice::from_ref(&w)), Some(Some(147.0)));
        // A silence still comes first.
        w.quiet = vec![(148.0, 148.5)];
        assert_eq!(boundary_near(150.0, std::slice::from_ref(&w)), Some(Some(148.0)));
        assert!(!needs_cuts(140.0, 160.0, &w.quiet, &[]));
        assert!(needs_cuts(140.0, 160.0, &[(170.0, 171.0)], &[]));
    }

    #[test]
    fn windows_around_each_end() {
        let c = [seg(Source::SkipDb, 443.6, 457.2), seg(Source::TheIntroDb, 446.15, 545.184), seg(Source::IntroDb, 446.0, 546.0)];
        let w = wanted(&c);
        assert_eq!(w.len(), 2);
        assert!((w[0].0 - 452.2).abs() < 1e-6 && (w[0].1 - 459.2).abs() < 1e-6);
        assert!((w[1].0 - 540.184).abs() < 1e-6 && (w[1].1 - 548.0).abs() < 1e-6);
    }

    #[test]
    fn silence_settles_conflicting_intro_ends() {
        // GoT S1E1 shape: SkipDB ends mid-theme at 457, TheIntroDB at 545 where the theme stops.
        let d = 3695.0;
        let c = vec![seg(Source::SkipDb, 443.6, 457.2), seg(Source::TheIntroDb, 446.15, 545.184)];
        // Not analysed yet: nothing changes.
        assert_eq!(apply(&c, &[]).0, c);
        let wins = vec![Window { a: 452.0, b: 460.0, ..Window::default() }, Window { a: 540.0, b: 548.0, quiet: vec![(543.9, 545.0)], ..Window::default() }];
        let (r, notes) = apply(&c, &wins);
        assert_eq!(r[0].confidence, Confidence::Low, "the end inside the theme is refuted");
        assert_eq!((r[1].end, r[1].confidence), (543.9, Confidence::High), "start agreed by SkipDB, end heard");
        assert!(notes[0].contains("çözüldü"));
        let m = crate::services::smartskip::segment::merge(&r, d);
        assert_eq!((m[0].source, m[0].end, m[0].confidence), (Source::TheIntroDb, 543.9, Confidence::High));
        // Only one window analysed: no decision.
        let (r, _) = apply(&c, &wins[1..]);
        assert_eq!(r, c);
        // Both ends quiet: undecided, manual.
        let both = vec![Window { a: 452.0, b: 460.0, quiet: vec![(456.0, 456.5)], ..Window::default() }, wins[1].clone()];
        let (r, notes) = apply(&c, &both);
        assert_eq!(r, c);
        assert!(notes[0].contains("ayırt etmedi"));
    }

    #[test]
    fn single_end_snaps_like_intro_skipper() {
        let c = vec![seg(Source::IntroDb, 60.0, 150.0)];
        // A silence 1 s early snaps; one 6 s early or 3 s late is outside the window.
        let w = |q: f64| vec![Window { a: 140.0, b: 160.0, quiet: vec![(q, q + 0.5)], ..Window::default() }];
        assert_eq!(apply(&c, &w(149.0)).0[0].end, 149.0);
        assert_eq!(apply(&c, &w(144.0)).0[0].end, 150.0);
        assert_eq!(apply(&c, &w(153.0)).0[0].end, 150.0);
        assert_eq!(apply(&c, &w(149.0)).0[0].confidence, Confidence::Medium, "a silence alone proves nothing");
        // The user's and the chapters' ends are never moved.
        let u = vec![Segment { source: Source::User, ..c[0].clone() }];
        assert_eq!(apply(&u, &w(149.0)).0, u);
    }

    #[test]
    fn a_cut_to_black_settles_ends_when_the_music_runs_on() {
        // Real GoT S1E1: no −50 dB silence at either end (music runs on).
        let c = vec![seg(Source::SkipDb, 443.6, 457.2), seg(Source::TheIntroDb, 446.15, 545.184)];
        let quiet_none = vec![Window { a: 452.2, b: 459.2, ..Window::default() }, Window { a: 540.184, b: 547.184, ..Window::default() }];
        let (r, notes) = apply(&c, &quiet_none);
        assert_eq!(r, c);
        assert!(notes[0].contains("ayırt etmedi"));
        let mut dark = quiet_none.clone();
        dark[1].dark = vec![(544.6, 545.4)];
        let (r, _) = apply(&c, &dark);
        assert_eq!((r[1].end, r[1].confidence, r[0].confidence), (544.6, Confidence::High, Confidence::Low));
        // Black at both ends: undecided.
        dark[0].dark = vec![(455.0, 455.2)];
        assert_eq!(apply(&c, &dark).0, c);
        // Continuous music (no silence, no black — real GoT S1E1): acoustic novelty settles it!
        let mut nov = quiet_none;
        nov[1].novelty = vec![544.5];
        let (r, _) = apply(&c, &nov);
        assert_eq!((r[1].end, r[1].confidence, r[0].confidence), (544.5, Confidence::High, Confidence::Low));
    }

    fn db(kind: Kind, source: Source, start: f64, end: f64, explicit_end: bool, conf: Confidence) -> Segment {
        Segment { kind, start, end, source, confidence: conf, content: "c".into(), version: "v".into(), duration: 2700.0, audio: String::new(), duration_checked: false, explicit_end }
    }

    fn win(a: f64, b: f64) -> Window {
        Window { a, b, ..Window::default() }
    }

    #[test]
    fn shifted_db_intro_and_outro_align_to_this_cut_and_become_high() {
        use crate::services::smartskip::segment::{merge, nothing_after, Cmd, Flow, FlowCfg};
        let d = 2700.0;
        // The databases timed another cut: this file runs 5 s later.
        let intro = db(Kind::Intro, Source::TheIntroDb, 60.0, 150.0, true, Confidence::Medium);
        let outro = db(Kind::Outro, Source::TheIntroDb, 2600.0, d, false, Confidence::Low);
        let pic = Segment { source: Source::Visual, confidence: Confidence::Medium, duration_checked: true, ..db(Kind::Outro, Source::Visual, 2606.0, d, true, Confidence::Medium) };
        let cands = vec![intro.clone(), outro.clone(), pic.clone()];
        let w = verify_windows(&cands);
        assert_eq!(w.len(), 3, "intro start, intro end, credits start: {w:?}");
        assert!(w.iter().any(|&(a, b)| a <= 43.6 && b >= 76.4));
        // Cut to black before the theme, silence after it, a music change at the credits;
        // unrelated transitions around them.
        let mut ws = vec![win(w[0].0, w[0].1), win(w[1].0, w[1].1), win(w[2].0, w[2].1)];
        ws[0].dark = vec![(64.2, 65.0)];
        ws[0].novelty = vec![50.0, 72.5];
        ws[1].quiet = vec![(155.0, 155.6)];
        ws[1].novelty = vec![141.0];
        ws[2].novelty = vec![2590.0, 2605.0];
        let (r, notes) = align(&cands, &ws);
        assert_eq!((r[0].start, r[0].end, r[0].confidence, r[0].duration_checked), (65.0, 155.0, Confidence::High, true), "{notes:?}");
        assert_eq!((r[1].start, r[1].end, r[1].confidence, r[1].duration_checked, r[1].explicit_end), (2605.0, d, Confidence::High, true, true), "{notes:?}");
        let m = merge(&r, d);
        assert!(nothing_after(&m, d), "checked credits to the end: rest evidence");
        let cfg = FlowCfg { auto_intro: true, auto_next: true, countdown: 5.0, outro_countdown: 4.0, first_of_season_watch: false, has_next: true };
        let mut f = Flow::new(m, d, cfg);
        let mut cmd = Cmd::None;
        for i in 650..=760 {
            cmd = f.on_time(f64::from(i) / 10.0).1;
            if cmd != Cmd::None {
                break;
            }
        }
        assert_eq!(cmd, Cmd::Seek(155.0), "aligned intro skips on its own to the shifted end");
        // Without the credits picture the start fits but the outro stays as it was.
        let (r, _) = align(&cands[..2], &ws);
        assert_eq!((r[1].start, r[1].confidence), (2600.0, Confidence::Low));
        // Not every window analysed yet: nothing changes.
        assert_eq!(align(&cands, &ws[..1]).0, cands);
    }

    #[test]
    fn db_segment_the_file_contradicts_never_skips_on_its_own() {
        use crate::services::smartskip::segment::{merge, Cmd, Flow, FlowCfg};
        let d = 2700.0;
        let a = db(Kind::Intro, Source::TheIntroDb, 60.0, 150.0, true, Confidence::Medium);
        let b = db(Kind::Intro, Source::IntroDb, 60.5, 149.0, true, Confidence::Medium);
        let cands = vec![a.clone(), b];
        // Agreement alone would make it High (automatic).
        assert_eq!(merge(&cands, d)[0].confidence, Confidence::High);
        let w = verify_windows(&cands);
        let mut ws: Vec<Window> = w.iter().map(|&(x, y)| win(x, y)).collect();
        // Boundaries are there, but no single shift fits both ends.
        ws[0].novelty = vec![47.0, 80.0];
        ws[1].quiet = vec![(140.0, 140.5)];
        let (r, notes) = align(&cands, &ws);
        assert!(r.iter().all(|s| s.confidence == Confidence::Low), "{notes:?}");
        assert!(notes[0].contains("uyuşmadı"));
        let m = merge(&r, d);
        assert!(m.iter().all(|s| s.confidence < Confidence::High), "at most a button");
        let cfg = FlowCfg { auto_intro: true, auto_next: true, countdown: 5.0, outro_countdown: 4.0, first_of_season_watch: false, has_next: true };
        let mut f = Flow::new(m, d, cfg);
        assert!((600..1490).all(|i| f.on_time(f64::from(i) / 10.0).1 == Cmd::None), "no automatic skip");
    }

}
